//! Folder snapshots and external change detection.

use super::*;

#[derive(Serialize, Clone)]
pub(super) struct IndexDoneDto {
    pub(super) lib: String,
    pub(super) ok: bool,
    pub(super) message: String,
    pub(super) issues: usize,
}

pub(super) const FOLDER_SNAPSHOT_FILE: &str = "folder-snapshot.json";

/// The format and meaning of `folder-snapshot.json`. Raised by the program when
/// a release needs a different snapshot (a new field, a different way of
/// measuring): an older snapshot then counts as missing, the library's index is
/// rebuilt, and the rebuild writes the current one — the same idea as
/// `search::INDEX_VERSION`. Node IDs are completed during that rebuild.
pub(crate) const SNAPSHOT_VERSION: u32 = 1;

#[derive(Serialize, Deserialize, Default)]
pub(crate) struct FolderSnapshot {
    #[serde(default)]
    pub(super) version: u32,
    pub(super) files: HashMap<String, (u64, u64)>,
    /// Directory relative path ("" for library root) -> (size, mtime) of its `.meta.json`.
    /// Every directory is recorded, also one with no indexed file under it.
    pub(crate) metas: HashMap<String, (u64, u64)>,
    #[serde(default)]
    pub(super) properties: Option<std::collections::BTreeMap<String, Dims>>,
    #[serde(default)]
    pub(super) layered_properties: bool,
}

pub(crate) fn folder_snapshot_map(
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

pub(super) fn changed_property_paths<'a>(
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

pub(crate) fn file_at_path(file: &str, path: &str) -> bool {
    file == path || file_in_dir(file, path)
}

pub(super) fn changed_meta_dirs(old: &FolderSnapshot, cur: &FolderSnapshot) -> Vec<String> {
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

pub(super) fn parent_dir(file_rel: &str) -> &str {
    file_rel.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("")
}

pub(super) fn file_in_dir(file_rel: &str, dir: &str) -> bool {
    if dir.is_empty() {
        return true;
    }
    file_rel.starts_with(dir) && file_rel.as_bytes().get(dir.len()) == Some(&b'/')
}

#[derive(Default)]
pub(super) struct FolderDelta<'a> {
    pub(super) added: HashSet<&'a str>,
    pub(super) modified: HashSet<&'a str>,
    pub(super) metadata: HashSet<&'a str>,
    pub(super) removed: HashSet<&'a str>,
}

impl<'a> FolderDelta<'a> {
    pub(super) fn is_empty(&self) -> bool {
        self.added.is_empty()
            && self.modified.is_empty()
            && self.metadata.is_empty()
            && self.removed.is_empty()
    }

    pub(super) fn between(old: &'a FolderSnapshot, current: &'a FolderSnapshot) -> Self {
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

pub(crate) fn save_folder_snapshot(index_dir: &Path, snap: &FolderSnapshot) {
    if let Ok(bytes) = serde_json::to_vec(snap) {
        let _ = std::fs::write(index_dir.join(FOLDER_SNAPSHOT_FILE), bytes);
    }
}

/// Capture the current `(len, mtime)` stamp of `<meta_dir>/.meta.json` before an
/// in-app metadata write so `sync_folder_meta_only` only advances the snapshot when
/// no prior unindexed external edit existed on that `.meta.json`.
pub(crate) fn capture_meta_stamps(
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
pub(crate) fn sync_folder_meta_only(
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
pub(crate) fn snapshot_is_current(state: &AppState, lib: &Library) -> bool {
    load_folder_snapshot(&state.index_dir(&lib.id)).is_some()
}

pub(super) fn load_folder_snapshot(index_dir: &Path) -> Option<FolderSnapshot> {
    let bytes = std::fs::read(index_dir.join(FOLDER_SNAPSHOT_FILE)).ok()?;
    let snap: FolderSnapshot = serde_json::from_slice(&bytes).ok()?;
    // a snapshot of another format is no reference point: rebuild instead
    (snap.version == SNAPSHOT_VERSION).then_some(snap)
}

/// The snapshot file is there but this program cannot use it (another format,
/// or damaged): the index is rebuilt, and the rebuild completes node IDs too.
pub(super) fn snapshot_is_outdated(index_dir: &Path) -> bool {
    let Ok(bytes) = std::fs::read(index_dir.join(FOLDER_SNAPSHOT_FILE)) else { return false };
    match serde_json::from_slice::<FolderSnapshot>(&bytes) {
        Ok(snap) => snap.version != SNAPSHOT_VERSION,
        Err(_) => true,
    }
}

#[derive(Serialize)]
pub struct FolderChangeDto {
    pub(super) lib: String,
    pub(super) title: String,
    pub(super) added: usize,
    pub(super) modified: usize,
    pub(super) removed: usize,
    pub(super) has_snapshot: bool,
    /// the snapshot is of another format (`SNAPSHOT_VERSION`): rebuild
    pub(super) outdated: bool,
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
                if !targets.is_empty() && super::super::assign_folder_node_ids_in(state.inner(), &l, &targets) {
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
