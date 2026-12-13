//! Recent / reading-history commands.

use super::*;

#[derive(Serialize)]
pub struct RecentDto {
    lib: String,
    lib_title: String,
    lib_kind: String,
    node_id: String,
    path: String,
    book_id: Option<String>,
    title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_title: Option<String>,
    reverse_path: String,
    lb: Option<String>,
    mode: Option<String>,
    /// unix seconds
    opened: i64,
    visits: i64,
}

#[tauri::command]
pub async fn recent_touch(
    lib: String,
    path: String,
    node_id: Option<String>,
    book_id: Option<String>,
    title: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let lib_id = state.library(&lib).map(|l| l.id).unwrap_or(lib);
    let nid = node_id
        .filter(|s| !s.is_empty())
        .or_else(|| state.resolve_to_node_id(&lib_id, book_id.as_deref(), &path))
        .unwrap_or_default();
    let live_path = if !path.is_empty() {
        path
    } else if !nid.is_empty() {
        state.resolve_from_node_id(&lib_id, &nid).map(|t| t.path).unwrap_or_default()
    } else {
        String::new()
    };
    state.history.touch_node(&lib_id, &nid, &live_path, book_id.as_deref(), &title)
}

#[tauri::command]
pub async fn recent_bump(
    lib: String,
    path: String,
    node_id: Option<String>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let lib_id = state.library(&lib).map(|l| l.id).unwrap_or(lib);
    if let Some(nid) = node_id
        .filter(|s| !s.is_empty())
        .or_else(|| state.resolve_to_node_id(&lib_id, None, &path))
    {
        if state.history.bump_node(&lib_id, &nid)? > 0 {
            return Ok(());
        }
        return state.history.bump_legacy(&lib_id, &path);
    }
    state.history.bump_legacy(&lib_id, &path)
}

#[tauri::command]
pub async fn recent_progress(
    lib: String,
    path: String,
    node_id: Option<String>,
    lb: String,
    mode: Option<String>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let lib_id = state.library(&lib).map(|l| l.id).unwrap_or(lib);
    if let Some(nid) = node_id
        .filter(|s| !s.is_empty())
        .or_else(|| state.resolve_to_node_id(&lib_id, None, &path))
    {
        if state.history.set_progress_node(&lib_id, &nid, &lb, mode.as_deref())? > 0 {
            return Ok(());
        }
        return state.history.set_progress_legacy(&lib_id, &path, &lb, mode.as_deref());
    }
    state.history.set_progress_legacy(&lib_id, &path, &lb, mode.as_deref())
}

#[tauri::command]
pub async fn recent_patch_extra(
    lib: String,
    path: String,
    node_id: Option<String>,
    patch: serde_json::Value,
    title: Option<String>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let lib_id = state.library(&lib).map(|l| l.id).unwrap_or(lib);
    let nid = node_id
        .filter(|s| !s.is_empty())
        .or_else(|| state.resolve_to_node_id(&lib_id, None, &path))
        .unwrap_or_default();
    state.history.patch_extra_node(&lib_id, &nid, &path, &patch, title.as_deref())
}

#[tauri::command]
pub async fn recent_list(filter: Option<String>, limit: Option<usize>, state: State<'_, AppState>) -> Result<Vec<RecentDto>, String> {
    let libs = state.libraries.read().unwrap().clone();
    let rows = state.history.list(filter.as_deref().unwrap_or(""), limit.unwrap_or(300).clamp(1, 2000))?;
    let mut cbeta_nav_cache: HashMap<String, Option<Vec<NodeDto>>> = HashMap::new();
    // documents of libraries that are no longer bound are not listed
    Ok(rows
        .into_iter()
        .filter_map(|e| {
            let l = find_library(&libs, &e.lib)?;
            let nid = if !e.node_id.is_empty() {
                e.node_id.clone()
            } else {
                state.resolve_to_node_id(&l.id, e.book_id.as_deref(), &e.path).unwrap_or_default()
            };
            let live_path = if !nid.is_empty() {
                state.resolve_from_node_id(&l.id, &nid).map(|t| t.path).unwrap_or_else(|| e.path.clone())
            } else {
                e.path.clone()
            };
            let dt = state.resolve_display_title(l, e.book_id.as_deref(), &live_path, &e.title);
            let cached_nav = if l.kind == "cbeta" {
                cbeta_nav_cache
                    .entry(l.id.clone())
                    .or_insert_with(|| navigation_nodes(&state, l).ok())
                    .as_deref()
            } else {
                None
            };
            let reverse_path = state
                .ancestor_titles(l, e.book_id.as_deref(), &live_path, cached_nav)
                .join(" ‹ ");
            Some(RecentDto {
                lib_title: l.title.clone(),
                lib_kind: l.kind.clone(),
                lib: l.id.clone(),
                node_id: nid,
                path: live_path,
                book_id: e.book_id,
                title: dt.title,
                parent_title: dt.parent,
                reverse_path,
                lb: e.lb,
                mode: e.mode,
                opened: e.opened,
                visits: e.visits,
            })
        })
        .collect())
}

/// What was ever opened in a library, to mark it in the tree.
#[derive(Serialize)]
pub struct OpenedDto {
    books: Vec<String>,
    paths: Vec<String>,
}

#[tauri::command]
pub async fn opened_set(lib: String, state: State<'_, AppState>) -> Result<OpenedDto, String> {
    let rows = state.history.opened(&lib)?;
    let mut books: Vec<String> = rows.iter().filter_map(|(_, b)| b.clone()).collect();
    books.sort();
    books.dedup();
    Ok(OpenedDto { books, paths: rows.into_iter().map(|(p, _)| p).collect() })
}

#[tauri::command]
pub async fn recent_remove(lib: String, path: String, node_id: Option<String>, state: State<'_, AppState>) -> Result<(), String> {
    let lib_id = state.library(&lib).map(|l| l.id).unwrap_or(lib);
    if let Some(nid) = node_id
        .filter(|s| !s.is_empty())
        .or_else(|| state.resolve_to_node_id(&lib_id, None, &path))
    {
        if state.history.remove_node(&lib_id, &nid)? > 0 {
            return Ok(());
        }
        return state.history.remove_legacy(&lib_id, &path);
    }
    state.history.remove_legacy(&lib_id, &path)
}

#[tauri::command]
pub async fn recent_clear(state: State<'_, AppState>) -> Result<(), String> {
    state.history.clear()
}
