//! Pending property-index sync records and incremental sync.

use super::*;

pub(super) const PROPS_DIRTY_FILE: &str = "props-dirty.json";

pub(crate) fn path_overlaps_any_bound_source(state: &AppState, candidate: &Path) -> bool {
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

pub(crate) fn check_index_dirs_not_overlapping_sources(state: &AppState, dir: &Path) -> Result<(), String> {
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

    pub(super) fn merge_from(&mut self, older: DirtyEntry) {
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

pub(super) fn load_props_dirty(dir: &Path) -> Vec<(Option<String>, String)> {
    let Ok(bytes) = std::fs::read(dir.join(PROPS_DIRTY_FILE)) else {
        return Vec::new();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

pub(super) fn save_props_dirty(dir: &Path, targets: &[(Option<String>, String)]) {
    if targets.is_empty() {
        clear_props_dirty(dir);
        return;
    }
    if let Ok(bytes) = serde_json::to_vec(targets) {
        let _ = std::fs::write(dir.join(PROPS_DIRTY_FILE), bytes);
    }
}

pub(super) fn clear_props_dirty(dir: &Path) {
    let _ = std::fs::remove_file(dir.join(PROPS_DIRTY_FILE));
}

pub(super) fn merge_prop_targets(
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

pub(super) enum PropSyncDecision {
    Empty,
    Synced(usize),
    NeedsFullRebuild,
}

pub(super) fn try_sync_prop_targets_incremental(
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
