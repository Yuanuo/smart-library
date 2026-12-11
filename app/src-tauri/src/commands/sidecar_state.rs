//! AppState: sidecar sync, restored-marks overrides and folder metadata migration.

use super::*;

impl AppState {
    /// A file or folder of a library got another path: what is kept by path
    /// (properties, marks, history, the stamps of open files) follows it, and
    /// the index must see the old documents gone and the new ones there.
    /// `before`: the files it stands for, by their old paths; `title`: the new
    /// title of a renamed file.
    pub(crate) fn after_move(&self, lib: &str, from: &str, to: &str, before: &[String], title: Option<&str>) {
        if from == to {
            if let Some(t) = title {
                let _ = self.marks.rekey(lib, from, to, Some(t));
                let _ = self.history.rekey(lib, from, to, Some(t));
                self.sidecar_sync(lib);
            }
            self.titles.write().unwrap().remove(lib);
            self.mark_dirty(lib, before.iter().cloned());
            return;
        }
        let swap = |p: &str| if p == from { to.to_string() } else { format!("{}{}", to, &p[from.len()..]) };
        if let Some(idx) = self.folder_node_indexes.write().unwrap().get_mut(lib) {
            idx.rekey_rel(from, to);
        }
        let _ = self.props.rekey(lib, from, to);
        let _ = self.marks.rekey(lib, from, to, title);
        let _ = self.history.rekey(lib, from, to, title);
        let _ = self.ai_chat.rekey(lib, from, to, title);
        if let Err(e) = self.snapshots.rekey(lib, from, to) {
            eprintln!("failed to move snapshots for {lib}: {from} -> {to}: {e}");
        }
        self.sidecar_sync(lib);
        self.titles.write().unwrap().remove(lib);
        {
            let mut stamps = self.stamps.lock().unwrap();
            for b in before {
                if let Some(s) = stamps.remove(&format!("{}|{}", lib, b)) {
                    stamps.insert(format!("{}|{}", lib, swap(b)), s);
                }
            }
        }
        self.mark_dirty(lib, before.iter().cloned().chain(before.iter().map(|b| swap(b))));
    }

    /// Write the changed read-write library's properties and marks into its
    /// `.smart-library/meta.json` (only when they differ from the file).
    /// Called after each change; a failure (a folder on a read-only disk …)
    /// does not stop the change, the data stays in our own files.
    pub(crate) fn sidecar_sync(&self, lib: &str) {
        if self.marks_degraded {
            return;
        }
        let Ok(l) = self.library(lib) else { return };
        if l.kind != "folder" || !l.writable {
            return;
        }
        if self.props_degraded {
            // `marks.db` is healthy while `props.db` is degraded: we cannot write
            // `.smart-library/meta.json` without risking dropping props, so record
            // that `marks.db` is newer until `props.db` recovers.
            self.mark_restored_marks_override(&l.id);
            return;
        }
        if self.sidecar_write(&l).is_err() {
            // If writing `.smart-library/meta.json` fails (e.g. file locked or
            // disk temporarily read-only), record that `marks.db` is newer so
            // the next load pushes our marks back instead of letting the stale
            // sidecar wipe them out.
            self.mark_restored_marks_override(&l.id);
        } else {
            self.clear_restored_marks_override(&l.id);
        }
    }

    pub(crate) fn sidecar_write(&self, l: &Library) -> Result<bool, String> {
        if self.marks_degraded || self.props_degraded {
            return Err("本地属性或收藏数据库处于只读降级状态，已跳过同步以保护文件夹元数据".into());
        }
        let props = self.props.all(&l.id)?.into_iter().filter(|(b, _, _)| b.is_empty()).map(|(_, p, d)| (p, d)).collect();
        let marks = self.marks.export_lib(&l.id)?;
        let root = Path::new(&l.source);
        let wrote = smart_library_core::sidecar::write(root, &smart_library_core::sidecar::Sidecar { props, marks })?;
        self.note_sidecar(l);
        Ok(wrote)
    }

    /// The file is as we have it now.
    pub(crate) fn note_sidecar(&self, l: &Library) {
        if let Some(s) = smart_library_core::sidecar::stamp(Path::new(&l.source)) {
            self.sidecar_seen.lock().unwrap().insert(l.id.clone(), s);
        }
    }

    /// The file of a read-write folder replaces what we keep for the library
    /// (it is the copy that travels with the folder).
    pub(crate) fn sidecar_load(&self, l: &Library) -> Result<(), String> {
        let restored_wins = self.restored_marks_wins.lock().unwrap().contains(&l.id);
        let Some(sc) = smart_library_core::sidecar::read(Path::new(&l.source), &l.id)? else {
            if restored_wins && self.sidecar_write(l).is_ok() {
                self.clear_restored_marks_override(&l.id);
            }
            return Ok(());
        };
        let mut props: Vec<(String, String, Dims)> = sc.props.into_iter().map(|(p, d)| (String::new(), p, d)).collect();
        // Preserve (and merge) any unmigrated `props.db` entries whose target path
        // is temporarily missing on disk (e.g. cloud sync still pulling a subdir)
        // so opening the folder does not wipe or overwrite newer local Tags.
        if let Ok(existing_props) = self.props.all(&l.id) {
            let root = Path::new(&l.source);
            for (b, p, d) in existing_props {
                if !b.is_empty() || d.is_empty() {
                    continue;
                }
                let missing_on_disk = if smart_library_core::node_id::is_hashed_node_id(&p) {
                    self.resolve_from_node_id(&l.id, &p)
                        .is_none_or(|t| !root.join(&t.path).exists())
                } else {
                    !root.join(&p).exists()
                };
                if !missing_on_disk {
                    continue;
                }
                if let Some((_, _, side_dims)) = props.iter_mut().find(|(sb, sp, _)| sb.is_empty() && sp == &p) {
                    for (k, v) in d {
                        if k == "tags" {
                            let existing = side_dims.remove("tags").unwrap_or_default();
                            let merged = Self::merge_string_lists(existing, v);
                            if !merged.is_empty() {
                                side_dims.insert(k, merged);
                            }
                        } else {
                            side_dims.entry(k).or_insert(v);
                        }
                    }
                } else {
                    props.push((b, p, d));
                }
            }
        }
        self.props.replace_lib(&l.id, &props)?;
        if restored_wins {
            // A `.smartbak` restore just replaced `marks.db`; preserve the restored
            // bookmarks and sync them back to `.smart-library/meta.json` instead of
            // letting the external folder's pre-restore sidecar wipe them out.
            // Only clear the override marker once the write-back actually succeeds.
            if self.sidecar_write(l).is_ok() {
                self.clear_restored_marks_override(&l.id);
            }
        } else {
            let marks: Vec<_> = sc.marks.into_iter().map(|mut m| { m.lib_title = l.title.clone(); m }).collect();
            self.marks.replace_lib(&l.id, &marks)?;
            self.note_sidecar(l);
        }
        // Immediately migrate any legacy `kind = 'node'` marks imported from an
        // older sidecar into `.meta.json` / `props.db` and sync the search index.
        self.migrate_node_marks_to_props(Some(&l.id));
        Ok(())
    }

    pub(crate) fn mark_restored_marks_override(&self, lib_id: &str) {
        let mut guard = self.restored_marks_wins.lock().unwrap();
        if !guard.insert(lib_id.to_string()) {
            return;
        }
        let marker = self.data_dir.join(smart_library_core::backup::RESTORE_MARKS_MARKER);
        let all: Vec<&String> = guard.iter().collect();
        if let Ok(json) = serde_json::to_vec(&all) {
            let _ = std::fs::write(&marker, json);
        }
    }

    pub(crate) fn rekey_restored_marks_override(&self, old_id: &str, new_id: &str) -> bool {
        let mut guard = self.restored_marks_wins.lock().unwrap();
        if !guard.remove(old_id) {
            return false;
        }
        guard.insert(new_id.to_string());
        let marker = self.data_dir.join(smart_library_core::backup::RESTORE_MARKS_MARKER);
        let all: Vec<&String> = guard.iter().collect();
        if let Ok(json) = serde_json::to_vec(&all) {
            let _ = std::fs::write(&marker, json);
        }
        true
    }

    pub(crate) fn clear_restored_marks_override(&self, lib_id: &str) {
        let mut guard = self.restored_marks_wins.lock().unwrap();
        if !guard.remove(lib_id) {
            return;
        }
        let marker = self.data_dir.join(smart_library_core::backup::RESTORE_MARKS_MARKER);
        if guard.is_empty() {
            let _ = std::fs::remove_file(&marker);
        } else {
            let remaining: Vec<&String> = guard.iter().collect();
            if let Ok(json) = serde_json::to_vec(&remaining) {
                let _ = std::fs::write(&marker, json);
            }
        }
    }

    pub(crate) fn merge_string_lists(primary: Vec<String>, secondary: Vec<String>) -> Vec<String> {
        let mut out = primary;
        for v in secondary {
            let trimmed = v.trim();
            if !trimmed.is_empty() && !out.iter().any(|x| x == trimmed) {
                out.push(trimmed.to_string());
            }
        }
        out
    }

    pub(crate) fn library_aliases(&self, lib: &Library) -> HashMap<(String, String), Vec<String>> {
        let raw = self.props.all_aliases(&lib.id).unwrap_or_default();
        let mut all: HashMap<(String, String), Vec<String>> = HashMap::new();
        for ((b, p), names) in raw {
            let key = if b.is_empty() && !p.is_empty() && lib.kind != "notes" {
                self.resolve_from_node_id(&lib.id, &p)
                    .map(|t| (t.book_id.unwrap_or_default(), t.path))
                    .unwrap_or((b, p))
            } else {
                (b, p)
            };
            let entry = all.entry(key).or_default();
            *entry = Self::merge_string_lists(std::mem::take(entry), names);
        }
        if lib.kind == "folder" {
            if let Ok(f) = self.folder(lib) {
                for (rel, meta_aliases) in f.all_dir_meta_aliases() {
                    let key = (String::new(), rel);
                    let local = all.remove(&key).unwrap_or_default();
                    let merged = Self::merge_string_lists(meta_aliases, local);
                    if !merged.is_empty() {
                        all.insert(key, merged);
                    }
                }
            }
        }
        all
    }

    pub(crate) fn folder_node_aliases(&self, l: &Library, book_id: Option<&str>, path: &str) -> Vec<String> {
        let by_id = self
            .resolve_to_node_id(&l.id, book_id, path)
            .and_then(|nid| self.props.aliases_by_id(&l.id, &nid).ok())
            .unwrap_or_default();
        let by_path = self.props.aliases(&l.id, book_id, path).unwrap_or_default();
        let local = Self::merge_string_lists(by_id, by_path);
        if l.kind == "folder" {
            let meta = self.folder(l).map(|f| f.dir_meta_own_aliases(path)).unwrap_or_default();
            Self::merge_string_lists(meta, local)
        } else {
            local
        }
    }

    /// Merge any `props.db` entries (dims including `tags`, plus `aliases`) of
    /// a writable folder library into the corresponding `.meta.json` files and
    /// clear each migrated entry from `props.db` only after its `.meta.json`
    /// write succeeds. User-level marks (`marks.db`) stay in `marks.db` / sidecar.
    pub(crate) fn migrate_folder_props_to_meta_json(&self, l: &Library) -> Result<usize, String> {
        if self.db_degraded || l.kind != "folder" || !l.writable {
            return Ok(0);
        }
        let entries: Vec<(String, Dims)> = self
            .props
            .all(&l.id)?
            .into_iter()
            .filter(|(b, _, d)| b.is_empty() && !d.is_empty())
            .map(|(_, p, d)| (p, d))
            .collect();
        let alias_entries: Vec<(String, Vec<String>)> = self
            .props
            .all_aliases(&l.id)?
            .into_iter()
            .filter(|((b, _), names)| b.is_empty() && !names.is_empty())
            .map(|((_, p), names)| (p, names))
            .collect();
        if entries.is_empty() && alias_entries.is_empty() {
            return Ok(0);
        }
        let filter = folder::FolderFilter {
            exts: l.exts.clone(),
            max_mb: l.max_mb,
        };
        let f = FolderLibrary::open(Path::new(&l.source), filter)?.with_writable(true);
        let mut migrated_paths = Vec::new();
        for (raw_key, dims) in entries {
            let rel = if !raw_key.is_empty() && smart_library_core::node_id::is_hashed_node_id(&raw_key) {
                self.resolve_from_node_id(&l.id, &raw_key)
                    .map(|t| t.path)
                    .unwrap_or_else(|| raw_key.clone())
            } else {
                raw_key.clone()
            };
            let Ok(target) = f.abs(&rel) else {
                continue;
            };
            if !target.exists() {
                // Target file/dir may be temporarily missing (e.g. cloud sync still
                // pulling a subfolder); keep the `props.db` entry intact so metadata
                // is not permanently lost.
                continue;
            }
            let mut merged = f.dir_meta_own_dims(&rel);
            for (k, v) in dims {
                if k == "tags" {
                    let existing = merged.remove("tags").unwrap_or_default();
                    let unioned = Self::merge_string_lists(existing, v);
                    if !unioned.is_empty() {
                        merged.insert(k, unioned);
                    }
                } else {
                    merged.entry(k).or_insert(v);
                }
            }
            f.set_dir_meta_dims(&rel, &merged)?;
            self.props.set(&l.id, None, &raw_key, &Dims::new())?;
            migrated_paths.push(rel);
        }
        let mut migrated_aliases = false;
        for (raw_key, aliases) in alias_entries {
            let rel = if !raw_key.is_empty() && smart_library_core::node_id::is_hashed_node_id(&raw_key) {
                self.resolve_from_node_id(&l.id, &raw_key)
                    .map(|t| t.path)
                    .unwrap_or_else(|| raw_key.clone())
            } else {
                raw_key.clone()
            };
            let Ok(target) = f.abs(&rel) else {
                continue;
            };
            if !target.exists() {
                // Keep aliases in `props.db` when the target is temporarily absent.
                continue;
            }
            let merged = Self::merge_string_lists(f.dir_meta_own_aliases(&rel), aliases);
            f.set_dir_meta_aliases(&rel, &merged)?;
            self.props.set_aliases(&l.id, None, &raw_key, &[])?;
            if !migrated_paths.iter().any(|p| p == &rel) {
                migrated_paths.push(rel);
            }
            migrated_aliases = true;
        }
        if !migrated_paths.is_empty() || migrated_aliases {
            let _ = self.sidecar_write(l);
        }
        if migrated_aliases {
            self.titles.write().unwrap().remove(&l.id);
        }
        if !migrated_paths.is_empty() {
            let dir = self.index_dir(&l.id);
            if dir.join("smart-library-index.json").exists() {
                self.mark_dirty(
                    &l.id,
                    f.files()
                        .into_iter()
                        .filter(|file| migrated_paths.iter().any(|p| index_cmds::file_at_path(&file.rel, p)))
                        .map(|file| file.rel),
                );
            }
        }
        Ok(migrated_paths.len())
    }

    /// A folder library has just become read-write: what its file has and what
    /// we kept so far are put together, migrated into `.meta.json`, and the
    /// sidecar file is written.
    pub(crate) fn sidecar_enable(&self, l: &Library) -> Result<(), String> {
        let mut imported_props = false;
        if let Some(sc) = smart_library_core::sidecar::read(Path::new(&l.source), &l.id)? {
            for (p, d) in sc.props {
                if self.props.get(&l.id, None, &p)?.is_empty() {
                    self.props.set(&l.id, None, &p, &d)?;
                    imported_props = true;
                }
            }
            let marks: Vec<_> = sc.marks.into_iter().map(|mut m| { m.lib_title = l.title.clone(); m }).collect();
            self.marks.merge_lib(&l.id, &marks)?;
        }
        let migrated = self.migrate_folder_props_to_meta_json(l)?;
        self.sidecar_write(l)?;
        if imported_props && migrated == 0 {
            if let Ok(f) = self.folder(l) {
                let _ = self.queue_folder_property_changes(l, &f);
            }
        }
        Ok(())
    }
}
