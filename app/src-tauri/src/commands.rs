//! Tauri commands. Each one converts arguments, calls `smart-library-core`
//! and returns plain serializable structs (DTOs).
//!
//! Knowledge libraries (design-spec 9a): the user binds data sources from the
//! tree panel. A bookcase gives one CBETA library (one of its official trees)
//! and any number of HTML libraries (its user-made trees). Each library has
//! its own index under `<app data>/repos/<id>/index`. The registry is
//! `<app config>/libraries.json`.
//!
//! Long work runs in `async` commands, off the window's main thread;
//! building an index runs on its own thread and reports progress with events.

use serde::{Deserialize, Serialize};
use smart_library_core::ai_chat::AiChatStore;
use smart_library_core::bookcase::Bookcase;
use smart_library_core::folder::{self, FolderFilter, FolderLibrary};
use smart_library_core::history::History;
use smart_library_core::marks::{parse_tags, MarkFilter, MarkNew, Marks};
use smart_library_core::props::{self, Dims, Props};
use smart_library_core::library::{classify_trees, HtmlTree, TreeGroup};
use smart_library_core::nav::NavNode;
use smart_library_core::notes::{self, NotesStore};
use smart_library_core::render::RenderOptions;
use smart_library_core::search::{facet_label, locate, snippets, Filter, Hit, MatchMode, SearchIndex, SearchRequest, Within};
use smart_library_core::snapshots::{SnapshotMeta, SnapshotPolicy, SnapshotRecord, SnapshotStore};
use smart_library_core::source::{DirSource, Source, ZipSource};
use smart_library_core::cite::{parse_citations, parse_command};
use smart_library_core::dict::{DictConfig, DictEntryDetail, DictInfo, DictManager, DictSearchResult};
use smart_library_core::titles::{query_words, TitleIndex};
use smart_library_core::toc::TocItem;
use smart_library_core::volume::VolumeText;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use tauri::{AppHandle, Emitter, Manager, State};

/// URL prefix of the `sl` protocol (images of a library): `<prefix><lib>/<path>`.
/// WebView2 on Windows reaches custom protocols as `http://<scheme>.localhost/`.
#[cfg(windows)]
pub const ASSET_PREFIX: &str = "http://sl.localhost/";
#[cfg(not(windows))]
pub const ASSET_PREFIX: &str = "sl://localhost/";

// ------------------------------------------------------------ registry

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Library {
    /// `cbeta`, `lz`, `zb` … (also the index folder name)
    pub id: String,
    /// `cbeta` or `html`
    pub kind: String,
    pub title: String,
    /// path of the bookcase (zip or folder)
    pub source: String,
    /// Tree shown for CBETA/HTML; for ZIM, the optional Wikimedia project ID.
    pub tree: String,
    /// folder libraries: suffixes that are indexed, and the size limit in MB (0 = none)
    #[serde(default)]
    pub exts: Vec<String>,
    #[serde(default)]
    pub max_mb: u64,
    /// folder libraries: linked in read-write mode. Kept here, in the
    /// settings of this computer, never in the folder: whoever clones the
    /// folder must accept the rules again (design-spec 6.5).
    #[serde(default)]
    pub writable: bool,
    /// remote git URL when this folder library is a read-only git clone
    #[serde(default)]
    pub remote: String,
    /// True when the local directory of a remote git library was cloned by this app
    /// (false when binding an existing user-managed local repository).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cloned_by_app: bool,
    /// Previous library IDs kept internally so old personal data (marks,
    /// history, workspace tabs, `smartlib://` links) keeps resolving after a
    /// library adopts a new standard ID from `/.meta.json`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub id_fallbacks: Vec<String>,
    /// True once the user explicitly renamed this library locally.
    #[serde(default)]
    pub custom_title: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowState {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub maximized: bool,
}

type ZimEntry = (String, Arc<Mutex<smart_library_core::zim::Zim>>);

#[derive(Default)]
pub(crate) struct PendingPropIndexSync {
    pub(crate) targets: Vec<(Option<String>, String)>,
    pub(crate) pre_meta_stamps: HashMap<String, Option<(u64, u64)>>,
}

pub struct AppState {
    config_dir: PathBuf,
    data_dir: PathBuf,
    workspace_file: PathBuf,
    window_file: PathBuf,
    window_state: Mutex<Option<WindowState>>,
    settings_lock: Mutex<()>,
    /// Coordinates hot `.smartbak` backups (write lock) against cross-DB
    /// note-delete / trash-restore operations (read lock) so a note can never
    /// disappear from both `notes.db` and `snapshots.db` during a backup.
    pub(crate) backup_gate: Arc<RwLock<()>>,
    /// Serializes read-modify-write appends (folder Markdown append, mindmap clips)
    /// so concurrent appends never overwrite each other.
    pub(crate) doc_write_lock: Mutex<()>,
    /// Process-wide exclusive lock on `<data_dir>` (held from startup until exit).
    data_lock: Mutex<Option<smart_library_core::instance_lock::PathLock>>,
    /// Exclusive locks on mounted read-write external folders, keyed by library ID.
    folder_locks: Mutex<HashMap<String, smart_library_core::instance_lock::PathLock>>,
    pub(crate) libraries: RwLock<Vec<Library>>,
    sources: RwLock<HashMap<String, Arc<Bookcase>>>,
    html: RwLock<HashMap<String, Arc<HtmlTree>>>,
    folders: RwLock<HashMap<String, Arc<FolderLibrary>>>,
    folder_node_indexes: RwLock<HashMap<String, smart_library_core::folder::FolderNodeIndex>>,
    virtual_trees: RwLock<HashMap<String, smart_library_core::node_id::VirtualTree>>,
    cbeta_nav_ids: RwLock<HashMap<String, Arc<smart_library_core::node_id::NavIdMap>>>,
    pending_offline_migrations: RwLock<HashSet<String>>,
    /// Migrated document-tag targets whose index sync was deferred (e.g. while
    /// an index build was already running or after a transient sync failure).
    pub(crate) pending_prop_index_sync: Mutex<HashMap<String, PendingPropIndexSync>>,
    zims: RwLock<HashMap<String, ZimEntry>>,
    notes: RwLock<HashMap<String, Arc<NotesStore>>>,
    /// read-write folder libraries: the stamp of each open file as last read or
    /// saved (`<lib>|<path>`), to notice changes made outside
    stamps: Mutex<HashMap<String, String>>,
    /// Edited folder paths, per library. SQLite notes keep their own index journal.
    dirty: Mutex<HashMap<String, HashSet<String>>>,
    /// Per-library dirty timestamps & pending property targets for unified deferred indexing.
    pub(crate) dirty_meta: Mutex<HashMap<String, index_cmds::DirtyEntry>>,
    /// Folder indexes compared with the source since this process started.
    checked_folder_indexes: Mutex<HashSet<String>>,
    /// the stamp of each read-write folder's `meta.json` as we last wrote or read it
    sidecar_seen: Mutex<HashMap<String, String>>,
    /// writable folder library IDs whose `marks.db` was just restored from `.smartbak`
    /// and must win over stale `.smart-library/meta.json` marks on first load
    restored_marks_wins: Mutex<HashSet<String>>,
    indexes: RwLock<HashMap<String, Arc<SearchIndex>>>,
    /// title quick search, per library (built on first use)
    titles: RwLock<HashMap<String, Arc<TitleIndex>>>,
    /// disk-backed SQLite title stores for large ZIM archives (>= LARGE_ZIM_ENTRIES)
    zim_title_stores: RwLock<HashMap<String, (String, Arc<smart_library_core::zim_titles::ZimTitleStore>)>>,
    /// nav folder -> ancestors, per library, with the stamp it was built for.
    /// Building it walks the whole navigation tree, so it is kept between
    /// property dialogs.
    #[allow(clippy::type_complexity)]
    nav_ancestors: Mutex<HashMap<String, (String, Arc<HashMap<String, Vec<(String, String)>>>)>>,
    /// monotonically increases whenever `titles` changes (used to invalidate book-ref caches)
    titles_version: AtomicU64,
    /// libraries whose title list is being built right now (the window shows
    /// progress on the library node; a second `prepare_titles` does not start
    /// the same work again)
    titles_building: Mutex<HashSet<String>>,
    building: Mutex<HashSet<String>>,
    pub(crate) index_queue: Mutex<index_cmds::IndexQueueState>,
    /// set by `cancel_bind` while the window waits for a long bind (opening a
    /// huge ZIM archive, cloning a Git repository or extracting a Git package);
    /// the operation checks it and gives up
    pub(crate) bind_cancel: Arc<AtomicBool>,
    /// true if `marks.db` or `props.db` failed to open on disk and fell back to in-memory
    db_degraded: bool,
    /// true if `marks.db` failed to open on disk and fell back to in-memory
    pub(crate) marks_degraded: bool,
    /// true if `props.db` failed to open on disk and fell back to in-memory
    pub(crate) props_degraded: bool,
    /// true if `ai_chat.db` failed to open on disk and fell back to in-memory
    pub(crate) ai_chat_degraded: bool,
    /// true if `snapshots.db` failed to open on disk and fell back to in-memory;
    /// destructive operations that rely on durable trash/snapshots must be blocked
    pub(crate) snapshots_degraded: bool,
    history: History,
    marks: Marks,
    /// user properties of nodes (部类, 时域, 人物, 藏经, 典类)
    props: Props,
    ai_chat: AiChatStore,
    pub(crate) snapshots: SnapshotStore,
    dicts: RwLock<Option<DictManager>>,
    dict_importing: Arc<AtomicBool>,
}

fn load_restored_marks_override(data_dir: &Path, libraries: &[Library]) -> HashSet<String> {
    let marker = data_dir.join(smart_library_core::backup::RESTORE_MARKS_MARKER);
    let Ok(raw) = std::fs::read_to_string(&marker) else {
        return HashSet::new();
    };
    let trimmed = raw.trim();
    if trimmed == "*" {
        let ids: HashSet<String> = libraries
            .iter()
            .filter(|l| l.kind == "folder" && l.writable)
            .map(|l| l.id.clone())
            .collect();
        if ids.is_empty() {
            let _ = std::fs::remove_file(&marker);
        } else if let Ok(json) = serde_json::to_vec(&ids.iter().collect::<Vec<_>>()) {
            let _ = std::fs::write(&marker, json);
        }
        return ids;
    }
    match serde_json::from_str::<Vec<String>>(trimmed) {
        Ok(list) => list.into_iter().collect(),
        Err(_) => HashSet::new(),
    }
}

impl AppState {
    pub fn new(config_dir: PathBuf, data_dir: PathBuf) -> Self {
        let _ = std::fs::create_dir_all(&config_dir);
        let _ = std::fs::create_dir_all(&data_dir);
        let libraries = load_registry(&config_dir);
        smart_library_core::dynasty::set_user(&std::fs::read_to_string(config_dir.join("dynasties.txt")).unwrap_or_default());
        smart_library_core::pinyin::set_user(&std::fs::read_to_string(config_dir.join("pinyin.txt")).unwrap_or_default());
        let data_dir_for_history = data_dir.join("history.db");
        // Snapshot pre-nodeId SQLite databases BEFORE opening them so no `init()`
        // schema rewrite or deduplication can alter files prior to backup.
        node_cmds::snapshot_pre_nodeid_backup_if_needed(&config_dir, &data_dir);
        let window_file = data_dir.join("window.json");
        let window_state = std::fs::read_to_string(&window_file)
            .ok()
            .and_then(|s| serde_json::from_str::<WindowState>(&s).ok());
        let mut db_degraded = false;
        let history = History::open(&data_dir_for_history).unwrap_or_else(|e| {
            eprintln!("failed to open history.db: {e}");
            db_degraded = true;
            History::memory().unwrap()
        });
        let mut marks_degraded = false;
        let marks = Marks::open(&data_dir_for_history.with_file_name("marks.db")).unwrap_or_else(|e| {
            eprintln!("failed to open marks.db: {e}");
            db_degraded = true;
            marks_degraded = true;
            Marks::memory().unwrap()
        });
        let mut props_degraded = false;
        let props = Props::open(&data_dir_for_history.with_file_name("props.db")).unwrap_or_else(|e| {
            eprintln!("failed to open props.db: {e}");
            db_degraded = true;
            props_degraded = true;
            Props::memory().unwrap()
        });
        let mut ai_chat_degraded = false;
        let ai_chat = AiChatStore::open(&data_dir_for_history.with_file_name("ai_chat.db")).unwrap_or_else(|e| {
            eprintln!("failed to open ai_chat.db: {e}");
            db_degraded = true;
            ai_chat_degraded = true;
            AiChatStore::memory().unwrap()
        });
        let mut snapshots_degraded = false;
        let snapshots = SnapshotStore::open(&data_dir_for_history.with_file_name("snapshots.db")).unwrap_or_else(|e| {
            eprintln!("failed to open snapshots.db: {e}");
            db_degraded = true;
            snapshots_degraded = true;
            SnapshotStore::memory().unwrap()
        });
        let restored_marks_wins = load_restored_marks_override(&data_dir, &libraries);
        let state = AppState {
            workspace_file: data_dir.join("workspace.json"),
            window_file,
            window_state: Mutex::new(window_state),
            settings_lock: Mutex::new(()),
            backup_gate: Arc::new(RwLock::new(())),
            doc_write_lock: Mutex::new(()),
            data_lock: Mutex::new(None),
            folder_locks: Mutex::new(HashMap::new()),
            config_dir,
            data_dir,
            libraries: RwLock::new(libraries),
            sources: RwLock::new(HashMap::new()),
            html: RwLock::new(HashMap::new()),
            folders: RwLock::new(HashMap::new()),
            folder_node_indexes: RwLock::new(HashMap::new()),
            virtual_trees: RwLock::new(HashMap::new()),
            cbeta_nav_ids: RwLock::new(HashMap::new()),
            pending_offline_migrations: RwLock::new(HashSet::new()),
            pending_prop_index_sync: Mutex::new(HashMap::new()),
            zims: RwLock::new(HashMap::new()),
            notes: RwLock::new(HashMap::new()),
            stamps: Mutex::new(HashMap::new()),
            dirty: Mutex::new(HashMap::new()),
            dirty_meta: Mutex::new(HashMap::new()),
            checked_folder_indexes: Mutex::new(HashSet::new()),
            sidecar_seen: Mutex::new(HashMap::new()),
            restored_marks_wins: Mutex::new(restored_marks_wins),
            indexes: RwLock::new(HashMap::new()),
            titles: RwLock::new(HashMap::new()),
            zim_title_stores: RwLock::new(HashMap::new()),
            nav_ancestors: Mutex::new(HashMap::new()),
            titles_version: AtomicU64::new(1),
            titles_building: Mutex::new(HashSet::new()),
            building: Mutex::new(HashSet::new()),
            index_queue: Mutex::new(index_cmds::IndexQueueState::default()),
            bind_cancel: Arc::new(AtomicBool::new(false)),
            db_degraded,
            marks_degraded,
            props_degraded,
            ai_chat_degraded,
            snapshots_degraded,
            history,
            marks,
            props,
            ai_chat,
            snapshots,
            dicts: RwLock::new(None),
            dict_importing: Arc::new(AtomicBool::new(false)),
        };
        // Sync folder libraries with root `/.meta.json` identity (standard id / title),
        // then run upgrade migration for writable folder properties.
        let startup_libs = state.libraries.read().unwrap().clone();
        for l in startup_libs {
            if l.kind == "folder" && Path::new(&l.source).is_dir() {
                if let Err(e) = state.sync_folder_library_identity(&l.id) {
                    eprintln!("failed to sync folder library identity for {}: {e}", l.id);
                }
            }
        }
        if !state.db_degraded {
            // Idempotently finish any personal-DB rekeying for libraries with fallback IDs.
            let libs = state.libraries.read().unwrap().clone();
            for l in &libs {
                for fb in &l.id_fallbacks {
                    let _ = state.props.rekey_lib(fb, &l.id);
                    let _ = state.marks.rekey_lib(fb, &l.id);
                    let _ = state.snapshots.rekey_lib(fb, &l.id);
                    let _ = state.history.rekey_lib(fb, &l.id);
                    let _ = state.ai_chat.rekey_lib(fb, &l.id);
                }
            }
            for l in libs {
                if l.kind == "folder" && l.writable && l.remote.is_empty() {
                    if let Err(e) = state.migrate_folder_props_to_meta_json(&l) {
                        eprintln!("failed to migrate folder props to .meta.json for {}: {e}", l.id);
                    }
                }
            }
            state.run_startup_node_id_migration();
            state.migrate_node_marks_to_props(None);
        }
        state
    }

    pub(crate) fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    /// Hold the process-wide `<data_dir>` exclusive lock for the lifetime of `AppState`.
    pub fn set_data_lock(&self, lock: smart_library_core::instance_lock::PathLock) {
        *self.data_lock.lock().unwrap() = Some(lock);
    }

    /// Acquire and retain an exclusive lock on a writable external folder library.
    fn acquire_folder_lock(&self, lib_id: &str, source: &str) -> Result<(), String> {
        let key = smart_library_core::instance_lock::canonical_path_key(Path::new(source));
        {
            let locks = self.folder_locks.lock().unwrap();
            if let Some(existing) = locks.get(lib_id) {
                if existing.canonical_key() == key {
                    return Ok(());
                }
            }
        }
        let lock = smart_library_core::instance_lock::acquire_path_lock(
            "folder",
            Path::new(source),
            "可写文件夹知识库",
        )?;
        self.folder_locks.lock().unwrap().insert(lib_id.to_string(), lock);
        Ok(())
    }

    /// Release any exclusive writable-folder lock held for `lib_id`.
    fn release_folder_lock(&self, lib_id: &str) {
        self.folder_locks.lock().unwrap().remove(lib_id);
    }

    pub(crate) fn library(&self, id: &str) -> Result<Library, String> {
        let lib = {
            let libs = self.libraries.read().unwrap();
            find_library(&libs, id)
                .cloned()
                .ok_or_else(|| format!("没有这个知识库：{}", id))?
        };
        self.retry_pending_migration_if_needed(&lib);
        Ok(lib)
    }

    /// An index of this library is being built right now.
    pub(crate) fn is_building(&self, id: &str) -> bool {
        self.building.lock().unwrap().contains(id)
    }

    /// The local folders this program may write to (the startup node-ID pass).
    pub(crate) fn writable_folder_libraries(&self) -> Vec<Library> {
        self.libraries
            .read()
            .unwrap()
            .iter()
            .filter(|l| l.kind == "folder" && l.writable && l.remote.is_empty())
            .cloned()
            .collect()
    }

    pub fn saved_window_state(&self) -> Option<WindowState> {
        self.window_state.lock().unwrap().clone()
    }

    pub fn update_window_state(&self, x: i32, y: i32, width: u32, height: u32, maximized: bool) {
        let mut guard = self.window_state.lock().unwrap();
        if maximized {
            if let Some(prev) = guard.as_mut() {
                prev.maximized = true;
            } else {
                *guard = Some(WindowState { x, y, width, height, maximized: true });
            }
        } else if width >= 400 && height >= 300 {
            *guard = Some(WindowState { x, y, width, height, maximized: false });
        }
    }

    pub fn set_window_maximized(&self, maximized: bool) {
        if let Some(prev) = self.window_state.lock().unwrap().as_mut() {
            prev.maximized = maximized;
        }
    }

    pub fn save_window_state(&self) {
        let state = self.window_state.lock().unwrap().clone();
        if let Some(ws) = state {
            if let Some(dir) = self.window_file.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let tmp = self.window_file.with_extension("json.tmp");
            if let Ok(bytes) = serde_json::to_vec(&ws) {
                if std::fs::write(&tmp, bytes).is_ok() {
                    let _ = std::fs::rename(&tmp, &self.window_file);
                }
            }
        }
    }

    fn source(&self, path: &str) -> Result<Arc<Bookcase>, String> {
        if let Some(bc) = self.sources.read().unwrap().get(path) {
            return Ok(bc.clone());
        }
        let bc = Arc::new(open_bookcase_at(path)?);
        self.sources.write().unwrap().insert(path.to_string(), bc.clone());
        Ok(bc)
    }

    pub(crate) fn bookcase_of(&self, lib: &Library) -> Result<Arc<Bookcase>, String> {
        self.source(&lib.source)
    }

    fn html_tree(&self, lib: &Library) -> Result<Arc<HtmlTree>, String> {
        if let Some(t) = self.html.read().unwrap().get(&lib.id) {
            return Ok(t.clone());
        }
        let bc = self.bookcase_of(lib)?;
        let t = Arc::new(HtmlTree::open(&bc, &lib.tree)?);
        self.html.write().unwrap().insert(lib.id.clone(), t.clone());
        Ok(t)
    }

    /// An external folder library (kind `folder`).
    fn folder(&self, lib: &Library) -> Result<Arc<FolderLibrary>, String> {
        if let Some(f) = self.folders.read().unwrap().get(&lib.id) {
            return Ok(f.clone());
        }
        if lib.writable {
            self.acquire_folder_lock(&lib.id, &lib.source)?;
        }
        let f = Arc::new(FolderLibrary::open(Path::new(&lib.source), filter_of(lib))?.with_writable(lib.writable));
        // Insert into cache BEFORE sidecar_load / queue_folder_property_changes so
        // downstream `index_overlay -> resolve_from_node_id -> folder()` never recurses.
        self.folders.write().unwrap().insert(lib.id.clone(), f.clone());
        if lib.writable {
            let _ = self.sidecar_load(lib); // a bad file leaves what we have
        }
        let _ = self.queue_folder_property_changes(lib, &f);
        Ok(f)
    }


    /// The notes of an internal library (kind `notes`).
    /// The notes library named by the first `/`-separated segment of `position`
    /// (the same rule `create_note_at` uses to pick a library by title), if any.
    pub fn notes_library_for_position(&self, position: &str) -> Option<Library> {
        let first = position.split('/').map(str::trim).find(|part| !part.is_empty())?;
        let libs = self.libraries.read().unwrap();
        libs.iter()
            .find(|l| l.kind == "notes" && l.title.to_lowercase() == first.to_lowercase())
            .cloned()
    }

    fn notes(&self, lib: &Library) -> Result<Arc<NotesStore>, String> {
        if let Some(n) = self.notes.read().unwrap().get(&lib.id) {
            return Ok(n.clone());
        }
        let n = Arc::new(NotesStore::open(&self.data_dir.join("repos").join(&lib.id).join("notes.db"))?);
        if lib.id == smart_library_core::diary::LIBRARY_ID || lib.title == smart_library_core::diary::LIBRARY {
            n.prepare_diary_days()?;
        }
        let mut floor: i64 = 0;
        if let Ok(Some(max_snap_id)) = self.snapshots.max_numeric_doc_id(&lib.id) {
            floor = floor.max(max_snap_id);
        }
        if let Ok(Some(max_mark_id)) = self.marks.max_numeric_doc_id(&lib.id) {
            floor = floor.max(max_mark_id);
        }
        if let Ok(Some(max_ai_id)) = self.ai_chat.max_numeric_doc_id(&lib.id) {
            floor = floor.max(max_ai_id);
        }
        if let Ok(all_props) = self.props.all(&lib.id) {
            for (_, p, _) in all_props {
                if let Ok(id) = p.trim().parse::<i64>() {
                    if id > 0 && !smart_library_core::diary::is_reserved_id(id) {
                        floor = floor.max(id);
                    }
                }
            }
        }
        if floor > 0 {
            let _ = n.raise_id_floor(floor);
        }
        self.notes.write().unwrap().insert(lib.id.clone(), n.clone());
        Ok(n)
    }

    /// Delete the pictures of an internal library that no note has referred to for `older_than`
    /// seconds; how many and how many bytes.
    pub fn sweep_pictures(&self, lib: &Library, older_than: i64) -> Result<(usize, u64), String> {
        if self.snapshots_degraded {
            return Err("快照数据库处于降级模式，已跳过附件清理以防误删快照引用的图片".into());
        }
        let dir = self.attachments_dir(&lib.id);
        let on_disk: Vec<String> = match std::fs::read_dir(&dir) {
            Ok(rd) => rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| smart_library_core::attach::is_name(n)).collect(),
            Err(_) => Vec::new(),
        };
        let protected = self.snapshots.referenced_attachments(&lib.id)?;
        let gone = self.notes(lib)?.sweep_pictures_excluding(older_than, &on_disk, &protected)?;
        let mut bytes = 0u64;
        let mut n = 0usize;
        for name in gone {
            let path = dir.join(&name);
            bytes += std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            if std::fs::remove_file(&path).is_ok() {
                n += 1;
            }
        }
        Ok((n, bytes))
    }

    /// The daily clean-up: pictures unreferenced for 24 hours.
    pub fn sweep_all_pictures(&self) {
        let libs: Vec<Library> = self.libraries.read().unwrap().clone();
        for l in libs.iter().filter(|l| l.kind == "notes") {
            let _ = self.sweep_pictures(l, 24 * 3600);
        }
    }

    fn titles(&self, lib: &Library) -> Result<Arc<TitleIndex>, String> {
        self.titles_with(lib, None)
    }

    /// Build (or reuse) the title list; `progress` is passed to the ZIM open,
    /// which is the slow part of a large archive.
    fn titles_with(&self, lib: &Library, progress: Option<&dyn Fn(usize, usize)>) -> Result<Arc<TitleIndex>, String> {
        if let Some(t) = self.titles.read().unwrap().get(&lib.id) {
            return Ok(t.clone());
        }
        // A bookcase tree or a big ZIM takes a while to turn into titles;
        // both are read again only when the source itself changed.
        // The cache stores folded keys (t2s/variants) and the title rules, so
        // it must also expire when INDEX_VERSION changes; the data version
        // alone does not change when the program's folding tables do.
        let stamp = match lib.kind.as_str() {
            "zim" => zim_version(&lib.source)
                .ok()
                .map(|v| format!("zim:{v}:v{}", smart_library_core::search::INDEX_VERSION)),
            "cbeta" | "html" => self.bookcase_of(lib).ok().map(|bc| {
                format!(
                    "{}:{}:{}:v{}",
                    lib.kind,
                    bc.data_version(),
                    lib.tree,
                    smart_library_core::search::INDEX_VERSION
                )
            }),
            _ => None,
        };
        if let Some(stamp) = &stamp {
            if let Some(mut t) = std::fs::read(self.titles_cache_path(&lib.id))
                .ok()
                .and_then(|b| TitleIndex::restore(&b, stamp))
            {
                t.add_aliases(&self.library_aliases(lib));
                let t = Arc::new(t);
                self.titles.write().unwrap().insert(lib.id.clone(), t.clone());
                self.titles_version.fetch_add(1, Ordering::Relaxed);
                return Ok(t);
            }
        }
        let mut built = if lib.kind == "zim" {
            TitleIndex::zim(&self.zim_with(lib, progress)?.lock().unwrap(), &lib.title)
        } else if lib.kind == "notes" {
            TitleIndex::notes(&self.notes(lib)?.rows()?, &lib.title)
        } else if lib.kind == "folder" {
            let f = self.folder(lib)?;
            let name = Path::new(&lib.source).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            TitleIndex::folder_with_titles(&f.files(), &f.dirs(), &f.dir_titles(), &name)
        } else if lib.kind == "html" {
            TitleIndex::html(&*self.html_tree(lib)?)
        } else {
            TitleIndex::cbeta(&*self.bookcase_of(lib)?, &lib.tree)?
        };
        if let Some(stamp) = &stamp {
            let path = self.titles_cache_path(&lib.id);
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
                let tmp = path.with_extension("bin.tmp");
                if std::fs::write(&tmp, built.store(stamp)).is_ok() {
                    let _ = std::fs::rename(&tmp, &path);
                }
            }
        }
        built.add_aliases(&self.library_aliases(lib));
        let t = Arc::new(built);
        self.titles.write().unwrap().insert(lib.id.clone(), t.clone());
        self.titles_version.fetch_add(1, Ordering::Relaxed);
        Ok(t)
    }

    /// The cached title list of a library (see `TitleIndex::store`).
    fn titles_cache_path(&self, id: &str) -> PathBuf {
        self.data_dir.join("repos").join(id).join("titles.bin")
    }

    /// Where the pictures pasted into the notes of a library are kept.
    pub fn attachments_dir(&self, lib: &str) -> PathBuf {
        self.data_dir.join("repos").join(lib).join("attachments")
    }

    fn index_dir(&self, id: &str) -> PathBuf {
        self.data_dir.join("repos").join(id).join("index")
    }


    fn save_registry(&self) -> Result<(), String> {
        let libs = self.libraries.read().unwrap();
        self.write_registry(&libs)
    }

    fn write_registry(&self, libs: &[Library]) -> Result<(), String> {
        std::fs::create_dir_all(&self.config_dir).map_err(|e| e.to_string())?;
        let json = serde_json::json!({ "libraries": libs });
        let temp = self.config_dir.join("libraries.json.tmp");
        let path = self.config_dir.join("libraries.json");
        std::fs::write(&temp, serde_json::to_string_pretty(&json).unwrap())
            .and_then(|()| std::fs::rename(&temp, &path))
            .map_err(|e| format!("保存知识库设置失败：{}", e))
    }

    /// Source settings change what the derived index can contain. Keep a
    /// marker on disk so a restart cannot reopen an index for the old rules.
    fn edit_library_source(&self, id: &str, update: impl FnOnce(&[Library], &mut Library) -> Result<bool, String>) -> Result<(), String> {
        let building = self.building.lock().unwrap();
        if building.contains(id) {
            return Err("正在建立这个知识库的索引，请完成后再修改资料源设置".into());
        }
        let mut libs = self.libraries.write().unwrap();
        let pos = libs.iter().position(|l| l.id == id).ok_or("找不到这个知识库")?;
        let mut next = libs[pos].clone();
        if !update(&libs, &mut next)? {
            return Ok(());
        }
        let dir = self.index_dir(id);
        let marker = dir.join("rebuild-required");
        let marked = dir.is_dir() && !marker.exists();
        if marked {
            std::fs::write(&marker, b"").map_err(|e| format!("无法标记旧索引：{}", e))?;
        }
        let old = std::mem::replace(&mut libs[pos], next);
        if let Err(e) = self.write_registry(&libs) {
            libs[pos] = old;
            if marked {
                let _ = std::fs::remove_file(&marker);
            }
            return Err(e);
        }
        self.indexes.write().unwrap().remove(id);
        self.folders.write().unwrap().remove(id);
        self.titles.write().unwrap().remove(id);
        self.checked_folder_indexes.lock().unwrap().remove(id);
        if old.source != libs[pos].source {
            self.html.write().unwrap().remove(id);
            self.zims.write().unwrap().remove(id);
            self.zim_title_stores.write().unwrap().remove(id);
            self.cbeta_nav_ids.write().unwrap().remove(id);
            self.sidecar_seen.lock().unwrap().remove(id);
            if !libs.iter().any(|l| l.source == old.source) {
                self.sources.write().unwrap().remove(&old.source);
            }
            let _ = std::fs::remove_file(self.titles_cache_path(id));
            let _ = std::fs::remove_file(self.zim_cache_path(id));
            let _ = std::fs::remove_file(self.zim_titles_db_path(id));
        }
        Ok(())
    }
}


/// Bytes of an image for the `sl` protocol: `<lib>/<path in the bookcase>`.
pub fn asset(state: &AppState, url_path: &str) -> Option<(Vec<u8>, &'static str)> {
    let decoded = percent_decode(url_path);
    let (lib, path) = decoded.split_once('/')?;
    let lib = state.library(lib).ok()?;
    if lib.kind == "zim" {
        let z = state.zim(&lib).ok()?;
        let mut z = z.lock().ok()?;
        let i = z.entry_index(path)?;
        let mime_owned = z.entry_mime(i)?;
        let mime = match mime_owned.as_str() {
            "image/png" => "image/png", "image/jpeg" => "image/jpeg", "image/gif" => "image/gif", "image/webp" => "image/webp", _ => return None,
        };
        return Some((z.read(i).ok()?, mime));
    }
    if lib.kind == "notes" || lib.kind == "folder" {
        // a picture pasted into a note
        let name = path.strip_prefix("attachments/")?;
        let file = if lib.kind == "folder" {
            state.folder(&lib).ok()?.find_picture(name)?
        } else {
            smart_library_core::attach::path_of(&state.attachments_dir(&lib.id), name)?
        };
        return Some((std::fs::read(file).ok()?, smart_library_core::attach::mime_of(name)));
    }
    let bytes = state.bookcase_of(&lib).ok()?.asset(path)?;
    let mime = match path.rsplit('.').next().map(|e| e.to_ascii_lowercase()).as_deref() {
        Some("gif") => "image/gif",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("svg") => "image/svg+xml",
        Some("webp") => "image/webp",
        _ => "application/octet-stream",
    };
    Some((bytes, mime))
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}





#[derive(Serialize, Clone)]
struct ProgressDto {
    lib: String,
    done: usize,
    total: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    stage: Option<String>,
}

mod index_cmds;
pub use index_cmds::*;

#[path = "commands/export_cmds.rs"]
mod export_cmds;
pub use export_cmds::*;

#[path = "commands/git_cmds.rs"]
mod git_cmds;
pub use git_cmds::*;

#[path = "commands/ai_cmds.rs"]
mod ai_cmds;
pub use ai_cmds::*;

#[path = "commands/dict_cmds.rs"]
mod dict_cmds;
pub use dict_cmds::*;

#[path = "commands/backup_cmds.rs"]
mod backup_cmds;
pub use backup_cmds::*;

#[path = "commands/node_cmds.rs"]
mod node_cmds;
pub use node_cmds::*;

mod marks_cmds;
pub use marks_cmds::*;

mod history_cmds;
pub use history_cmds::*;

mod app_cmds;
pub use app_cmds::*;

mod snapshot_cmds;
pub use snapshot_cmds::*;

mod tree_cmds;
pub use tree_cmds::*;

mod reader_cmds;
pub use reader_cmds::*;

mod search_cmds;
pub use search_cmds::*;

mod library_cmds;
pub use library_cmds::*;

mod note_cmds;
pub use note_cmds::*;

mod misc_cmds;
pub use misc_cmds::*;

mod file_cmds;
pub use file_cmds::*;

mod zim_state;

mod sidecar_state;

mod registry;
pub(crate) use registry::*;

#[cfg(test)]
mod library_id_tests;
