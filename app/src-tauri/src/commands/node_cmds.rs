//! Unified `nodeId` resolution, read-only folder `VirtualTree` syncing,
//! startup personal-DB migration, and `smartlib://` link upgrading on save.

use super::{AppState, Library};
use serde::{Deserialize, Serialize};
use smart_library_core::node_id::{
    self, NavIdMap, VirtualTree, VirtualTreeSyncReport, VIRTUAL_TREE_FILE,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tauri::State;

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
        let mut rekey_err: Option<String> = None;
        for (old_id, new_id) in &report.rekey_pairs {
            if let Err(e) = self.rekey_node_id_all_dbs(&lib.id, old_id, new_id) {
                eprintln!("{e}");
                rekey_err.get_or_insert(e);
            }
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

    /// Get or lazily build the `NavIdMap` for a CBETA library.
    pub(crate) fn cbeta_nav_ids(&self, lib: &Library) -> Option<Arc<NavIdMap>> {
        if let Some(m) = self.cbeta_nav_ids.read().unwrap().get(&lib.id) {
            return Some(Arc::clone(m));
        }
        let bc = self.bookcase_of(lib).ok()?;
        let tree_id = if lib.tree.is_empty() { "simple" } else { lib.tree.as_str() };
        let nav = bc.nav(tree_id).ok()?;
        let map = Arc::new(NavIdMap::build(tree_id, &nav.items));
        self.cbeta_nav_ids
            .write()
            .unwrap()
            .insert(lib.id.clone(), Arc::clone(&map));
        Some(map)
    }

    /// Resolve `(lib_id, book_id, path)` to its canonical `node_id`.
    /// Works even when external libraries are offline for deterministic ID schemes.
    pub(crate) fn resolve_to_node_id(
        &self,
        lib_id: &str,
        book_id: Option<&str>,
        path: &str,
    ) -> Option<String> {
        let lib = self.library(lib_id).ok()?;
        let path_trim = path.trim();
        match lib.kind.as_str() {
            "notes" => {
                if path_trim.is_empty() {
                    None
                } else {
                    Some(path_trim.to_string())
                }
            }
            "cbeta" => {
                if path_trim.starts_with("nav_") || node_id::is_hashed_node_id(path_trim) {
                    return Some(path_trim.to_string());
                }
                if path_trim.starts_with("@nav/") || path_trim.starts_with('/') {
                    return self
                        .cbeta_nav_ids(&lib)
                        .and_then(|m| m.id_for_key(path_trim).map(str::to_string));
                }
                if book_id.is_none() && !path_trim.is_empty() {
                    if node_id::cbeta_volume_path(path_trim).is_some() {
                        return Some(path_trim.to_string());
                    }
                    if let Ok(bc) = self.bookcase_of(&lib) {
                        if bc.book(path_trim).is_some() {
                            return Some(path_trim.to_string());
                        }
                    }
                }
                node_id::cbeta_node_id(book_id, path_trim)
            }
            "html" => {
                if path_trim.starts_with("nav_") || node_id::is_hashed_node_id(path_trim) {
                    return Some(path_trim.to_string());
                }
                if path_trim.starts_with("@nav/") || path_trim.starts_with('/') {
                    let ht = self.html_tree(&lib).ok()?;
                    return ht.nav_ids.id_for_key(path_trim).map(str::to_string);
                }
                if path_trim.is_empty() {
                    None
                } else {
                    Some(node_id::derived_html_article_id(path_trim))
                }
            }
            "zim" => {
                if path_trim.is_empty() {
                    return None;
                }
                if node_id::is_hashed_node_id(path_trim) {
                    return Some(path_trim.to_string());
                }
                if let Ok(z) = self.zim(&lib) {
                    if let Ok(guard) = z.lock() {
                        if let Some(id) = guard.node_id_for_path(path_trim) {
                            return Some(id);
                        }
                    }
                }
                Some(node_id::derived_zim_id(path_trim))
            }
            "folder" => {
                let rel = path_trim.replace('\\', "/");
                let rel = rel.trim_matches('/');
                if rel.is_empty() {
                    return None;
                }
                if node_id::is_hashed_node_id(rel) {
                    // Already a node_id (unless a real file/dir literally has this exact name).
                    let exists_on_disk = self
                        .folder(&lib)
                        .ok()
                        .and_then(|f| f.abs(rel).ok())
                        .is_some_and(|p| p.exists());
                    if !exists_on_disk {
                        return Some(rel.to_string());
                    }
                }
                if lib.writable && lib.remote.is_empty() {
                    if let Some(id) = self
                        .folder_node_indexes
                        .read()
                        .unwrap()
                        .get(&lib.id)
                        .and_then(|idx| idx.id_for_rel(rel).map(str::to_string))
                    {
                        return Some(id);
                    }
                    if !Path::new(&lib.source).is_dir() {
                        // Offline writable folder: do NOT fabricate a path hash because
                        // `.meta.json` may hold a moved/random ID; leave unmigrated until relink.
                        return None;
                    }
                    if let Ok(folder) = self.folder(&lib) {
                        if let Some(id) = folder.stored_node_id(rel) {
                            let mut map = self.folder_node_indexes.write().unwrap();
                            map.entry(lib.id.clone()).or_default().upsert(id.clone(), rel.to_string());
                            return Some(id);
                        }
                        if folder.abs(rel).ok().is_some_and(|p| p.exists()) {
                            return Some(node_id::derived_folder_id(rel));
                        }
                    }
                    None
                } else {
                    if let Some(id) = self
                        .virtual_trees
                        .read()
                        .unwrap()
                        .get(&lib.id)
                        .and_then(|vt| vt.id_for_rel(rel).map(str::to_string))
                    {
                        return Some(id);
                    }
                    // Lazy load virtual-tree.json if not in memory yet
                    let vt_path = self.virtual_tree_path(&lib.id);
                    if vt_path.is_file() {
                        let vt = VirtualTree::load(&vt_path);
                        let found = vt.id_for_rel(rel).map(str::to_string);
                        self.virtual_trees.write().unwrap().insert(lib.id.clone(), vt);
                        if found.is_some() {
                            return found;
                        }
                    }
                    if !Path::new(&lib.source).is_dir() {
                        // Offline read-only folder without a recorded VirtualTree entry:
                        // do NOT fabricate a path hash; wait until relink.
                        return None;
                    }
                    if self.sync_readonly_virtual_tree(&lib).is_ok() {
                        if let Some(id) = self
                            .virtual_trees
                            .read()
                            .unwrap()
                            .get(&lib.id)
                            .and_then(|vt| vt.id_for_rel(rel).map(str::to_string))
                        {
                            return Some(id);
                        }
                    }
                    None
                }
            }
            _ => None,
        }
    }

    /// Resolve `(lib_id, node_id)` back to its physical `(book_id, path)`.
    pub(crate) fn resolve_from_node_id(
        &self,
        lib_id: &str,
        nid: &str,
    ) -> Option<ResolvedTarget> {
        let lib = self.library(lib_id).ok()?;
        let nid = nid.trim();
        if nid.is_empty() {
            return None;
        }
        match lib.kind.as_str() {
            "notes" => Some(ResolvedTarget {
                lib: lib.id,
                node_id: nid.to_string(),
                book_id: None,
                path: nid.to_string(),
            }),
            "cbeta" => {
                if nid.starts_with("nav_") {
                    let at_nav = self.cbeta_nav_ids(&lib)?.at_nav_for_id(nid)?;
                    return Some(ResolvedTarget {
                        lib: lib.id,
                        node_id: nid.to_string(),
                        book_id: None,
                        path: at_nav,
                    });
                }
                if let Some(xml_path) = node_id::cbeta_volume_path(nid) {
                    let book_id = smart_library_core::toc::parse_volume_path(&xml_path)
                        .map(|v| format!("{}{}", v.canon, v.number));
                    return Some(ResolvedTarget {
                        lib: lib.id,
                        node_id: nid.to_string(),
                        book_id,
                        path: xml_path,
                    });
                }
                // Check if it is a book_id (e.g. T0001)
                if let Ok(bc) = self.bookcase_of(&lib) {
                    if bc.book(nid).is_some() {
                        return Some(ResolvedTarget {
                            lib: lib.id,
                            node_id: nid.to_string(),
                            book_id: Some(nid.to_string()),
                            path: String::new(),
                        });
                    }
                    // Check help/extra static documents in nav
                    let tree_id = if lib.tree.is_empty() { "simple" } else { lib.tree.as_str() };
                    if let Ok(nav) = bc.nav(tree_id) {
                        if let Some(help_path) = find_cbeta_help_path(&nav.items, nid) {
                            return Some(ResolvedTarget {
                                lib: lib.id,
                                node_id: nid.to_string(),
                                book_id: None,
                                path: help_path,
                            });
                        }
                    }
                }
                None
            }
            "html" => {
                let ht = self.html_tree(&lib).ok()?;
                if nid.starts_with("nav_") {
                    let at_nav = ht.nav_ids.at_nav_for_id(nid)?;
                    return Some(ResolvedTarget {
                        lib: lib.id,
                        node_id: nid.to_string(),
                        book_id: None,
                        path: at_nav,
                    });
                }
                let leaf = ht.leaf_by_node_id(nid)?;
                Some(ResolvedTarget {
                    lib: lib.id,
                    node_id: nid.to_string(),
                    book_id: None,
                    path: leaf.path.clone(),
                })
            }
            "zim" => {
                let z = self.zim(&lib).ok()?;
                let guard = z.lock().ok()?;
                let path = guard.path_for_node_id(nid)?;
                Some(ResolvedTarget {
                    lib: lib.id,
                    node_id: nid.to_string(),
                    book_id: None,
                    path,
                })
            }
            "folder" => {
                if lib.writable && lib.remote.is_empty() {
                    let _ = self.ensure_folder_node_index(&lib);
                    // Also check historical alias forwarding from `virtual-tree.json` in case
                    // this library was previously read-only and had `.meta.json` ID overrides.
                    let lookup_id = {
                        let vt_alias = self
                            .virtual_trees
                            .read()
                            .unwrap()
                            .get(&lib.id)
                            .and_then(|vt| vt.alias_target(nid).map(str::to_string));
                        if let Some(target) = vt_alias {
                            target
                        } else {
                            let vt_path = self.virtual_tree_path(&lib.id);
                            if vt_path.is_file() {
                                let vt = VirtualTree::load(&vt_path);
                                let target = vt.alias_target(nid).map(str::to_string);
                                self.virtual_trees.write().unwrap().insert(lib.id.clone(), vt);
                                target.unwrap_or_else(|| nid.to_string())
                            } else {
                                nid.to_string()
                            }
                        }
                    };
                    if let Some(rel) = self
                        .folder_node_indexes
                        .read()
                        .unwrap()
                        .get(&lib.id)
                        .and_then(|idx| idx.rel_for_id(&lookup_id).map(str::to_string))
                    {
                        return Some(ResolvedTarget {
                            lib: lib.id,
                            node_id: lookup_id,
                            book_id: None,
                            path: rel,
                        });
                    }
                    // Refresh once in case of external edits
                    self.refresh_folder_node_index(&lib);
                    let rel = self
                        .folder_node_indexes
                        .read()
                        .unwrap()
                        .get(&lib.id)
                        .and_then(|idx| idx.rel_for_id(&lookup_id).map(str::to_string))?;
                    Some(ResolvedTarget {
                        lib: lib.id,
                        node_id: lookup_id,
                        book_id: None,
                        path: rel,
                    })
                } else {
                    if let Some((cid, rel)) = self
                        .virtual_trees
                        .read()
                        .unwrap()
                        .get(&lib.id)
                        .and_then(|vt| {
                            let cid = vt.canonical_id(nid)?.to_string();
                            let rel = vt.rel_for_id(&cid)?.to_string();
                            Some((cid, rel))
                        })
                    {
                        return Some(ResolvedTarget {
                            lib: lib.id,
                            node_id: cid,
                            book_id: None,
                            path: rel,
                        });
                    }
                    let vt_path = self.virtual_tree_path(&lib.id);
                    if vt_path.is_file() {
                        let vt = VirtualTree::load(&vt_path);
                        let found = vt.canonical_id(nid).and_then(|cid| {
                            let rel = vt.rel_for_id(cid)?;
                            Some((cid.to_string(), rel.to_string()))
                        });
                        self.virtual_trees.write().unwrap().insert(lib.id.clone(), vt);
                        if let Some((cid, rel)) = found {
                            return Some(ResolvedTarget {
                                lib: lib.id,
                                node_id: cid,
                                book_id: None,
                                path: rel,
                            });
                        }
                    }
                    if self.sync_readonly_virtual_tree(&lib).is_ok() {
                        let (cid, rel) = self
                            .virtual_trees
                            .read()
                            .unwrap()
                            .get(&lib.id)
                            .and_then(|vt| {
                                let cid = vt.canonical_id(nid)?.to_string();
                                let rel = vt.rel_for_id(&cid)?.to_string();
                                Some((cid, rel))
                            })?;
                        return Some(ResolvedTarget {
                            lib: lib.id,
                            node_id: cid,
                            book_id: None,
                            path: rel,
                        });
                    }
                    None
                }
            }
            _ => None,
        }
    }

    /// Run once on startup (idempotently) to back up pre-nodeId DBs and migrate
    /// all 5 personal SQLite DBs to `user_version = 1`.
    pub(crate) fn run_startup_node_id_migration(&self) {
        if self.db_degraded {
            return;
        }
        let need_marks =
            self.marks.user_version().unwrap_or(0) < smart_library_core::marks::SCHEMA_VERSION;
        let need_props =
            self.props.user_version().unwrap_or(0) < smart_library_core::props::SCHEMA_VERSION;
        let need_history =
            self.history.user_version().unwrap_or(0) < smart_library_core::history::SCHEMA_VERSION;
        let need_snapshots = self.snapshots.user_version().unwrap_or(0)
            < smart_library_core::snapshots::SCHEMA_VERSION;
        let need_ai =
            self.ai_chat.user_version().unwrap_or(0) < smart_library_core::ai_chat::SCHEMA_VERSION;

        if !(need_marks || need_props || need_history || need_snapshots || need_ai) {
            return;
        }

        // 1. Consistent safety snapshot before migration (VACUUM INTO for SQLite DBs
        //    so WAL-mode databases like `snapshots.db` are captured consistently).
        let bak_dir = self.data_dir.join(".pre-nodeid-backup");
        if !bak_dir.exists() {
            if std::fs::create_dir_all(&bak_dir).is_ok() {
                for db_name in [
                    "history.db",
                    "marks.db",
                    "props.db",
                    "ai_chat.db",
                    "snapshots.db",
                ] {
                    let src = self.data_dir.join(db_name);
                    if src.is_file() {
                        let dst = bak_dir.join(db_name);
                        if let Err(e) = smart_library_core::backup::snapshot_sqlite(&src, &dst) {
                            eprintln!("pre-nodeid SQLite snapshot failed for {db_name}, falling back to copy: {e}");
                            let _ = std::fs::copy(&src, &dst);
                        }
                    }
                }
                let ws_src = self.data_dir.join("workspace.json");
                if ws_src.is_file() {
                    let _ = std::fs::copy(&ws_src, bak_dir.join("workspace.json"));
                }
                let settings_src = self.config_dir.join("settings.json");
                if settings_src.is_file() {
                    let _ = std::fs::copy(&settings_src, bak_dir.join("settings.json"));
                }
            }
        }

        // 2. Sync online read-only folder VirtualTrees and writable folder indexes.
        let libs = self.libraries.read().unwrap().clone();
        for l in &libs {
            if l.kind == "folder" && Path::new(&l.source).is_dir() {
                if l.writable && l.remote.is_empty() {
                    let _ = self.ensure_folder_node_index(l);
                } else {
                    let _ = self.sync_readonly_virtual_tree(l);
                }
            }
        }

        // 3. Migrate only the DBs whose `user_version` is still below target.
        let resolver = |lib: &str, book_id: Option<&str>, path: &str| {
            self.resolve_to_node_id(lib, book_id, path)
        };
        if need_marks {
            if let Err(e) = self.marks.migrate_to_node_ids(None, resolver) {
                eprintln!("nodeId migration failed for marks.db: {e}");
            }
        }
        if need_props {
            if let Err(e) = self.props.migrate_to_node_ids(None, resolver) {
                eprintln!("nodeId migration failed for props.db: {e}");
            }
        }
        if need_history {
            if let Err(e) = self.history.migrate_to_node_ids(None, resolver) {
                eprintln!("nodeId migration failed for history.db: {e}");
            }
        }
        if need_snapshots {
            if let Err(e) = self.snapshots.migrate_to_node_ids(None, resolver) {
                eprintln!("nodeId migration failed for snapshots.db: {e}");
            }
        }
        if need_ai {
            if let Err(e) = self.ai_chat.migrate_to_node_ids(None, resolver) {
                eprintln!("nodeId migration failed for ai_chat.db: {e}");
            }
        }
    }

    /// Re-run lazy nodeId migration for a single library (e.g. after relinking an offline library).
    pub(crate) fn migrate_library_node_ids(&self, lib_id: &str) {
        if self.db_degraded {
            return;
        }
        if let Ok(l) = self.library(lib_id) {
            if l.kind == "folder" && Path::new(&l.source).is_dir() {
                if l.writable && l.remote.is_empty() {
                    self.refresh_folder_node_index(&l);
                } else {
                    let _ = self.sync_readonly_virtual_tree(&l);
                }
            }
        }
        let resolver = |lib: &str, book_id: Option<&str>, path: &str| {
            self.resolve_to_node_id(lib, book_id, path)
        };
        let _ = self.marks.migrate_to_node_ids(Some(lib_id), resolver);
        let _ = self.props.migrate_to_node_ids(Some(lib_id), resolver);
        let _ = self.history.migrate_to_node_ids(Some(lib_id), resolver);
        let _ = self.snapshots.migrate_to_node_ids(Some(lib_id), resolver);
        let _ = self.ai_chat.migrate_to_node_ids(Some(lib_id), resolver);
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn make_tmp(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("sl_node_cmds_{}_{}_{}", tag, std::process::id(), nanos));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn readonly_folder_meta_override_and_scheme_a_rename_end_to_end() {
        let root = make_tmp("ro_vt");
        let cfg = root.join("config");
        let data = root.join("data");
        let src = root.join("ro_src");
        fs::create_dir_all(src.join("专题")).unwrap();
        fs::write(src.join("专题/甲.md"), "# 甲\n正文内容A\n").unwrap();
        fs::write(src.join("专题/乙.md"), "# 乙\n正文内容BBBBB\n").unwrap();

        let state = AppState::new(cfg, data);
        let lib = Library {
            id: "ro-lib".into(),
            kind: "folder".into(),
            title: "只读库".into(),
            source: src.to_string_lossy().into_owned(),
            writable: false,
            exts: vec!["md".into()],
            ..Default::default()
        };
        state.libraries.write().unwrap().push(lib.clone());

        // 1. Initial sync without `.meta.json` -> generates virtual-tree.json
        let r1 = state.sync_readonly_virtual_tree(&lib).unwrap();
        assert!(r1.changed);
        assert!(state.virtual_tree_path(&lib.id).is_file());
        let old_a = state.resolve_to_node_id(&lib.id, None, "专题/甲.md").unwrap();
        let old_b = state.resolve_to_node_id(&lib.id, None, "专题/乙.md").unwrap();

        // Attach personal data to `old_a`
        state
            .marks
            .set_node_tags_by_id(&lib.id, &old_a, None, "专题/甲.md", "甲", "只读库", &["重要".into()])
            .unwrap();
        let mut dims = smart_library_core::props::Dims::new();
        dims.insert("tags".into(), vec!["专题".into()]);
        state.props.set_by_id(&lib.id, &old_a, &dims).unwrap();
        state.history.touch_node(&lib.id, &old_a, "专题/甲.md", None, "甲").unwrap();
        state
            .ai_chat
            .save_session_with_node(None, "doc", &lib.id, &old_a, "专题/甲.md", None, "讨论甲", "甲", "[]", "[]")
            .unwrap();

        // 2. External update: `.meta.json` appears in `专题/` giving `甲.md` an authoritative ID,
        //    and `乙.md` is renamed to `乙_重命名.md` (preserving size & mtime).
        let meta_id_a = "naaaabbbbccccdddd";
        fs::write(
            src.join("专题/.meta.json"),
            format!(r#"{{"list":[{{"name":"甲.md","id":"{}"}}]}}"#, meta_id_a),
        )
        .unwrap();
        fs::rename(src.join("专题/乙.md"), src.join("专题/乙_重命名.md")).unwrap();

        let r2 = state.sync_readonly_virtual_tree(&lib).unwrap();
        assert_eq!(r2.rekey_pairs, vec![(old_a.clone(), meta_id_a.to_string())]);
        assert_eq!(r2.migrated, 1);

        // Verify all personal DBs migrated cleanly to `meta_id_a`
        assert_eq!(state.marks.node_tags_by_id(&lib.id, meta_id_a).unwrap(), vec!["重要"]);
        assert_eq!(
            state.props.get_by_id(&lib.id, meta_id_a).unwrap().get("tags"),
            Some(&vec!["专题".to_string()])
        );
        assert!(state.ai_chat.latest_for_node(&lib.id, meta_id_a).unwrap().is_some());
        // Verify old_a deep-link still resolves via persistent VirtualTree alias chain to meta_id_a
        let via_old = state.resolve_from_node_id(&lib.id, &old_a).unwrap();
        assert_eq!(via_old.path, "专题/甲.md");
        assert_eq!(via_old.node_id, meta_id_a);
        // Reload VirtualTree from disk to ensure aliases persisted
        state.virtual_trees.write().unwrap().remove(&lib.id);
        let via_old_reloaded = state.resolve_from_node_id(&lib.id, &old_a).unwrap();
        assert_eq!(via_old_reloaded.path, "专题/甲.md");
        assert_eq!(via_old_reloaded.node_id, meta_id_a);

        // Verify Scheme A preserved `old_b` across rename
        assert_eq!(
            state.resolve_from_node_id(&lib.id, &old_b).unwrap().path,
            "专题/乙_重命名.md"
        );

        // 3. Switch read-only folder to read-write: `.meta.json` MUST inherit `old_b` from VirtualTree
        let mut rw_lib = lib.clone();
        rw_lib.writable = true;
        {
            let mut libs = state.libraries.write().unwrap();
            libs[0].writable = true;
        }
        state.folders.write().unwrap().remove(&rw_lib.id);
        super::super::prepare_writable_folder(&state, &rw_lib);
        let f_rw = state.folder(&rw_lib).unwrap();
        assert_eq!(
            f_rw.stored_node_id("专题/乙_重命名.md").as_deref(),
            Some(old_b.as_str()),
            "switching read-only folder to writable must preserve VirtualTree IDs of moved files"
        );
        // Historical alias forwarding (`old_a -> meta_id_a`) must STILL resolve after switching to writable!
        let via_old_rw = state.resolve_from_node_id(&rw_lib.id, &old_a).unwrap();
        assert_eq!(via_old_rw.path, "专题/甲.md");
        assert_eq!(via_old_rw.node_id, meta_id_a);

        // Offline folder library must NOT fabricate a derived path hash
        let offline = Library {
            id: "offline-rw".into(),
            kind: "folder".into(),
            title: "离线库".into(),
            source: root.join("does_not_exist").to_string_lossy().into_owned(),
            writable: true,
            exts: vec!["md".into()],
            ..Default::default()
        };
        state.libraries.write().unwrap().push(offline);
        assert_eq!(state.resolve_to_node_id("offline-rw", None, "a.md"), None);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn upgrade_smartlib_links_on_save_rewrites_resolvable_legacy_links() {
        let root = make_tmp("links");
        let cfg = root.join("config");
        let data = root.join("data");
        let src = root.join("rw_src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("目标.md"), "# 目标\n").unwrap();

        let state = AppState::new(cfg, data);
        let rw_lib = Library {
            id: "my-notes".into(),
            kind: "folder".into(),
            title: "笔记".into(),
            source: src.to_string_lossy().into_owned(),
            writable: true,
            exts: vec!["md".into()],
            ..Default::default()
        };
        let cbeta_lib = Library {
            id: "cbeta".into(),
            kind: "cbeta".into(),
            title: "CBETA".into(),
            source: String::new(),
            tree: "simple".into(),
            ..Default::default()
        };
        state.libraries.write().unwrap().push(rw_lib.clone());
        state.libraries.write().unwrap().push(cbeta_lib);

        let expected_nid = state.resolve_to_node_id("my-notes", None, "目标.md").unwrap();
        let md = concat!(
            "旧笔记：[目标](smartlib://open?lib=my-notes&path=%E7%9B%AE%E6%A0%87.md&lb=3)\n",
            "旧佛经：[法华](smartlib://open?lib=cbeta&book=T0262&path=XML%2FT%2FT09%2FT09n0262_001.xml&lb=0001a01)\n",
            "已升级：[已新](smartlib://open?lib=my-notes&node=n1234567890abcdef)\n",
            "未知库：[未知](smartlib://open?lib=missing-lib&path=a.md)\n",
        );
        let upgraded = state.upgrade_smartlib_links_on_save("my-notes", md);
        assert!(upgraded.contains(&format!("smartlib://open?lib=my-notes&node={expected_nid}&lb=3")));
        assert!(upgraded.contains("smartlib://open?lib=cbeta&node=T09n0262_001&lb=0001a01"));
        assert!(upgraded.contains("smartlib://open?lib=my-notes&node=n1234567890abcdef"));
        assert!(upgraded.contains("smartlib://open?lib=missing-lib&path=a.md"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn props_migration_is_idempotent_and_overlay_applies_node_id_props_and_aliases() {
        let root = make_tmp("props_idempotent_overlay");
        let cfg = root.join("config");
        let data = root.join("data");
        let src = root.join("ro_src");
        fs::create_dir_all(src.join("专题")).unwrap();
        fs::write(src.join("专题/文章.md"), "# 文章\n内容\n").unwrap();

        let state = AppState::new(cfg, data);
        let lib = Library {
            id: "ro-props".into(),
            kind: "folder".into(),
            title: "只读属性库".into(),
            source: src.to_string_lossy().into_owned(),
            writable: false,
            exts: vec!["md".into()],
            ..Default::default()
        };
        state.libraries.write().unwrap().push(lib.clone());
        state.sync_readonly_virtual_tree(&lib).unwrap();

        let dir_nid = state.resolve_to_node_id(&lib.id, None, "专题").unwrap();
        let file_nid = state.resolve_to_node_id(&lib.id, None, "专题/文章.md").unwrap();

        // Store props on folder node_id and alias on file node_id
        let mut dims = smart_library_core::props::Dims::new();
        dims.insert("tags".into(), vec!["经论".into()]);
        dims.insert("index_content".into(), vec!["off".into()]);
        state.props.set_by_id(&lib.id, &dir_nid, &dims).unwrap();
        state.props.set_aliases_by_id(&lib.id, &file_nid, &["旧名".into()]).unwrap();

        // Repeatedly running migration (e.g. after relink) must NEVER double-hash or lose node_id keys
        state.migrate_library_node_ids(&lib.id);
        state.migrate_library_node_ids(&lib.id);
        assert_eq!(
            state.props.get_by_id(&lib.id, &dir_nid).unwrap().get("tags"),
            Some(&vec!["经论".to_string()])
        );
        assert_eq!(state.props.aliases_by_id(&lib.id, &file_nid).unwrap(), vec!["旧名"]);

        // Overlay must expand node_id keys so folder inheritance, index facets, index_content, and aliases work
        let overlay = super::super::index_cmds::index_overlay(&state, &lib).unwrap();
        let f = state.folder(&lib).unwrap();
        let inherited = f.inherited_properties("专题/文章.md", &overlay);
        assert_eq!(inherited.get("tags"), Some(&vec!["经论".to_string()]));
        assert_eq!(inherited.get("index_content"), Some(&vec!["off".to_string()]));

        let mut doc = smart_library_core::library::IndexDoc {
            path: "专题/文章.md".into(),
            book: "专题".into(),
            juan: 0,
            title: "文章".into(),
            text: "正文".into(),
            facets: Vec::new(),
            keys: vec![(String::new(), "专题".into()), (String::new(), "专题/文章.md".into())],
            aliases: Vec::new(),
        };
        overlay.apply(&mut doc);
        assert!(doc.text.is_empty(), "inherited index_content=off must clear body text");
        assert!(doc.facets.contains(&vec!["tags".to_string(), "经论".to_string()]));
        assert!(doc.aliases.contains(&"旧名".to_string()));

        // Title-search alias map must also resolve node_id -> rel path
        let aliases = state.library_aliases(&lib);
        assert_eq!(
            aliases.get(&(String::new(), "专题/文章.md".to_string())),
            Some(&vec!["旧名".to_string()])
        );

        // Own `is_chapter` stored under node_id must be read by `node_is_chapter`
        let mut chapter_dims = smart_library_core::props::Dims::new();
        chapter_dims.insert("is_chapter".into(), vec!["on".into()]);
        state.props.set_by_id(&lib.id, &file_nid, &chapter_dims).unwrap();
        assert!(state.node_is_chapter(&lib, None, "专题/文章.md"));
        chapter_dims.insert("is_chapter".into(), vec!["off".into()]);
        state.props.set_by_id(&lib.id, &file_nid, &chapter_dims).unwrap();
        assert!(!state.node_is_chapter(&lib, None, "专题/文章.md"));

        let _ = fs::remove_dir_all(&root);
    }
}
