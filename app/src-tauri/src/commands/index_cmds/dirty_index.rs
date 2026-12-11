//! Dirty-index scheduling and polling.

use super::*;

impl AppState {
    pub(super) fn touch_dirty_meta(&self, lib: &str) {
        let now = Instant::now();
        let mut meta = self.dirty_meta.lock().unwrap();
        meta.entry(lib.to_string())
            .and_modify(|e| e.last_dirty_at = now)
            .or_insert_with(|| DirtyEntry::new(now));
    }

    pub(super) fn restore_dirty_meta(&self, lib: &str, older: DirtyEntry) {
        let mut meta = self.dirty_meta.lock().unwrap();
        meta.entry(lib.to_string())
            .and_modify(|cur| cur.merge_from(older.clone()))
            .or_insert(older);
    }

    /// Remember that documents of a library were changed (saved, made, renamed, deleted).
    pub(crate) fn mark_dirty(&self, lib: &str, paths: impl IntoIterator<Item = String>) {
        let mut added = false;
        {
            let mut dirty = self.dirty.lock().unwrap();
            let set = dirty.entry(lib.to_string()).or_default();
            for p in paths {
                set.insert(p);
                added = true;
            }
        }
        if added {
            self.touch_dirty_meta(lib);
        }
    }

    /// Record a folder change observed on window focus without resetting `last_dirty_at`
    /// when the library is already dirty.
    /// Returns `true` when the title cache should be invalidated (either newly marked dirty
    /// or the disk fingerprint advanced since the previous focus check, e.g. a second batch of files).
    pub(crate) fn note_focus_folder_change(&self, lib: &str, cur_ver: &str) -> bool {
        let now = Instant::now();
        let mut meta = self.dirty_meta.lock().unwrap();
        if let Some(entry) = meta.get_mut(lib) {
            if entry.last_seen_ver.as_deref() != Some(cur_ver) {
                entry.last_seen_ver = Some(cur_ver.to_string());
                return true;
            }
            return false;
        }
        let mut entry = DirtyEntry::new(now);
        entry.last_seen_ver = Some(cur_ver.to_string());
        meta.insert(lib.to_string(), entry);
        true
    }

    /// Mark a library's properties as dirty so the unified index scheduler updates it later.
    pub(crate) fn mark_props_dirty(&self, lib: &Library, book_id: Option<String>, path: String) {
        let now = Instant::now();
        let persisted_targets = {
            let mut meta = self.dirty_meta.lock().unwrap();
            let entry = meta
                .entry(lib.id.clone())
                .and_modify(|e| e.last_dirty_at = now)
                .or_insert_with(|| DirtyEntry::new(now));
            if lib.kind != "folder" {
                let target = (book_id, path);
                if !entry.prop_targets.contains(&target) {
                    entry.prop_targets.push(target);
                }
                Some(entry.prop_targets.clone())
            } else {
                None
            }
        };
        if let Some(targets) = persisted_targets {
            let dir = self.index_dir(&lib.id);
            if dir.join("smart-library-index.json").exists() {
                let merged = merge_prop_targets(&load_props_dirty(&dir), targets);
                save_props_dirty(&dir, &merged);
            }
        }
    }

    /// Return libraries whose dirty state is due for background indexing
    /// (idle >= `DIRTY_IDLE_SECS` or max wait >= `DIRTY_MAX_WAIT_SECS`).
    pub(crate) fn due_dirty_libraries(&self, now: Instant) -> Vec<Library> {
        let due_ids: HashSet<String> = {
            let meta = self.dirty_meta.lock().unwrap();
            let building = self.building.lock().unwrap();
            let queue = self.index_queue.lock().unwrap();
            meta.iter()
                .filter(|(id, entry)| {
                    entry.is_due(now) && !building.contains(*id) && !queue.contains(id)
                })
                .map(|(id, _)| id.clone())
                .collect()
        };
        if due_ids.is_empty() {
            return Vec::new();
        }
        self.libraries
            .read()
            .unwrap()
            .iter()
            .filter(|l| due_ids.contains(&l.id))
            .cloned()
            .collect()
    }

    pub(crate) fn queue_folder_property_changes(
        &self,
        lib: &Library,
        folder: &FolderLibrary,
    ) -> Result<(), String> {
        let dir = self.index_dir(&lib.id);
        if !dir.join("smart-library-index.json").exists() {
            return Ok(());
        }
        let old = load_folder_snapshot(&dir);
        let current = index_overlay(self, lib)?.folder_properties();
        if let Some(mut snap) = old {
            if snap.properties.is_none() && current.is_empty() {
                snap.properties = Some(current);
                save_folder_snapshot(&dir, &snap);
                return Ok(());
            }
            let paths = changed_property_paths(snap.properties.as_ref(), &current);
            if !paths.is_empty() {
                self.mark_dirty(
                    &lib.id,
                    folder
                        .files()
                        .into_iter()
                        .filter(|f| paths.iter().any(|p| file_at_path(&f.rel, p)))
                        .map(|f| f.rel),
                );
            }
        }
        Ok(())
    }

    /// Test helper: reconcile the way a full-text search would.
    #[cfg(test)]
    pub(crate) fn flush_dirty(&self, libs: &[Library]) -> bool {
        self.reconcile_dirty_libraries(None, libs, DirtySyncMode::BeforeSearch)
            .notes_synced
    }

    /// Unified dirty-index reconciler shared by the background idle timer and full-text search.
    /// - Changes <= `INCREMENTAL_INDEX_MAX_CHANGES` (200): incremental sync (synchronous before search,
    ///   queued in background for the timer).
    /// - Changes > 200 or full rebuild needed: enqueues a background full rebuild into `IndexQueueState`
    ///   and records the library in `rebuilding_libs` so the UI shows a non-blocking banner and auto-refreshes.
    pub(crate) fn reconcile_dirty_libraries(
        &self,
        app: Option<&AppHandle>,
        libs: &[Library],
        mode: DirtySyncMode,
    ) -> ReconcileOutcome {
        let mut outcome = ReconcileOutcome::default();
        for l in libs {
            let dir = self.index_dir(&l.id);
            if !dir.join("smart-library-index.json").exists() {
                continue;
            }
            if dir.join("rebuild-required").exists() {
                if let Some(app) = app {
                    let _ = enqueue_index_build(app, self, &l.id, false);
                }
                outcome.rebuilding_libs.push(l.id.clone());
                continue;
            }
            if self.building.lock().unwrap().contains(&l.id)
                || self.index_queue.lock().unwrap().contains(&l.id)
            {
                // Keep dirty state intact while a build is in flight.
                outcome.rebuilding_libs.push(l.id.clone());
                continue;
            }

            if l.kind == "notes" {
                let has_meta = self.dirty_meta.lock().unwrap().contains_key(&l.id);
                let has_paths = self
                    .dirty
                    .lock()
                    .unwrap()
                    .get(&l.id)
                    .is_some_and(|s| !s.is_empty());
                let disk_props = load_props_dirty(&dir);
                if mode == DirtySyncMode::Background && !has_meta && !has_paths && disk_props.is_empty() {
                    continue;
                }
                if mode == DirtySyncMode::Background {
                    if let Some(app) = app {
                        if enqueue_index_build(app, self, &l.id, true).is_ok() {
                            outcome.rebuilding_libs.push(l.id.clone());
                        }
                    }
                    continue;
                }
                // BeforeSearch: sync note journal + any pending note prop targets.
                let pending_meta = self.dirty_meta.lock().unwrap().remove(&l.id);
                let pending_paths = self.dirty.lock().unwrap().remove(&l.id).unwrap_or_default();
                let mut notes_err = false;
                match self.sync_notes_index(l, &dir) {
                    Ok(synced) => outcome.notes_synced |= synced,
                    Err(e) => {
                        eprintln!("failed to update note index for {}: {e}", l.id);
                        notes_err = true;
                    }
                }
                let prop_targets = merge_prop_targets(
                    pending_meta.as_ref().map_or(&[][..], |m| &m.prop_targets),
                    disk_props,
                );
                if !prop_targets.is_empty() {
                    if !self.building.lock().unwrap().insert(l.id.clone()) {
                        if let Some(m) = pending_meta {
                            self.restore_dirty_meta(&l.id, m);
                        }
                        if !pending_paths.is_empty() {
                            self.mark_dirty(&l.id, pending_paths);
                        }
                        outcome.rebuilding_libs.push(l.id.clone());
                        continue;
                    }
                    let sync_res = (|| -> Result<PropSyncDecision, String> {
                        let overlay = index_overlay(self, l)?;
                        try_sync_prop_targets_incremental(self, l, &dir, &prop_targets, &overlay)
                    })();
                    self.building.lock().unwrap().remove(&l.id);
                    match sync_res {
                        Ok(PropSyncDecision::NeedsFullRebuild) => {
                            if let Some(app) = app {
                                let _ = enqueue_index_build(app, self, &l.id, false);
                                outcome.rebuilding_libs.push(l.id.clone());
                            } else if let Some(m) = pending_meta {
                                self.restore_dirty_meta(&l.id, m);
                            }
                        }
                        Ok(PropSyncDecision::Synced(_)) | Ok(PropSyncDecision::Empty) => {
                            clear_props_dirty(&dir);
                            self.indexes.write().unwrap().remove(&l.id);
                        }
                        Err(e) => {
                            eprintln!("failed to sync note props for {}: {e}", l.id);
                            if let Some(m) = pending_meta {
                                self.restore_dirty_meta(&l.id, m);
                            }
                        }
                    }
                } else if notes_err {
                    if let Some(m) = pending_meta {
                        self.restore_dirty_meta(&l.id, m);
                    }
                    if !pending_paths.is_empty() {
                        self.mark_dirty(&l.id, pending_paths);
                    }
                }
                continue;
            }

            if l.kind == "folder" {
                let Ok(f) = self.folder(l) else { continue };
                let has_meta = self.dirty_meta.lock().unwrap().contains_key(&l.id);
                let has_paths = self
                    .dirty
                    .lock()
                    .unwrap()
                    .get(&l.id)
                    .is_some_and(|s| !s.is_empty());
                let first_check = mode == DirtySyncMode::BeforeSearch
                    && self
                        .checked_folder_indexes
                        .lock()
                        .unwrap()
                        .insert(l.id.clone());
                if !has_meta && !has_paths && !first_check {
                    continue;
                }
                if mode == DirtySyncMode::Background {
                    if let Some(app) = app {
                        if enqueue_index_build(app, self, &l.id, true).is_ok() {
                            outcome.rebuilding_libs.push(l.id.clone());
                        }
                    }
                    continue;
                }
                // BeforeSearch: analyze delta size; <= 200 sync inline, > 200 enqueue full rebuild.
                let paths = self.dirty.lock().unwrap().remove(&l.id).unwrap_or_default();
                let pending_meta = self.dirty_meta.lock().unwrap().remove(&l.id);
                let mut needs_bg_rebuild = false;
                let result = (|| -> Result<(), String> {
                    let indexed = load_folder_snapshot(&dir);
                    if indexed.is_none() && paths.is_empty() && pending_meta.is_none() {
                        return Ok(()); // no baseline to compare; startup/manual check handles this
                    }
                    if indexed.is_none()
                        && (pending_meta.is_some() || paths.len() > INCREMENTAL_INDEX_MAX_CHANGES)
                        && app.is_some()
                    {
                        needs_bg_rebuild = true;
                        return Ok(());
                    }
                    let overlay = index_overlay(self, l)?;
                    let all = f.files();
                    let mut changed = paths.clone();
                    let (version, folder_snap) = if let Some(old) = indexed {
                        let version = f.fingerprint(&all);
                        let snap = folder_snapshot_map(&f, &all, &overlay);
                        let delta = FolderDelta::between(&old, &snap);
                        changed.extend(
                            delta
                                .added
                                .iter()
                                .chain(&delta.modified)
                                .chain(&delta.metadata)
                                .chain(&delta.removed)
                                .map(|rel| (*rel).to_owned()),
                        );
                        if old.files != snap.files || old.metas != snap.metas {
                            self.titles.write().unwrap().remove(&l.id);
                        }
                        if changed.is_empty() {
                            return Ok(());
                        }
                        (Some(version), Some(snap))
                    } else {
                        (None, None)
                    };
                    if changed.len() > INCREMENTAL_INDEX_MAX_CHANGES && app.is_some() {
                        needs_bg_rebuild = true;
                        return Ok(());
                    }
                    if !self.building.lock().unwrap().insert(l.id.clone()) {
                        return Err("build already running".into());
                    }
                    let files: Vec<_> = all
                        .into_iter()
                        .filter(|file| changed.remove(&file.rel))
                        .collect();
                    let removed: Vec<_> = changed.into_iter().collect();
                    let sync_res = sync_folder_documents(
                        &dir,
                        &f,
                        &files,
                        removed,
                        version.as_deref(),
                        &overlay,
                    );
                    if sync_res.is_ok() {
                        if let Some(snap) = folder_snap {
                            save_folder_snapshot(&dir, &snap);
                        }
                        self.indexes.write().unwrap().remove(&l.id);
                    }
                    self.building.lock().unwrap().remove(&l.id);
                    sync_res.map(|_| ())
                })();
                if needs_bg_rebuild {
                    if let Some(app) = app {
                        if enqueue_index_build(app, self, &l.id, false).is_ok() {
                            outcome.rebuilding_libs.push(l.id.clone());
                        }
                    }
                } else if result.is_err() {
                    if !paths.is_empty() {
                        self.mark_dirty(&l.id, paths);
                    }
                    if let Some(m) = pending_meta {
                        self.restore_dirty_meta(&l.id, m);
                    }
                    if first_check {
                        self.checked_folder_indexes.lock().unwrap().remove(&l.id);
                    }
                }
                continue;
            }

            // Non-folder libraries (cbeta / html / zim): check pending property targets.
            let disk_props = load_props_dirty(&dir);
            let has_mem_props = self
                .dirty_meta
                .lock()
                .unwrap()
                .get(&l.id)
                .is_some_and(|e| !e.prop_targets.is_empty());
            if !has_mem_props && disk_props.is_empty() {
                continue;
            }
            if mode == DirtySyncMode::Background {
                if let Some(app) = app {
                    if enqueue_index_build(app, self, &l.id, true).is_ok() {
                        outcome.rebuilding_libs.push(l.id.clone());
                    }
                }
                continue;
            }
            let pending_meta = self.dirty_meta.lock().unwrap().remove(&l.id);
            let targets = merge_prop_targets(
                pending_meta.as_ref().map_or(&[][..], |m| &m.prop_targets),
                disk_props,
            );
            if !self.building.lock().unwrap().insert(l.id.clone()) {
                if let Some(m) = pending_meta {
                    self.restore_dirty_meta(&l.id, m);
                }
                outcome.rebuilding_libs.push(l.id.clone());
                continue;
            }
            let sync_res = (|| -> Result<PropSyncDecision, String> {
                let overlay = index_overlay(self, l)?;
                try_sync_prop_targets_incremental(self, l, &dir, &targets, &overlay)
            })();
            self.building.lock().unwrap().remove(&l.id);
            match sync_res {
                Ok(PropSyncDecision::NeedsFullRebuild) => {
                    if let Some(app) = app {
                        if enqueue_index_build(app, self, &l.id, false).is_ok() {
                            outcome.rebuilding_libs.push(l.id.clone());
                        }
                    } else if let Some(m) = pending_meta {
                        self.restore_dirty_meta(&l.id, m);
                    }
                }
                Ok(PropSyncDecision::Synced(_)) | Ok(PropSyncDecision::Empty) => {
                    clear_props_dirty(&dir);
                    self.indexes.write().unwrap().remove(&l.id);
                }
                Err(e) => {
                    eprintln!("failed to sync property index for {}: {e}", l.id);
                    if let Some(m) = pending_meta {
                        self.restore_dirty_meta(&l.id, m);
                    }
                }
            }
        }
        outcome
    }
}

/// Called periodically by the background timer thread in `main.rs`.
pub fn poll_due_dirty_indexes(app: &AppHandle) {
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    let due = state.due_dirty_libraries(Instant::now());
    if due.is_empty() {
        return;
    }
    state.reconcile_dirty_libraries(Some(app), &due, DirtySyncMode::Background);
}

impl AppState {

    pub(crate) fn sync_notes_index(&self, lib: &Library, dir: &Path) -> Result<bool, String> {
        let store = self.notes(lib)?;
        let since = SearchIndex::data_version(dir)
            .and_then(|version| version.strip_prefix("notes:")?.parse().ok());
        let Some(batch) = store.index_changes(since)? else {
            return Ok(false);
        };
        let version = notes::index_version(batch.revision);
        let overlay = index_overlay(self, lib)?;
        if let Some(changed) = batch.changed {
            let mut removed = changed.clone();
            let rows: Vec<_> = batch
                .rows
                .into_iter()
                .filter(|row| {
                    removed.remove(&row.id) || row.ancestors.iter().any(|id| changed.contains(id))
                })
                .collect();
            let removed: Vec<_> = removed.into_iter().map(|id| id.to_string()).collect();
            let docs = notes::docs(&rows, &lib.title).into_iter().map(Ok);
            smart_library_core::search::sync_docs(dir, docs, &removed, Some(&version), &overlay)?;
        } else {
            let docs = notes::docs(&batch.rows, &lib.title).into_iter();
            smart_library_core::search::replace_docs(dir, docs, &version, &overlay)?;
        }
        self.indexes.write().unwrap().remove(&lib.id);
        if let Err(e) = store.prune_index_changes(batch.revision) {
            eprintln!("failed to prune note index journal for {}: {e}", lib.id);
        }
        Ok(true)
    }

    pub(crate) fn index(&self, id: &str) -> Option<Arc<SearchIndex>> {
        let lib = self.library(id).ok()?;
        if source_is_missing(&lib) { return None; }
        let dir = self.index_dir(id);
        if dir.join("rebuild-required").exists() {
            return None;
        }
        if lib.kind == "zim"
            && (zim_version(&lib.source).ok()? != SearchIndex::data_version(&dir)?)
        {
            return None;
        }
        if let Some(i) = self.indexes.read().unwrap().get(id) {
            return Some(i.clone());
        }
        let idx = Arc::new(SearchIndex::open(&dir).ok()?);
        self.indexes
            .write()
            .unwrap()
            .insert(id.to_string(), idx.clone());
        Some(idx)
    }
}
