// Index maintenance shared by search, source scans, and the desktop commands.
use std::collections::VecDeque;
use std::time::Instant;
use super::*;

pub const DIRTY_IDLE_SECS: u64 = 3 * 60;
pub const DIRTY_MAX_WAIT_SECS: u64 = 10 * 60;
pub const DIRTY_POLL_SECS: u64 = 60;
const PROPS_DIRTY_FILE: &str = "props-dirty.json";

pub(super) fn path_overlaps_any_bound_source(state: &AppState, candidate: &Path) -> bool {
    let key = smart_library_core::instance_lock::canonical_path_key(candidate);
    state
        .libraries
        .read()
        .unwrap()
        .iter()
        .filter(|l| !l.source.trim().is_empty())
        .any(|l| {
            let src_key = smart_library_core::instance_lock::canonical_path_key(Path::new(&l.source));
            src_key == key
                || src_key.starts_with(&format!("{}/", key))
                || key.starts_with(&format!("{}/", src_key))
        })
}

pub(super) fn check_index_dirs_not_overlapping_sources(state: &AppState, dir: &Path) -> Result<(), String> {
    let candidates = [
        dir.to_path_buf(),
        dir.with_file_name("index.old"),
        dir.with_file_name("index.building"),
    ];
    for cand in &candidates {
        if path_overlaps_any_bound_source(state, cand) {
            return Err(format!(
                "索引目录 {} 与已绑定的资料源路径重叠，为防止覆盖原文档已中止建索引",
                cand.display()
            ));
        }
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub(crate) struct DirtyEntry {
    pub first_dirty_at: Instant,
    pub last_dirty_at: Instant,
    /// Pending property targets `(book_id, path)` for non-folder / notes libraries.
    pub prop_targets: Vec<(Option<String>, String)>,
    /// Last folder fingerprint seen by focus checks, so consecutive external file additions
    /// invalidate the quick-search title cache without resetting `last_dirty_at`.
    pub last_seen_ver: Option<String>,
}

impl DirtyEntry {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            first_dirty_at: now,
            last_dirty_at: now,
            prop_targets: Vec::new(),
            last_seen_ver: None,
        }
    }

    pub(crate) fn is_due(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.last_dirty_at).as_secs() >= DIRTY_IDLE_SECS
            || now.saturating_duration_since(self.first_dirty_at).as_secs() >= DIRTY_MAX_WAIT_SECS
    }

    fn merge_from(&mut self, older: DirtyEntry) {
        if older.first_dirty_at < self.first_dirty_at {
            self.first_dirty_at = older.first_dirty_at;
        }
        if older.last_dirty_at > self.last_dirty_at {
            self.last_dirty_at = older.last_dirty_at;
        }
        for t in older.prop_targets {
            if !self.prop_targets.contains(&t) {
                self.prop_targets.push(t);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DirtySyncMode {
    /// Background timer: enqueue into the global IndexQueueState (incremental if <= 200, else full rebuild).
    Background,
    /// Before full-text search:
    /// - Small changes (<= 200): sync synchronously so search sees fresh results immediately.
    /// - Large changes (> 200) or already building: enqueue full rebuild in background and report in `rebuilding_libs`.
    BeforeSearch,
}

#[derive(Default, Debug)]
pub(crate) struct ReconcileOutcome {
    pub notes_synced: bool,
    pub rebuilding_libs: Vec<String>,
}

fn load_props_dirty(dir: &Path) -> Vec<(Option<String>, String)> {
    let Ok(bytes) = std::fs::read(dir.join(PROPS_DIRTY_FILE)) else {
        return Vec::new();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

fn save_props_dirty(dir: &Path, targets: &[(Option<String>, String)]) {
    if targets.is_empty() {
        clear_props_dirty(dir);
        return;
    }
    if let Ok(bytes) = serde_json::to_vec(targets) {
        let _ = std::fs::write(dir.join(PROPS_DIRTY_FILE), bytes);
    }
}

fn clear_props_dirty(dir: &Path) {
    let _ = std::fs::remove_file(dir.join(PROPS_DIRTY_FILE));
}

fn merge_prop_targets(
    primary: &[(Option<String>, String)],
    extra: Vec<(Option<String>, String)>,
) -> Vec<(Option<String>, String)> {
    let mut out = primary.to_vec();
    for t in extra {
        if !out.contains(&t) {
            out.push(t);
        }
    }
    out
}

enum PropSyncDecision {
    Empty,
    Synced(usize),
    NeedsFullRebuild,
}

fn try_sync_prop_targets_incremental(
    state: &AppState,
    l: &Library,
    dir: &Path,
    targets: &[(Option<String>, String)],
    overlay: &props::Overlay,
) -> Result<PropSyncDecision, String> {
    if targets.is_empty() {
        return Ok(PropSyncDecision::Empty);
    }
    use smart_library_core::search::update_docs;
    let has_root = targets.iter().any(|(_, p)| p.is_empty());
    match IndexSource::open(state, l)? {
        IndexSource::Cbeta(bc) => {
            if has_root {
                return Ok(PropSyncDecision::NeedsFullRebuild);
            }
            let mut books = HashSet::new();
            for (book_id, path) in targets {
                if path.starts_with("@nav/") {
                    books.extend(nav_targets(state, l, path)?);
                } else if let Some(b) = book_id {
                    books.extend(nav_document_targets(state, l, b)?);
                }
            }
            if books.is_empty() {
                return Ok(PropSyncDecision::Empty);
            }
            if books.len() > INCREMENTAL_INDEX_MAX_CHANGES {
                return Ok(PropSyncDecision::NeedsFullRebuild);
            }
            let n = update_docs(
                dir,
                smart_library_core::library::cbeta_docs(&bc, Some(&books)).1,
                overlay,
            )?;
            Ok(PropSyncDecision::Synced(n))
        }
        IndexSource::Html(bc, tree) => {
            if has_root {
                return Ok(PropSyncDecision::NeedsFullRebuild);
            }
            let mut paths = HashSet::new();
            for (_, path) in targets {
                if path.starts_with("@nav/") {
                    paths.extend(nav_targets(state, l, path)?);
                } else if !path.is_empty() {
                    paths.extend(nav_document_targets(state, l, path)?);
                }
            }
            if paths.is_empty() {
                return Ok(PropSyncDecision::Empty);
            }
            if paths.len() > INCREMENTAL_INDEX_MAX_CHANGES {
                return Ok(PropSyncDecision::NeedsFullRebuild);
            }
            let n = update_docs(dir, tree.docs(&bc, Some(&paths)).1, overlay)?;
            Ok(PropSyncDecision::Synced(n))
        }
        IndexSource::Notes(store) => {
            let rows = store.rows()?;
            let target_rows: Vec<_> = if has_root {
                rows
            } else {
                let mut ids = HashSet::new();
                for (_, path) in targets {
                    if let Ok(id) = note_id(path) {
                        if let Ok(desc) = store.descendants(id) {
                            ids.extend(desc);
                        }
                    }
                }
                rows.into_iter().filter(|r| ids.contains(&r.id)).collect()
            };
            if target_rows.is_empty() {
                return Ok(PropSyncDecision::Empty);
            }
            if target_rows.len() > INCREMENTAL_INDEX_MAX_CHANGES {
                return Ok(PropSyncDecision::NeedsFullRebuild);
            }
            let n = update_docs(
                dir,
                notes::docs(&target_rows, &l.title).into_iter().map(Ok),
                overlay,
            )?;
            Ok(PropSyncDecision::Synced(n))
        }
        IndexSource::Zim(z) => {
            let jobs: Vec<usize> = {
                let mut locked = z.lock().unwrap();
                if has_root {
                    let all = locked.article_jobs();
                    if all.len() > INCREMENTAL_INDEX_MAX_CHANGES {
                        return Ok(PropSyncDecision::NeedsFullRebuild);
                    }
                    all
                } else {
                    targets
                        .iter()
                        .filter_map(|(_, path)| locked.entry_index(path))
                        .collect()
                }
            };
            if jobs.is_empty() {
                return Ok(PropSyncDecision::Empty);
            }
            if jobs.len() > INCREMENTAL_INDEX_MAX_CHANGES {
                return Ok(PropSyncDecision::NeedsFullRebuild);
            }
            let mut locked = z.lock().unwrap();
            let n = update_docs(dir, jobs.iter().map(|&i| locked.index_doc(i)), overlay)?;
            Ok(PropSyncDecision::Synced(n))
        }
        IndexSource::Folder(_) => Ok(PropSyncDecision::Empty),
    }
}

impl AppState {
    fn touch_dirty_meta(&self, lib: &str) {
        let now = Instant::now();
        let mut meta = self.dirty_meta.lock().unwrap();
        meta.entry(lib.to_string())
            .and_modify(|e| e.last_dirty_at = now)
            .or_insert_with(|| DirtyEntry::new(now));
    }

    fn restore_dirty_meta(&self, lib: &str, older: DirtyEntry) {
        let mut meta = self.dirty_meta.lock().unwrap();
        meta.entry(lib.to_string())
            .and_modify(|cur| cur.merge_from(older.clone()))
            .or_insert(older);
    }

    /// Remember that documents of a library were changed (saved, made, renamed, deleted).
    pub(super) fn mark_dirty(&self, lib: &str, paths: impl IntoIterator<Item = String>) {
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
    pub(super) fn note_focus_folder_change(&self, lib: &str, cur_ver: &str) -> bool {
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
    pub(super) fn mark_props_dirty(&self, lib: &Library, book_id: Option<String>, path: String) {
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

    pub(super) fn queue_folder_property_changes(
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
    pub(super) fn flush_dirty(&self, libs: &[Library]) -> bool {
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

    pub(super) fn sync_notes_index(&self, lib: &Library, dir: &Path) -> Result<bool, String> {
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

    pub(super) fn index(&self, id: &str) -> Option<Arc<SearchIndex>> {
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

const INDEX_REPORT: &str = "coverage.json";

fn read_index_report(dir: &Path) -> Result<Option<Vec<folder::FolderIndexIssue>>, String> {
    match std::fs::read(dir.join(INDEX_REPORT)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|e| e.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

fn save_index_report(dir: &Path, issues: &[folder::FolderIndexIssue]) {
    let path = dir.join(INDEX_REPORT);
    let bytes = serde_json::to_vec(issues).expect("index report contains only strings and booleans");
    if let Err(e) = std::fs::write(path, bytes) {
        eprintln!("failed to save index coverage: {e}");
    }
}

pub(super) fn index_issue_count(dir: &Path) -> usize {
    read_index_report(dir).ok().flatten().map_or(0, |r| r.len())
}

#[tauri::command]
pub async fn index_report(lib: String, state: State<'_, AppState>) -> Result<Option<Vec<folder::FolderIndexIssue>>, String> {
    state.library(&lib)?;
    read_index_report(&state.index_dir(&lib))
}

fn sync_folder_documents(
    dir: &Path,
    source: &FolderLibrary,
    files: &[folder::FolderFile],
    mut removed: Vec<String>,
    version: Option<&str>,
    overlay: &props::Overlay,
) -> Result<usize, String> {
    let mut issues = Vec::new();
    let docs: Vec<_> = source.docs_with_properties(files, Some(overlay), |issue| issues.push(issue)).filter_map(Result::ok).collect();
    let report = read_index_report(dir).ok().flatten().map(|mut report| {
        let affected: HashSet<_> = removed.iter().map(String::as_str).chain(files.iter().map(|f| f.rel.as_str())).collect();
        report.retain(|issue| !affected.contains(issue.path.as_str()));
        report
    });
    removed.extend(issues.iter().filter(|issue| !issue.metadata_only).map(|issue| issue.path.clone()));
    let written = smart_library_core::search::sync_docs(dir, docs.into_iter().map(Ok), &removed, version, &props::Overlay::default())?;
    if let Some(mut report) = report {
        report.extend(issues);
        save_index_report(dir, &report);
    }
    Ok(written)
}

pub(super) fn index_overlay(state: &AppState, l: &Library) -> Result<props::Overlay, String> {
    let mut overlay = state.props.overlay(&l.id)?;
    if !overlay.is_empty() && l.kind != "notes" {
        overlay.expand_node_ids(|nid| {
            state
                .resolve_from_node_id(&l.id, nid)
                .map(|t| (t.book_id.unwrap_or_default(), t.path))
        });
    }
    // Only a property set on a navigation folder (`@nav…` / `nav_…`) needs the ancestors;
    // without one, walking the whole tree would be pure waste.
    if overlay.is_empty() || !matches!(l.kind.as_str(), "cbeta" | "html") || !overlay.has_nav_properties() {
        return Ok(overlay);
    }
    // The ancestors of every document in a navigation tree. Walking the tree
    // (and resolving every leaf) is expensive; do it once per library and
    // source version, not on every property lookup.
    let bc = state.bookcase_of(l)?;
    let stamp = format!("{}:{}:{}", l.kind, l.tree, bc.data_version());
    if let Some((cached_stamp, map)) = state.nav_ancestors.lock().unwrap().get(&l.id).cloned() {
        if cached_stamp == stamp {
            overlay.set_nav_ancestors((*map).clone());
            return Ok(overlay);
        }
    }
    let nodes = navigation_nodes(state, l)?;
    let map = Arc::new(navigation_ancestors(&nodes));
    state
        .nav_ancestors
        .lock()
        .unwrap()
        .insert(l.id.clone(), (stamp, map.clone()));
    overlay.set_nav_ancestors((*map).clone());
    Ok(overlay)
}

// ------------------------------------------------------------ index

#[derive(Serialize, Clone)]
struct IndexDoneDto {
    lib: String,
    ok: bool,
    message: String,
    issues: usize,
}

const FOLDER_SNAPSHOT_FILE: &str = "folder-snapshot.json";

/// The format and meaning of `folder-snapshot.json`. Raised by the program when
/// a release needs a different snapshot (a new field, a different way of
/// measuring): an older snapshot then counts as missing, the library's index is
/// rebuilt, and the rebuild writes the current one — the same idea as
/// `search::INDEX_VERSION`. Node IDs are completed during that rebuild.
pub(super) const SNAPSHOT_VERSION: u32 = 1;

#[derive(Serialize, Deserialize, Default)]
pub(super) struct FolderSnapshot {
    #[serde(default)]
    version: u32,
    files: HashMap<String, (u64, u64)>,
    /// Directory relative path ("" for library root) -> (size, mtime) of its `.meta.json`.
    /// Every directory is recorded, also one with no indexed file under it.
    pub(super) metas: HashMap<String, (u64, u64)>,
    #[serde(default)]
    properties: Option<std::collections::BTreeMap<String, Dims>>,
    #[serde(default)]
    layered_properties: bool,
}

pub(super) fn folder_snapshot_map(
    f: &folder::FolderLibrary,
    files: &[folder::FolderFile],
    overlay: &props::Overlay,
) -> FolderSnapshot {
    let mut file_map = HashMap::with_capacity(files.len());
    for file in files {
        let mtime = f
            .abs(&file.rel)
            .ok()
            .and_then(|p| std::fs::metadata(p).ok())
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        file_map.insert(file.rel.clone(), (file.size, mtime));
    }
    let mut meta_map = HashMap::new();
    for dir in f.all_dirs() {
        let meta_path = if dir.is_empty() {
            f.root.join(folder::DIR_META_FILE)
        } else {
            f.root.join(&dir).join(folder::DIR_META_FILE)
        };
        if let Ok(m) = std::fs::metadata(&meta_path) {
            let mtime = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0);
            meta_map.insert(dir, (m.len(), mtime));
        }
    }
    FolderSnapshot {
        version: SNAPSHOT_VERSION,
        files: file_map,
        metas: meta_map,
        properties: Some(overlay.folder_properties()),
        layered_properties: true,
    }
}

fn changed_property_paths<'a>(
    old: Option<&'a std::collections::BTreeMap<String, Dims>>,
    cur: &'a std::collections::BTreeMap<String, Dims>,
) -> Vec<&'a str> {
    let Some(old) = old else {
        // Older snapshots did not record properties; only re-index paths that
        // actually have properties now (an empty map needs no re-index).
        return cur.keys().map(String::as_str).collect();
    };
    cur.iter()
        .filter(|(path, dims)| old.get(*path) != Some(*dims))
        .map(|(path, _)| path.as_str())
        .chain(
            old.keys()
                .filter(|path| !cur.contains_key(*path))
                .map(String::as_str),
        )
        .collect()
}

pub(super) fn file_at_path(file: &str, path: &str) -> bool {
    file == path || file_in_dir(file, path)
}

fn changed_meta_dirs(old: &FolderSnapshot, cur: &FolderSnapshot) -> Vec<String> {
    let mut dirs = Vec::new();
    for (dir, stamp) in &cur.metas {
        if old.metas.get(dir) != Some(stamp) {
            dirs.push(dir.clone());
        }
    }
    for dir in old.metas.keys() {
        if !cur.metas.contains_key(dir) {
            dirs.push(dir.clone());
        }
    }
    dirs
}

fn parent_dir(file_rel: &str) -> &str {
    file_rel.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("")
}

fn file_in_dir(file_rel: &str, dir: &str) -> bool {
    if dir.is_empty() {
        return true;
    }
    file_rel.starts_with(dir) && file_rel.as_bytes().get(dir.len()) == Some(&b'/')
}

#[derive(Default)]
struct FolderDelta<'a> {
    added: HashSet<&'a str>,
    modified: HashSet<&'a str>,
    metadata: HashSet<&'a str>,
    removed: HashSet<&'a str>,
}

impl<'a> FolderDelta<'a> {
    fn is_empty(&self) -> bool {
        self.added.is_empty()
            && self.modified.is_empty()
            && self.metadata.is_empty()
            && self.removed.is_empty()
    }

    fn between(old: &'a FolderSnapshot, current: &'a FolderSnapshot) -> Self {
        let mut delta = Self::default();
        let meta_dirs = changed_meta_dirs(old, current);
        let prop_paths = current
            .properties
            .as_ref()
            .map(|props| changed_property_paths(old.properties.as_ref(), props))
            .unwrap_or_default();
        // Older indexes applied all local properties after reading source metadata.
        // Refresh only metadata-bearing folders affected by the old precedence.
        let layered_paths: Vec<_> = if !old.layered_properties {
            current.properties.iter().flat_map(|props| props.keys().map(String::as_str)).collect()
        } else {
            Vec::new()
        };
        for (rel, stamp) in &current.files {
            match old.files.get(rel) {
                None => {
                    delta.added.insert(rel);
                }
                Some(indexed) if indexed != stamp => {
                    delta.modified.insert(rel);
                }
                _ if meta_dirs.iter().any(|dir| file_in_dir(rel, dir))
                    || prop_paths.iter().any(|path| file_at_path(rel, path))
                    || (layered_paths.iter().any(|path| file_at_path(rel, path))
                        && current.metas.keys().any(|dir| file_in_dir(rel, dir))) =>
                {
                    delta.metadata.insert(rel);
                }
                _ => {}
            }
        }
        delta.removed = old
            .files
            .keys()
            .filter(|path| !current.files.contains_key(*path))
            .map(String::as_str)
            .collect();
        delta
    }
}

pub(super) fn save_folder_snapshot(index_dir: &Path, snap: &FolderSnapshot) {
    if let Ok(bytes) = serde_json::to_vec(snap) {
        let _ = std::fs::write(index_dir.join(FOLDER_SNAPSHOT_FILE), bytes);
    }
}

/// Capture the current `(len, mtime)` stamp of `<meta_dir>/.meta.json` before an
/// in-app metadata write so `sync_folder_meta_only` only advances the snapshot when
/// no prior unindexed external edit existed on that `.meta.json`.
pub(super) fn capture_meta_stamps(
    state: &AppState,
    lib: &Library,
    meta_dirs: &[&str],
) -> HashMap<String, Option<(u64, u64)>> {
    if lib.kind != "folder" {
        return HashMap::new();
    }
    let Ok(f) = state.folder(lib) else { return HashMap::new() };
    meta_dirs
        .iter()
        .map(|&d| (d.to_string(), meta_file_stamp(&f.root, d)))
        .collect()
}

/// After an in-app metadata-only write that does not change any indexed document
/// content (e.g. renaming a writable folder library's root `.meta.json` title or
/// removing an empty folder's `.meta.json` entry), advance the saved snapshot's
/// `metas` stamps (only for directories whose `.meta.json` matched the snapshot
/// BEFORE our write) and—when no other external drift exists—advance `data_version`
/// so the next focus check does not falsely report external updates.
pub(super) fn sync_folder_meta_only(
    state: &AppState,
    lib: &Library,
    pre_stamps: &HashMap<String, Option<(u64, u64)>>,
) {
    if lib.kind != "folder" || state.building.lock().unwrap().contains(&lib.id) {
        return;
    }
    if state.index(&lib.id).is_none() {
        return;
    }
    let dir = state.index_dir(&lib.id);
    let Some(mut snap) = load_folder_snapshot(&dir) else { return };
    let Ok(f) = state.folder(lib) else { return };
    let Ok(overlay) = index_overlay(state, lib) else { return };
    let all_files = f.files();
    // the index already has this version: nothing to advance (a node ID write
    // that reached the index before this call must not cause another pass)
    if SearchIndex::data_version(&dir).as_deref() == Some(f.fingerprint(&all_files).as_str()) {
        return;
    }
    let cur_snap = folder_snapshot_map(&f, &all_files, &overlay);
    let mut advanced_any = false;
    for (meta_dir, &prev_disk) in pre_stamps {
        let prev_snap = snap.metas.get(meta_dir).copied();
        if prev_disk == prev_snap {
            if let Some(&stamp) = cur_snap.metas.get(meta_dir) {
                snap.metas.insert(meta_dir.clone(), stamp);
            } else {
                snap.metas.remove(meta_dir);
            }
            advanced_any = true;
        }
    }
    if !advanced_any {
        return;
    }
    if FolderDelta::between(&snap, &cur_snap).is_empty()
        && changed_meta_dirs(&snap, &cur_snap).is_empty()
    {
        let ver = f.fingerprint(&all_files);
        state.indexes.write().unwrap().remove(&lib.id);
        let empty = std::iter::empty::<Result<smart_library_core::library::IndexDoc, String>>();
        if smart_library_core::search::sync_docs(&dir, empty, &[], Some(&ver), &props::Overlay::default()).is_ok() {
            save_folder_snapshot(&dir, &snap);
        }
    } else {
        save_folder_snapshot(&dir, &snap);
    }
}

/// The library has a snapshot this program can use (same `SNAPSHOT_VERSION`).
pub(super) fn snapshot_is_current(state: &AppState, lib: &Library) -> bool {
    load_folder_snapshot(&state.index_dir(&lib.id)).is_some()
}

fn load_folder_snapshot(index_dir: &Path) -> Option<FolderSnapshot> {
    let bytes = std::fs::read(index_dir.join(FOLDER_SNAPSHOT_FILE)).ok()?;
    let snap: FolderSnapshot = serde_json::from_slice(&bytes).ok()?;
    // a snapshot of another format is no reference point: rebuild instead
    (snap.version == SNAPSHOT_VERSION).then_some(snap)
}

/// The snapshot file is there but this program cannot use it (another format,
/// or damaged): the index is rebuilt, and the rebuild completes node IDs too.
fn snapshot_is_outdated(index_dir: &Path) -> bool {
    let Ok(bytes) = std::fs::read(index_dir.join(FOLDER_SNAPSHOT_FILE)) else { return false };
    match serde_json::from_slice::<FolderSnapshot>(&bytes) {
        Ok(snap) => snap.version != SNAPSHOT_VERSION,
        Err(_) => true,
    }
}

#[derive(Serialize)]
pub struct FolderChangeDto {
    lib: String,
    title: String,
    added: usize,
    modified: usize,
    removed: usize,
    has_snapshot: bool,
    /// the snapshot is of another format (`SNAPSHOT_VERSION`): rebuild
    outdated: bool,
}

/// Check all indexed local folder libraries for external file changes (add/modify/delete or `.meta.json`),
/// and non-folder libraries with persisted `props-dirty.json` from a previous session.
///
/// When `mark_dirty_only` is `true` (window focus):
/// - Performs immediate node ID alignment (`assign_folder_node_ids_in` / `sync_readonly_virtual_tree`)
/// - Refreshes title cache (quick search) when changes are detected
/// - Marks the library dirty for deferred indexing without flushing or triggering an immediate rebuild.
///
/// When `mark_dirty_only` is `false` or omitted (startup):
/// - Returns all libraries that need immediate startup indexing (folder changes, outdated snapshots,
///   or persisted `props-dirty.json`).
#[tauri::command]
pub async fn check_folder_changes(
    mark_dirty_only: Option<bool>,
    app: AppHandle,
) -> Result<Vec<FolderChangeDto>, String> {
    let dirty_only = mark_dirty_only.unwrap_or(false);
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let all_libs: Vec<Library> = state.libraries.read().unwrap().clone();
        let mut changed = Vec::new();
        for l in all_libs {
            if l.kind != "folder" {
                if !dirty_only {
                    let dir = state.index_dir(&l.id);
                    if dir.join("smart-library-index.json").exists()
                        && !load_props_dirty(&dir).is_empty()
                        && !state.building.lock().unwrap().contains(&l.id)
                        && !state.index_queue.lock().unwrap().contains(&l.id)
                    {
                        changed.push(FolderChangeDto {
                            lib: l.id,
                            title: l.title,
                            added: 0,
                            modified: 1,
                            removed: 0,
                            has_snapshot: true,
                            outdated: false,
                        });
                    }
                }
                continue;
            }
            state.retry_pending_migration_if_needed(&l);
            if state.building.lock().unwrap().contains(&l.id)
                || state.index_queue.lock().unwrap().contains(&l.id)
            {
                continue;
            }
            if state.index(&l.id).is_none() {
                if !l.writable {
                    let _ = state.sync_readonly_virtual_tree(&l);
                }
                continue;
            }
            let dir = state.index_dir(&l.id);
            let Ok(f) = state.folder(&l) else { continue };
            let files = f.files();
            // Two things need an ID pass before anything is indexed or counted:
            // files that are not in the snapshot (added outside the program, or
            // in it since the last index), and a `.meta.json` that is no longer
            // the one the snapshot recorded (an external edit such as a git
            // merge may have dropped IDs from some or all entries). Modified
            // and deleted files keep their ID. Only the folders those two point
            // at are read, not the whole library; a whole-library pass runs
            // once at startup.
            let mut old_snapshot = load_folder_snapshot(&dir);
            if l.writable {
                let mut targets: Vec<String> = Vec::new();
                if let Some(snap) = &old_snapshot {
                    for file in files.iter().filter(|file| !snap.files.contains_key(&file.rel)) {
                        targets.push(parent_dir(&file.rel).to_string());
                    }
                    for (meta_dir, &stamp) in &snap.metas {
                        if meta_file_stamp(&f.root, meta_dir) != Some(stamp) {
                            targets.push(meta_dir.clone());
                        }
                    }
                }
                if !targets.is_empty() && super::assign_folder_node_ids_in(state.inner(), &l, &targets) {
                    // The write touched `.meta.json`; the metadata-only sync
                    // recorded the new stamps in the snapshot, so read it again
                    // and those folders are not counted as metadata changes.
                    old_snapshot = load_folder_snapshot(&dir);
                    state.refresh_folder_node_index(&l);
                }
            } else {
                // Read-only folder / Git clone: sync persistent VirtualTree
                // (adopts any `.meta.json` IDs and rekeys personal DBs if needed).
                let _ = state.sync_readonly_virtual_tree(&l);
            }
            let cur_ver = f.fingerprint(&files);
            let indexed_ver = SearchIndex::data_version(&dir);
            let overlay = index_overlay(state.inner(), &l)?;
            let properties = overlay.folder_properties();
            let props_changed = old_snapshot
                .as_ref()
                .is_some_and(|snap| !changed_property_paths(snap.properties.as_ref(), &properties).is_empty());
            let outdated = snapshot_is_outdated(&dir);
            if outdated || indexed_ver.as_deref() != Some(cur_ver.as_str()) || props_changed {
                let (added, modified, removed, has_snapshot) = match old_snapshot {
                    Some(old) => {
                        let cur = folder_snapshot_map(&f, &files, &overlay);
                        let delta = FolderDelta::between(&old, &cur);
                        if l.writable && (!delta.added.is_empty() || !delta.removed.is_empty() || !delta.metadata.is_empty()) {
                            state.refresh_folder_node_index(&l);
                        }
                        (
                            delta.added.len(),
                            delta.modified.len() + delta.metadata.len(),
                            delta.removed.len(),
                            true,
                        )
                    }
                    None => (0, 0, 0, false),
                };
                if dirty_only {
                    if state.note_focus_folder_change(&l.id, &cur_ver) {
                        state.titles.write().unwrap().remove(&l.id);
                    }
                } else {
                    state.titles.write().unwrap().remove(&l.id);
                }
                changed.push(FolderChangeDto {
                    lib: l.id,
                    title: l.title,
                    added,
                    modified,
                    removed,
                    has_snapshot,
                    outdated,
                });
            }
        }
        Ok(changed)
    })
    .await
    .map_err(|e| e.to_string())?
}

const INCREMENTAL_INDEX_MAX_CHANGES: usize = 200;

enum IndexSource {
    Cbeta(Arc<Bookcase>),
    Html(Arc<Bookcase>, Arc<HtmlTree>),
    Folder(Arc<FolderLibrary>),
    Notes(Arc<NotesStore>),
    Zim(Arc<Mutex<smart_library_core::zim::Zim>>),
}

impl IndexSource {
    fn open(state: &AppState, lib: &Library) -> Result<Self, String> {
        match lib.kind.as_str() {
            "cbeta" => Ok(Self::Cbeta(state.bookcase_of(lib)?)),
            "html" => Ok(Self::Html(state.bookcase_of(lib)?, state.html_tree(lib)?)),
            "folder" => {
                let folder = state.folder(lib)?;
                if !folder.root.is_dir() {
                    return Err(format!("文件夹不存在：{}", folder.root.display()));
                }
                Ok(Self::Folder(folder))
            }
            "notes" => Ok(Self::Notes(state.notes(lib)?)),
            "zim" => Ok(Self::Zim(state.zim(lib)?)),
            _ => Err("没有可索引的数据源".into()),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct IndexJob {
    pub lib: String,
    pub incremental: bool,
}

/// Global single-concurrency full-text index scheduler owned by `AppState`.
/// Every index build request (startup auto-rebuild, focus folder check, multi-bind,
/// relink, remote pull, or manual trigger) goes through this service so big corpora
/// never fight for CPU simultaneously.
#[derive(Default)]
pub(crate) struct IndexQueueState {
    pub worker_active: bool,
    pub running: Option<String>,
    pub queued: VecDeque<IndexJob>,
}

impl IndexQueueState {
    pub fn contains(&self, lib: &str) -> bool {
        self.running.as_deref() == Some(lib) || self.queued.iter().any(|j| j.lib == lib)
    }

    pub fn queued_ids(&self) -> Vec<String> {
        self.queued.iter().map(|j| j.lib.clone()).collect()
    }

    pub fn remove(&mut self, lib: &str) -> bool {
        let before = self.queued.len();
        self.queued.retain(|j| j.lib != lib);
        self.queued.len() != before
    }
}

fn emit_index_queue(app: &AppHandle, state: &AppState) {
    let ids = state.index_queue.lock().unwrap().queued_ids();
    let _ = app.emit("index-queue", ids);
}

/// Enqueue a library into the global full-text index service (shared by Tauri commands,
/// background dirty timer, and search-triggered rebuilds).
pub(crate) fn enqueue_index_build(
    app: &AppHandle,
    state: &AppState,
    lib: &str,
    incremental: bool,
) -> Result<(), String> {
    // Validate library exists before enqueueing.
    let canonical = state.library(lib)?.id;
    let spawn_worker = {
        let mut q = state.index_queue.lock().unwrap();
        if q.running.as_deref() == Some(canonical.as_str())
            || state.building.lock().unwrap().contains(&canonical)
        {
            return Ok(());
        }
        if let Some(existing) = q.queued.iter_mut().find(|j| j.lib == canonical) {
            if !incremental {
                existing.incremental = false;
            }
            false
        } else {
            q.queued.push_back(IndexJob {
                lib: canonical,
                incremental,
            });
            if !q.worker_active {
                q.worker_active = true;
                true
            } else {
                false
            }
        }
    };
    emit_index_queue(app, state);
    if spawn_worker {
        let app_cloned = app.clone();
        std::thread::spawn(move || run_index_queue_worker(app_cloned));
    }
    Ok(())
}

/// Enqueue a library into the global full-text index service.
/// Emits `index-queue` (waiting lib IDs), `index-progress` {lib, done, total},
/// and finally `index-done` {lib, ok, message}.
/// When `incremental` is true for a library that already has an index,
/// updates only the changed documents if the change count is within
/// `INCREMENTAL_INDEX_MAX_CHANGES`, otherwise falls back to a full rebuild.
#[tauri::command]
pub async fn build_index(
    lib: String,
    incremental: Option<bool>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    enqueue_index_build(&app, &state, &lib, incremental.unwrap_or(false))
}

fn run_index_queue_worker(app: AppHandle) {
    loop {
        let next = {
            let state = app.state::<AppState>();
            let mut q = state.index_queue.lock().unwrap();
            match q.queued.pop_front() {
                Some(job) => {
                    q.running = Some(job.lib.clone());
                    Some(job)
                }
                None => {
                    q.running = None;
                    q.worker_active = false;
                    None
                }
            }
        };
        let state = app.state::<AppState>();
        emit_index_queue(&app, &state);
        let Some(job) = next else {
            break;
        };
        execute_index_build(&app, &job.lib, job.incremental);
        {
            let mut q = state.index_queue.lock().unwrap();
            q.running = None;
        }
    }
}

fn execute_index_build(app: &AppHandle, lib_id: &str, incremental: bool) {
    let state = app.state::<AppState>();
    let lib = lib_id.to_string();
    if !state.building.lock().unwrap().insert(lib.clone()) {
        return;
    }
    let setup = (|| -> Result<_, String> {
        let l = state.library(&lib)?;
        let source = IndexSource::open(&state, &l)?;
        let zim_stamp = if matches!(&source, IndexSource::Zim(_)) { zim_version(&l.source)? } else { String::new() };
        let overlay = index_overlay(&state, &l)?;
        Ok((l, source, zim_stamp, overlay))
    })();
    let (lib_meta, source, zim_stamp, overlay) = match setup {
        Ok(setup) => setup,
        Err(e) => {
            state.building.lock().unwrap().remove(&lib);
            flush_pending_prop_index_sync(&state, &lib);
            let _ = app.emit(
                "index-done",
                IndexDoneDto {
                    lib,
                    ok: false,
                    message: e,
                    issues: 0,
                },
            );
            return;
        }
    };
    let lib_title = lib_meta.title.clone();
    let lib_writable = lib_meta.writable;
    state.titles.write().unwrap().remove(&lib);
    let dir = state.index_dir(&lib);
    let try_incremental = incremental && !dir.join("rebuild-required").exists();
    let pending = state.dirty.lock().unwrap().remove(&lib).unwrap_or_default();
    let pending_meta = state.dirty_meta.lock().unwrap().remove(&lib);
    let pending_prop_targets = merge_prop_targets(
        pending_meta.as_ref().map_or(&[][..], |m| &m.prop_targets),
        load_props_dirty(&dir),
    );
    // drop the open index before deleting or updating its files
    state.indexes.write().unwrap().remove(&lib);
    let _ = app.emit(
        "index-progress",
        ProgressDto {
            lib: lib.clone(),
            done: 0,
            total: 1,
            stage: None,
        },
    );
    let result = (|| -> Result<String, String> {
            // The same normalisation the focus check does, for a build started
            // directly (a manual rebuild): every node has its ID before this
            // build takes the fingerprint it stores, so an ID write can never
            // look like an external change right after the build.
            if lib_writable {
                if let IndexSource::Folder(f) = &source {
                    let _ = f.assign_node_ids(false);
                }
            }
            let app2 = app.clone();
            let lib2 = lib.clone();
            let progress = move |done, total| {
                let _ = app2.emit(
                    "index-progress",
                    ProgressDto {
                        lib: lib2.clone(),
                        done,
                        total,
                        stage: None,
                    },
                );
            };
            let app_stage = app.clone();
            let lib_stage = lib.clone();
            let mut emit_stage = move |name: &str| {
                let _ = app_stage.emit(
                    "index-progress",
                    ProgressDto {
                        lib: lib_stage.clone(),
                        done: 0,
                        total: 0,
                        stage: Some(name.to_string()),
                    },
                );
            };
            if try_incremental && dir.join("smart-library-index.json").exists() {
                if let IndexSource::Folder(f) = &source {
                    if let Some(old_snap) = load_folder_snapshot(&dir) {
                        let files = f.files();
                        let cur_snap = folder_snapshot_map(f, &files, &overlay);
                        let cur_ver = f.fingerprint(&files);
                        let mut delta = FolderDelta::between(&old_snap, &cur_snap);
                        let changed_files: Vec<_> = files
                            .iter()
                            .filter(|file| {
                                let path = file.rel.as_str();
                                if delta.added.contains(path)
                                    || delta.modified.contains(path)
                                    || delta.metadata.contains(path)
                                {
                                    true
                                } else if pending.contains(path) {
                                    delta.modified.insert(path);
                                    true
                                } else {
                                    false
                                }
                            })
                            .cloned()
                            .collect();
                        let added_count = delta.added.len();
                        let modified_count = delta.modified.len();
                        let meta_affected_count = delta.metadata.len();
                        let removed: Vec<_> =
                            delta.removed.into_iter().map(str::to_owned).collect();
                        let total_changes = changed_files.len() + removed.len();
                        if total_changes == 0 {
                            if SearchIndex::data_version(&dir).as_deref()
                                == Some(cur_ver.as_str())
                            {
                                save_folder_snapshot(&dir, &cur_snap);
                                return Ok("索引已是最新".into());
                            }
                            // Fingerprint changed with no affected files; fall through to full rebuild.
                        } else if total_changes <= INCREMENTAL_INDEX_MAX_CHANGES {
                            emit_stage("增量更新…");
                            let start = std::time::Instant::now();
                            let removed_count = removed.len();
                            if sync_folder_documents(
                                &dir,
                                f,
                                &changed_files,
                                removed,
                                Some(&cur_ver),
                                &overlay,
                            )
                            .is_ok()
                            {
                                emit_stage("保存快照…");
                                save_folder_snapshot(&dir, &cur_snap);
                                progress(total_changes, total_changes);
                                let mut parts = Vec::new();
                                if added_count > 0 {
                                    parts.push(format!("新增 {} 篇", added_count));
                                }
                                if modified_count > 0 {
                                    parts.push(format!("修改 {} 篇", modified_count));
                                }
                                if meta_affected_count > 0 {
                                    parts.push(format!("元数据更新 {} 篇", meta_affected_count));
                                }
                                if removed_count > 0 {
                                    parts.push(format!("删除 {} 篇", removed_count));
                                }
                                return Ok(format!(
                                    "已增量更新索引（{}），用时 {:.1} 秒",
                                    parts.join("、"),
                                    start.elapsed().as_secs_f64()
                                ));
                            }
                            // Incremental sync failed (e.g. old index version); fall through to full rebuild.
                        }
                    }
                } else {
                    // Non-folder & notes libraries: incremental journal/property sync if <= 200.
                    let mut notes_synced = false;
                    if matches!(&source, IndexSource::Notes(_)) {
                        emit_stage("增量更新…");
                        if let Ok(synced) = state.sync_notes_index(&lib_meta, &dir) {
                            notes_synced = synced;
                        }
                    }
                    if !pending_prop_targets.is_empty() {
                        emit_stage("增量更新属性…");
                        let start = std::time::Instant::now();
                        match try_sync_prop_targets_incremental(
                            &state,
                            &lib_meta,
                            &dir,
                            &pending_prop_targets,
                            &overlay,
                        ) {
                            Ok(PropSyncDecision::Synced(n)) => {
                                clear_props_dirty(&dir);
                                progress(n.max(1), n.max(1));
                                return Ok(format!(
                                    "已增量更新索引（属性更新 {} 篇），用时 {:.1} 秒",
                                    n,
                                    start.elapsed().as_secs_f64()
                                ));
                            }
                            Ok(PropSyncDecision::Empty) => {
                                clear_props_dirty(&dir);
                                return Ok("索引已是最新".into());
                            }
                            Ok(PropSyncDecision::NeedsFullRebuild) | Err(_) => {
                                // Fall through to full rebuild.
                            }
                        }
                    } else if notes_synced {
                        let _ = app.emit("note-index-synced", ());
                        return Ok("已增量更新笔记索引".into());
                    } else if matches!(&source, IndexSource::Notes(_)) {
                        return Ok("索引已是最新".into());
                    }
                }
            }
            // Never stage, swap, or delete an index directory that overlaps any bound library source.
            check_index_dirs_not_overlapping_sources(app.state::<AppState>().inner(), &dir)?;
            // Build the full index into a sibling staging directory first so a
            // failure or abrupt exit leaves the previous working index intact.
            let build_dir = dir.with_file_name("index.building");
            if build_dir.exists() {
                std::fs::remove_dir_all(&build_dir)
                    .map_err(|e| format!("无法清理旧的临时索引目录：{}", e))?;
            }
            let mut issues = Vec::new();
            let build_res = (|| -> Result<smart_library_core::search::BuildStats, String> {
                let stats = match &source {
                    IndexSource::Zim(_) => {
                        // Open a dedicated lazy ZIM handle so full-text indexing never holds
                        // the shared `state.zims` mutex and blocks reading/navigation.
                        let mut z = smart_library_core::zim::Zim::open_lazy(Path::new(&lib_meta.source))?;
                        let jobs = z.article_jobs();
                        let total = jobs.len();
                        let docs = jobs.into_iter().map(|i| z.index_doc(i));
                        smart_library_core::search::build_index_with_stage(
                            &build_dir,
                            serde_json::json!({"kind": "zim", "data_version": zim_stamp}),
                            total,
                            docs,
                            &overlay,
                            progress,
                            &mut emit_stage,
                        )?
                    }
                    IndexSource::Notes(n) => {
                        let batch = n
                            .index_changes(None)?
                            .expect("an index build reads every note");
                        let docs = notes::docs(&batch.rows, &lib_title);
                        let meta = serde_json::json!({ "kind": "notes", "data_version": notes::index_version(batch.revision) });
                        let stats = smart_library_core::search::build_index_with_stage(
                            &build_dir,
                            meta,
                            docs.len(),
                            docs.into_iter().map(Ok),
                            &overlay,
                            progress,
                            &mut emit_stage,
                        )?;
                        let _ = n.prune_index_changes(batch.revision);
                        stats
                    }
                    IndexSource::Folder(f) => {
                        let files = f.files();
                        let meta = serde_json::json!({
                            "kind": "folder",
                            "data_version": f.fingerprint(&files),
                        });
                        let stats = smart_library_core::search::build_index_with_stage(
                            &build_dir,
                            meta,
                            files.len(),
                            f.docs_with_properties(&files, Some(&overlay), |issue| issues.push(issue)),
                            &props::Overlay::default(),
                            progress,
                            &mut emit_stage,
                        )?;
                        emit_stage("保存快照…");
                        save_folder_snapshot(&build_dir, &folder_snapshot_map(f, &files, &overlay));
                        stats
                    }
                    IndexSource::Html(bc, t) => {
                        SearchIndex::build_html_with_stage(bc, t, &build_dir, &overlay, progress, &mut emit_stage)?
                    }
                    IndexSource::Cbeta(bc) => {
                        SearchIndex::build_with_stage(bc, &build_dir, &overlay, progress, &mut emit_stage)?
                    }
                };
                if !matches!(source, IndexSource::Folder(_)) {
                    issues.extend(stats.skipped.iter().map(|reason| folder::FolderIndexIssue {
                        path: String::new(), reason: reason.clone(), metadata_only: false,
                    }));
                }
                save_index_report(&build_dir, &issues);
                Ok(stats)
            })();
            let stats = match build_res {
                Ok(s) => s,
                Err(e) => {
                    if !path_overlaps_any_bound_source(app.state::<AppState>().inner(), &build_dir) {
                        let _ = std::fs::remove_dir_all(&build_dir);
                    }
                    return Err(e);
                }
            };
            // Re-check source overlap right before swapping directories (another library may have been bound).
            if let Err(e) = check_index_dirs_not_overlapping_sources(app.state::<AppState>().inner(), &dir) {
                if !path_overlaps_any_bound_source(app.state::<AppState>().inner(), &build_dir) {
                    let _ = std::fs::remove_dir_all(&build_dir);
                }
                return Err(e);
            }
            // Drop any cached handle that might have been reopened during the build
            // so Windows allows renaming `dir` aside.
            app.state::<AppState>().indexes.write().unwrap().remove(&lib);
            let old_dir = dir.with_file_name("index.old");
            if old_dir.exists() {
                let _ = std::fs::remove_dir_all(&old_dir);
            }
            let moved_old = if dir.exists() {
                if let Err(e) = std::fs::rename(&dir, &old_dir) {
                    let _ = std::fs::remove_dir_all(&build_dir);
                    return Err(format!("无法切换旧索引目录：{}", e));
                }
                true
            } else {
                false
            };
            if let Err(e) = std::fs::rename(&build_dir, &dir) {
                if moved_old {
                    let _ = std::fs::rename(&old_dir, &dir);
                }
                let _ = std::fs::remove_dir_all(&build_dir);
                return Err(format!("无法激活新索引目录：{}", e));
            }
            if moved_old {
                let _ = std::fs::remove_dir_all(&old_dir);
            }
            Ok(format!(
                "已索引 {} 篇，用时 {:.0} 秒{}",
                stats.volumes,
                stats.seconds,
                if stats.skipped.is_empty() {
                    String::new()
                } else {
                    format!("，跳过 {} 篇", stats.skipped.len())
                }
            ))
        })();
        let state = app.state::<AppState>();
        if result.is_err() {
            if !pending.is_empty() {
                state.mark_dirty(&lib, pending);
            }
            if let Some(m) = pending_meta {
                state.restore_dirty_meta(&lib, m);
            }
        } else {
            clear_props_dirty(&dir);
        }
        state.building.lock().unwrap().remove(&lib);
        if result.is_ok() {
            flush_pending_prop_index_sync(&state, &lib);
        }
        let done = match result {
            Ok(message) => IndexDoneDto {
                lib: lib.clone(),
                ok: true,
                message,
                issues: index_issue_count(&state.index_dir(&lib)),
            },
            Err(message) => IndexDoneDto {
                lib: lib.clone(),
                ok: false,
                message,
                issues: 0,
            },
        };
        let _ = app.emit("index-done", done);
}

#[derive(Serialize)]
pub struct PropsSaved {
    /// the documents of the index that are being updated (0: no index, or none affected)
    updating: usize,
}

/// Keep the properties of a node, and bring the index up to date for the
fn meta_file_stamp(root: &Path, meta_dir: &str) -> Option<(u64, u64)> {
    let meta_path = if meta_dir.is_empty() {
        root.join(folder::DIR_META_FILE)
    } else {
        root.join(meta_dir).join(folder::DIR_META_FILE)
    };
    let m = std::fs::metadata(&meta_path).ok()?;
    let mtime = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    Some((m.len(), mtime))
}

fn touched_meta_dirs_for_path(f: &FolderLibrary, prop_path: &str) -> Vec<String> {
    let is_dir = f.abs(prop_path).ok().is_some_and(|p| p.is_dir());
    let mut dirs = Vec::with_capacity(2);
    if is_dir {
        dirs.push(prop_path.to_string());
        if !prop_path.is_empty() {
            dirs.push(prop_path.rsplit_once('/').map_or("", |(d, _)| d).to_string());
        }
    } else {
        dirs.push(prop_path.rsplit_once('/').map_or("", |(d, _)| d).to_string());
    }
    dirs
}

/// Save the properties (and optional aliases) of a node, invalidate title/quick-search
/// caches immediately, and mark the library dirty for deferred full-text indexing.
#[tauri::command]
pub async fn props_set(
    lib: String,
    book_id: Option<String>,
    path: String,
    dims: Dims,
    aliases: Option<Vec<String>>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<PropsSaved, String> {
    let l = state.library(&lib)?;
    let prop_nid = state
        .resolve_to_node_id(&l.id, book_id.as_deref(), &path)
        .unwrap_or_default();
    if state.props_degraded && !(l.kind == "folder" && l.writable) {
        return Err("属性数据库未能打开，当前处于临时内存模式，已禁止保存以防重启后丢失。请重启或检查 props.db 后再试。".into());
    }
    if l.kind == "folder" {
        let f = state.folder(&l)?;
        if l.writable {
            f.set_dir_meta_dims(&path, &dims)?;
            state.props.set(&l.id, book_id.as_deref(), &path, &Dims::new())?;
            if !prop_nid.is_empty() {
                state.props.set_by_id(&l.id, &prop_nid, &Dims::new())?;
            }
        } else if !prop_nid.is_empty() {
            state.props.set_by_id(&l.id, &prop_nid, &dims)?;
        } else {
            state.props.set(&l.id, book_id.as_deref(), &path, &dims)?;
        }
    } else if !prop_nid.is_empty() {
        state.props.set_by_id(&l.id, &prop_nid, &dims)?;
    } else {
        state.props.set(&l.id, book_id.as_deref(), &path, &dims)?;
    }
    let aliases_changed = aliases.is_some();
    if let Some(names) = aliases {
        if l.kind == "folder" {
            let f = state.folder(&l)?;
            if l.writable {
                f.set_dir_meta_aliases(&path, &names)?;
                state
                    .props
                    .set_aliases(&l.id, book_id.as_deref(), &path, &[])?;
                if !prop_nid.is_empty() {
                    state.props.set_aliases_by_id(&l.id, &prop_nid, &[])?;
                }
            } else {
                let meta_aliases = f.dir_meta_own_aliases(&path);
                let local_only: Vec<String> = names
                    .into_iter()
                    .filter(|a| !meta_aliases.iter().any(|m| m == a.trim()))
                    .collect();
                if !prop_nid.is_empty() {
                    state.props.set_aliases_by_id(&l.id, &prop_nid, &local_only)?;
                } else {
                    state
                        .props
                        .set_aliases(&l.id, book_id.as_deref(), &path, &local_only)?;
                }
            }
        } else if !prop_nid.is_empty() {
            state.props.set_aliases_by_id(&l.id, &prop_nid, &names)?;
        } else {
            state
                .props
                .set_aliases(&l.id, book_id.as_deref(), &path, &names)?;
        }
    }
    // Keep quick search (`TitleIndex`) immediately up to date after property/alias edits.
    state.titles.write().unwrap().remove(&lib);
    if aliases_changed {
        // Open documents resolve 《…》 against the title list; make them look again.
        let _ = app.emit("titles-invalidated", &lib);
    }
    state.sidecar_sync(&lib);
    let dir = state.index_dir(&lib);
    if dir.join("smart-library-index.json").exists() {
        state.mark_props_dirty(&l, book_id, path);
    }
    Ok(PropsSaved { updating: 0 })
}

pub(super) fn capture_meta_stamps_for_path(
    f: &FolderLibrary,
    prop_path: &str,
    out: &mut HashMap<String, Option<(u64, u64)>>,
) {
    for d in touched_meta_dirs_for_path(f, prop_path) {
        out.entry(d.clone())
            .or_insert_with(|| meta_file_stamp(&f.root, &d));
    }
}

fn enqueue_pending_prop_index_sync(
    state: &AppState,
    lib_id: &str,
    targets: Vec<(Option<String>, String)>,
    pre_meta_stamps: &HashMap<String, Option<(u64, u64)>>,
) {
    if targets.is_empty() {
        return;
    }
    let mut map = state.pending_prop_index_sync.lock().unwrap();
    let entry = map.entry(lib_id.to_string()).or_default();
    for t in targets {
        if !entry.targets.contains(&t) {
            entry.targets.push(t);
        }
    }
    for (dir, stamp) in pre_meta_stamps {
        entry.pre_meta_stamps.entry(dir.clone()).or_insert(*stamp);
    }
}

/// Retry any migrated document-tag index updates that were deferred while an
/// index build was running or after a transient sync failure.
pub(super) fn flush_pending_prop_index_sync(state: &AppState, lib_id: &str) {
    let has_pending = state
        .pending_prop_index_sync
        .lock()
        .unwrap()
        .get(lib_id)
        .is_some_and(|v| !v.targets.is_empty());
    if !has_pending {
        return;
    }
    if let Ok(l) = state.library(lib_id) {
        if let Err(e) = sync_migrated_props_to_index(state, &l, &[], &HashMap::new()) {
            eprintln!("deferred migrated-tag index sync failed for {lib_id}: {e}");
        }
    }
}

/// Synchronously apply migrated node properties to an existing search index so
/// newly migrated tags become searchable immediately and writable folder
/// `.meta.json` writes are not mistaken for unindexed external edits.
/// When an index build is already running or syncing fails, the targets are
/// retained in `pending_prop_index_sync` and retried automatically once the
/// build finishes or on the next sync opportunity.
pub(super) fn sync_migrated_props_to_index(
    state: &AppState,
    l: &Library,
    targets: &[(Option<String>, String)],
    pre_meta_stamps: &HashMap<String, Option<(u64, u64)>>,
) -> Result<(), String> {
    let prev = state
        .pending_prop_index_sync
        .lock()
        .unwrap()
        .remove(&l.id)
        .unwrap_or_default();
    let mut all_targets = prev.targets;
    let mut merged_stamps = prev.pre_meta_stamps;
    for (dir, stamp) in pre_meta_stamps {
        merged_stamps.entry(dir.clone()).or_insert(*stamp);
    }
    for t in targets {
        if !all_targets.contains(t) {
            all_targets.push(t.clone());
        }
    }
    if all_targets.is_empty() {
        return Ok(());
    }
    let dir = state.index_dir(&l.id);
    if !dir.join("smart-library-index.json").exists() {
        return Ok(());
    }
    if state.building.lock().unwrap().contains(&l.id) {
        enqueue_pending_prop_index_sync(state, &l.id, all_targets, &merged_stamps);
        return Ok(());
    }
    let targets = &all_targets;
    let pre_meta_stamps = &merged_stamps;
    let overlay = match index_overlay(state, l) {
        Ok(o) => o,
        Err(e) => {
            enqueue_pending_prop_index_sync(state, &l.id, all_targets, &merged_stamps);
            return Err(e);
        }
    };
    let lib_title = l.title.clone();
    state.building.lock().unwrap().insert(l.id.clone());
    state.indexes.write().unwrap().remove(&l.id);
    let res = (|| -> Result<(), String> {
        use smart_library_core::search::update_docs;
        match IndexSource::open(state, l)? {
            IndexSource::Cbeta(bc) => {
                let mut books = HashSet::new();
                for (book_id, path) in targets {
                    if path.starts_with("@nav/") {
                        books.extend(nav_targets(state, l, path)?);
                    } else if let Some(b) = book_id {
                        books.extend(nav_document_targets(state, l, b)?);
                    }
                }
                if !books.is_empty() {
                    update_docs(
                        &dir,
                        smart_library_core::library::cbeta_docs(&bc, Some(&books)).1,
                        &overlay,
                    )?;
                }
            }
            IndexSource::Html(bc, tree) => {
                let mut paths = HashSet::new();
                for (_, path) in targets {
                    if path.starts_with("@nav/") {
                        paths.extend(nav_targets(state, l, path)?);
                    } else if !path.is_empty() {
                        paths.extend(nav_document_targets(state, l, path)?);
                    }
                }
                if !paths.is_empty() {
                    update_docs(&dir, tree.docs(&bc, Some(&paths)).1, &overlay)?;
                }
            }
            IndexSource::Folder(f) => {
                let prop_paths: Vec<&str> = targets.iter().map(|(_, p)| p.as_str()).collect();
                let all_files = f.files();
                let files: Vec<_> = all_files
                    .iter()
                    .filter(|file| prop_paths.iter().any(|p| file_at_path(&file.rel, p)))
                    .cloned()
                    .collect();
                let docs = f.docs_with_properties(&files, Some(&overlay), |_| {});
                let cur_snap = folder_snapshot_map(&f, &all_files, &overlay);
                let mut new_ver: Option<String> = None;
                let mut next_snap: Option<FolderSnapshot> = None;
                if let Some(mut snap) = load_folder_snapshot(&dir) {
                    let cur_props = overlay.folder_properties();
                    for &prop_path in &prop_paths {
                        if prop_path.is_empty() {
                            snap.properties = Some(cur_props.clone());
                        } else if let Some(props) = snap.properties.as_mut() {
                            if let Some(d) = cur_props.get(prop_path) {
                                props.insert(prop_path.to_string(), d.clone());
                            } else {
                                props.remove(prop_path);
                            }
                        }
                        for meta_dir in touched_meta_dirs_for_path(&f, prop_path) {
                            let prev_disk = pre_meta_stamps.get(&meta_dir).copied().flatten();
                            let prev_snap = snap.metas.get(&meta_dir).copied();
                            if prev_disk == prev_snap {
                                if let Some(&stamp) = cur_snap.metas.get(&meta_dir) {
                                    snap.metas.insert(meta_dir, stamp);
                                } else {
                                    snap.metas.remove(&meta_dir);
                                }
                            }
                        }
                    }
                    if FolderDelta::between(&snap, &cur_snap).is_empty()
                        && changed_meta_dirs(&snap, &cur_snap).is_empty()
                    {
                        new_ver = Some(f.fingerprint(&all_files));
                    }
                    next_snap = Some(snap);
                }
                smart_library_core::search::sync_docs(
                    &dir,
                    docs,
                    &[],
                    new_ver.as_deref(),
                    &props::Overlay::default(),
                )?;
                if let Some(snap) = next_snap {
                    save_folder_snapshot(&dir, &snap);
                }
            }
            IndexSource::Notes(store) => {
                let mut ids = HashSet::new();
                for (_, path) in targets {
                    if let Ok(id) = note_id(path) {
                        if let Ok(desc) = store.descendants(id) {
                            ids.extend(desc);
                        }
                    }
                }
                if !ids.is_empty() {
                    let rows: Vec<_> = store
                        .rows()?
                        .into_iter()
                        .filter(|r| ids.contains(&r.id))
                        .collect();
                    update_docs(&dir, notes::docs(&rows, &lib_title).into_iter().map(Ok), &overlay)?;
                }
            }
            IndexSource::Zim(z) => {
                let jobs: Vec<usize> = {
                    let mut locked = z.lock().unwrap();
                    targets
                        .iter()
                        .filter_map(|(_, path)| locked.entry_index(path))
                        .collect()
                };
                if !jobs.is_empty() {
                    let mut locked = z.lock().unwrap();
                    update_docs(&dir, jobs.iter().map(|&i| locked.index_doc(i)), &overlay)?;
                }
            }
        }
        Ok(())
    })();
    state.building.lock().unwrap().remove(&l.id);
    state.indexes.write().unwrap().remove(&l.id);
    if res.is_err() {
        enqueue_pending_prop_index_sync(state, &l.id, all_targets, &merged_stamps);
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_files_id_is_not_counted_as_a_metadata_change() {
        let tmp = std::env::temp_dir().join(format!("sl_index_added_id_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let root = tmp.join("folder");
        std::fs::create_dir_all(root.join("专题")).unwrap();
        std::fs::write(root.join("专题/甲.md"), "一").unwrap();
        std::fs::write(root.join("专题/乙.md"), "二").unwrap();
        let lib = Library {
            id: "folder-added".into(),
            kind: "folder".into(),
            title: "新增文件".into(),
            source: root.to_string_lossy().into_owned(),
            exts: vec!["md".into()],
            max_mb: 0,
            writable: true,
            ..Default::default()
        };
        let state = AppState::new(tmp.join("cfg"), tmp.join("data"));
        state.libraries.write().unwrap().push(lib.clone());
        let f = state.folder(&lib).unwrap();
        let files = f.files();
        let dir = state.index_dir(&lib.id);
        let overlay = props::Overlay::default();
        smart_library_core::search::build_index(
            &dir, serde_json::json!({"data_version": f.fingerprint(&files)}), files.len(),
            f.docs(&files), &overlay, |_, _| {},
        ).unwrap();
        save_folder_snapshot(&dir, &folder_snapshot_map(&f, &files, &overlay));

        // a file added outside the program
        std::fs::write(root.join("专题/丙.md"), "三").unwrap();
        let files = f.files();
        let old = load_folder_snapshot(&dir).unwrap();
        assert!(files.iter().any(|file| !old.files.contains_key(&file.rel)));
        assert!(super::super::assign_folder_node_ids(&state, &lib));

        // the check reads the snapshot again: the ID write is not a metadata change
        let old = load_folder_snapshot(&dir).unwrap();
        let cur = folder_snapshot_map(&f, &files, &overlay);
        let delta = FolderDelta::between(&old, &cur);
        assert_eq!(delta.added.len(), 1);
        assert!(delta.added.contains("专题/丙.md"));
        assert!(delta.metadata.is_empty(), "{:?}", delta.metadata);
        assert!(delta.modified.is_empty());
        assert!(delta.removed.is_empty());
        drop(state);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}

#[cfg(test)]
mod lost_id_tests {
    use super::*;

    #[test]
    fn ids_lost_to_an_external_meta_edit_are_detected_and_given_back() {
        let tmp = std::env::temp_dir().join(format!("sl_index_lost_id_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let root = tmp.join("folder");
        std::fs::create_dir_all(root.join("专题")).unwrap();
        std::fs::write(root.join("专题/甲.md"), "一").unwrap();
        std::fs::write(root.join("专题/乙.md"), "二").unwrap();
        let lib = Library {
            id: "folder-lost-id".into(),
            kind: "folder".into(),
            title: "ID 丢失".into(),
            source: root.to_string_lossy().into_owned(),
            exts: vec!["md".into()],
            max_mb: 0,
            writable: true,
            ..Default::default()
        };
        let state = AppState::new(tmp.join("cfg"), tmp.join("data"));
        state.libraries.write().unwrap().push(lib.clone());
        let f = state.folder(&lib).unwrap();
        let files = f.files();
        let dir = state.index_dir(&lib.id);
        let overlay = props::Overlay::default();
        smart_library_core::search::build_index(
            &dir, serde_json::json!({"data_version": f.fingerprint(&files)}), files.len(),
            f.docs(&files), &overlay, |_, _| {},
        ).unwrap();
        save_folder_snapshot(&dir, &folder_snapshot_map(&f, &files, &overlay));
        assert!(super::super::assign_folder_node_ids(&state, &lib));
        let changed = |snap: &FolderSnapshot| {
            snap.metas.iter().any(|(meta_dir, &stamp)| meta_file_stamp(&f.root, meta_dir) != Some(stamp))
        };
        let snap = load_folder_snapshot(&dir).unwrap();
        assert!(!changed(&snap), "our own write is recorded in the snapshot");

        // a git merge or another tool rewrites the file without the IDs
        std::fs::write(
            root.join("专题/.meta.json"),
            "{\"list\":[{\"name\":\"甲.md\"},{\"name\":\"乙.md\"}]}",
        ).unwrap();
        let snap = load_folder_snapshot(&dir).unwrap();
        assert!(changed(&snap));

        assert!(super::super::assign_folder_node_ids(&state, &lib));
        assert_eq!(f.stored_node_id("专题/甲.md").unwrap(), FolderLibrary::derived_node_id("专题/甲.md"));
        assert!(f.stored_node_id("专题").is_some(), "the folder's own ID comes back too");
        // the next pass has nothing left to write
        assert!(!super::super::assign_folder_node_ids(&state, &lib));
        drop(state);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}

#[cfg(test)]
mod deferred_dirty_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn dirty_entry_idle_and_max_wait_thresholds() {
        let t0 = Instant::now();
        let mut entry = DirtyEntry::new(t0);
        // Right after marking dirty: not due
        assert!(!entry.is_due(t0));
        assert!(!entry.is_due(t0 + Duration::from_secs(DIRTY_IDLE_SECS - 1)));

        // Continuous edit at t0 + 2 min pushes back last_dirty_at
        entry.last_dirty_at = t0 + Duration::from_secs(120);
        assert!(!entry.is_due(t0 + Duration::from_secs(DIRTY_IDLE_SECS)));

        // Once idle >= DIRTY_IDLE_SECS after last edit: due
        assert!(entry.is_due(entry.last_dirty_at + Duration::from_secs(DIRTY_IDLE_SECS)));

        // Even with continuous edits right up to max wait, hitting DIRTY_MAX_WAIT_SECS triggers due
        entry.last_dirty_at = t0 + Duration::from_secs(DIRTY_MAX_WAIT_SECS - 5);
        assert!(!entry.is_due(t0 + Duration::from_secs(DIRTY_MAX_WAIT_SECS - 1)));
        assert!(entry.is_due(t0 + Duration::from_secs(DIRTY_MAX_WAIT_SECS)));
    }

    #[test]
    fn folder_props_dirty_defers_while_building_and_syncs_before_search() {
        let tmp = std::env::temp_dir().join(format!("sl_deferred_props_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let root = tmp.join("folder");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.md"), "妙法莲华经正文").unwrap();

        let lib = Library {
            id: "folder-deferred-props".into(),
            kind: "folder".into(),
            title: "延迟属性索引".into(),
            source: root.to_string_lossy().into_owned(),
            exts: vec!["md".into()],
            max_mb: 0,
            writable: true,
            ..Default::default()
        };
        let state = AppState::new(tmp.join("cfg"), tmp.join("data"));
        state.libraries.write().unwrap().push(lib.clone());
        let f = state.folder(&lib).unwrap();
        let files = f.files();
        let dir = state.index_dir(&lib.id);
        let overlay = index_overlay(&state, &lib).unwrap();
        smart_library_core::search::build_index(
            &dir,
            serde_json::json!({"data_version": f.fingerprint(&files)}),
            files.len(),
            f.docs_with_properties(&files, Some(&overlay), |_| {}),
            &props::Overlay::default(),
            |_, _| {},
        )
        .unwrap();
        save_folder_snapshot(&dir, &folder_snapshot_map(&f, &files, &overlay));

        // Simulate an active index build while user saves new properties
        state.building.lock().unwrap().insert(lib.id.clone());
        let mut dims = Dims::new();
        dims.insert("tags".into(), vec!["延迟同步标签".into()]);
        f.set_dir_meta_dims("a.md", &dims).unwrap();
        state.mark_props_dirty(&lib, None, "a.md".into());

        // Reconcile while building: must keep dirty_meta intact and report lib as rebuilding
        let out_busy = state.reconcile_dirty_libraries(
            None,
            std::slice::from_ref(&lib),
            DirtySyncMode::BeforeSearch,
        );
        assert_eq!(out_busy.rebuilding_libs, vec![lib.id.clone()]);
        assert!(state.dirty_meta.lock().unwrap().contains_key(&lib.id));

        // Finish build -> next search reconcile incrementally syncs the tag into the index
        state.building.lock().unwrap().remove(&lib.id);
        let out_ready = state.reconcile_dirty_libraries(
            None,
            std::slice::from_ref(&lib),
            DirtySyncMode::BeforeSearch,
        );
        assert!(out_ready.rebuilding_libs.is_empty());
        assert!(!state.dirty_meta.lock().unwrap().contains_key(&lib.id));

        let idx = SearchIndex::open(&dir).unwrap();
        let res = idx
            .search(&SearchRequest {
                query: "莲华".into(),
                mode: MatchMode::Loose,
                offset: 0,
                limit: 10,
                filters: vec![Filter {
                    root: "/tags".into(),
                    values: vec!["延迟同步标签".into()],
                }],
                within: None,
            })
            .unwrap();
        assert_eq!(res.total_volumes, 1);

        drop(state);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn props_dirty_file_persists_for_non_folder_libraries() {
        let tmp = std::env::temp_dir().join(format!("sl_props_dirty_disk_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let state = AppState::new(tmp.join("cfg"), tmp.join("data"));
        let lib = Library {
            id: "cbeta-test".into(),
            kind: "cbeta".into(),
            title: "CBETA".into(),
            ..Default::default()
        };
        let dir = state.index_dir(&lib.id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("smart-library-index.json"), "{}").unwrap();

        state.mark_props_dirty(&lib, Some("T0001".into()), "T0001".into());
        state.mark_props_dirty(&lib, Some("T0001".into()), "T0001".into()); // deduped
        let disk = load_props_dirty(&dir);
        assert_eq!(disk, vec![(Some("T0001".into()), "T0001".into())]);

        clear_props_dirty(&dir);
        assert!(load_props_dirty(&dir).is_empty());

        drop(state);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn consecutive_external_folder_additions_invalidate_titles_without_resetting_idle_timer() {
        let tmp = std::env::temp_dir().join(format!("sl_focus_titles_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let root = tmp.join("folder");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("orig.md"), "原文").unwrap();

        let state = AppState::new(tmp.join("cfg"), tmp.join("data"));
        let lib = Library {
            id: "folder-focus-titles".into(),
            kind: "folder".into(),
            title: "连续新增".into(),
            source: root.to_string_lossy().into_owned(),
            exts: vec!["md".into()],
            max_mb: 0,
            writable: false,
            ..Default::default()
        };
        state.libraries.write().unwrap().push(lib.clone());
        let f = state.folder(&lib).unwrap();

        // Batch 1: add first.md -> focus check marks dirty & requests title invalidation
        std::fs::write(root.join("first.md"), "第一批").unwrap();
        let ver1 = f.fingerprint(&f.files());
        assert!(state.note_focus_folder_change(&lib.id, &ver1));
        let first_ts = state.dirty_meta.lock().unwrap().get(&lib.id).unwrap().last_dirty_at;

        // Alt-Tab back with no new changes -> must NOT invalidate titles again
        assert!(!state.note_focus_folder_change(&lib.id, &ver1));

        // Batch 2: add second.md -> focus check MUST invalidate titles again, while preserving last_dirty_at
        std::fs::write(root.join("second.md"), "第二批").unwrap();
        let ver2 = f.fingerprint(&f.files());
        assert_ne!(ver1, ver2);
        assert!(state.note_focus_folder_change(&lib.id, &ver2));
        let second_ts = state.dirty_meta.lock().unwrap().get(&lib.id).unwrap().last_dirty_at;
        assert_eq!(first_ts, second_ts, "consecutive focus check must not reset idle timer");

        drop(state);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
