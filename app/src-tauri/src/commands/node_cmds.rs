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

    fn readonly_node_matches_disk(
        &self,
        lib: &Library,
        cid: &str,
        node: &smart_library_core::node_id::VirtualNode,
    ) -> bool {
        let Ok(folder) = self.folder(lib) else {
            return false;
        };
        let Ok(abs) = folder.abs(&node.rel) else {
            return false;
        };
        if node.is_dir {
            return abs.is_dir()
                && (!node.from_meta || folder.stored_node_id(&node.rel).as_deref() == Some(cid));
        }
        if !abs.is_file() {
            return false;
        }
        if node.from_meta {
            return folder.stored_node_id(&node.rel).as_deref() == Some(cid);
        }
        if let Some(meta_id) = folder.stored_node_id(&node.rel) {
            if meta_id != cid {
                return false;
            }
        }
        let Ok(meta) = std::fs::metadata(&abs) else {
            return false;
        };
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        meta.len() == node.size && mtime == node.mtime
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
                    if let Ok(mut guard) = z.lock() {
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
                    let cached_id = self
                        .folder_node_indexes
                        .read()
                        .unwrap()
                        .get(&lib.id)
                        .and_then(|idx| idx.id_for_rel(rel).map(str::to_string));
                    if let Some(id) = cached_id {
                        if let Ok(folder) = self.folder(&lib) {
                            if folder.stored_node_id(rel).as_deref() == Some(id.as_str()) {
                                return Some(id);
                            }
                            self.refresh_folder_node_index(&lib);
                        } else {
                            return Some(id);
                        }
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
                    let cached = self
                        .virtual_trees
                        .read()
                        .unwrap()
                        .get(&lib.id)
                        .and_then(|vt| {
                            let id = vt.id_for_rel(rel)?.to_string();
                            let node = vt.node(&id)?.clone();
                            Some((id, node))
                        });
                    if let Some((id, node)) = cached {
                        if self.readonly_node_matches_disk(&lib, &id, &node) {
                            return Some(id);
                        }
                    } else {
                        // Lazy load virtual-tree.json if not in memory yet
                        let vt_path = self.virtual_tree_path(&lib.id);
                        if vt_path.is_file() {
                            let vt = VirtualTree::load(&vt_path);
                            let found = vt.id_for_rel(rel).and_then(|id| {
                                let node = vt.node(id)?.clone();
                                Some((id.to_string(), node))
                            });
                            self.virtual_trees.write().unwrap().insert(lib.id.clone(), vt);
                            if let Some((id, node)) = found {
                                if self.readonly_node_matches_disk(&lib, &id, &node) {
                                    return Some(id);
                                }
                            }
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
                let path = if let Some(store) = self.zim_title_store_if_ready(&lib) {
                    store.path_for_node_id(nid)
                } else {
                    let z = self.zim(&lib).ok()?;
                    let guard = z.lock().ok()?;
                    guard.path_for_node_id(nid)
                }?;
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
                        // Verify on disk that `rel` still belongs to `lookup_id` so an external
                        // move/replacement at the old path never returns a stale file.
                        let still_valid = self
                            .folder(&lib)
                            .ok()
                            .is_some_and(|f| f.stored_node_id(&rel).as_deref() == Some(lookup_id.as_str()));
                        if still_valid {
                            return Some(ResolvedTarget {
                                lib: lib.id,
                                node_id: lookup_id,
                                book_id: None,
                                path: rel,
                            });
                        }
                    }
                    // Refresh once in case of external edits, moves, or replacements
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
                    let cached = self
                        .virtual_trees
                        .read()
                        .unwrap()
                        .get(&lib.id)
                        .and_then(|vt| {
                            let cid = vt.canonical_id(nid)?.to_string();
                            let node = vt.node(&cid)?.clone();
                            Some((cid, node))
                        });
                    if let Some((cid, node)) = cached {
                        if self.readonly_node_matches_disk(&lib, &cid, &node) {
                            return Some(ResolvedTarget {
                                lib: lib.id,
                                node_id: cid,
                                book_id: None,
                                path: node.rel,
                            });
                        }
                    } else {
                        let vt_path = self.virtual_tree_path(&lib.id);
                        if vt_path.is_file() {
                            let vt = VirtualTree::load(&vt_path);
                            let found = vt.canonical_id(nid).and_then(|cid| {
                                let node = vt.node(cid)?.clone();
                                Some((cid.to_string(), node))
                            });
                            self.virtual_trees.write().unwrap().insert(lib.id.clone(), vt);
                            if let Some((cid, node)) = found {
                                if self.readonly_node_matches_disk(&lib, &cid, &node) {
                                    return Some(ResolvedTarget {
                                        lib: lib.id,
                                        node_id: cid,
                                        book_id: None,
                                        path: node.rel,
                                    });
                                }
                            }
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

    fn is_library_online(l: &Library) -> bool {
        match l.kind.as_str() {
            "folder" => Path::new(&l.source).is_dir(),
            "cbeta" | "html" => Path::new(&l.source).exists(),
            "zim" => Path::new(&l.source).is_file(),
            _ => true,
        }
    }

    pub(crate) fn retry_pending_migration_if_needed(&self, lib: &Library) {
        if self.db_degraded {
            return;
        }
        let is_pending = self
            .pending_offline_migrations
            .read()
            .unwrap()
            .contains(&lib.id);
        if !is_pending || !Self::is_library_online(lib) {
            return;
        }
        if self
            .pending_offline_migrations
            .write()
            .unwrap()
            .remove(&lib.id)
        {
            self.migrate_library_node_ids(&lib.id);
        }
    }

    fn collect_unmigrated_libs(&self) -> std::collections::BTreeSet<String> {
        let libs_snap = self.libraries.read().unwrap().clone();
        let kind_map: std::collections::HashMap<String, String> = libs_snap
            .iter()
            .map(|l| (l.id.clone(), l.kind.clone()))
            .collect();
        let kind_of = |lib_id: &str| kind_map.get(lib_id).cloned();
        let mut pending = std::collections::BTreeSet::new();
        pending.extend(self.marks.unmigrated_libs());
        pending.extend(self.history.unmigrated_libs());
        pending.extend(self.ai_chat.unmigrated_libs());
        pending.extend(self.props.unmigrated_libs_with_kind(kind_of));
        pending.extend(self.snapshots.unmigrated_libs_with_kind(kind_of));
        if let Ok(node_marks) = self.marks.list_node_marks(None) {
            for m in node_marks {
                if !m.tags.is_empty() {
                    pending.insert(m.lib);
                }
            }
        }
        pending
    }

    fn retry_pending_virtual_tree_rekeys(&self) {
        let libs = self.libraries.read().unwrap().clone();
        for l in libs {
            if l.kind != "folder" || (l.writable && l.remote.is_empty()) || !Path::new(&l.source).is_dir() {
                continue;
            }
            let vt_path = self.virtual_tree_path(&l.id);
            let has_pending = self
                .virtual_trees
                .read()
                .unwrap()
                .get(&l.id)
                .map(|vt| !vt.pending_rekeys().is_empty())
                .unwrap_or_else(|| {
                    vt_path.is_file() && !VirtualTree::load(&vt_path).pending_rekeys().is_empty()
                });
            if has_pending {
                let _ = self.sync_readonly_virtual_tree(&l);
            }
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
            self.retry_pending_virtual_tree_rekeys();
            let pending_libs = self.collect_unmigrated_libs();
            let mut still_offline = Vec::new();
            for lib_id in pending_libs {
                let Ok(l) = self.library(&lib_id) else { continue };
                if Self::is_library_online(&l) {
                    self.migrate_library_node_ids(&lib_id);
                } else {
                    still_offline.push(lib_id);
                }
            }
            if !still_offline.is_empty() {
                self.pending_offline_migrations
                    .write()
                    .unwrap()
                    .extend(still_offline);
            }
            return;
        }

        // 1. Consistent safety snapshot before migration (also called in AppState::new
        //    before opening any DB; kept here as an idempotent guard for tests/direct calls).
        snapshot_pre_nodeid_backup_if_needed(&self.config_dir, &self.data_dir);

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

        // Record any libraries that were offline during initial migration so they
        // auto-migrate as soon as they come back online at runtime.
        // IMPORTANT: resolve `self.library()` BEFORE taking `pending_offline_migrations.write()`
        // because `self.library()` calls `retry_pending_migration_if_needed`, which acquires
        // `pending_offline_migrations.read()` on the same thread.
        let remaining = self.collect_unmigrated_libs();
        let mut still_offline = Vec::new();
        for lib_id in remaining {
            if let Ok(l) = self.library(&lib_id) {
                if !Self::is_library_online(&l) {
                    still_offline.push(lib_id);
                }
            }
        }
        if !still_offline.is_empty() {
            self.pending_offline_migrations
                .write()
                .unwrap()
                .extend(still_offline);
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
        self.migrate_node_marks_to_props(Some(lib_id));
    }

    /// One-time idempotent migration: move legacy document-level `kind = 'node'`
    /// rows from `marks.db` into `props.db` (or `.meta.json` for writable folder
    /// libraries) under the `tags` dimension, then remove the migrated rows so
    /// document tags have a single source of truth.
    pub(crate) fn migrate_node_marks_to_props(&self, only_lib: Option<&str>) {
        if self.db_degraded {
            return;
        }
        let Ok(rows) = self.marks.list_node_marks(only_lib) else {
            return;
        };
        if rows.is_empty() {
            return;
        }
        let mut touched_targets: std::collections::HashMap<String, Vec<(Option<String>, String)>> =
            std::collections::HashMap::new();
        let mut pre_meta_stamps: std::collections::HashMap<
            String,
            std::collections::HashMap<String, Option<(u64, u64)>>,
        > = std::collections::HashMap::new();
        let mut offline_libs: HashSet<String> = HashSet::new();

        for m in rows {
            if m.tags.is_empty() {
                let _ = self.marks.delete(m.id);
                continue;
            }
            let Ok(l) = self.library(&m.lib) else {
                continue;
            };
            if !Self::is_library_online(&l) {
                offline_libs.insert(l.id);
                continue;
            }
            let (book_id, path) = if l.kind == "cbeta" {
                let b = m
                    .book_id
                    .clone()
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        smart_library_core::toc::parse_volume_path(&m.path)
                            .map(|v| format!("{}{}", v.canon, v.number))
                    });
                let Some(b) = b else {
                    continue;
                };
                (Some(b), String::new())
            } else {
                let resolved_path = if !m.node_id.is_empty() {
                    if let Some(p) = self
                        .resolve_from_node_id(&l.id, &m.node_id)
                        .map(|t| t.path)
                        .filter(|p| !p.is_empty())
                    {
                        Some(p)
                    } else {
                        // The mark explicitly identifies a node_id, but that node no
                        // longer resolves. Only fall back to `m.path` if the node at
                        // `m.path` still has the SAME node_id; never attach old tags
                        // to a different file that later occupied the same path.
                        let current_nid = self.resolve_to_node_id(&l.id, None, &m.path);
                        if current_nid.as_deref() == Some(m.node_id.as_str()) {
                            Some(m.path.clone())
                        } else {
                            continue;
                        }
                    }
                } else {
                    Some(m.path.clone())
                };
                let Some(path) = resolved_path else {
                    continue;
                };
                (None, path)
            };
            let prop_nid = self
                .resolve_to_node_id(&l.id, book_id.as_deref(), &path)
                .unwrap_or_default();

            // Merge existing properties from BOTH `.meta.json` (for writable folders)
            // and `props.db` (by node_id and by path) so nothing still sitting in
            // `props.db` is ever dropped when cleaning up after writing `.meta.json`.
            let mut own = if l.kind == "folder" && l.writable {
                match self.folder(&l) {
                    Ok(f) => {
                        let stamps = pre_meta_stamps.entry(l.id.clone()).or_default();
                        super::index_cmds::capture_meta_stamps_for_path(&f, &path, stamps);
                        f.dir_meta_own_dims(&path)
                    }
                    Err(_) => continue,
                }
            } else {
                Dims::new()
            };
            let merge_db_dims = |dst: &mut Dims, src: Dims| {
                for (k, v) in src {
                    if k == "tags" {
                        let entry = dst.entry(k).or_default();
                        for t in v {
                            let t = t.trim();
                            if !t.is_empty() && !entry.iter().any(|x| x == t) {
                                entry.push(t.to_string());
                            }
                        }
                    } else {
                        dst.entry(k).or_insert(v);
                    }
                }
            };
            if !prop_nid.is_empty() {
                if let Ok(by_id) = self.props.get_by_id(&l.id, &prop_nid) {
                    merge_db_dims(&mut own, by_id);
                }
            }
            if let Ok(by_path) = self.props.get(&l.id, book_id.as_deref(), &path) {
                merge_db_dims(&mut own, by_path);
            }

            let entry = own.entry("tags".to_string()).or_default();
            for t in &m.tags {
                let t = t.trim();
                if !t.is_empty() && !entry.iter().any(|x| x == t) {
                    entry.push(t.to_string());
                }
            }
            let saved = if l.kind == "folder" && l.writable {
                self.folder(&l).and_then(|f| {
                    f.set_dir_meta_dims(&path, &own)?;
                    let _ = self.props.set(&l.id, book_id.as_deref(), &path, &Dims::new());
                    if !prop_nid.is_empty() {
                        let _ = self.props.set_by_id(&l.id, &prop_nid, &Dims::new());
                    }
                    Ok(())
                })
            } else if !prop_nid.is_empty() {
                self.props.set_by_id(&l.id, &prop_nid, &own)
            } else {
                self.props.set(&l.id, book_id.as_deref(), &path, &own)
            };
            if saved.is_ok() {
                let _ = self.marks.delete(m.id);
                touched_targets
                    .entry(l.id)
                    .or_default()
                    .push((book_id, path));
            }
        }
        if !offline_libs.is_empty() {
            self.pending_offline_migrations
                .write()
                .unwrap()
                .extend(offline_libs);
        }
        for (lib_id, targets) in touched_targets {
            self.sidecar_sync(&lib_id);
            if let Ok(l) = self.library(&lib_id) {
                let stamps = pre_meta_stamps.remove(&lib_id).unwrap_or_default();
                if let Err(e) =
                    super::index_cmds::sync_migrated_props_to_index(self, &l, &targets, &stamps)
                {
                    eprintln!("failed to sync migrated tags to index for {lib_id}: {e}");
                }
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

    #[test]
    fn folder_first_load_with_indexed_nodeid_props_does_not_recurse() {
        let root = make_tmp("folder_no_recurse");
        let cfg = root.join("config");
        let data = root.join("data");
        let src = root.join("rw_src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a.md"), "# A\nhello\n").unwrap();

        let state = AppState::new(cfg.clone(), data.clone());
        let lib = Library {
            id: "rw-rec".into(),
            kind: "folder".into(),
            title: "递归测试".into(),
            source: src.to_string_lossy().into_owned(),
            writable: true,
            exts: vec!["md".into()],
            ..Default::default()
        };
        state.libraries.write().unwrap().push(lib.clone());

        // Populate a dummy index directory and a node_id prop so `queue_folder_property_changes`
        // enters `index_overlay -> resolve_from_node_id` on cold start.
        let idx_dir = data.join("repos").join(&lib.id).join("index");
        fs::create_dir_all(&idx_dir).unwrap();
        let mut dims = smart_library_core::props::Dims::new();
        dims.insert("tags".into(), vec!["测试".into()]);
        state.props.set_by_id(&lib.id, "n1111111111111111", &dims).unwrap();

        // Cold-loading `state.folder(&lib)` must complete without stack overflow.
        let f = state.folder(&lib).unwrap();
        assert_eq!(f.root.as_path(), src.as_path());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn stale_folder_node_index_refreshes_after_external_move_and_replace() {
        let root = make_tmp("stale_index_refresh");
        let cfg = root.join("config");
        let data = root.join("data");
        let src = root.join("rw_src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a.md"), "# Old A\n").unwrap();

        let state = AppState::new(cfg, data);
        let lib = Library {
            id: "rw-move".into(),
            kind: "folder".into(),
            title: "外部移动测试".into(),
            source: src.to_string_lossy().into_owned(),
            writable: true,
            exts: vec!["md".into()],
            ..Default::default()
        };
        state.libraries.write().unwrap().push(lib.clone());

        // Assign ID to `a.md` and warm up `folder_node_indexes`.
        let folder = state.folder(&lib).unwrap();
        folder.assign_node_ids(false).unwrap();
        let old_id = folder.stored_node_id("a.md").unwrap();
        state.ensure_folder_node_index(&lib).unwrap();
        assert_eq!(
            state.resolve_from_node_id(&lib.id, &old_id).map(|t| t.path),
            Some("a.md".into())
        );

        // Simulate external move of `a.md` -> `b.md` (carrying its ID in `.meta.json`)
        // and a brand new file placed at `a.md` with a different ID.
        fs::rename(src.join("a.md"), src.join("b.md")).unwrap();
        fs::write(src.join("a.md"), "# Brand New A\n").unwrap();
        let meta_path = src.join(".meta.json");
        let new_id = "n9999999999999999";
        let meta_json = serde_json::json!({
            "list": [
                { "name": "a.md", "id": new_id },
                { "name": "b.md", "id": old_id }
            ]
        });
        fs::write(&meta_path, serde_json::to_vec_pretty(&meta_json).unwrap()).unwrap();

        // Without manually refreshing `folder_node_indexes`, resolving `old_id` must detect
        // the mismatch at `a.md`, refresh the index, and resolve to `b.md`.
        let resolved = state.resolve_from_node_id(&lib.id, &old_id).unwrap();
        assert_eq!(resolved.path, "b.md");
        assert_eq!(resolved.node_id, old_id);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn ai_session_fallback_does_not_hijack_other_node_at_same_path() {
        let store = smart_library_core::ai_chat::AiChatStore::memory().unwrap();
        // Old node at `a.md` has a session with its own `node_id`.
        store
            .save_session_with_node(
                None,
                "doc",
                "lib1",
                "n1111111111111111",
                "a.md",
                None,
                "旧文档会话",
                "旧文档",
                "[]",
                "[]",
            )
            .unwrap();
        // A new node at recycled path `a.md` has no sessions of its own:
        assert!(store.latest_for_node("lib1", "n2222222222222222").unwrap().is_none());
        // Legacy fallback must only match `node_id = ''`, NEVER `n1111111111111111`.
        assert!(store.latest_for_legacy_doc("lib1", "a.md").unwrap().is_none());
        assert!(store.list_for_legacy_doc("lib1", "a.md", 10).unwrap().is_empty());

        // An unmigrated legacy session (`node_id = ''`) IS still returned by legacy fallback.
        store
            .save_session_with_node(
                None,
                "doc",
                "lib1",
                "",
                "a.md",
                None,
                "遗留会话",
                "旧文档",
                "[]",
                "[]",
            )
            .unwrap();
        assert_eq!(
            store.latest_for_legacy_doc("lib1", "a.md").unwrap().unwrap().title,
            "遗留会话"
        );
        assert_eq!(store.unmigrated_libs(), vec!["lib1".to_string()]);
    }

    #[test]
    fn virtual_tree_pending_rekeys_persist_and_clear_on_retry() {
        let root = make_tmp("vt_pending_rekeys");
        let vt_path = root.join("virtual-tree.json");

        let mut vt = VirtualTree::default();
        let r1 = vt.sync_with_entries(vec![smart_library_core::folder::FolderNodeEntry {
            rel: "a.md".into(),
            is_dir: false,
            meta_id: None,
            size: 10,
            mtime: 100,
        }]);
        assert!(r1.rekey_pairs.is_empty());
        let old_id = vt.id_for_rel("a.md").unwrap().to_string();

        // `.meta.json` later assigns an authoritative ID.
        let r2 = vt.sync_with_entries(vec![smart_library_core::folder::FolderNodeEntry {
            rel: "a.md".into(),
            is_dir: false,
            meta_id: Some("n2222222222222222".into()),
            size: 10,
            mtime: 100,
        }]);
        assert_eq!(r2.rekey_pairs, vec![(old_id.clone(), "n2222222222222222".into())]);
        assert_eq!(vt.pending_rekeys(), &[(old_id.clone(), "n2222222222222222".into())]);

        // Persist before DB rekey completes (simulating partial failure / crash) and reload.
        vt.save(&vt_path).unwrap();
        let mut reloaded = VirtualTree::load(&vt_path);
        assert_eq!(
            reloaded.pending_rekeys(),
            &[(old_id.clone(), "n2222222222222222".into())]
        );

        // Next sync with no disk changes must still retain pending_rekeys until marked done.
        let r3 = reloaded.sync_with_entries(vec![smart_library_core::folder::FolderNodeEntry {
            rel: "a.md".into(),
            is_dir: false,
            meta_id: Some("n2222222222222222".into()),
            size: 10,
            mtime: 100,
        }]);
        assert!(r3.rekey_pairs.is_empty());
        assert_eq!(
            reloaded.pending_rekeys(),
            &[(old_id.clone(), "n2222222222222222".into())]
        );

        assert!(reloaded.mark_rekey_done(&old_id, "n2222222222222222"));
        assert!(reloaded.pending_rekeys().is_empty());
        reloaded.save(&vt_path).unwrap();
        assert!(VirtualTree::load(&vt_path).pending_rekeys().is_empty());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn startup_migration_auto_retries_restored_offline_library() {
        let root = make_tmp("auto_retry_offline");
        let cfg = root.join("config");
        let data = root.join("data");
        let src = root.join("offline_src");

        let state = AppState::new(cfg, data);
        let lib = Library {
            id: "offline-lib".into(),
            kind: "folder".into(),
            title: "离线恢复测试".into(),
            source: src.to_string_lossy().into_owned(),
            writable: true,
            exts: vec!["md".into()],
            ..Default::default()
        };
        state.libraries.write().unwrap().push(lib.clone());

        // Seed legacy unmigrated history & mark while the folder is offline.
        state.history.touch(&lib.id, "note.md", None, "笔记").unwrap();
        state
            .marks
            .add(
                &smart_library_core::marks::MarkNew {
                    kind: "bookmark".into(),
                    lib: lib.id.clone(),
                    node_id: String::new(),
                    book_id: None,
                    path: "note.md".into(),
                    doc_title: "笔记".into(),
                    lib_title: lib.title.clone(),
                    lb: None,
                    quote: String::new(),
                    note: String::new(),
                    author: String::new(),
                },
                &[],
            )
            .unwrap();

        // First startup migration runs while offline: DBs reach user_version=1,
        // but offline rows remain unmigrated (`node_id = ''`).
        state.run_startup_node_id_migration();
        assert_eq!(state.history.unmigrated_libs(), vec![lib.id.clone()]);
        assert_eq!(state.marks.unmigrated_libs(), vec![lib.id.clone()]);

        // Source folder comes back online at its original path with an authoritative `.meta.json` ID.
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("note.md"), "# Note\n").unwrap();
        fs::write(
            src.join(".meta.json"),
            r#"{"list":[{"name":"note.md","id":"n7777777777777777"}]}"#,
        )
        .unwrap();

        // Next startup automatically detects unmigrated rows for the now-online library and migrates them.
        state.run_startup_node_id_migration();
        assert!(state.history.unmigrated_libs().is_empty());
        assert!(state.marks.unmigrated_libs().is_empty());
        let hist = state.history.list("", 10).unwrap();
        assert_eq!(hist[0].node_id, "n7777777777777777");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn props_unmigrated_libs_includes_numeric_folder_paths() {
        let props = smart_library_core::props::Props::memory().unwrap();
        let mut dims = smart_library_core::props::Dims::new();
        dims.insert("tags".into(), vec!["年份".into()]);
        props.set("folder-lib", None, "2024", &dims).unwrap();
        props.set("notes-lib", None, "42", &dims).unwrap();

        let kind_of = |lib: &str| match lib {
            "folder-lib" => Some("folder".to_string()),
            "notes-lib" => Some("notes".to_string()),
            _ => None,
        };
        let pending = props.unmigrated_libs_with_kind(kind_of);
        assert_eq!(pending, vec!["folder-lib".to_string()]);
    }

    #[test]
    fn ai_unmigrated_libs_includes_cross_library_refs_json() {
        let store = smart_library_core::ai_chat::AiChatStore::memory().unwrap();
        let refs = serde_json::json!([
            { "lib": "offline-lib", "path": "a.md", "title": "A" },
            { "lib": "already-ok", "node_id": "n1111111111111111", "path": "b.md", "title": "B" }
        ]);
        store
            .save_session_with_node(
                None,
                "free",
                "",
                "",
                "",
                None,
                "独立聊天",
                "",
                "[]",
                &refs.to_string(),
            )
            .unwrap();
        assert_eq!(store.unmigrated_libs(), vec!["offline-lib".to_string()]);
    }

    #[test]
    fn resolve_to_node_id_refreshes_stale_path_cache_after_external_move_and_replace() {
        let root = make_tmp("stale_path_to_id");
        let cfg = root.join("config");
        let data = root.join("data");
        let src = root.join("rw_src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a.md"), "# Old A\n").unwrap();

        let state = AppState::new(cfg, data);
        let lib = Library {
            id: "rw-p2id".into(),
            kind: "folder".into(),
            title: "路径缓存测试".into(),
            source: src.to_string_lossy().into_owned(),
            writable: true,
            exts: vec!["md".into()],
            ..Default::default()
        };
        state.libraries.write().unwrap().push(lib.clone());

        let folder = state.folder(&lib).unwrap();
        folder.assign_node_ids(false).unwrap();
        let old_id = folder.stored_node_id("a.md").unwrap();
        state.ensure_folder_node_index(&lib).unwrap();
        assert_eq!(state.resolve_to_node_id(&lib.id, None, "a.md").as_deref(), Some(old_id.as_str()));

        // External move of `a.md` -> `b.md` and new `a.md` with `new_id`
        fs::rename(src.join("a.md"), src.join("b.md")).unwrap();
        fs::write(src.join("a.md"), "# Brand New A\n").unwrap();
        let new_id = "n8888888888888888";
        let meta_json = serde_json::json!({
            "list": [
                { "name": "a.md", "id": new_id },
                { "name": "b.md", "id": old_id }
            ]
        });
        fs::write(src.join(".meta.json"), serde_json::to_vec_pretty(&meta_json).unwrap()).unwrap();

        // Resolving `a.md` -> node_id must detect the mismatch and return `new_id`, not `old_id`.
        assert_eq!(state.resolve_to_node_id(&lib.id, None, "a.md").as_deref(), Some(new_id));
        assert_eq!(state.resolve_to_node_id(&lib.id, None, "b.md").as_deref(), Some(old_id.as_str()));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn runtime_offline_library_recovery_auto_migrates_without_restart() {
        let root = make_tmp("runtime_offline_recovery");
        let cfg = root.join("config");
        let data = root.join("data");
        let src = root.join("offline_src");

        let state = AppState::new(cfg, data);
        let lib = Library {
            id: "rt-offline".into(),
            kind: "folder".into(),
            title: "运行中恢复测试".into(),
            source: src.to_string_lossy().into_owned(),
            writable: true,
            exts: vec!["md".into()],
            ..Default::default()
        };
        state.libraries.write().unwrap().push(lib.clone());
        state.history.touch(&lib.id, "2024.md", None, "2024").unwrap();

        // Startup runs while offline -> `rt-offline` is queued in `pending_offline_migrations`.
        state.run_startup_node_id_migration();
        assert_eq!(state.history.unmigrated_libs(), vec![lib.id.clone()]);

        // Source comes back online during runtime (NO restart, NO second run_startup_node_id_migration).
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("2024.md"), "# 2024\n").unwrap();
        fs::write(
            src.join(".meta.json"),
            r#"{"list":[{"name":"2024.md","id":"n6666666666666666"}]}"#,
        )
        .unwrap();

        // Any normal runtime access (`state.library(&lib.id)`) triggers auto-migration immediately.
        let _ = state.library(&lib.id).unwrap();
        assert!(state.history.unmigrated_libs().is_empty());
        let hist = state.history.list("", 10).unwrap();
        assert_eq!(hist[0].node_id, "n6666666666666666");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn startup_retries_pending_virtual_tree_rekeys_even_when_dbs_are_v1() {
        let root = make_tmp("startup_retry_vt_rekeys");
        let cfg = root.join("config");
        let data = root.join("data");
        let src = root.join("ro_src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a.md"), "# A\n").unwrap();

        let state = AppState::new(cfg, data);
        let lib = Library {
            id: "ro-retry".into(),
            kind: "folder".into(),
            title: "只读待重试".into(),
            source: src.to_string_lossy().into_owned(),
            writable: false,
            exts: vec!["md".into()],
            ..Default::default()
        };
        state.libraries.write().unwrap().push(lib.clone());

        // Mark all 5 DBs at v1 so startup skips initial full migration.
        state.run_startup_node_id_migration();

        // Simulate a VirtualTree with a pending rekey (old_id -> meta_id) whose DB rekey didn't finish.
        let mut vt = VirtualTree::default();
        vt.sync_with_entries(vec![smart_library_core::folder::FolderNodeEntry {
            rel: "a.md".into(),
            is_dir: false,
            meta_id: None,
            size: 4,
            mtime: 1,
        }]);
        let old_id = vt.id_for_rel("a.md").unwrap().to_string();
        let meta_id = "n5555555555555555";
        vt.sync_with_entries(vec![smart_library_core::folder::FolderNodeEntry {
            rel: "a.md".into(),
            is_dir: false,
            meta_id: Some(meta_id.into()),
            size: 4,
            mtime: 1,
        }]);
        vt.save(&state.virtual_tree_path(&lib.id)).unwrap();
        fs::write(
            src.join(".meta.json"),
            format!(r#"{{"list":[{{"name":"a.md","id":"{meta_id}"}}]}}"#),
        )
        .unwrap();
        state.history.touch_node(&lib.id, &old_id, "a.md", None, "A").unwrap();

        // Next startup detects `pending_rekeys` in virtual-tree.json and finishes rekeying `history.db`.
        state.run_startup_node_id_migration();
        let hist = state.history.list("", 10).unwrap();
        assert_eq!(hist[0].node_id, meta_id);
        let reloaded_vt = VirtualTree::load(&state.virtual_tree_path(&lib.id));
        assert!(reloaded_vt.pending_rekeys().is_empty());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn initial_startup_migration_with_offline_library_does_not_deadlock() {
        let root = make_tmp("initial_offline_no_deadlock");
        let cfg = root.join("config");
        let data = root.join("data");
        let src = root.join("offline_src");

        let state = AppState::new(cfg, data);
        let lib = Library {
            id: "offline-init".into(),
            kind: "folder".into(),
            title: "首次迁移离线".into(),
            source: src.to_string_lossy().into_owned(),
            writable: true,
            exts: vec!["md".into()],
            ..Default::default()
        };
        state.libraries.write().unwrap().push(lib.clone());
        state.history.touch(&lib.id, "doc.md", None, "文档").unwrap();
        // Force initial migration branch (`user_version = 0`).
        state.history.set_user_version(0).unwrap();

        // Must complete without deadlocking on `pending_offline_migrations` + `self.library()`.
        state.run_startup_node_id_migration();
        assert_eq!(state.history.unmigrated_libs(), vec![lib.id.clone()]);

        // Once the library comes online during runtime, normal access auto-migrates it.
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("doc.md"), "# Doc\n").unwrap();
        fs::write(
            src.join(".meta.json"),
            r#"{"list":[{"name":"doc.md","id":"n4444444444444444"}]}"#,
        )
        .unwrap();
        let _ = state.library(&lib.id).unwrap();
        assert!(state.history.unmigrated_libs().is_empty());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn migrate_node_marks_merges_into_props_and_preserves_clips() {
        let root = make_tmp("migrate_node_marks_to_props");
        let cfg = root.join("config");
        let data = root.join("data");
        let src = root.join("rw_folder");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a.md"), "# A\n").unwrap();
        fs::write(
            src.join(".meta.json"),
            r#"{"list":[{"name":"a.md","id":"n5555555555555555","period":"唐","tags":["已有","重复"]}]}"#,
        )
        .unwrap();

        let state = AppState::new(cfg, data);
        let lib = Library {
            id: "rw-tags".into(),
            kind: "folder".into(),
            title: "可写库".into(),
            source: src.to_string_lossy().into_owned(),
            writable: true,
            exts: vec!["md".into()],
            ..Default::default()
        };
        state.libraries.write().unwrap().push(lib.clone());

        // Also place unmigrated dims in `props.db` to verify they are merged
        // into `.meta.json` rather than dropped when `props.db` is cleared.
        let mut db_dims = Dims::new();
        db_dims.insert("person".into(), vec!["玄奘".into()]);
        db_dims.insert("tags".into(), vec!["库中未迁标签".into(), "重复".into()]);
        state
            .props
            .set_by_id(&lib.id, "n5555555555555555", &db_dims)
            .unwrap();

        // Legacy document-level mark (`kind = 'node'`) + text-level clip (`kind = 'clip'`).
        state
            .marks
            .set_node_tags_by_id(
                &lib.id,
                "n5555555555555555",
                None,
                "a.md",
                "A",
                &lib.title,
                &["重复".into(), "旧文档标签".into()],
            )
            .unwrap();
        state
            .marks
            .add(
                &smart_library_core::marks::MarkNew {
                    kind: "clip".into(),
                    lib: lib.id.clone(),
                    node_id: "n5555555555555555".into(),
                    path: "a.md".into(),
                    book_id: None,
                    lb: None,
                    quote: "摘录原文".into(),
                    note: "批注".into(),
                    doc_title: "A".into(),
                    lib_title: lib.title.clone(),
                    author: String::new(),
                },
                &["摘录标签".into()],
            )
            .unwrap();

        state.migrate_node_marks_to_props(None);

        // Node mark + unmigrated `props.db` dims merged and deduplicated into `.meta.json`.
        let f = state.folder(&lib).unwrap();
        let dims = f.dir_meta_own_dims("a.md");
        assert_eq!(dims.get("period").cloned().unwrap_or_default(), vec!["唐"]);
        assert_eq!(dims.get("person").cloned().unwrap_or_default(), vec!["玄奘"]);
        assert_eq!(
            dims.get("tags").cloned().unwrap_or_default(),
            vec!["已有", "重复", "库中未迁标签", "旧文档标签"]
        );
        assert!(state
            .props
            .get_by_id(&lib.id, "n5555555555555555")
            .unwrap()
            .is_empty());

        // Legacy `kind = 'node'` row removed, while `clip` and its tag stay untouched.
        assert!(state.marks.list_node_marks(None).unwrap().is_empty());
        let clips = state
            .marks
            .list(&smart_library_core::marks::MarkFilter::default(), 20)
            .unwrap();
        assert_eq!(clips.len(), 1);
        assert_eq!(clips[0].kind, "clip");
        assert_eq!(clips[0].tags, vec!["摘录标签"]);

        // Idempotent second run.
        state.migrate_node_marks_to_props(None);
        assert_eq!(
            state
                .folder(&lib)
                .unwrap()
                .dir_meta_own_dims("a.md")
                .get("tags")
                .cloned()
                .unwrap_or_default(),
            vec!["已有", "重复", "库中未迁标签", "旧文档标签"]
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn migrate_node_marks_syncs_existing_index_and_snapshot() {
        let root = make_tmp("migrate_node_marks_sync_index");
        let cfg = root.join("config");
        let data = root.join("data");
        let src = root.join("rw_indexed");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a.md"), "般若波罗蜜多心经正文").unwrap();
        fs::write(
            src.join(".meta.json"),
            r#"{"list":[{"name":"a.md","id":"n6666666666666666"}]}"#,
        )
        .unwrap();

        let state = AppState::new(cfg, data);
        let lib = Library {
            id: "rw-idx".into(),
            kind: "folder".into(),
            title: "已建索引库".into(),
            source: src.to_string_lossy().into_owned(),
            writable: true,
            exts: vec!["md".into()],
            ..Default::default()
        };
        state.libraries.write().unwrap().push(lib.clone());

        // Build initial index + FolderSnapshot before migration.
        let f = state.folder(&lib).unwrap();
        let files = f.files();
        let overlay = super::super::index_cmds::index_overlay(&state, &lib).unwrap();
        let idx_dir = state.index_dir(&lib.id);
        let docs = f.docs_with_properties(&files, Some(&overlay), |_| {});
        let ver = f.fingerprint(&files);
        smart_library_core::search::build_index(
            &idx_dir,
            serde_json::json!({"data_version": ver}),
            files.len(),
            docs,
            &smart_library_core::props::Overlay::default(),
            |_, _| {},
        )
        .unwrap();
        let snap = super::super::index_cmds::folder_snapshot_map(&f, &files, &overlay);
        super::super::index_cmds::save_folder_snapshot(&idx_dir, &snap);

        // Insert a legacy `kind = 'node'` tag and run migration.
        state
            .marks
            .set_node_tags_by_id(
                &lib.id,
                "n6666666666666666",
                None,
                "a.md",
                "a",
                &lib.title,
                &["迁入索引标签".into()],
            )
            .unwrap();
        state.migrate_node_marks_to_props(None);

        // Newly migrated tag must be searchable immediately in the existing index.
        let idx = smart_library_core::search::SearchIndex::open(&idx_dir).unwrap();
        let res = idx
            .search(&smart_library_core::search::SearchRequest {
                query: "心经".into(),
                mode: smart_library_core::search::MatchMode::Loose,
                offset: 0,
                limit: 10,
                filters: vec![smart_library_core::search::Filter {
                    root: "/tags".into(),
                    values: vec!["迁入索引标签".into()],
                }],
                within: None,
            })
            .unwrap();
        assert_eq!(res.total_volumes, 1);

        // FolderSnapshot `.meta.json` stamp must be advanced (not reported as external edit).
        let f2 = state.folder(&lib).unwrap();
        let files2 = f2.files();
        let overlay2 = super::super::index_cmds::index_overlay(&state, &lib).unwrap();
        let cur_snap = super::super::index_cmds::folder_snapshot_map(&f2, &files2, &overlay2);
        let saved_snap: super::super::index_cmds::FolderSnapshot =
            serde_json::from_str(&fs::read_to_string(idx_dir.join("folder-snapshot.json")).unwrap())
                .unwrap();
        assert_eq!(saved_snap.metas, cur_snap.metas);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn offline_node_marks_with_node_id_auto_migrate_on_recovery() {
        let root = make_tmp("offline_node_marks_recovery");
        let cfg = root.join("config");
        let data = root.join("data");
        let src = root.join("offline_rw");

        let state = AppState::new(cfg, data);
        let lib = Library {
            id: "offline-tags".into(),
            kind: "folder".into(),
            title: "离线标签库".into(),
            source: src.to_string_lossy().into_owned(),
            writable: true,
            exts: vec!["md".into()],
            ..Default::default()
        };
        state.libraries.write().unwrap().push(lib.clone());

        // Legacy `kind = 'node'` row that ALREADY has a `node_id`.
        state
            .marks
            .set_node_tags_by_id(
                &lib.id,
                "n7777777777777777",
                None,
                "a.md",
                "A",
                &lib.title,
                &["离线旧标签".into()],
            )
            .unwrap();

        // Startup migration runs while the library is offline -> queued for retry.
        state.run_startup_node_id_migration();
        state.migrate_node_marks_to_props(None);
        assert_eq!(state.marks.list_node_marks(Some(&lib.id)).unwrap().len(), 1);
        assert!(state
            .pending_offline_migrations
            .read()
            .unwrap()
            .contains(&lib.id));

        // Library comes back online at runtime -> normal `state.library()` triggers migration.
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a.md"), "# A\n").unwrap();
        fs::write(
            src.join(".meta.json"),
            r#"{"list":[{"name":"a.md","id":"n7777777777777777"}]}"#,
        )
        .unwrap();

        let _ = state.library(&lib.id).unwrap();
        assert!(state.marks.list_node_marks(Some(&lib.id)).unwrap().is_empty());
        let dims = state.folder(&lib).unwrap().dir_meta_own_dims("a.md");
        assert_eq!(
            dims.get("tags").cloned().unwrap_or_default(),
            vec!["离线旧标签"]
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sidecar_load_migrates_legacy_node_marks_and_updates_index() {
        let root = make_tmp("sidecar_load_migrates_node_marks");
        let cfg = root.join("config");
        let data = root.join("data");
        let src = root.join("rw_sidecar");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a.md"), "金刚般若波罗蜜经正文").unwrap();
        fs::write(
            src.join(".meta.json"),
            r#"{"list":[{"name":"a.md","id":"n8888888888888888"}]}"#,
        )
        .unwrap();

        let state = AppState::new(cfg, data);
        let lib = Library {
            id: "rw-sc".into(),
            kind: "folder".into(),
            title: "Sidecar库".into(),
            source: src.to_string_lossy().into_owned(),
            writable: true,
            exts: vec!["md".into()],
            ..Default::default()
        };
        state.libraries.write().unwrap().push(lib.clone());

        // Build initial index before external sidecar import.
        let f = state.folder(&lib).unwrap();
        let files = f.files();
        let overlay = super::super::index_cmds::index_overlay(&state, &lib).unwrap();
        let idx_dir = state.index_dir(&lib.id);
        let docs = f.docs_with_properties(&files, Some(&overlay), |_| {});
        let ver = f.fingerprint(&files);
        smart_library_core::search::build_index(
            &idx_dir,
            serde_json::json!({"data_version": ver}),
            files.len(),
            docs,
            &smart_library_core::props::Overlay::default(),
            |_, _| {},
        )
        .unwrap();
        super::super::index_cmds::save_folder_snapshot(
            &idx_dir,
            &super::super::index_cmds::folder_snapshot_map(&f, &files, &overlay),
        );

        // Simulate an external Git pull / sync bringing in a legacy sidecar with a `kind = 'node'` mark.
        let legacy_marks = vec![smart_library_core::marks::Mark {
            id: 1,
            kind: "node".into(),
            lib: lib.id.clone(),
            node_id: "n8888888888888888".into(),
            path: "a.md".into(),
            book_id: None,
            lb: None,
            quote: String::new(),
            note: String::new(),
            doc_title: "a".into(),
            lib_title: lib.title.clone(),
            author: String::new(),
            created: 100,
            tags: vec!["旧Sidecar标签".into()],
        }];
        smart_library_core::sidecar::write(
            &src,
            &smart_library_core::sidecar::Sidecar {
                props: Vec::new(),
                marks: legacy_marks,
            },
        )
        .unwrap();

        state.sidecar_load(&lib).unwrap();

        // Immediately migrated into `.meta.json`, cleared from `marks.db`, and searchable in index.
        let dims = state.folder(&lib).unwrap().dir_meta_own_dims("a.md");
        assert_eq!(
            dims.get("tags").cloned().unwrap_or_default(),
            vec!["旧Sidecar标签"]
        );
        assert!(state.marks.list_node_marks(Some(&lib.id)).unwrap().is_empty());

        let idx = smart_library_core::search::SearchIndex::open(&idx_dir).unwrap();
        let res = idx
            .search(&smart_library_core::search::SearchRequest {
                query: "金刚".into(),
                mode: smart_library_core::search::MatchMode::Loose,
                offset: 0,
                limit: 10,
                filters: vec![smart_library_core::search::Filter {
                    root: "/tags".into(),
                    values: vec!["旧Sidecar标签".into()],
                }],
                within: None,
            })
            .unwrap();
        assert_eq!(res.total_volumes, 1);

        // Deferred sync must also advance FolderSnapshot `.meta.json` stamp.
        let f2 = state.folder(&lib).unwrap();
        let files2 = f2.files();
        let overlay2 = super::super::index_cmds::index_overlay(&state, &lib).unwrap();
        let cur_snap = super::super::index_cmds::folder_snapshot_map(&f2, &files2, &overlay2);
        let saved_snap: super::super::index_cmds::FolderSnapshot =
            serde_json::from_str(&fs::read_to_string(idx_dir.join("folder-snapshot.json")).unwrap())
                .unwrap();
        assert_eq!(saved_snap.metas, cur_snap.metas);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn migrate_node_marks_defers_index_sync_while_building_and_retries_on_flush() {
        let root = make_tmp("migrate_node_marks_defer_building");
        let cfg = root.join("config");
        let data = root.join("data");
        let src = root.join("rw_defer");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a.md"), "妙法莲华经正文").unwrap();
        fs::write(
            src.join(".meta.json"),
            r#"{"list":[{"name":"a.md","id":"n9999999999999999"}]}"#,
        )
        .unwrap();

        let state = AppState::new(cfg, data);
        let lib = Library {
            id: "rw-defer".into(),
            kind: "folder".into(),
            title: "延迟同步库".into(),
            source: src.to_string_lossy().into_owned(),
            writable: true,
            exts: vec!["md".into()],
            ..Default::default()
        };
        state.libraries.write().unwrap().push(lib.clone());

        let f = state.folder(&lib).unwrap();
        let files = f.files();
        let overlay = super::super::index_cmds::index_overlay(&state, &lib).unwrap();
        let idx_dir = state.index_dir(&lib.id);
        let docs = f.docs_with_properties(&files, Some(&overlay), |_| {});
        let ver = f.fingerprint(&files);
        smart_library_core::search::build_index(
            &idx_dir,
            serde_json::json!({"data_version": ver}),
            files.len(),
            docs,
            &smart_library_core::props::Overlay::default(),
            |_, _| {},
        )
        .unwrap();
        super::super::index_cmds::save_folder_snapshot(
            &idx_dir,
            &super::super::index_cmds::folder_snapshot_map(&f, &files, &overlay),
        );

        state
            .marks
            .set_node_tags_by_id(
                &lib.id,
                "n9999999999999999",
                None,
                "a.md",
                "a",
                &lib.title,
                &["构建后补刷标签".into()],
            )
            .unwrap();

        // Simulate an in-flight index build while migration runs.
        state.building.lock().unwrap().insert(lib.id.clone());
        state.migrate_node_marks_to_props(None);

        // Migration wrote `.meta.json` and queued the target for deferred index sync.
        assert!(state.marks.list_node_marks(Some(&lib.id)).unwrap().is_empty());
        assert_eq!(
            state
                .pending_prop_index_sync
                .lock()
                .unwrap()
                .get(&lib.id)
                .map(|v| v.targets.len())
                .unwrap_or(0),
            1
        );

        // Once the build finishes and flushes pending syncs, the tag becomes searchable.
        state.building.lock().unwrap().remove(&lib.id);
        super::super::index_cmds::flush_pending_prop_index_sync(&state, &lib.id);
        assert!(state
            .pending_prop_index_sync
            .lock()
            .unwrap()
            .get(&lib.id)
            .is_none());

        let idx = smart_library_core::search::SearchIndex::open(&idx_dir).unwrap();
        let res = idx
            .search(&smart_library_core::search::SearchRequest {
                query: "莲华".into(),
                mode: smart_library_core::search::MatchMode::Loose,
                offset: 0,
                limit: 10,
                filters: vec![smart_library_core::search::Filter {
                    root: "/tags".into(),
                    values: vec!["构建后补刷标签".into()],
                }],
                within: None,
            })
            .unwrap();
        assert_eq!(res.total_volumes, 1);

        // Deferred sync must also advance FolderSnapshot `.meta.json` stamp.
        let f2 = state.folder(&lib).unwrap();
        let files2 = f2.files();
        let overlay2 = super::super::index_cmds::index_overlay(&state, &lib).unwrap();
        let cur_snap = super::super::index_cmds::folder_snapshot_map(&f2, &files2, &overlay2);
        let saved_snap: super::super::index_cmds::FolderSnapshot =
            serde_json::from_str(&fs::read_to_string(idx_dir.join("folder-snapshot.json")).unwrap())
                .unwrap();
        assert_eq!(saved_snap.metas, cur_snap.metas);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn migrate_node_marks_does_not_attach_old_tags_to_new_file_at_same_path() {
        let root = std::env::temp_dir().join(format!("sl-nodeid-reuse-path-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let cfg = root.join("config");
        let data = root.join("data");
        let folder_dir = root.join("folder");
        fs::create_dir_all(&cfg).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&folder_dir).unwrap();
        fs::write(folder_dir.join("doc.md"), "# 旧文档").unwrap();

        let lib = Library {
            id: "f-reuse".into(),
            title: "文件夹".into(),
            kind: "folder".into(),
            source: folder_dir.to_string_lossy().into_owned(),
            writable: true,
            exts: vec!["md".into()],
            ..Default::default()
        };

        let state = AppState::new(cfg.clone(), data.clone());
        state.libraries.write().unwrap().push(lib.clone());
        let f = state.folder(&lib).unwrap();
        f.assign_node_ids(false).unwrap();
        let old_nid = f.stored_node_id("doc.md").unwrap();
        assert!(!old_nid.is_empty());

        // Add legacy node mark tied to old_nid at "doc.md"
        state
            .marks
            .set_node_tags_by_id(
                &lib.id,
                &old_nid,
                None,
                "doc.md",
                &lib.title,
                "旧文档",
                &["旧标签".into()],
            )
            .unwrap();

        // Replace doc.md with a brand-new file that has a DIFFERENT node_id
        fs::remove_file(folder_dir.join("doc.md")).unwrap();
        fs::write(folder_dir.join("doc.md"), "# 全新文档").unwrap();
        fs::write(
            folder_dir.join(".meta.json"),
            r#"{"list":[{"name":"doc.md","id":"n1111111111111111"}]}"#,
        )
        .unwrap();
        // Force fresh folder + node id cache
        state.folders.write().unwrap().remove(&lib.id);
        state.folder_node_indexes.write().unwrap().remove(&lib.id);
        let f2 = state.folder(&lib).unwrap();
        let new_nid = f2.stored_node_id("doc.md").unwrap();
        assert_ne!(new_nid, old_nid);

        // Run migration: must NOT copy "旧标签" onto the new file and must NOT delete the old mark
        state.migrate_node_marks_to_props(Some(&lib.id));
        let new_dims = f2.dir_meta_own_dims("doc.md");
        assert!(
            new_dims.get("tags").is_none_or(|t| !t.contains(&"旧标签".to_string())),
            "new file at reused path must not inherit old tags: {:?}",
            new_dims
        );
        let remaining = state
            .marks
            .list(
                &smart_library_core::marks::MarkFilter {
                    kinds: vec!["node".into()],
                    lib: Some(lib.id.clone()),
                    ..Default::default()
                },
                50,
            )
            .unwrap();
        assert_eq!(remaining.len(), 1, "old mark should not be deleted");
        assert_eq!(remaining[0].node_id, old_nid);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn restored_backup_marks_win_over_stale_writable_folder_sidecar() {
        let root = std::env::temp_dir().join(format!("sl-restore-marks-win-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let cfg = root.join("config");
        let data = root.join("data");
        let folder_dir = root.join("folder");
        fs::create_dir_all(&cfg).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&folder_dir).unwrap();
        fs::write(folder_dir.join("a.md"), "# 文档 A").unwrap();

        let lib = Library {
            id: "f-restore".into(),
            title: "可写文件夹".into(),
            kind: "folder".into(),
            source: folder_dir.to_string_lossy().into_owned(),
            writable: true,
            exts: vec!["md".into()],
            ..Default::default()
        };
        fs::write(
            cfg.join("libraries.json"),
            serde_json::to_vec_pretty(&serde_json::json!({ "libraries": [&lib] })).unwrap(),
        )
        .unwrap();

        // 1. Add bookmark and take backup
        let archive = root.join("bak.smartbak");
        let filter_all = smart_library_core::marks::MarkFilter {
            lib: Some(lib.id.clone()),
            ..Default::default()
        };
        {
            let state = AppState::new(cfg.clone(), data.clone());
            let _ = state.folder(&lib).unwrap();
            let nid = state.resolve_to_node_id(&lib.id, None, "a.md").unwrap_or_default();
            state
                .marks
                .add(
                    &smart_library_core::marks::MarkNew {
                        kind: "clip".into(),
                        lib: lib.id.clone(),
                        lib_title: lib.title.clone(),
                        book_id: None,
                        path: "a.md".into(),
                        node_id: nid,
                        doc_title: "文档 A".into(),
                        author: String::new(),
                        quote: "重要书签".into(),
                        note: String::new(),
                        lb: None,
                    },
                    &[],
                )
                .unwrap();
            state.sidecar_sync(&lib.id);
            smart_library_core::backup::create_backup(
                &cfg,
                &data,
                &archive,
                "26.12.01",
                &smart_library_core::backup::BackupOptions { include_secrets: true, include_dicts: false },
            )
            .unwrap();

            // 2. Delete bookmark (updates both marks.db and external folder's .smart-library/meta.json)
            for m in state.marks.list(&filter_all, 50).unwrap() {
                state.marks.delete(m.id).unwrap();
            }
            state.sidecar_sync(&lib.id);
            assert!(state.marks.list(&filter_all, 50).unwrap().is_empty());
        }

        // 3. Stage & apply backup restore
        smart_library_core::backup::stage_restore(&archive, &data).unwrap();
        smart_library_core::backup::apply_pending_restore(&cfg, &data).unwrap();

        // 4. Restart AppState and open the writable folder: restored bookmark must survive!
        let restored_state = AppState::new(cfg.clone(), data.clone());
        let _ = restored_state.folder(&lib).unwrap();
        let marks = restored_state.marks.list(&filter_all, 50).unwrap();
        assert_eq!(marks.len(), 1, "restored bookmark must not be wiped by stale sidecar");
        assert_eq!(marks[0].quote, "重要书签");

        // Sidecar on disk must also be synced back to include the restored bookmark
        let sc = smart_library_core::sidecar::read(&folder_dir, &lib.id).unwrap().unwrap();
        assert_eq!(sc.marks.len(), 1);
        assert_eq!(sc.marks[0].quote, "重要书签");

        drop(restored_state);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn readonly_unindexed_folder_follows_external_rename_and_replacement() {
        let root = std::env::temp_dir().join(format!("sl-ro-unindexed-move-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let cfg = root.join("config");
        let data = root.join("data");
        let folder_dir = root.join("folder");
        fs::create_dir_all(&cfg).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&folder_dir).unwrap();
        fs::write(folder_dir.join("a.md"), "这是原文 A，内容比较长一些用来区分文件大小").unwrap();

        let lib = Library {
            id: "ro-unindexed".into(),
            title: "只读文件夹".into(),
            kind: "folder".into(),
            source: folder_dir.to_string_lossy().into_owned(),
            writable: false,
            exts: vec!["md".into()],
            ..Default::default()
        };
        let state = AppState::new(cfg, data);
        state.libraries.write().unwrap().push(lib.clone());

        // Record a.md's node_id in VirtualTree (no search index exists)
        let id_a = state.resolve_to_node_id(&lib.id, None, "a.md").unwrap();
        assert_eq!(state.resolve_from_node_id(&lib.id, &id_a).unwrap().path, "a.md");

        // Externally rename a.md -> b.md and place a DIFFERENT file at a.md
        fs::rename(folder_dir.join("a.md"), folder_dir.join("b.md")).unwrap();
        fs::write(folder_dir.join("a.md"), "替代文件").unwrap();

        // Resolving id_a must detect disk mismatch, sync VirtualTree, and open b.md (not the replacement a.md)
        let resolved = state.resolve_from_node_id(&lib.id, &id_a).unwrap();
        assert_eq!(resolved.path, "b.md", "old node_id must follow renamed file b.md, not replacement a.md");
        // Resolving the NEW a.md by path must return a DIFFERENT node_id than id_a
        let new_id_a = state.resolve_to_node_id(&lib.id, None, "a.md").unwrap();
        assert_ne!(new_id_a, id_a, "replacement a.md must not inherit moved file's old node_id");

        drop(state);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn migrate_folder_props_preserves_db_metadata_when_subdir_temporarily_missing() {
        let root = std::env::temp_dir().join(format!("sl-mig-missing-sub-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let cfg = root.join("config");
        let data = root.join("data");
        let folder_dir = root.join("folder");
        fs::create_dir_all(&cfg).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&folder_dir).unwrap();

        let lib = Library {
            id: "rw-missing".into(),
            title: "同步文件夹".into(),
            kind: "folder".into(),
            source: folder_dir.to_string_lossy().into_owned(),
            writable: true,
            exts: vec!["md".into()],
            ..Default::default()
        };
        let state = AppState::new(cfg, data);
        state.libraries.write().unwrap().push(lib.clone());

        // Seed legacy props + alias for a file in a temporarily absent subdir
        let mut dims = Dims::new();
        dims.insert("tags".into(), vec!["珍贵标签".into()]);
        state.props.set(&lib.id, None, "sub/doc.md", &dims).unwrap();
        state.props.set_aliases(&lib.id, None, "sub/doc.md", &["旧别名".into()]).unwrap();

        // Run migration while `sub/` is missing: must NOT delete props/aliases from props.db
        state.migrate_folder_props_to_meta_json(&lib).unwrap();
        assert_eq!(
            state.props.get(&lib.id, None, "sub/doc.md").unwrap().get("tags"),
            Some(&vec!["珍贵标签".to_string()])
        );
        assert_eq!(
            state.props.aliases(&lib.id, None, "sub/doc.md").unwrap(),
            vec!["旧别名".to_string()]
        );

        // Once `sub/doc.md` returns (already having its own Tag in `.meta.json`),
        // migration must UNION both tags instead of overwriting.
        fs::create_dir_all(folder_dir.join("sub")).unwrap();
        fs::write(folder_dir.join("sub/doc.md"), "# 恢复的文件").unwrap();
        {
            let mut existing = Dims::new();
            existing.insert("tags".into(), vec!["已有标签".into()]);
            state.folder(&lib).unwrap().set_dir_meta_dims("sub/doc.md", &existing).unwrap();
        }
        state.migrate_folder_props_to_meta_json(&lib).unwrap();
        let f = state.folder(&lib).unwrap();
        let tags = f.dir_meta_own_dims("sub/doc.md").get("tags").cloned().unwrap_or_default();
        assert!(tags.contains(&"已有标签".to_string()), "existing tag lost: {:?}", tags);
        assert!(tags.contains(&"珍贵标签".to_string()), "migrated tag lost: {:?}", tags);
        assert_eq!(f.dir_meta_own_aliases("sub/doc.md"), vec!["旧别名".to_string()]);

        drop(state);
        let _ = fs::remove_dir_all(&root);
    }
}
