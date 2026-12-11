//! Property saving and pending property index sync.

use super::*;

#[derive(Serialize)]
pub struct PropsSaved {
    /// the documents of the index that are being updated (0: no index, or none affected)
    pub(super) updating: usize,
}

/// Keep the properties of a node, and bring the index up to date for the
pub(super) fn meta_file_stamp(root: &Path, meta_dir: &str) -> Option<(u64, u64)> {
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

pub(super) fn touched_meta_dirs_for_path(f: &FolderLibrary, prop_path: &str) -> Vec<String> {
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

pub(crate) fn capture_meta_stamps_for_path(
    f: &FolderLibrary,
    prop_path: &str,
    out: &mut HashMap<String, Option<(u64, u64)>>,
) {
    for d in touched_meta_dirs_for_path(f, prop_path) {
        out.entry(d.clone())
            .or_insert_with(|| meta_file_stamp(&f.root, &d));
    }
}

pub(super) fn enqueue_pending_prop_index_sync(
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
pub(crate) fn flush_pending_prop_index_sync(state: &AppState, lib_id: &str) {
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
pub(crate) fn sync_migrated_props_to_index(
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
