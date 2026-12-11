//! Library status, binding, relinking, writable folders and internal libraries.

use super::*;

#[derive(Serialize)]
pub struct LibraryDto {
    pub(crate) id: String,
    pub(crate) kind: String,
    pub(crate) title: String,
    pub(crate) source: String,
    pub(crate) tree: String,
    pub(crate) exts: Vec<String>,
    pub(crate) max_mb: u64,
    /// the library can be edited in the program (internal libraries; folders in read-write mode)
    pub(crate) writable: bool,
    /// remote git URL (non-empty for read-only git remote libraries)
    pub(crate) remote: String,
    /// true when this remote git library's local directory was cloned by the app
    pub(crate) cloned_by_app: bool,
    /// true when a local folder library's root contains a `.git` repository
    pub(crate) is_git_repo: bool,
    /// previous library IDs kept internally for compatibility
    pub(crate) id_fallbacks: Vec<String>,
    /// the source cannot be opened (moved, deleted …)
    pub(crate) error: Option<String>,
    pub(crate) data_version: Option<String>,
    pub(crate) index_ready: bool,
    /// index files exist but cannot be opened (usually a new INDEX_VERSION)
    pub(crate) index_outdated: bool,
    /// data version the index was built for (may differ from the source)
    pub(crate) index_data_version: Option<String>,
    /// number of skipped/metadata-only issues recorded in the latest index report
    pub(crate) index_issues: usize,
    pub(crate) building: bool,
}

#[derive(Serialize)]
pub struct StatusDto {
    pub(crate) libraries: Vec<LibraryDto>,
}

pub(crate) fn status_of(state: &AppState) -> StatusDto {
    let libs = state.libraries.read().unwrap().clone();
    let building = state.building.lock().unwrap().clone();
    let libraries = libs
        .into_iter()
        .map(|l| {
            let (error, data_version) = if source_is_missing(&l) {
                (Some(format!("找不到资料源：{}", l.source)), None)
            } else if l.kind == "zim" {
                // header and MIME table only: opening a huge archive parses
                // every entry and would keep the tree blank for seconds
                (zim_probe_error(&l.source), zim_version(&l.source).ok())
            } else if l.kind == "notes" {
                // Lazily open notes.db when the library tree or a note is accessed,
                // rather than running diary/floor scans synchronously during status.
                (None, None)
            } else if l.kind == "folder" {
                // `source_is_missing` already verified the folder exists; defer
                // `sidecar_load` and property-change checks until the folder is accessed.
                (None, None)
            } else {
                // Lazily open CBETA/HTML bookcases when their tree or documents are
                // accessed; if already cached in memory, report its data_version.
                let cached = state.sources.read().unwrap().get(&l.source).cloned();
                (None, cached.map(|b| b.data_version()))
            };
            let dir = state.index_dir(&l.id);
            let writable = l.writable || l.kind == "notes";
            let rebuild_required = dir.join("rebuild-required").exists();
            let probed = SearchIndex::probe(&dir);
            let index_data_version = probed.as_ref().and_then(|(_, v)| v.clone());
            let index_has_meta = probed.is_some();
            let index_probe_ok = probed.is_some_and(|(ok, _)| ok);
            // Do NOT call `state.index(&l.id)` here: opening Tantivy readers for every
            // bound library synchronously blocks startup before the root tree can render.
            let index_ready = error.is_none()
                && !rebuild_required
                && (state.indexes.read().unwrap().contains_key(&l.id) || index_probe_ok)
                && (l.kind != "zim" || (data_version.is_some() && data_version == index_data_version));
            let index_outdated = !index_ready && error.is_none() && index_has_meta;
            let index_issues = index_cmds::index_issue_count(&dir);
            let is_git_repo = l.kind == "folder" && l.remote.is_empty() && Path::new(&l.source).join(".git").exists();
            LibraryDto {
                writable,
                remote: l.remote,
                cloned_by_app: l.cloned_by_app,
                is_git_repo,
                id_fallbacks: l.id_fallbacks,
                error,
                data_version,
                index_ready,
                index_outdated,
                index_data_version,
                index_issues,
                building: building.contains(&l.id),
                id: l.id,
                kind: l.kind,
                title: l.title,
                source: l.source,
                tree: l.tree,
                exts: l.exts,
                max_mb: l.max_mb,
            }
        })
        .collect();
    StatusDto { libraries }
}

#[tauri::command]
pub async fn status(state: State<'_, AppState>) -> Result<StatusDto, String> {
    Ok(status_of(&state))
}

// ------------------------------------------------------------ binding

/// What the window is waiting for while a library is read and bound. A huge
/// ZIM can be many gigabytes with millions of entries, so the bind dialog
/// shows `done / total` while its pointer table is parsed, and offers to give
/// up (`cancel_bind`).
#[derive(Serialize, Clone)]
pub(crate) struct BindProgressDto {
    pub(crate) label: String,
    pub(crate) done: usize,
    pub(crate) total: usize,
}

pub(crate) fn bind_progress(app: &AppHandle, label: &str, done: usize, total: usize) {
    let _ = app.emit("bind-progress", BindProgressDto { label: label.to_string(), done, total });
}

/// Give up on the long operation the bind dialog is waiting for.
#[tauri::command]
pub async fn cancel_bind(state: State<'_, AppState>) -> Result<(), String> {
    state.bind_cancel.store(true, Ordering::SeqCst);
    Ok(())
}

/// What a ZIM file says about itself: quick enough to run as soon as the file
/// is picked, so 「绑定」only becomes available for an archive we can read.
#[derive(Serialize)]
pub struct ZimInfoDto {
    pub(crate) major: u16,
    pub(crate) minor: u16,
    pub(crate) entries: usize,
    pub(crate) clusters: usize,
    pub(crate) bytes: u64,
}

#[tauri::command]
pub async fn inspect_zim(path: String) -> Result<ZimInfoDto, String> {
    let path = std::fs::canonicalize(path.trim().trim_matches('"')).map_err(|e| e.to_string())?;
    let info = smart_library_core::zim::Zim::probe(&path)?;
    Ok(ZimInfoDto {
        major: info.major,
        minor: info.minor,
        entries: info.entries,
        clusters: info.clusters,
        bytes: info.bytes,
    })
}

#[tauri::command]
pub async fn add_zim(
    path: String,
    library_id: Option<String>,
    state: State<'_, AppState>,
) -> Result<StatusDto, String> {
    let path = std::fs::canonicalize(path.trim().trim_matches('"')).map_err(|e| e.to_string())?;
    // Quick header + MIME table validation only (< 1 ms). The root node appears
    // in the library tree immediately; `prepare_titles` then uniformly checks,
    // builds or loads the title cache (`titles.db` for large ZIMs, `titles.bin`
    // for small/medium ones) in the background with per-library progress.
    smart_library_core::zim::Zim::probe(&path)?;
    let clean_path = folder::strip_win_prefix(&path.to_string_lossy());
    {
        let mut libs = state.libraries.write().unwrap();
        if libs.iter().any(|l| l.kind == "zim" && same_path(&l.source, &clean_path)) {
            return Err("这个 ZIM 数据包已经绑定".into());
        }
        let title = Path::new(&clean_path)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "ZIM".into());
        let id = self::library_id(library_id.as_deref(), "zim", &libs)?;
        libs.push(Library {
            id,
            kind: "zim".into(),
            title,
            source: clean_path,
            tree: String::new(),
            exts: vec![],
            max_mb: 0,
            writable: false,
            remote: String::new(),
            ..Default::default()
        });
    }
    state.save_registry()?;
    Ok(status_of(&state))
}

#[derive(Serialize)]
pub struct TreeChoiceDto {
    pub(crate) id: String,
    pub(crate) title: String,
    /// `cbeta`, `html` or `other`
    pub(crate) group: String,
    /// `LZ`, `ZB` for html trees
    pub(crate) code: String,
    pub(crate) leaves: usize,
    /// id of the library that shows this tree now, if any
    pub(crate) bound_as: Option<String>,
}

#[derive(Serialize)]
pub struct SourceDto {
    pub(crate) path: String,
    pub(crate) version: String,
    pub(crate) data_version: String,
    pub(crate) trees: Vec<TreeChoiceDto>,
    /// the CBETA tree to preselect: the bound one, else 部類
    pub(crate) default_cbeta_tree: Option<String>,
}

/// Open a data source and list what can be bound from it.
#[tauri::command]
pub async fn inspect_source(path: String, app: AppHandle, state: State<'_, AppState>) -> Result<SourceDto, String> {
    let path = path.trim().trim_matches('"').to_string();
    bind_progress(&app, "正在读取数据包…", 0, 0);
    let bc = state.source(&path)?;
    let libs = state.libraries.read().unwrap().clone();
    let mut trees = Vec::new();
    let mut cbeta_bound_tree = None;
    for t in classify_trees(&bc) {
        let (group, code) = match &t.group {
            TreeGroup::Cbeta => ("cbeta", String::new()),
            TreeGroup::Html(c) => ("html", c.clone()),
            TreeGroup::Other => ("other", String::new()),
        };
        let bound_as = libs
            .iter()
            .find(|l| same_path(&l.source, &path) && l.kind == group && l.tree == t.id)
            .map(|l| l.id.clone());
        if group == "cbeta" && bound_as.is_some() {
            cbeta_bound_tree = Some(t.id.clone());
        }
        trees.push(TreeChoiceDto {
            id: t.id,
            title: t.title,
            group: group.to_string(),
            code,
            leaves: t.leaves,
            bound_as,
        });
    }
    let default_cbeta_tree = cbeta_bound_tree.or_else(|| {
        trees
            .iter()
            .find(|t| t.group == "cbeta" && t.id == "bulei")
            .or_else(|| trees.iter().find(|t| t.group == "cbeta"))
            .map(|t| t.id.clone())
    });
    Ok(SourceDto {
        path,
        version: bc.version.clone(),
        data_version: bc.data_version(),
        trees,
        default_cbeta_tree,
    })
}

/// Bind a source: the CBETA data with one tree (`cbeta_tree`, or none), and
/// the chosen HTML trees. The CBETA tree is fixed once bound.
#[tauri::command]
pub async fn bind_libraries(
    path: String,
    cbeta_tree: Option<String>,
    html_trees: Vec<String>,
    library_ids: Option<HashMap<String, String>>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<StatusDto, String> {
    let path = path.trim().trim_matches('"').to_string();
    bind_progress(&app, "正在绑定…", 0, 0);
    let bc = state.source(&path)?;
    let choices = classify_trees(&bc);
    {
        let mut guard = state.libraries.write().unwrap();
        let mut libs = guard.clone();
        let ids = library_ids.unwrap_or_default();
        if let Some(tree) = cbeta_tree {
            let t = choices
                .iter()
                .find(|c| c.id == tree && c.group == TreeGroup::Cbeta)
                .ok_or_else(|| format!("{} 不是 CBETA 的目录树", tree))?;
            // The tree is chosen once: the index records where each volume sits
            // in it. To use another tree, unbind the library and bind it again.
            match libs.iter().find(|l| same_path(&l.source, &path) && l.kind == "cbeta") {
                Some(l) if l.tree != t.id => {
                    return Err(format!(
                        "这个数据包的 CBETA 已按「{}」绑定，不能更换目录树。如需更换，请先解除绑定再重新绑定。",
                        l.title
                    ))
                }
                Some(_) => {}
                None => {
                    let id = self::library_id(ids.get(&t.id).map(String::as_str), "cbeta", &libs)?;
                    libs.push(Library {
                        id,
                        kind: "cbeta".into(),
                        title: t.title.clone(),
                        source: path.clone(),
                        tree: t.id.clone(),
                        exts: Vec::new(),
                        max_mb: 0,
                        writable: false,
                        remote: String::new(),
            ..Default::default()
                    });
                }
            }
        }
        for tree in html_trees {
            let t = choices
                .iter()
                .find(|c| c.id == tree)
                .ok_or_else(|| format!("没有这个目录树：{}", tree))?;
            let code = match &t.group {
                TreeGroup::Html(c) => c.clone(),
                _ => return Err(format!("{} 不是 HTML 知识库", t.title)),
            };
            if libs.iter().any(|l| same_path(&l.source, &path) && l.kind == "html" && l.tree == t.id) {
                continue;
            }
            let id = self::library_id(ids.get(&t.id).map(String::as_str), &code.to_ascii_lowercase(), &libs)?;
            libs.push(Library {
                id,
                kind: "html".into(),
                title: t.title.clone(),
                source: path.clone(),
                tree: t.id.clone(),
                exts: Vec::new(),
                max_mb: 0,
                writable: false,
                remote: String::new(),
            ..Default::default()
            });
        }
        *guard = libs;
    }
    state.save_registry()?;
    // titles follow the tree
    let ids: Vec<String> = state
        .libraries
        .read()
        .unwrap()
        .iter()
        .filter(|l| same_path(&l.source, &path))
        .map(|l| l.id.clone())
        .collect();
    let mut titles = state.titles.write().unwrap();
    for id in ids {
        titles.remove(&id);
    }
    drop(titles);
    Ok(status_of(&state))
}

pub(crate) fn unbind_library_inner(state: &AppState, id: &str, delete_local: bool) -> Result<StatusDto, String> {
    // Resolve first: `id` may be an old fallback, and an unknown or unsafe id
    // must never reach the `repos/<id>` join (see `repo_dir`). Unbinding an
    // already-gone library stays a no-op, as before.
    let Ok(removed) = state.library(id) else { return Ok(status_of(state)) };
    let canonical = removed.id.clone();
    let repo = repo_dir(&state.data_dir, &canonical)?;
    if state.building.lock().unwrap().contains(&canonical) {
        return Err("正在建立这个知识库的索引，请稍后再解除绑定".into());
    }
    let own_lib = removed.kind == "notes";
    let remote_dir = if delete_local
        && removed.kind == "folder"
        && !removed.remote.is_empty()
        && removed.cloned_by_app
        && !removed.source.is_empty()
    {
        Some(PathBuf::from(&removed.source))
    } else {
        None
    };

    // Hold the registry write lock while persisting the candidate list so a failed
    // `libraries.json` write never mutates memory or overwrites a concurrent bind.
    {
        let mut libs = state.libraries.write().unwrap();
        if !libs.iter().any(|l| l.id == canonical) {
            drop(libs);
            return Ok(status_of(state));
        }
        let mut candidate = libs.clone();
        candidate.retain(|l| l.id != canonical);
        state.write_registry(&candidate)?;
        *libs = candidate;
    }

    state.index_queue.lock().unwrap().remove(&canonical);
    state.indexes.write().unwrap().remove(&canonical);
    state.html.write().unwrap().remove(&canonical);
    state.folders.write().unwrap().remove(&canonical);
    state.release_folder_lock(&canonical);
    state.checked_folder_indexes.lock().unwrap().remove(&canonical);
    state.zims.write().unwrap().remove(&canonical);
    state.zim_title_stores.write().unwrap().remove(&canonical);
    state.notes.write().unwrap().remove(&canonical);
    let _ = state.history.remove_lib(&canonical);
    if own_lib {
        let _ = state.props.remove_lib(&canonical);
        let _ = state.ai_chat.remove_lib(&canonical);
        // the notes database goes for good, and with it its deleted snapshots
        let _ = state.snapshots.remove_lib(&canonical);
    }
    state.titles.write().unwrap().remove(&canonical);
    if repo.exists() {
        let mut protected_sources: Vec<String> = Vec::new();
        if !own_lib && !removed.source.trim().is_empty() {
            protected_sources.push(smart_library_core::instance_lock::canonical_path_key(Path::new(&removed.source)));
        }
        for other in state.libraries.read().unwrap().iter() {
            if !other.source.trim().is_empty() {
                protected_sources.push(smart_library_core::instance_lock::canonical_path_key(Path::new(&other.source)));
            }
        }
        let overlaps_any = |candidate: &Path| {
            let key = smart_library_core::instance_lock::canonical_path_key(candidate);
            protected_sources.iter().any(|src_key| {
                src_key == &key
                    || src_key.starts_with(&format!("{}/", key))
                    || key.starts_with(&format!("{}/", src_key))
            })
        };
        if overlaps_any(&repo) {
            // Never delete a bound source directory (or a child entry such as `index`
            // that overlaps a bound source) during unbind; only remove non-overlapping
            // app-owned cache artifacts.
            let idx_dir = repo.join("index");
            if idx_dir.exists() && !overlaps_any(&idx_dir) {
                let _ = std::fs::remove_dir_all(&idx_dir);
            }
            for name in [
                "titles.bin",
                "titles.db",
                "zim.bin",
                smart_library_core::node_id::VIRTUAL_TREE_FILE,
            ] {
                let item = repo.join(name);
                if item.exists() && !overlaps_any(&item) {
                    let _ = std::fs::remove_file(&item);
                }
            }
        } else {
            let _ = std::fs::remove_dir_all(&repo);
        }
    }
    if let Some(local_dir) = remote_dir {
        if local_dir.is_dir() {
            smart_library_core::git_package::remove_dir_all_force(&local_dir)
                .map_err(|e| format!("已解除绑定，但删除本地数据失败：{}", e))?;
        }
    }
    Ok(status_of(state))
}

/// Remove a library; its index is derived data and is deleted.
/// For remote git libraries, `delete_local` can optionally remove the cloned local directory.
#[tauri::command]
pub async fn unbind_library(id: String, delete_local: Option<bool>, state: State<'_, AppState>) -> Result<StatusDto, String> {
    unbind_library_inner(&state, &id, delete_local.unwrap_or(false))
}

/// Check a folder before it is linked.
#[derive(Serialize)]
pub struct FolderDto {
    pub(crate) path: String,
    pub(crate) name: String,
    pub(crate) id: Option<String>,
    /// why it cannot be linked, if so
    pub(crate) conflict: Option<String>,
}

#[tauri::command]
pub async fn inspect_folder(path: String, state: State<'_, AppState>) -> Result<FolderDto, String> {
    let canon = folder::canonical(&path)?;
    let libs = state.libraries.read().unwrap().clone();
    let existing: Vec<&str> = libs.iter().filter(|l| l.kind == "folder").map(|l| l.source.as_str()).collect();
    let meta = folder::read_library_meta(Path::new(&canon));
    let fallback_name = Path::new(&canon).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| canon.clone());
    Ok(FolderDto {
        name: meta.title.unwrap_or(fallback_name),
        id: meta.id.filter(|id| is_valid_library_id(id) && !id_taken(&libs, id, None)),
        conflict: folder::conflict(&existing, &canon),
        path: canon,
    })
}

/// Link a folder as a library. `exts`: suffixes separated by commas or
/// spaces; `max_mb`: size limit, 0 for none; `writable`: read-write mode (the
/// window has asked the user to accept the rules first).
#[tauri::command]
pub async fn add_folder(
    path: String,
    title: Option<String>,
    exts: String,
    max_mb: u64,
    writable: Option<bool>,
    library_id: Option<String>,
    state: State<'_, AppState>,
) -> Result<StatusDto, String> {
    let canon = folder::canonical(&path)?;
    let writable_flag = writable.unwrap_or(false);
    let mut pending_folder_lock = None;
    if writable_flag {
        // Read-write mode can create, move and delete files: verify the folder
        // is actually writable and not already mounted writable by another instance.
        check_dir_writable(Path::new(&canon))?;
        pending_folder_lock = Some(smart_library_core::instance_lock::acquire_path_lock(
            "folder",
            Path::new(&canon),
            "可写文件夹知识库",
        )?);
    }
    let exts = FolderFilter::parse_exts(&exts);
    if exts.is_empty() {
        return Err("请至少填写一种文件后缀".into());
    }
    let new_id = {
        let mut libs = state.libraries.write().unwrap();
        let existing: Vec<&str> = libs.iter().filter(|l| l.kind == "folder").map(|l| l.source.as_str()).collect();
        if let Some(c) = folder::conflict(&existing, &canon) {
            return Err(c);
        }
        let meta = folder::read_library_meta(Path::new(&canon));
        let default_name = Path::new(&canon).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "folder".into());
        let preferred_id = library_id
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| meta.id.as_deref().filter(|id| is_valid_library_id(id) && !id_taken(&libs, id, None)));
        let id = self::library_id(preferred_id, "folder", &libs)?;
        let requested_title = title.as_deref().map(str::trim).filter(|t| !t.is_empty());
        let chosen_title = requested_title
            .map(String::from)
            .or_else(|| meta.title.clone())
            .unwrap_or_else(|| default_name.clone());
        let custom_title = requested_title.is_some_and(|t| t != default_name && meta.title.as_deref() != Some(t));
        libs.push(Library {
            id: id.clone(),
            kind: "folder".into(),
            title: chosen_title,
            source: canon,
            tree: String::new(),
            exts,
            max_mb,
            writable: writable.unwrap_or(false),
            remote: String::new(),
            custom_title,
            ..Default::default()
        });
        id
    };
    state.save_registry()?;
    if let Some(lock) = pending_folder_lock {
        state.folder_locks.lock().unwrap().insert(new_id.clone(), lock);
    }
    if let Ok(l) = state.library(&new_id) {
        prepare_writable_folder(&state, &l);
    }
    Ok(status_of(&state))
}

#[tauri::command]
pub async fn set_folder_filter(id: String, exts: String, max_mb: u64, state: State<'_, AppState>) -> Result<StatusDto, String> {
    let exts = FolderFilter::parse_exts(&exts);
    if exts.is_empty() {
        return Err("请至少填写一种文件后缀".into());
    }
    state.edit_library_source(&id, |_, l| {
        if l.kind != "folder" {
            return Err("只有文件夹知识库可以修改收录规则".into());
        }
        if l.exts == exts && l.max_mb == max_mb {
            return Ok(false);
        }
        l.exts = exts;
        l.max_mb = max_mb;
        Ok(true)
    })?;
    Ok(status_of(&state))
}

/// Move or upgrade a binding to a new location (or reload an in-place updated
/// package for CBETA/HTML/ZIM), preserving its library ID and all personal data.
/// When `relink_siblings` is true for CBETA/HTML, other bound libraries from the
/// same old bookcase whose trees exist in the new package are upgraded together.
#[tauri::command]
pub async fn relink_library(
    id: String,
    path: String,
    relink_siblings: Option<bool>,
    state: State<'_, AppState>,
) -> Result<StatusDto, String> {
    relink_library_inner(&state, &id, &path, relink_siblings.unwrap_or(false))?;
    Ok(status_of(&state))
}

pub(crate) fn relink_library_inner(
    state: &AppState,
    id: &str,
    path: &str,
    relink_siblings: bool,
) -> Result<Vec<String>, String> {
    let original = state.library(id)?;
    let path = match original.kind.as_str() {
        "notes" => return Err("内部知识库没有可更改的资料源路径".into()),
        "folder" => folder::canonical(path)?,
        _ => {
            let path = std::fs::canonicalize(path.trim().trim_matches('"')).map_err(|e| e.to_string())?;
            folder::strip_win_prefix(&path.to_string_lossy())
        }
    };
    let in_place = same_path(&path, &original.source);
    if in_place && original.kind == "folder" {
        return Ok(Vec::new());
    }
    let mut new_folder_lock = None;
    let (bookcase, available_trees) = match original.kind.as_str() {
        "folder" => {
            if !original.remote.is_empty() {
                git_cmds::validate_relinked_repo(state, &path, &original.remote)?;
            }
            if original.writable {
                new_folder_lock = Some(smart_library_core::instance_lock::acquire_path_lock(
                    "folder",
                    Path::new(&path),
                    "可写文件夹知识库",
                )?);
            }
            (None, Vec::new())
        }
        "zim" => {
            if let Some(error) = zim_probe_error(&path) { return Err(error); }
            (None, Vec::new())
        }
        "cbeta" | "html" => {
            let bookcase = Arc::new(open_bookcase_at(&path)?);
            let trees = classify_trees(&bookcase);
            let matches = trees.iter().any(|tree| {
                tree.id == original.tree
                    && matches!((&*original.kind, &tree.group), ("cbeta", TreeGroup::Cbeta) | ("html", TreeGroup::Html(_)))
            });
            if !matches { return Err("新位置的数据包缺少这个知识库正在使用的目录".into()); }
            (Some(bookcase), trees)
        }
        _ => return Err("这种知识库没有可更改的资料源路径".into()),
    };

    // Determine which libraries to relink (primary + optional compatible siblings sharing the same bookcase)
    let mut targets: Vec<String> = vec![original.id.clone()];
    if relink_siblings && matches!(original.kind.as_str(), "cbeta" | "html") {
        let building = state.building.lock().unwrap();
        let libs = state.libraries.read().unwrap();
        for other in libs.iter() {
            if other.id == original.id || building.contains(&other.id) {
                continue;
            }
            if !matches!(other.kind.as_str(), "cbeta" | "html") || !same_path(&other.source, &original.source) {
                continue;
            }
            let has_tree = available_trees.iter().any(|tree| {
                tree.id == other.tree
                    && matches!((&*other.kind, &tree.group), ("cbeta", TreeGroup::Cbeta) | ("html", TreeGroup::Html(_)))
            });
            if !has_tree {
                continue;
            }
            let conflicts = !in_place
                && libs.iter().any(|l| {
                    l.id != other.id
                        && !targets.contains(&l.id)
                        && l.kind == other.kind
                        && l.tree == other.tree
                        && same_path(&l.source, &path)
                });
            if !conflicts {
                targets.push(other.id.clone());
            }
        }
    }

    for tid in &targets {
        let is_primary = tid == &original.id;
        state.edit_library_source(tid, |libraries, current| {
            if is_primary
                && (current.source != original.source || current.kind != original.kind || current.tree != original.tree)
            {
                return Err("资料源设置已变化，请重新打开此对话框".into());
            }
            if current.kind == "folder" {
                let existing = libraries
                    .iter()
                    .filter(|l| l.kind == "folder" && l.id != *tid)
                    .map(|l| l.source.as_str())
                    .collect::<Vec<_>>();
                if let Some(error) = folder::conflict(&existing, &path) { return Err(error); }
            } else if !in_place
                && libraries
                    .iter()
                    .any(|l| l.id != *tid && l.kind == current.kind && l.tree == current.tree && same_path(&l.source, &path))
            {
                return Err("新位置的这份资料已经绑定为其他知识库".into());
            }
            current.source = path.clone();
            if current.kind == "folder" && !current.remote.is_empty() {
                current.cloned_by_app = false;
            }
            Ok(true)
        })?;
        if in_place {
            // In-place package replacement: `old.source == current.source`, so also
            // explicitly drop package caches that `edit_library_source` only clears on path change.
            state.html.write().unwrap().remove(tid);
            state.zims.write().unwrap().remove(tid);
            state.zim_title_stores.write().unwrap().remove(tid);
            state.cbeta_nav_ids.write().unwrap().remove(tid);
            let _ = std::fs::remove_file(state.titles_cache_path(tid));
            let _ = std::fs::remove_file(state.zim_cache_path(tid));
            let _ = std::fs::remove_file(state.zim_titles_db_path(tid));
        }
    }

    if let Some(lock) = new_folder_lock {
        state.folder_locks.lock().unwrap().insert(original.id.clone(), lock);
    }
    if let Some(bookcase) = bookcase {
        state.sources.write().unwrap().insert(path, bookcase);
    }
    if original.kind == "folder" {
        let sync = state.sync_folder_library_identity(&original.id)?;
        if let Some(first) = targets.first_mut() {
            *first = sync.new_id;
        }
    }
    for tid in &targets {
        state.migrate_library_node_ids(tid);
    }
    Ok(targets)
}

/// Verify that the folder exists and the current process can create files in it.
pub(crate) fn check_dir_writable(dir: &Path) -> Result<(), String> {
    if !dir.is_dir() {
        return Err(format!("找不到文件夹：{}", dir.display()));
    }
    let probe = dir.join(format!(
        ".smart-library-write-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .map_err(|e| format!("该文件夹没有写入权限，无法切换为读写模式：{}（{}）", dir.display(), e))?;
    let _ = std::fs::remove_file(&probe);
    Ok(())
}

/// Give every node of a read-write folder library an ID of its own in
/// `.meta.json` (the design-spec's "node IDs"): derived from its path when it
/// has none, random when that value is taken. Nothing else changes; the
/// folders it writes are handed to the index as a metadata-only change so the
/// conversion does not look like an external edit. Returns whether anything
/// was written.
pub(crate) fn assign_folder_node_ids(state: &AppState, l: &Library) -> bool {
    if l.kind != "folder" || !l.writable {
        return false;
    }
    let filter = folder::FolderFilter { exts: l.exts.clone(), max_mb: l.max_mb };
    let Ok(f) = FolderLibrary::open(Path::new(&l.source), filter).map(|f| f.with_writable(true)) else {
        return false;
    };
    let dirs = f.all_dirs();
    let refs: Vec<&str> = dirs.iter().map(String::as_str).collect();
    let pre = index_cmds::capture_meta_stamps(state, l, &refs);
    // Carry over any preserved node IDs from a read-only `VirtualTree` so
    // files moved/renamed while read-only keep their exact identity when
    // switching to read-write mode.
    let preferred: HashMap<String, String> = {
        let in_mem = state.virtual_trees.read().unwrap().get(&l.id).cloned();
        let vt = in_mem.unwrap_or_else(|| {
            smart_library_core::node_id::VirtualTree::load(&state.virtual_tree_path(&l.id))
        });
        vt.rel_to_id_map()
    };
    if f.assign_node_ids_with_preferred(&preferred, false).is_ok_and(|r| r.assigned > 0) {
        index_cmds::sync_folder_meta_only(state, l, &pre);
        state.refresh_folder_node_index(l);
        true
    } else {
        state.refresh_folder_node_index(l);
        false
    }
}

/// The same for the folders the focus check found affected (new or lost IDs):
/// only those `.meta.json` files are read, not the whole library.
pub(crate) fn assign_folder_node_ids_in(state: &AppState, l: &Library, dirs: &[String]) -> bool {
    if l.kind != "folder" || !l.writable || dirs.is_empty() {
        return false;
    }
    let filter = folder::FolderFilter { exts: l.exts.clone(), max_mb: l.max_mb };
    let Ok(f) = FolderLibrary::open(Path::new(&l.source), filter).map(|f| f.with_writable(true)) else {
        return false;
    };
    let refs: Vec<&str> = dirs.iter().map(String::as_str).collect();
    let pre = index_cmds::capture_meta_stamps(state, l, &refs);
    if f.assign_node_ids_in(dirs, false).is_ok_and(|r| r.assigned > 0) {
        index_cmds::sync_folder_meta_only(state, l, &pre);
        true
    } else {
        false
    }
}

/// The once-per-launch job for read-write folders. A usable `folder-snapshot.json`
/// (current `SNAPSHOT_VERSION`) is the reference: the focus check finds what
/// changed while the program was closed. Without one — never indexed, or a
/// snapshot of an older format that a rebuild is about to replace — there is no
/// reference point, so the whole library gets one node-ID pass. Also keeps this
/// computer's private files out of the git repository the folder belongs to.
pub(crate) fn startup_writable_folder(state: &AppState, l: &Library) {
    if l.kind != "folder" || !l.writable || !l.remote.is_empty() {
        return;
    }
    if !index_cmds::snapshot_is_current(state, l) {
        assign_folder_node_ids(state, l);
    }
    git_cmds::ensure_private_gitignore(state, &l.source);
}

/// Persist a writable local folder library's `id` and `title` into its root
/// `.meta.json` under `"."`, advancing the index's metadata-only version so
/// the write is not treated as an external edit.
pub(crate) fn persist_folder_library_identity(state: &AppState, l: &Library) {
    if l.kind != "folder" || !l.writable || !l.remote.is_empty() {
        return;
    }
    let Ok(f) = state.folder(l) else {
        return;
    };
    let pre = index_cmds::capture_meta_stamps(state, l, &[""]);
    if f.set_library_identity(Some(&l.id), Some(&l.title)).is_ok_and(|changed| changed) {
        index_cmds::sync_folder_meta_only(state, l, &pre);
    }
}

/// A folder library that just became read-write: record its library identity
/// (`id` and `title`) in root `.meta.json`, give every node an ID of its own
/// (a full pass — there may be no snapshot to rely on), and keep this
/// computer's private files out of the git repository it belongs to.
pub(crate) fn prepare_writable_folder(state: &AppState, l: &Library) {
    if l.kind != "folder" || !l.writable || !l.remote.is_empty() {
        return;
    }
    persist_folder_library_identity(state, l);
    assign_folder_node_ids(state, l);
    git_cmds::ensure_private_gitignore(state, &l.source);
}

/// Switch a folder library between read-only and read-write mode (the window
/// has asked the user to accept the rules before going to read-write).
#[tauri::command]
pub async fn set_folder_writable(id: String, writable: bool, state: State<'_, AppState>) -> Result<StatusDto, String> {
    let mut candidate = {
        let libs = state.libraries.read().unwrap();
        let l = libs.iter().find(|l| l.id == id).ok_or("找不到这个知识库")?;
        if l.kind != "folder" {
            return Err("只有外部文件夹可以切换读写模式".into());
        }
        if !l.remote.is_empty() {
            return Err("远程知识库（Git）目前仅支持只读模式".into());
        }
        l.clone()
    };
    if writable {
        check_dir_writable(Path::new(&candidate.source))?;
        state.acquire_folder_lock(&id, &candidate.source)?;
        candidate.writable = true;
        // Merge sidecar + props.db into `.meta.json` BEFORE flipping `writable`.
        if let Err(e) = state.sidecar_enable(&candidate) {
            state.release_folder_lock(&id);
            return Err(e);
        }
    }
    {
        let mut libs = state.libraries.write().unwrap();
        let l = libs.iter_mut().find(|l| l.id == id).ok_or("找不到这个知识库")?;
        l.writable = writable;
    }
    if !writable {
        state.release_folder_lock(&id);
    }
    state.folders.write().unwrap().remove(&id);
    state.titles.write().unwrap().remove(&id);
    state.stamps.lock().unwrap().retain(|k, _| !k.starts_with(&format!("{}|", id)));
    state.save_registry()?;
    if writable {
        // one-time: every node gets its ID now, so renaming, moving, sharing
        // or a later `.meta.json` restored from a backup keeps the same value
        if let Ok(l) = state.library(&id) {
            prepare_writable_folder(&state, &l);
        }
    }
    Ok(status_of(&state))
}

// ------------------------------------------------------------ internal libraries

/// Acquire an exclusive cross-process/cross-instance lock on `<config_dir>/.registry.lock`.
pub(crate) fn lock_registry_file(config_dir: &Path) -> Result<std::fs::File, String> {
    std::fs::create_dir_all(config_dir).map_err(|e| e.to_string())?;
    let path = config_dir.join(".registry.lock");
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| format!("无法打开知识库注册表锁：{}", e))?;
    f.lock().map_err(|e| format!("获取知识库注册表锁失败：{}", e))?;
    Ok(f)
}

/// Add an internal (read-write) library; `Err` if the name is taken or empty.
pub(crate) fn add_notes_library(state: &AppState, title: &str, requested_id: Option<&str>) -> Result<Library, String> {
    let title = title.trim().to_string();
    if title.is_empty() {
        return Err("请填写知识库名称".into());
    }
    let _reg_lock = lock_registry_file(&state.config_dir)?;
    let lib = {
        let mut libs = state.libraries.write().unwrap();
        // Reload from disk under the registry lock so another running instance's
        // newly created library is visible and its ID / registry entry is never clobbered.
        if state.config_dir.join("libraries.json").is_file() {
            let disk_libs = load_registry(&state.config_dir);
            for dl in disk_libs {
                if !libs.iter().any(|l| l.id == dl.id) {
                    libs.push(dl);
                }
            }
        }
        if libs.iter().any(|l| l.title == title) {
            return Err("已经有同名的知识库".into());
        }
        let id = if let Some(req) = requested_id {
            library_id(Some(req), "notes", &libs)?
        } else {
            let mut candidate = library_id(None, "notes", &libs)?;
            let mut n = 2usize;
            while state.data_dir.join("repos").join(&candidate).join("notes.db").exists()
                || libs.iter().any(|l| l.id == candidate)
            {
                candidate = format!("notes-{n}");
                n += 1;
            }
            candidate
        };
        let lib = Library { id, kind: "notes".into(), title, source: String::new(), tree: String::new(), exts: Vec::new(), max_mb: 0, writable: true, remote: String::new(), ..Default::default() };
        let repo_dir = state.data_dir.join("repos").join(&lib.id);
        let existed_repo = repo_dir.exists();
        if let Err(e) = state.notes(&lib) {
            if !existed_repo {
                let _ = std::fs::remove_dir_all(&repo_dir);
            }
            return Err(e);
        }
        let mut candidate = libs.clone();
        candidate.push(lib.clone());
        if let Err(e) = state.write_registry(&candidate) {
            state.notes.write().unwrap().remove(&lib.id);
            if !existed_repo {
                let _ = std::fs::remove_dir_all(&repo_dir);
            }
            return Err(e);
        }
        *libs = candidate;
        lib
    };
    Ok(lib)
}

/// Create an internal (read-write) library.
#[tauri::command]
pub async fn create_notes_library(title: String, library_id: Option<String>, state: State<'_, AppState>) -> Result<StatusDto, String> {
    add_notes_library(&state, &title, library_id.as_deref())?;
    Ok(status_of(&state))
}

/// Show a library under another name. Only the registry changes: a bound
/// source (a data package, a folder) is not touched.
#[tauri::command]
pub async fn rename_library(id: String, title: String, state: State<'_, AppState>) -> Result<StatusDto, String> {
    let title = title.trim().to_string();
    if title.is_empty() {
        return Err("请填写知识库名称".into());
    }
    let writable_folder_lib = {
        let mut libs = state.libraries.write().unwrap();
        if libs.iter().any(|l| l.id != id && l.title == title) {
            return Err("已经有同名的知识库".into());
        }
        let l = libs.iter_mut().find(|l| l.id == id).ok_or("找不到这个知识库")?;
        l.title = title.clone();
        l.custom_title = true;
        if l.kind == "folder" && l.writable && l.remote.is_empty() {
            Some(l.clone())
        } else {
            None
        }
    };
    if let Some(l) = writable_folder_lib {
        persist_folder_library_identity(&state, &l);
    }
    state.titles.write().unwrap().remove(&id);
    state.save_registry()?;
    Ok(status_of(&state))
}

/// Reorder the registered libraries. Any registered library omitted from `ids`
/// is kept at the end in its existing order.
#[tauri::command]
pub async fn reorder_libraries(ids: Vec<String>, state: State<'_, AppState>) -> Result<StatusDto, String> {
    {
        let mut libs = state.libraries.write().unwrap();
        let mut remaining = std::mem::take(&mut *libs);
        let mut ordered = Vec::with_capacity(remaining.len());
        for id in ids {
            if let Some(pos) = remaining.iter().position(|l| l.id == id) {
                ordered.push(remaining.remove(pos));
            }
        }
        ordered.extend(remaining);
        *libs = ordered;
    }
    state.save_registry()?;
    Ok(status_of(&state))
}
