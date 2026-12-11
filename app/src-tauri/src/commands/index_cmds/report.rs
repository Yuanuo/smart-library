//! Index coverage report and folder document sync.

use super::*;

pub(super) const INDEX_REPORT: &str = "coverage.json";

pub(super) fn read_index_report(dir: &Path) -> Result<Option<Vec<folder::FolderIndexIssue>>, String> {
    match std::fs::read(dir.join(INDEX_REPORT)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|e| e.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

pub(super) fn save_index_report(dir: &Path, issues: &[folder::FolderIndexIssue]) {
    let path = dir.join(INDEX_REPORT);
    let bytes = serde_json::to_vec(issues).expect("index report contains only strings and booleans");
    if let Err(e) = std::fs::write(path, bytes) {
        eprintln!("failed to save index coverage: {e}");
    }
}

pub(crate) fn index_issue_count(dir: &Path) -> usize {
    read_index_report(dir).ok().flatten().map_or(0, |r| r.len())
}

#[tauri::command]
pub async fn index_report(lib: String, state: State<'_, AppState>) -> Result<Option<Vec<folder::FolderIndexIssue>>, String> {
    state.library(&lib)?;
    read_index_report(&state.index_dir(&lib))
}

pub(super) fn sync_folder_documents(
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

pub(crate) fn index_overlay(state: &AppState, l: &Library) -> Result<props::Overlay, String> {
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
