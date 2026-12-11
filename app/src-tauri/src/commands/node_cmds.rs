//! Unified `nodeId` resolution, read-only folder `VirtualTree` syncing,
//! startup personal-DB migration, and `smartlib://` link upgrading on save.

use super::{AppState, Library};
use serde::{Deserialize, Serialize};
use smart_library_core::node_id::{
    self, NavIdMap, VirtualTree, VirtualTreeSyncReport, VIRTUAL_TREE_FILE,
};
use smart_library_core::props::Dims;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tauri::State;

mod resolve;
mod migrate;
#[cfg(test)]
mod tests;


#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedTarget {
    pub lib: String,
    pub node_id: String,
    pub book_id: Option<String>,
    pub path: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ResolveNodeReq {
    pub lib: String,
    #[serde(default)]
    pub node_id: Option<String>,
    #[serde(default)]
    pub book_id: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ResolvedNodeDto {
    pub lib: String,
    pub node_id: String,
    pub book_id: Option<String>,
    pub path: String,
    pub resolved: bool,
}

/// Snapshot pre-nodeId SQLite DBs and JSON state into `<data_dir>/.pre-nodeid-backup`
/// **before** any DB is opened or schema-migrated (e.g., before `History::init` rebuilds
/// `history.db`). No-op if the backup directory already exists or all existing DBs are
/// already at their target `user_version`.
pub(crate) fn snapshot_pre_nodeid_backup_if_needed(config_dir: &Path, data_dir: &Path) {
    let bak_dir = data_dir.join(".pre-nodeid-backup");
    if bak_dir.exists() {
        return;
    }
    let db_targets: &[(&str, u32)] = &[
        ("history.db", smart_library_core::history::SCHEMA_VERSION),
        ("marks.db", smart_library_core::marks::SCHEMA_VERSION),
        ("props.db", smart_library_core::props::SCHEMA_VERSION),
        ("ai_chat.db", smart_library_core::ai_chat::SCHEMA_VERSION),
        ("snapshots.db", smart_library_core::snapshots::SCHEMA_VERSION),
    ];
    let any_needs_migration = db_targets.iter().any(|(name, target)| {
        let p = data_dir.join(name);
        if !p.is_file() {
            return false;
        }
        if *name == "history.db" && smart_library_core::backup::history_needs_schema_rebuild(&p) {
            return true;
        }
        smart_library_core::backup::sqlite_user_version(&p).unwrap_or(0) < (*target as i64)
    });
    if !any_needs_migration {
        return;
    }
    if std::fs::create_dir_all(&bak_dir).is_err() {
        return;
    }
    for (db_name, _) in db_targets {
        let src = data_dir.join(db_name);
        if src.is_file() {
            let dst = bak_dir.join(db_name);
            if let Err(e) = smart_library_core::backup::snapshot_sqlite(&src, &dst) {
                eprintln!(
                    "pre-nodeid SQLite snapshot failed for {db_name}, falling back to copy: {e}"
                );
                let _ = std::fs::copy(&src, &dst);
            }
        }
    }
    let ws_src = data_dir.join("workspace.json");
    if ws_src.is_file() {
        let _ = std::fs::copy(&ws_src, bak_dir.join("workspace.json"));
    }
    let settings_src = config_dir.join("settings.json");
    if settings_src.is_file() {
        let _ = std::fs::copy(&settings_src, bak_dir.join("settings.json"));
    }
}

impl AppState {
    pub(crate) fn virtual_tree_path(&self, lib_id: &str) -> PathBuf {
        self.data_dir.join("repos").join(lib_id).join(VIRTUAL_TREE_FILE)
    }

    /// Re-associate `old_id` -> `new_id` across all 5 personal SQLite DBs.
    /// Used when a read-only folder gains an authoritative `.meta.json` ID
    /// for a node that previously had a `VirtualTree`-generated ID.
    pub(crate) fn rekey_node_id_all_dbs(&self, lib_id: &str, old_id: &str, new_id: &str) -> Result<(), String> {
        if old_id.is_empty() || new_id.is_empty() || old_id == new_id {
            return Ok(());
        }
        let mut errs = Vec::new();
        if let Err(e) = self.marks.rekey_node_id(lib_id, old_id, new_id) {
            errs.push(format!("marks: {e}"));
        }
        if let Err(e) = self.props.rekey_node_id(lib_id, old_id, new_id) {
            errs.push(format!("props: {e}"));
        }
        if let Err(e) = self.history.rekey_node_id(lib_id, old_id, new_id) {
            errs.push(format!("history: {e}"));
        }
        if let Err(e) = self.snapshots.rekey_node_id(lib_id, old_id, new_id) {
            errs.push(format!("snapshots: {e}"));
        }
        if let Err(e) = self.ai_chat.rekey_node_id(lib_id, old_id, new_id) {
            errs.push(format!("ai_chat: {e}"));
        }
        if errs.is_empty() {
            Ok(())
        } else {
            Err(format!("迁移节点 ID（{old_id} -> {new_id}）部分失败：{}", errs.join("；")))
        }
    }

    /// Load/sync the persistent `VirtualTree` for a read-only folder library.
    /// Automatically applies any `(old_id, meta_id)` rekey pairs across all 5 DBs.
    pub(crate) fn sync_readonly_virtual_tree(
        &self,
        lib: &Library,
    ) -> Result<VirtualTreeSyncReport, String> {
        let folder = self.folder(lib)?;
        let vt_path = self.virtual_tree_path(&lib.id);
        let mut vt = {
            let guard = self.virtual_trees.read().unwrap();
            guard
                .get(&lib.id)
                .cloned()
                .unwrap_or_else(|| VirtualTree::load(&vt_path))
        };
        let report = vt.sync_with_folder(&folder)?;
        if report.changed || !vt_path.is_file() {
            vt.save(&vt_path)?;
        }
        let pending = vt.pending_rekeys().to_vec();
        let mut rekey_err: Option<String> = None;
        let mut cleared_any = false;
        for (old_id, new_id) in pending {
            match self.rekey_node_id_all_dbs(&lib.id, &old_id, &new_id) {
                Ok(()) => {
                    if vt.mark_rekey_done(&old_id, &new_id) {
                        cleared_any = true;
                    }
                }
                Err(e) => {
                    eprintln!("{e}");
                    rekey_err.get_or_insert(e);
                }
            }
        }
        if cleared_any {
            vt.save(&vt_path)?;
        }
        self.virtual_trees.write().unwrap().insert(lib.id.clone(), vt);
        if let Some(e) = rekey_err {
            return Err(e);
        }
        Ok(report)
    }

    /// Ensure the in-memory bidirectional `FolderNodeIndex` is populated for a
    /// writable folder library.
    pub(crate) fn ensure_folder_node_index(&self, lib: &Library) -> Result<(), String> {
        if self.folder_node_indexes.read().unwrap().contains_key(&lib.id) {
            return Ok(());
        }
        let folder = self.folder(lib)?;
        let idx = folder.build_node_index()?;
        self.folder_node_indexes
            .write()
            .unwrap()
            .insert(lib.id.clone(), idx);
        Ok(())
    }

    /// Refresh the in-memory `FolderNodeIndex` for a writable folder library.
    pub(crate) fn refresh_folder_node_index(&self, lib: &Library) {
        if let Ok(folder) = self.folder(lib) {
            if let Ok(idx) = folder.build_node_index() {
                self.folder_node_indexes
                    .write()
                    .unwrap()
                    .insert(lib.id.clone(), idx);
            }
        }
    }

    /// Upgrade legacy `smartlib://open?lib=...&path=...` links inside an edited
    /// document (Markdown or MindMap JSON) to `smartlib://open?lib=...&node=...`
    /// when saved. Links that cannot be resolved are left untouched.
    pub(crate) fn upgrade_smartlib_links_on_save(
        &self,
        current_lib: &str,
        content: &str,
    ) -> String {
        if !content.contains("smartlib://open?") {
            return content.to_string();
        }
        let mut out = String::with_capacity(content.len());
        let mut rest = content;
        while let Some(pos) = rest.find("smartlib://open?") {
            out.push_str(&rest[..pos]);
            let after = &rest[pos..];
            // Find end of URL (stops at whitespace, quote, `)`, `]`, `<`, `>`)
            let end = after
                .find(|c: char| {
                    c.is_whitespace() || matches!(c, ')' | ']' | '"' | '\'' | '<' | '>')
                })
                .unwrap_or(after.len());
            let url = &after[..end];
            if let Some(upgraded) = self.upgrade_single_smartlib_url(current_lib, url) {
                out.push_str(&upgraded);
            } else {
                out.push_str(url);
            }
            rest = &after[end..];
        }
        out.push_str(rest);
        out
    }

    fn upgrade_single_smartlib_url(&self, current_lib: &str, url: &str) -> Option<String> {
        let query = url.strip_prefix("smartlib://open?")?;
        let mut lib: Option<String> = None;
        let mut node: Option<String> = None;
        let mut path: Option<String> = None;
        let mut book: Option<String> = None;
        let mut extra: Vec<(String, String)> = Vec::new();
        for pair in query.split('&') {
            let Some((k, v)) = pair.split_once('=') else {
                continue;
            };
            match k {
                "lib" => lib = Some(pct_decode(v)),
                "node" => node = Some(pct_decode(v)),
                "path" => path = Some(pct_decode(v)),
                "book" => book = Some(pct_decode(v)),
                _ => extra.push((k.to_string(), v.to_string())),
            }
        }
        if node.as_deref().is_some_and(|s| !s.is_empty()) {
            return None; // Already upgraded
        }
        let raw_lib = lib.as_deref()?;
        let effective_lib = if raw_lib == "." { current_lib } else { raw_lib };
        let path_str = path.as_deref().unwrap_or("");
        let nid = self.resolve_to_node_id(effective_lib, book.as_deref(), path_str)?;
        let mut next = format!(
            "smartlib://open?lib={}&node={}",
            pct_encode(raw_lib),
            pct_encode(&nid)
        );
        for (k, v) in extra {
            next.push('&');
            next.push_str(&k);
            next.push('=');
            next.push_str(&v);
        }
        Some(next)
    }
}

fn find_cbeta_help_path(items: &[smart_library_core::nav::NavNode], target_id: &str) -> Option<String> {
    for n in items {
        match n {
            smart_library_core::nav::NavNode::Folder { children, .. } => {
                if let Some(p) = find_cbeta_help_path(children, target_id) {
                    return Some(p);
                }
            }
            smart_library_core::nav::NavNode::Leaf { href, children, .. } => {
                let p = href.split('#').next().unwrap_or("");
                if !p.is_empty() && !p.starts_with("XML/") && node_id::derived_cbeta_help_id(p) == target_id {
                    return Some(p.to_string());
                }
                if let Some(p) = find_cbeta_help_path(children, target_id) {
                    return Some(p);
                }
            }
        }
    }
    None
}

fn pct_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(b) = u8::from_str_radix(hex, 16) {
                    out.push(b);
                    i += 3;
                    continue;
                }
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

/// Batch-resolve `(lib, path/book_id/node_id)` items for frontend workspace /
/// settings migration and link resolution.
#[tauri::command]
pub fn resolve_nodes(
    state: State<'_, AppState>,
    items: Vec<ResolveNodeReq>,
) -> Vec<ResolvedNodeDto> {
    items
        .into_iter()
        .map(|req| {
            let lib = req.lib;
            if let Some(nid) = req.node_id.as_deref().filter(|s| !s.is_empty()) {
                if let Some(t) = state.resolve_from_node_id(&lib, nid) {
                    return ResolvedNodeDto {
                        lib: t.lib,
                        node_id: t.node_id,
                        book_id: t.book_id,
                        path: t.path,
                        resolved: true,
                    };
                }
            }
            let path_str = req.path.as_deref().unwrap_or("");
            if let Some(nid) = state.resolve_to_node_id(&lib, req.book_id.as_deref(), path_str) {
                let target = state.resolve_from_node_id(&lib, &nid);
                return ResolvedNodeDto {
                    lib,
                    node_id: nid,
                    book_id: target.as_ref().and_then(|t| t.book_id.clone()).or(req.book_id),
                    path: target.map(|t| t.path).unwrap_or_else(|| path_str.to_string()),
                    resolved: true,
                };
            }
            ResolvedNodeDto {
                lib,
                node_id: req.node_id.unwrap_or_default(),
                book_id: req.book_id,
                path: req.path.unwrap_or_default(),
                resolved: false,
            }
        })
        .collect()
}
