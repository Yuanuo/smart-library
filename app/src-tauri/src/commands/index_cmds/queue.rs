//! Index build queue and worker.

use super::*;

pub(super) const INCREMENTAL_INDEX_MAX_CHANGES: usize = 200;

pub(super) enum IndexSource {
    Cbeta(Arc<Bookcase>),
    Html(Arc<Bookcase>, Arc<HtmlTree>),
    Folder(Arc<FolderLibrary>),
    Notes(Arc<NotesStore>),
    Zim(Arc<Mutex<smart_library_core::zim::Zim>>),
}

impl IndexSource {
    pub(super) fn open(state: &AppState, lib: &Library) -> Result<Self, String> {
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

pub(super) fn emit_index_queue(app: &AppHandle, state: &AppState) {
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

pub(super) fn run_index_queue_worker(app: AppHandle) {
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

pub(super) fn execute_index_build(app: &AppHandle, lib_id: &str, incremental: bool) {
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
