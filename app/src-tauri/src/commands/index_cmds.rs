// Index maintenance shared by search, source scans, and the desktop commands.
use std::collections::VecDeque;
use super::*;

impl AppState {
    /// Remember that documents of a library were changed (saved, made, renamed, deleted).
    pub(super) fn mark_dirty(&self, lib: &str, paths: impl IntoIterator<Item = String>) {
        self.dirty
            .lock()
            .unwrap()
            .entry(lib.to_string())
            .or_default()
            .extend(paths);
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

    /// Bring the indexes of `libs` up to date with the documents edited since:
    /// those that exist are written again, those that are gone are dropped.
    /// Done just before a full-text search, so saving a note stays cheap and
    /// the index only matters when it is used. Failures are left for a rebuild.
    pub(super) fn flush_dirty(&self, libs: &[Library]) -> bool {
        let mut notes_synced = false;
        for l in libs {
            let dir = self.index_dir(&l.id);
            if !dir.join("smart-library-index.json").exists()
                || dir.join("rebuild-required").exists()
                || self.building.lock().unwrap().contains(&l.id)
            {
                continue; // no index to update yet, or a build is running; keep dirty paths for later
            }
            if l.kind == "notes" {
                match self.sync_notes_index(l, &dir) {
                    Ok(synced) => notes_synced |= synced,
                    Err(e) => eprintln!("failed to update note index for {}: {e}", l.id),
                }
                continue;
            }
            if l.kind != "folder" {
                continue;
            }
            let Ok(f) = self.folder(l) else { continue };
            let first_check = self.checked_folder_indexes.lock().unwrap().insert(l.id.clone());
            let paths = self.dirty.lock().unwrap().remove(&l.id).unwrap_or_default();
            if paths.is_empty() && !first_check {
                continue;
            }
            let result = (|| -> Result<(), String> {
                let indexed = load_folder_snapshot(&dir);
                if indexed.is_none() && paths.is_empty() {
                    return Ok(()); // no baseline to compare; the folder check handles this case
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
                    // An older index has no baseline for external changes.
                    // Let the folder check still detect that it needs a rebuild.
                    (None, None)
                };
                let files: Vec<_> = all
                    .into_iter()
                    .filter(|file| changed.remove(&file.rel))
                    .collect();
                let removed: Vec<_> = changed.into_iter().collect();
                sync_folder_documents(
                    &dir,
                    &f,
                    &files,
                    removed,
                    version.as_deref(),
                    &overlay,
                )?;
                if let Some(snap) = folder_snap {
                    save_folder_snapshot(&dir, &snap);
                }
                self.indexes.write().unwrap().remove(&l.id); // opened again with the new documents
                Ok(())
            })();
            if result.is_err() {
                self.mark_dirty(&l.id, paths); // try again at the next search
                if first_check {
                    self.checked_folder_indexes.lock().unwrap().remove(&l.id);
                }
            }
        }
        notes_synced
    }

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

/// Check all indexed local folder libraries for external file changes (add/modify/delete or `.meta.json`).
/// Returns libraries whose current disk fingerprint differs from their index's `data_version`,
/// along with counts of added, modified, and removed documents when a previous snapshot is available.
#[tauri::command]
pub async fn check_folder_changes(app: AppHandle) -> Result<Vec<FolderChangeDto>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let libs: Vec<Library> = state
            .libraries
            .read()
            .unwrap()
            .iter()
            .filter(|l| l.kind == "folder")
            .cloned()
            .collect();
        let mut changed = Vec::new();
        for l in libs {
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
            // Flush any pending in-app edits before comparing with the index
            state.flush_dirty(std::slice::from_ref(&l));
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
                state.titles.write().unwrap().remove(&l.id);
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

/// Enqueue a library into the global full-text index service.
/// Emits `index-queue` (waiting lib IDs), `index-progress` {lib, done, total},
/// and finally `index-done` {lib, ok, message}.
/// When `incremental` is true for a folder library that already has an index and snapshot,
/// updates only the added/modified/removed documents if the change count is within
/// `INCREMENTAL_INDEX_MAX_CHANGES`, otherwise falls back to a full rebuild.
#[tauri::command]
pub async fn build_index(
    lib: String,
    incremental: Option<bool>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    // Validate library exists before enqueueing.
    let canonical = state.library(&lib)?.id;
    let inc = incremental.unwrap_or(false);
    let spawn_worker = {
        let mut q = state.index_queue.lock().unwrap();
        if q.running.as_deref() == Some(canonical.as_str())
            || state.building.lock().unwrap().contains(&canonical)
        {
            return Ok(());
        }
        if let Some(existing) = q.queued.iter_mut().find(|j| j.lib == canonical) {
            if !inc {
                existing.incremental = false;
            }
            false
        } else {
            q.queued.push_back(IndexJob {
                lib: canonical,
                incremental: inc,
            });
            if !q.worker_active {
                q.worker_active = true;
                true
            } else {
                false
            }
        }
    };
    emit_index_queue(&app, &state);
    if spawn_worker {
        std::thread::spawn(move || run_index_queue_worker(app));
    }
    Ok(())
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
        Ok((source, zim_stamp, overlay, l.title, l.writable))
    })();
    let (source, zim_stamp, overlay, lib_title, lib_writable) = match setup {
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
    state.titles.write().unwrap().remove(&lib);
    let dir = state.index_dir(&lib);
    let try_incremental = incremental && !dir.join("rebuild-required").exists();
    let pending = state.dirty.lock().unwrap().remove(&lib).unwrap_or_default();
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
            if try_incremental {
                if let IndexSource::Folder(f) = &source {
                    if dir.join("smart-library-index.json").exists() {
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
                                        parts
                                            .push(format!("元数据更新 {} 篇", meta_affected_count));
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
                    }
                }
            }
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
                    IndexSource::Zim(archive) => {
                        let mut z = archive.lock().unwrap();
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
                    let _ = std::fs::remove_dir_all(&build_dir);
                    return Err(e);
                }
            };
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
        if result.is_err() && !pending.is_empty() {
            state.mark_dirty(&lib, pending);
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

/// documents they apply to (in the background; `index-done` tells when).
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
    // Capture `.meta.json` stamps BEFORE writing so we only advance a directory's
    // snapshot stamp when no earlier unindexed external edit existed on that file.
    let pre_meta_stamps: HashMap<String, Option<(u64, u64)>> = if l.kind == "folder" && l.writable {
        if let Ok(f) = state.folder(&l) {
            touched_meta_dirs_for_path(&f, &path)
                .into_iter()
                .map(|d| {
                    let st = meta_file_stamp(&f.root, &d);
                    (d, st)
                })
                .collect()
        } else {
            HashMap::new()
        }
    } else {
        HashMap::new()
    };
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
        state.titles.write().unwrap().remove(&lib); // the quick search reads them again
        // open documents resolve 《…》 against the title list; make them look again
        let _ = app.emit("titles-invalidated", &lib);
    }
    state.sidecar_sync(&lib);
    let dir = state.index_dir(&lib);
    if !dir.join("smart-library-index.json").exists() {
        return Ok(PropsSaved { updating: 0 });
    }
    if state.building.lock().unwrap().contains(&lib) {
        // a rebuild is running: it may have read the old properties
        return Err("正在建立索引：属性已保存，索引完成后请再保存一次或重建索引".into());
    }
    // the documents the properties apply to
    enum Job {
        Cbeta(Arc<Bookcase>, Option<HashSet<String>>),
        Html(Arc<Bookcase>, Arc<HtmlTree>, Option<HashSet<String>>),
        Folder(Arc<FolderLibrary>, Vec<folder::FolderFile>, String, HashMap<String, Option<(u64, u64)>>),
        Notes(Arc<NotesStore>, Option<HashSet<i64>>),
        Zim(Arc<Mutex<smart_library_core::zim::Zim>>, Vec<usize>),
    }
    let job = match IndexSource::open(&state, &l)? {
        IndexSource::Cbeta(bc) => Job::Cbeta(
            bc,
            if path.starts_with("@nav/") {
                Some(nav_targets(&state, &l, &path)?)
            } else if let Some(b) = &book_id {
                Some(nav_document_targets(&state, &l, b)?)
            } else {
                None
            },
        ),
        IndexSource::Html(bc, tree) => Job::Html(
            bc,
            tree,
            if path.is_empty() {
                None
            } else if path.starts_with("@nav/") {
                Some(nav_targets(&state, &l, &path)?)
            } else {
                Some(nav_document_targets(&state, &l, &path)?)
            },
        ),
        IndexSource::Folder(f) => {
            let files: Vec<_> = f
                .files()
                .into_iter()
                .filter(|file| file_at_path(&file.rel, &path))
                .collect();
            Job::Folder(f, files, path.clone(), pre_meta_stamps)
        }
        IndexSource::Notes(store) => {
            let ids = if path.is_empty() {
                None
            } else {
                Some(store.descendants(note_id(&path)?)?.into_iter().collect())
            };
            Job::Notes(store, ids)
        }
        IndexSource::Zim(z) => {
            let jobs = {
                let locked = z.lock().unwrap();
                if path.is_empty() {
                    locked.article_jobs()
                } else {
                    vec![locked.entry_index(&path).ok_or("ZIM 文章不存在")?]
                }
            };
            Job::Zim(z, jobs)
        }
    };
    let overlay = index_overlay(&state, &l)?;
    let lib_title = l.title.clone();
    state.building.lock().unwrap().insert(lib.clone());
    state.indexes.write().unwrap().remove(&lib);
    std::thread::spawn(move || {
        let result = (|| -> Result<usize, String> {
            use smart_library_core::search::update_docs;
            match &job {
                Job::Cbeta(bc, books) => update_docs(
                    &dir,
                    smart_library_core::library::cbeta_docs(bc, books.as_ref()).1,
                    &overlay,
                ),
                Job::Html(bc, t, paths) => {
                    update_docs(&dir, t.docs(bc, paths.as_ref()).1, &overlay)
                }
                Job::Folder(f, files, prop_path, pre_meta_stamps) => {
                    let docs = f.docs_with_properties(files, Some(&overlay), |_| {});
                    let all_files = f.files();
                    let cur_snap = folder_snapshot_map(f, &all_files, &overlay);
                    let mut new_ver: Option<String> = None;
                    let mut next_snap: Option<FolderSnapshot> = None;
                    if let Some(mut snap) = load_folder_snapshot(&dir) {
                        let cur_props = overlay.folder_properties();
                        if prop_path.is_empty() {
                            snap.properties = Some(cur_props);
                        } else if let Some(props) = snap.properties.as_mut() {
                            if let Some(d) = cur_props.get(prop_path) {
                                props.insert(prop_path.clone(), d.clone());
                            } else {
                                props.remove(prop_path);
                            }
                        }
                        for meta_dir in touched_meta_dirs_for_path(f, prop_path) {
                            let prev_disk = pre_meta_stamps.get(&meta_dir).copied().flatten();
                            let prev_snap = snap.metas.get(&meta_dir).copied();
                            // Only advance this directory's `.meta.json` stamp when it matched
                            // the snapshot before our write (i.e. no prior unindexed external edit).
                            if prev_disk == prev_snap {
                                if let Some(&stamp) = cur_snap.metas.get(&meta_dir) {
                                    snap.metas.insert(meta_dir, stamp);
                                } else {
                                    snap.metas.remove(&meta_dir);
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
                    let n = smart_library_core::search::sync_docs(
                        &dir,
                        docs,
                        &[],
                        new_ver.as_deref(),
                        &props::Overlay::default(),
                    )?;
                    if let Some(snap) = next_snap {
                        save_folder_snapshot(&dir, &snap);
                    }
                    Ok(n)
                }
                Job::Notes(store, ids) => {
                    let rows: Vec<_> = store
                        .rows()?
                        .into_iter()
                        .filter(|r| ids.as_ref().is_none_or(|ids| ids.contains(&r.id)))
                        .collect();
                    update_docs(
                        &dir,
                        notes::docs(&rows, &lib_title).into_iter().map(Ok),
                        &overlay,
                    )
                }
                Job::Zim(z, jobs) => {
                    let mut z = z.lock().unwrap();
                    update_docs(&dir, jobs.iter().map(|&i| z.index_doc(i)), &overlay)
                }
            }
        })();
        let state = app.state::<AppState>();
        state.building.lock().unwrap().remove(&lib);
        if result.is_ok() {
            flush_pending_prop_index_sync(&state, &lib);
        }
        state.indexes.write().unwrap().remove(&lib); // opened again with the new documents
        let done = match result {
            Ok(n) => IndexDoneDto {
                lib: lib.clone(),
                ok: true,
                message: format!("属性已更新到索引（{} 篇）", n),
                issues: index_issue_count(&state.index_dir(&lib)),
            },
            Err(e) => IndexDoneDto {
                lib: lib.clone(),
                ok: false,
                message: format!("更新索引失败：{}，可以重建索引", e),
                issues: 0,
            },
        };
        let _ = app.emit("index-done", done);
    });
    Ok(PropsSaved { updating: 1 })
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
                    let locked = z.lock().unwrap();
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
