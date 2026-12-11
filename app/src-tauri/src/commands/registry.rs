//! Library registry file, id rules and personal-data re-keying.

use super::*;

/// `libraries.json`; or, the first time, the bookcase of the old single
/// setting (`config.json` / `SMART_LIBRARY_BOOKCASE`) bound with its 部類
/// tree as library `cbeta` (which keeps the existing index).
pub(crate) fn load_registry(config_dir: &Path) -> Vec<Library> {
    if let Ok(s) = std::fs::read_to_string(config_dir.join("libraries.json")) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&s) {
            if let Some(items) = v["libraries"].as_array() {
                // One damaged entry must not discard every other binding, so
                // deserialize each item on its own.
                let mut parsed: Vec<(serde_json::Value, Library)> = Vec::new();
                let mut rejected = 0usize;
                for item in items {
                    match serde_json::from_value::<Library>(item.clone()) {
                        Ok(l) => parsed.push((item.clone(), l)),
                        Err(_) => rejected += 1,
                    }
                }
                for (raw, l) in parsed.iter_mut() {
                    if !l.source.is_empty() {
                        l.source = folder::strip_win_prefix(&l.source);
                    }
                    // Upgrade compatibility: registries saved before `custom_title` existed
                    // lack that field. If a folder library's title already differs from both
                    // its default folder/repo name and any `/.meta.json` title, preserve it as
                    // user-customized so startup identity sync does not overwrite it.
                    let missing_flag = raw
                        .as_object()
                        .is_some_and(|obj| !obj.contains_key("custom_title"));
                    if missing_flag && !l.custom_title && l.kind == "folder" && !l.source.is_empty() {
                        let default_name = if !l.remote.is_empty() {
                            git_cmds::repo_name_from_url(&l.remote)
                        } else {
                            Path::new(&l.source)
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_default()
                        };
                        let meta_title = folder::read_library_meta(Path::new(&l.source)).title;
                        if l.title != default_name && meta_title.as_deref() != Some(l.title.as_str()) {
                            l.custom_title = true;
                        }
                    }
                }
                let mut libs: Vec<Library> = parsed.into_iter().map(|(_, l)| l).collect();
                // A registry file can come from a restored backup or from an older
                // version; `id` is joined into `<data>/repos/<id>` everywhere, so a
                // value like `..` or `C:\…` must never reach the rest of the app.
                // Drop such entries (the original file is kept for the user).
                for l in libs.iter_mut() {
                    let id = l.id.clone();
                    l.id_fallbacks.retain(|fb| fb != &id && is_valid_library_id(fb));
                }
                let before = libs.len();
                libs.retain(|l| is_valid_library_id(&l.id));
                let dropped = rejected + (before - libs.len());
                if dropped > 0 {
                    let original = config_dir.join("libraries.json");
                    let _ = std::fs::copy(&original, config_dir.join("libraries.json.invalid"));
                    eprintln!(
                        "libraries.json: ignored {} entries (invalid format or unsafe id); the original file is kept as libraries.json.invalid",
                        dropped
                    );
                }
                return libs;
            }
        }
    }
    let old = std::fs::read_to_string(config_dir.join("config.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v["bookcase"].as_str().map(|s| s.to_string()))
        .or_else(|| std::env::var("SMART_LIBRARY_BOOKCASE").ok());
    match old {
        Some(source) => vec![Library {
            id: "cbeta".into(),
            kind: "cbeta".into(),
            title: "大藏经 · 部類目錄".into(),
            source,
            tree: "bulei".into(),
            exts: Vec::new(),
            max_mb: 0,
            writable: false,
            remote: String::new(),
            ..Default::default()
        }],
        None => Vec::new(),
    }
}

pub(crate) fn filter_of(l: &Library) -> FolderFilter {
    FolderFilter { exts: l.exts.clone(), max_mb: l.max_mb }
}

/// Libraries whose documents are read as articles (paragraph view).
pub(crate) fn is_article(l: &Library) -> bool {
    l.kind != "cbeta"
}

/// The article of a document of an article-like library.
pub(crate) fn article_of(
    state: &AppState,
    l: &Library,
    path: &str,
    render: Option<&RenderOptions>,
) -> Result<smart_library_core::article::Article, String> {
    if l.kind == "zim" {
        let z = state.zim(l)?;
        let mut z = z.lock().unwrap();
        let i = z.entry_index(path).ok_or("ZIM 文章不存在")?;
        z.article(i, render)
    } else if l.kind == "folder" {
        state.folder(l)?.article(path, render)
    } else if l.kind == "notes" {
        let id: i64 = path.parse().map_err(|_| format!("不是笔记：{}", path))?;
        let note = state.notes(l)?.get(id)?.ok_or("笔记不存在")?;
        Ok(notes::article(&note.content, render))
    } else {
        state.bookcase_of(l)?.article(path, render)
    }
}

pub(crate) fn open_bookcase_at(path: &str) -> Result<Bookcase, String> {
    let p = Path::new(path);
    let source: Box<dyn Source> = if p.is_dir() {
        Box::new(DirSource::open(p)?)
    } else {
        Box::new(ZipSource::open(p)?)
    };
    Bookcase::open(source)
}

pub(crate) fn same_path(a: &str, b: &str) -> bool {
    folder::strip_win_prefix(a)
        .replace('/', "\\")
        .eq_ignore_ascii_case(&folder::strip_win_prefix(b).replace('/', "\\"))
}

pub(crate) fn source_is_missing(lib: &Library) -> bool {
    match lib.kind.as_str() {
        "notes" => false,
        "folder" => !Path::new(&lib.source).is_dir(),
        _ => !Path::new(&lib.source).exists(),
    }
}

pub(crate) fn zim_version(path: &str) -> Result<String, String> {
    let m = std::fs::metadata(path).map_err(|e| e.to_string())?;
    let modified = m.modified().map_err(|e| e.to_string())?.duration_since(std::time::UNIX_EPOCH).map_err(|e| e.to_string())?;
    Ok(format!("{}-{}-{}-content3", m.len(), modified.as_secs(), modified.subsec_nanos()))
}

/// Is this ZIM still there and readable? Header only (see `Zim::probe`), so
/// the window's status call stays fast however large the archive is.
pub(crate) fn zim_probe_error(path: &str) -> Option<String> {
    smart_library_core::zim::Zim::probe(Path::new(path)).err()
}

pub(crate) fn find_library<'a>(libs: &'a [Library], id: &str) -> Option<&'a Library> {
    libs.iter()
        .find(|l| l.id == id)
        .or_else(|| libs.iter().find(|l| l.id_fallbacks.iter().any(|old| old == id)))
}

pub(crate) fn id_taken(libs: &[Library], id: &str, ignore_idx: Option<usize>) -> bool {
    libs.iter().enumerate().any(|(i, l)| {
        Some(i) != ignore_idx
            && (l.id.eq_ignore_ascii_case(id)
                || l.id_fallbacks.iter().any(|old| old.eq_ignore_ascii_case(id)))
    })
}

/// The directory that holds a library's own data, `<data>/repos/<id>`.
/// Validating here means a bad id can never make `join` leave `repos` (on
/// Windows `join` replaces the whole path when the argument is absolute).
pub(crate) fn repo_dir(data_dir: &Path, id: &str) -> Result<PathBuf, String> {
    if !is_valid_library_id(id) {
        return Err(format!("知识库 ID 不合法：{id}"));
    }
    Ok(data_dir.join("repos").join(id))
}

pub(crate) fn is_valid_library_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id.bytes().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && id
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'_')
}

/// `lz`, then `lz-2` … if taken.
pub(crate) fn new_id(base: &str, libs: &[Library]) -> String {
    let base: String = base.to_ascii_lowercase().bytes().filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-' || *c == b'_').map(char::from).take(50).collect();
    let base = base.trim_matches(['-', '_']);
    let base = if base.is_empty() { "lib" } else { base };
    if !id_taken(libs, base, None) {
        return base.to_string();
    }
    (2..).map(|n| format!("{}-{}", base, n)).find(|id| !id_taken(libs, id, None)).unwrap()
}

pub(crate) fn library_id(requested: Option<&str>, fallback: &str, libs: &[Library]) -> Result<String, String> {
    let id = requested.unwrap_or("").trim();
    if id.is_empty() { return Ok(new_id(fallback, libs)); }
    if !is_valid_library_id(id) {
        return Err("知识库 ID 须以小写字母或数字开头，只能包含小写字母、数字、连字符和下划线，最多 64 位".into());
    }
    if id_taken(libs, id, None) { return Err("知识库 ID 已被使用".into()); }
    Ok(id.to_string())
}

#[derive(Debug, Default)]
pub(super) struct LibraryIdentitySync {
    pub id_changed: bool,
    pub new_id: String,
    pub title_changed: bool,
    pub new_title: String,
}

impl AppState {
    /// Expand a set of denied library IDs across every library's current `id` and `id_fallbacks`.
    pub fn expand_denied_libs(&self, denied: &mut HashSet<String>) {
        if denied.is_empty() {
            return;
        }
        let libs = self.libraries.read().unwrap();
        for l in libs.iter() {
            let is_denied = denied.contains(&l.id)
                || l.id_fallbacks.iter().any(|fb| denied.contains(fb));
            if is_denied {
                denied.insert(l.id.clone());
                for fb in &l.id_fallbacks {
                    denied.insert(fb.clone());
                }
            }
        }
    }

    /// Whether any user-owned personal database already holds records under `lib`.
    pub(crate) fn personal_data_exists_for_lib(&self, lib: &str) -> Result<bool, String> {
        Ok(self.props.has_lib(lib)?
            || self.marks.has_lib(lib)?
            || self.snapshots.has_lib(lib)?
            || self.history.has_lib(lib)?
            || self.ai_chat.has_lib(lib)?)
    }

    /// Rekey all five personal databases from `old_id` to `target_id`.
    /// Refuses if `target_id` already has any personal data, and rolls back
    /// previously rekeyed databases if a later one fails.
    pub(crate) fn rekey_personal_dbs(&self, old_id: &str, target_id: &str) -> Result<(), String> {
        if old_id == target_id {
            return Ok(());
        }
        if self.personal_data_exists_for_lib(target_id)? {
            return Err(format!("目标知识库 ID「{target_id}」下已存在个人数据，已跳过自动迁移"));
        }
        self.props.rekey_lib(old_id, target_id)?;
        if let Err(e) = self.marks.rekey_lib(old_id, target_id) {
            let _ = self.props.rekey_lib(target_id, old_id);
            return Err(e);
        }
        if let Err(e) = self.snapshots.rekey_lib(old_id, target_id) {
            let _ = self.marks.rekey_lib(target_id, old_id);
            let _ = self.props.rekey_lib(target_id, old_id);
            return Err(e);
        }
        if let Err(e) = self.history.rekey_lib(old_id, target_id) {
            let _ = self.snapshots.rekey_lib(target_id, old_id);
            let _ = self.marks.rekey_lib(target_id, old_id);
            let _ = self.props.rekey_lib(target_id, old_id);
            return Err(e);
        }
        if let Err(e) = self.ai_chat.rekey_lib(old_id, target_id) {
            let _ = self.history.rekey_lib(target_id, old_id);
            let _ = self.snapshots.rekey_lib(target_id, old_id);
            let _ = self.marks.rekey_lib(target_id, old_id);
            let _ = self.props.rekey_lib(target_id, old_id);
            return Err(e);
        }
        Ok(())
    }

    /// Sync a folder library's ID and default title against its root `/.meta.json`:
    /// - If `/.meta.json` specifies a valid, unused `id` different from `l.id`,
    ///   and no personal data already exists under that target ID, adopt it,
    ///   record the previous ID in `id_fallbacks`, rename `repos/<old>` to
    ///   `repos/<new>`, and mark the index as needing a full rebuild.
    /// - If `/.meta.json` specifies a `title` and the user has not customized the
    ///   library title locally (still matches the default folder/repo name), adopt it.
    pub(super) fn sync_folder_library_identity(&self, id: &str) -> Result<LibraryIdentitySync, String> {
        let current = self.library(id)?;
        if current.kind != "folder" || !Path::new(&current.source).is_dir() {
            return Ok(LibraryIdentitySync {
                new_id: current.id,
                new_title: current.title,
                ..Default::default()
            });
        }
        let meta = folder::read_library_meta(Path::new(&current.source));
        if meta.id.is_none() && meta.title.is_none() {
            return Ok(LibraryIdentitySync {
                new_id: current.id,
                new_title: current.title,
                ..Default::default()
            });
        }

        let mut pending_id_migration: Option<(String, String)> = None;
        let mut sync = LibraryIdentitySync {
            new_id: current.id.clone(),
            new_title: current.title.clone(),
            ..Default::default()
        };
        let mut dirty_registry = false;

        {
            let libs = self.libraries.read().unwrap();
            let Some(idx) = libs.iter().position(|l| l.id == current.id) else {
                return Ok(sync);
            };
            if !self.db_degraded {
                if let Some(target_id) = meta.id.as_deref() {
                    if is_valid_library_id(target_id)
                        && !libs[idx].id.eq_ignore_ascii_case(target_id)
                        && !id_taken(&libs, target_id, Some(idx))
                    {
                        pending_id_migration = Some((libs[idx].id.clone(), target_id.to_string()));
                    }
                }
            }
        }

        struct IdMigrationUndo {
            old_id: String,
            target_id: String,
            prev_fallbacks: Vec<String>,
            rekeyed_dbs: bool,
            prev_denied_libs: Option<Vec<String>>,
            moved_restored_marks: bool,
            moved_lock: bool,
            renamed_repo: bool,
            moved_cache_entries: Vec<String>,
            wrote_rebuild_marker: bool,
        }
        let mut id_undo: Option<IdMigrationUndo> = None;
        let orig_title = current.title.clone();

        if let Some((old_id, target_id)) = pending_id_migration {
            // Do not silently overwrite or merge personal data that already exists
            // under `target_id` (e.g. left behind after unbinding another copy).
            if !self.personal_data_exists_for_lib(&target_id)? {
                let prev_fallbacks = self
                    .libraries
                    .read()
                    .unwrap()
                    .iter()
                    .find(|l| l.id == old_id)
                    .map(|l| l.id_fallbacks.clone())
                    .unwrap_or_default();

                // Migrate user-owned personal data records first and roll back all
                // databases if any single database fails.
                self.rekey_personal_dbs(&old_id, &target_id)?;
                let prev_denied_libs = crate::mcp_server::rekey_denied_lib(&self.config_dir, &old_id, &target_id)
                    .ok()
                    .flatten();
                let moved_restored_marks = self.rekey_restored_marks_override(&old_id, &target_id);

                // Drop cached index / folder / title handles BEFORE renaming `repos/<old_id>`
                // so Windows does not reject the directory rename due to open Tantivy handles.
                self.folders.write().unwrap().remove(&old_id);
                self.folder_node_indexes.write().unwrap().remove(&old_id);
                self.virtual_trees.write().unwrap().remove(&old_id);
                self.titles.write().unwrap().remove(&old_id);
                self.indexes.write().unwrap().remove(&old_id);
                self.dirty.lock().unwrap().remove(&old_id);
                self.dirty_meta.lock().unwrap().remove(&old_id);
                self.checked_folder_indexes.lock().unwrap().remove(&old_id);
                self.sidecar_seen.lock().unwrap().remove(&old_id);
                self.stamps
                    .lock()
                    .unwrap()
                    .retain(|k, _| !k.starts_with(&format!("{}|", old_id)));
                let moved_lock = {
                    let mut locks = self.folder_locks.lock().unwrap();
                    if let Some(lock) = locks.remove(&old_id) {
                        locks.insert(target_id.clone(), lock);
                        true
                    } else {
                        false
                    }
                };

                let old_repo = self.data_dir.join("repos").join(&old_id);
                let new_repo = self.data_dir.join("repos").join(&target_id);
                let mut renamed_repo = false;
                let mut moved_cache_entries: Vec<String> = Vec::new();
                if old_repo.exists() && !new_repo.exists() {
                    let protected_sources: Vec<String> = self
                        .libraries
                        .read()
                        .unwrap()
                        .iter()
                        .filter(|l| !l.source.trim().is_empty())
                        .map(|l| smart_library_core::instance_lock::canonical_path_key(Path::new(&l.source)))
                        .collect();
                    let overlaps_any = |candidate: &Path| {
                        let key = smart_library_core::instance_lock::canonical_path_key(candidate);
                        protected_sources.iter().any(|src_key| {
                            src_key == &key
                                || src_key.starts_with(&format!("{}/", key))
                                || key.starts_with(&format!("{}/", src_key))
                        })
                    };
                    if overlaps_any(&old_repo) {
                        // Never rename a `repos/<old_id>` directory (or any child entry such as
                        // `index`) that overlaps a bound user source; only move non-overlapping
                        // app-owned cache artifacts into `repos/<target_id>`.
                        for name in [
                            "index",
                            "titles.bin",
                            "titles.db",
                            "zim.bin",
                            smart_library_core::node_id::VIRTUAL_TREE_FILE,
                        ] {
                            let src_item = old_repo.join(name);
                            let dst_item = new_repo.join(name);
                            if src_item.exists()
                                && !overlaps_any(&src_item)
                                && !dst_item.exists()
                                && std::fs::create_dir_all(&new_repo).is_ok()
                                && std::fs::rename(&src_item, &dst_item).is_ok()
                            {
                                moved_cache_entries.push(name.to_string());
                            }
                        }
                    } else {
                        if let Some(parent) = new_repo.parent() {
                            let _ = std::fs::create_dir_all(parent);
                        }
                        if std::fs::rename(&old_repo, &new_repo).is_ok() {
                            renamed_repo = true;
                        }
                    }
                }
                let new_index_dir = self.index_dir(&target_id);
                let mut wrote_rebuild_marker = false;
                if new_index_dir.join("smart-library-index.json").exists()
                    && !new_index_dir.join("rebuild-required").exists()
                    && std::fs::write(new_index_dir.join("rebuild-required"), b"id-changed").is_ok()
                {
                    wrote_rebuild_marker = true;
                }

                {
                    let mut libs = self.libraries.write().unwrap();
                    if let Some(idx) = libs.iter().position(|l| l.id == old_id) {
                        if !libs[idx].id_fallbacks.iter().any(|x| x == &old_id) {
                            libs[idx].id_fallbacks.push(old_id.clone());
                        }
                        libs[idx].id_fallbacks.retain(|x| !x.eq_ignore_ascii_case(&target_id));
                        libs[idx].id = target_id.clone();
                        sync.id_changed = true;
                        sync.new_id = target_id.clone();
                        dirty_registry = true;
                    }
                }

                id_undo = Some(IdMigrationUndo {
                    old_id,
                    target_id,
                    prev_fallbacks,
                    rekeyed_dbs: true,
                    prev_denied_libs,
                    moved_restored_marks,
                    moved_lock,
                    renamed_repo,
                    moved_cache_entries,
                    wrote_rebuild_marker,
                });
            }
        }

        if let Some(target_title) = meta.title.as_deref() {
            let mut libs = self.libraries.write().unwrap();
            if let Some(idx) = libs.iter().position(|l| l.id == sync.new_id) {
                let title_taken = libs
                    .iter()
                    .enumerate()
                    .any(|(i, l)| i != idx && l.title == target_title);
                if !libs[idx].custom_title && libs[idx].title != target_title && !title_taken {
                    libs[idx].title = target_title.to_string();
                    sync.title_changed = true;
                    sync.new_title = target_title.to_string();
                    dirty_registry = true;
                }
            }
        }
        if sync.title_changed {
            self.titles.write().unwrap().remove(&sync.new_id);
        }
        if dirty_registry {
            if let Err(e) = self.save_registry() {
                // Roll back in-memory registry, repo rename, locks, and personal DBs
                // so a failed `libraries.json` write never leaves personal data orphaned.
                if let Some(undo) = id_undo {
                    {
                        let mut libs = self.libraries.write().unwrap();
                        if let Some(idx) = libs.iter().position(|l| l.id == undo.target_id) {
                            libs[idx].id = undo.old_id.clone();
                            libs[idx].id_fallbacks = undo.prev_fallbacks;
                            if sync.title_changed {
                                libs[idx].title = orig_title;
                            }
                        }
                    }
                    if undo.wrote_rebuild_marker {
                        let _ = std::fs::remove_file(self.index_dir(&undo.target_id).join("rebuild-required"));
                    }
                    if undo.renamed_repo {
                        let old_repo = self.data_dir.join("repos").join(&undo.old_id);
                        let new_repo = self.data_dir.join("repos").join(&undo.target_id);
                        if new_repo.exists() && !old_repo.exists() {
                            let _ = std::fs::rename(&new_repo, &old_repo);
                        }
                    } else if !undo.moved_cache_entries.is_empty() {
                        let old_repo = self.data_dir.join("repos").join(&undo.old_id);
                        let new_repo = self.data_dir.join("repos").join(&undo.target_id);
                        for name in &undo.moved_cache_entries {
                            let src_item = new_repo.join(name);
                            let dst_item = old_repo.join(name);
                            if src_item.exists() && !dst_item.exists() {
                                let _ = std::fs::rename(&src_item, &dst_item);
                            }
                        }
                        let _ = std::fs::remove_dir(&new_repo);
                    }
                    if undo.moved_lock {
                        let mut locks = self.folder_locks.lock().unwrap();
                        if let Some(lock) = locks.remove(&undo.target_id) {
                            locks.insert(undo.old_id.clone(), lock);
                        }
                    }
                    if let Some(prev_denied) = undo.prev_denied_libs {
                        let _ = crate::mcp_server::restore_denied_libs(&self.config_dir, prev_denied);
                    }
                    if undo.moved_restored_marks {
                        let _ = self.rekey_restored_marks_override(&undo.target_id, &undo.old_id);
                    }
                    if undo.rekeyed_dbs {
                        let _ = self.ai_chat.rekey_lib(&undo.target_id, &undo.old_id);
                        let _ = self.history.rekey_lib(&undo.target_id, &undo.old_id);
                        let _ = self.snapshots.rekey_lib(&undo.target_id, &undo.old_id);
                        let _ = self.marks.rekey_lib(&undo.target_id, &undo.old_id);
                        let _ = self.props.rekey_lib(&undo.target_id, &undo.old_id);
                    }
                } else if sync.title_changed {
                    let mut libs = self.libraries.write().unwrap();
                    if let Some(idx) = libs.iter().position(|l| l.id == sync.new_id) {
                        libs[idx].title = orig_title;
                    }
                }
                return Err(e);
            }
        }
        Ok(sync)
    }
}
