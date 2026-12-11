//! AppState: node id migration at startup and per library.

use super::*;

impl AppState {
    pub(super) fn is_library_online(l: &Library) -> bool {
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

    pub(super) fn collect_unmigrated_libs(&self) -> std::collections::BTreeSet<String> {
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

    pub(super) fn retry_pending_virtual_tree_rekeys(&self) {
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
                        super::super::index_cmds::capture_meta_stamps_for_path(&f, &path, stamps);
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
                    super::super::index_cmds::sync_migrated_props_to_index(self, &l, &targets, &stamps)
                {
                    eprintln!("failed to sync migrated tags to index for {lib_id}: {e}");
                }
            }
        }
    }
}
