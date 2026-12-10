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

    fn zim(&self, lib: &Library) -> Result<Arc<Mutex<smart_library_core::zim::Zim>>, String> {
        self.zim_with(lib, None)
    }

    /// Open (or reuse) a ZIM. Parsing a big archive takes a while; `progress`
    /// gets `(done, total)` entries while it happens, and what was parsed is
    /// kept on disk so the next open does not parse the archive again.
    fn zim_with(
        &self,
        lib: &Library,
        progress: Option<&dyn Fn(usize, usize)>,
    ) -> Result<Arc<Mutex<smart_library_core::zim::Zim>>, String> {
        let stamp = zim_version(&lib.source)?;
        if let Some((old, z)) = self.zims.read().unwrap().get(&lib.id) {
            if *old == stamp { return Ok(z.clone()); }
        }
        let path = Path::new(&lib.source);
        let is_large = smart_library_core::zim::Zim::probe(path)
            .is_ok_and(|info| info.entries >= smart_library_core::zim::LARGE_ZIM_ENTRIES);
        let z = if is_large {
            smart_library_core::zim::Zim::open_lazy(path)?
        } else {
            let cache = std::fs::read(self.zim_cache_path(&lib.id)).ok();
            match cache.as_deref().and_then(|b| smart_library_core::zim::Zim::restore_cached(path, b, &stamp)) {
                Some(z) => z,
                None => {
                    let z = match progress {
                        Some(cb) => smart_library_core::zim::Zim::open_with(path, |done, total| {
                            cb(done, total);
                            true
                        })?,
                        None => smart_library_core::zim::Zim::open(path)?,
                    };
                    self.write_zim_cache(&lib.id, &z, &stamp);
                    z
                }
            }
        };
        let z = Arc::new(Mutex::new(z));
        self.zims.write().unwrap().insert(lib.id.clone(), (stamp, z.clone()));
        self.titles.write().unwrap().remove(&lib.id);
        self.indexes.write().unwrap().remove(&lib.id);
        Ok(z)
    }

    /// Where the parsed entry table of a ZIM is kept (see `Zim::store_entries`).
    fn zim_cache_path(&self, id: &str) -> PathBuf {
        self.data_dir.join("repos").join(id).join("zim.bin")
    }

    /// Disk-backed SQLite title index for large ZIM archives.
    fn zim_titles_db_path(&self, id: &str) -> PathBuf {
        self.data_dir.join("repos").join(id).join("titles.db")
    }

    fn is_large_zim_lib(&self, lib: &Library) -> bool {
        lib.kind == "zim"
            && smart_library_core::zim::Zim::probe(Path::new(&lib.source))
                .is_ok_and(|info| info.entries >= smart_library_core::zim::LARGE_ZIM_ENTRIES)
    }

    fn zim_title_stamp(&self, lib: &Library) -> Option<String> {
        zim_version(&lib.source)
            .ok()
            .map(|v| format!("zim:{v}:v{}", smart_library_core::search::INDEX_VERSION))
    }

    /// Return an already-built SQLite title store for a large ZIM without blocking to build it.
    pub(crate) fn zim_title_store_if_ready(
        &self,
        lib: &Library,
    ) -> Option<Arc<smart_library_core::zim_titles::ZimTitleStore>> {
        if lib.kind != "zim" {
            return None;
        }
        let stamp = self.zim_title_stamp(lib)?;
        let mut stale = false;
        if let Some((old, s)) = self.zim_title_stores.read().unwrap().get(&lib.id) {
            if *old == stamp {
                return Some(s.clone());
            }
            stale = true;
        }
        if stale {
            self.zim_title_stores.write().unwrap().remove(&lib.id);
        }
        let db_path = self.zim_titles_db_path(&lib.id);
        let store = smart_library_core::zim_titles::ZimTitleStore::open_if_valid(&db_path, &stamp)?;
        let store = Arc::new(store);
        self.zim_title_stores
            .write()
            .unwrap()
            .insert(lib.id.clone(), (stamp, store.clone()));
        Some(store)
    }

    /// Open (or stream-build once on disk) the SQLite title store for a large ZIM.
    fn zim_title_store_with(
        &self,
        lib: &Library,
        progress: Option<&dyn Fn(usize, usize)>,
    ) -> Result<Arc<smart_library_core::zim_titles::ZimTitleStore>, String> {
        let is_current = || {
            self.libraries
                .read()
                .unwrap()
                .iter()
                .any(|l| l.id == lib.id && l.source == lib.source)
        };
        if !is_current() {
            return Err("资料库已解绑或已变更".to_string());
        }
        let stamp = self
            .zim_title_stamp(lib)
            .ok_or_else(|| format!("无法读取 ZIM 版本：{}", lib.source))?;
        let mut stale = false;
        if let Some((old, s)) = self.zim_title_stores.read().unwrap().get(&lib.id) {
            if *old == stamp {
                return Ok(s.clone());
            }
            stale = true;
        }
        if stale {
            // Release the open SQLite handle before `build_from_zim` replaces `titles.db` on Windows.
            self.zim_title_stores.write().unwrap().remove(&lib.id);
        }
        let db_path = self.zim_titles_db_path(&lib.id);
        let store = match smart_library_core::zim_titles::ZimTitleStore::open_if_valid(&db_path, &stamp) {
            Some(s) => s,
            None => smart_library_core::zim_titles::ZimTitleStore::build_from_zim_checked(
                Path::new(&lib.source),
                &db_path,
                &stamp,
                |done, total| {
                    if !is_current() {
                        return false;
                    }
                    if let Some(cb) = progress {
                        cb(done, total);
                    }
                    true
                },
                is_current,
            )?,
        };
        let store = Arc::new(store);
        {
            let libs = self.libraries.read().unwrap();
            let still_current = libs.iter().any(|l| l.id == lib.id && l.source == lib.source);
            if !still_current {
                drop(libs);
                drop(store);
                let _ = std::fs::remove_file(&db_path);
                return Err("资料库已解绑或已变更".to_string());
            }
            self.zim_title_stores
                .write()
                .unwrap()
                .insert(lib.id.clone(), (stamp, store.clone()));
        }
        self.titles_version.fetch_add(1, Ordering::Relaxed);
        Ok(store)
    }

    fn write_zim_cache(&self, id: &str, z: &smart_library_core::zim::Zim, source: &str) {
        let path = self.zim_cache_path(id);
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
            let tmp = path.with_extension("bin.tmp");
            if std::fs::write(&tmp, z.store_entries(source)).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        }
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

    /// A file or folder of a library got another path: what is kept by path
    /// (properties, marks, history, the stamps of open files) follows it, and
    /// the index must see the old documents gone and the new ones there.
    /// `before`: the files it stands for, by their old paths; `title`: the new
    /// title of a renamed file.
    fn after_move(&self, lib: &str, from: &str, to: &str, before: &[String], title: Option<&str>) {
        if from == to {
            if let Some(t) = title {
                let _ = self.marks.rekey(lib, from, to, Some(t));
                let _ = self.history.rekey(lib, from, to, Some(t));
                self.sidecar_sync(lib);
            }
            self.titles.write().unwrap().remove(lib);
            self.mark_dirty(lib, before.iter().cloned());
            return;
        }
        let swap = |p: &str| if p == from { to.to_string() } else { format!("{}{}", to, &p[from.len()..]) };
        if let Some(idx) = self.folder_node_indexes.write().unwrap().get_mut(lib) {
            idx.rekey_rel(from, to);
        }
        let _ = self.props.rekey(lib, from, to);
        let _ = self.marks.rekey(lib, from, to, title);
        let _ = self.history.rekey(lib, from, to, title);
        let _ = self.ai_chat.rekey(lib, from, to, title);
        if let Err(e) = self.snapshots.rekey(lib, from, to) {
            eprintln!("failed to move snapshots for {lib}: {from} -> {to}: {e}");
        }
        self.sidecar_sync(lib);
        self.titles.write().unwrap().remove(lib);
        {
            let mut stamps = self.stamps.lock().unwrap();
            for b in before {
                if let Some(s) = stamps.remove(&format!("{}|{}", lib, b)) {
                    stamps.insert(format!("{}|{}", lib, swap(b)), s);
                }
            }
        }
        self.mark_dirty(lib, before.iter().cloned().chain(before.iter().map(|b| swap(b))));
    }

    /// Write the changed read-write library's properties and marks into its
    /// `.smart-library/meta.json` (only when they differ from the file).
    /// Called after each change; a failure (a folder on a read-only disk …)
    /// does not stop the change, the data stays in our own files.
    fn sidecar_sync(&self, lib: &str) {
        if self.marks_degraded {
            return;
        }
        let Ok(l) = self.library(lib) else { return };
        if l.kind != "folder" || !l.writable {
            return;
        }
        if self.props_degraded {
            // `marks.db` is healthy while `props.db` is degraded: we cannot write
            // `.smart-library/meta.json` without risking dropping props, so record
            // that `marks.db` is newer until `props.db` recovers.
            self.mark_restored_marks_override(&l.id);
            return;
        }
        if self.sidecar_write(&l).is_err() {
            // If writing `.smart-library/meta.json` fails (e.g. file locked or
            // disk temporarily read-only), record that `marks.db` is newer so
            // the next load pushes our marks back instead of letting the stale
            // sidecar wipe them out.
            self.mark_restored_marks_override(&l.id);
        } else {
            self.clear_restored_marks_override(&l.id);
        }
    }

    fn sidecar_write(&self, l: &Library) -> Result<bool, String> {
        if self.marks_degraded || self.props_degraded {
            return Err("本地属性或收藏数据库处于只读降级状态，已跳过同步以保护文件夹元数据".into());
        }
        let props = self.props.all(&l.id)?.into_iter().filter(|(b, _, _)| b.is_empty()).map(|(_, p, d)| (p, d)).collect();
        let marks = self.marks.export_lib(&l.id)?;
        let root = Path::new(&l.source);
        let wrote = smart_library_core::sidecar::write(root, &smart_library_core::sidecar::Sidecar { props, marks })?;
        self.note_sidecar(l);
        Ok(wrote)
    }

    /// The file is as we have it now.
    fn note_sidecar(&self, l: &Library) {
        if let Some(s) = smart_library_core::sidecar::stamp(Path::new(&l.source)) {
            self.sidecar_seen.lock().unwrap().insert(l.id.clone(), s);
        }
    }

    /// The file of a read-write folder replaces what we keep for the library
    /// (it is the copy that travels with the folder).
    fn sidecar_load(&self, l: &Library) -> Result<(), String> {
        let restored_wins = self.restored_marks_wins.lock().unwrap().contains(&l.id);
        let Some(sc) = smart_library_core::sidecar::read(Path::new(&l.source), &l.id)? else {
            if restored_wins && self.sidecar_write(l).is_ok() {
                self.clear_restored_marks_override(&l.id);
            }
            return Ok(());
        };
        let mut props: Vec<(String, String, Dims)> = sc.props.into_iter().map(|(p, d)| (String::new(), p, d)).collect();
        // Preserve (and merge) any unmigrated `props.db` entries whose target path
        // is temporarily missing on disk (e.g. cloud sync still pulling a subdir)
        // so opening the folder does not wipe or overwrite newer local Tags.
        if let Ok(existing_props) = self.props.all(&l.id) {
            let root = Path::new(&l.source);
            for (b, p, d) in existing_props {
                if !b.is_empty() || d.is_empty() {
                    continue;
                }
                let missing_on_disk = if smart_library_core::node_id::is_hashed_node_id(&p) {
                    self.resolve_from_node_id(&l.id, &p)
                        .is_none_or(|t| !root.join(&t.path).exists())
                } else {
                    !root.join(&p).exists()
                };
                if !missing_on_disk {
                    continue;
                }
                if let Some((_, _, side_dims)) = props.iter_mut().find(|(sb, sp, _)| sb.is_empty() && sp == &p) {
                    for (k, v) in d {
                        if k == "tags" {
                            let existing = side_dims.remove("tags").unwrap_or_default();
                            let merged = Self::merge_string_lists(existing, v);
                            if !merged.is_empty() {
                                side_dims.insert(k, merged);
                            }
                        } else {
                            side_dims.entry(k).or_insert(v);
                        }
                    }
                } else {
                    props.push((b, p, d));
                }
            }
        }
        self.props.replace_lib(&l.id, &props)?;
        if restored_wins {
            // A `.smartbak` restore just replaced `marks.db`; preserve the restored
            // bookmarks and sync them back to `.smart-library/meta.json` instead of
            // letting the external folder's pre-restore sidecar wipe them out.
            // Only clear the override marker once the write-back actually succeeds.
            if self.sidecar_write(l).is_ok() {
                self.clear_restored_marks_override(&l.id);
            }
        } else {
            let marks: Vec<_> = sc.marks.into_iter().map(|mut m| { m.lib_title = l.title.clone(); m }).collect();
            self.marks.replace_lib(&l.id, &marks)?;
            self.note_sidecar(l);
        }
        // Immediately migrate any legacy `kind = 'node'` marks imported from an
        // older sidecar into `.meta.json` / `props.db` and sync the search index.
        self.migrate_node_marks_to_props(Some(&l.id));
        Ok(())
    }

    fn mark_restored_marks_override(&self, lib_id: &str) {
        let mut guard = self.restored_marks_wins.lock().unwrap();
        if !guard.insert(lib_id.to_string()) {
            return;
        }
        let marker = self.data_dir.join(smart_library_core::backup::RESTORE_MARKS_MARKER);
        let all: Vec<&String> = guard.iter().collect();
        if let Ok(json) = serde_json::to_vec(&all) {
            let _ = std::fs::write(&marker, json);
        }
    }

    fn rekey_restored_marks_override(&self, old_id: &str, new_id: &str) -> bool {
        let mut guard = self.restored_marks_wins.lock().unwrap();
        if !guard.remove(old_id) {
            return false;
        }
        guard.insert(new_id.to_string());
        let marker = self.data_dir.join(smart_library_core::backup::RESTORE_MARKS_MARKER);
        let all: Vec<&String> = guard.iter().collect();
        if let Ok(json) = serde_json::to_vec(&all) {
            let _ = std::fs::write(&marker, json);
        }
        true
    }

    fn clear_restored_marks_override(&self, lib_id: &str) {
        let mut guard = self.restored_marks_wins.lock().unwrap();
        if !guard.remove(lib_id) {
            return;
        }
        let marker = self.data_dir.join(smart_library_core::backup::RESTORE_MARKS_MARKER);
        if guard.is_empty() {
            let _ = std::fs::remove_file(&marker);
        } else {
            let remaining: Vec<&String> = guard.iter().collect();
            if let Ok(json) = serde_json::to_vec(&remaining) {
                let _ = std::fs::write(&marker, json);
            }
        }
    }

    fn merge_string_lists(primary: Vec<String>, secondary: Vec<String>) -> Vec<String> {
        let mut out = primary;
        for v in secondary {
            let trimmed = v.trim();
            if !trimmed.is_empty() && !out.iter().any(|x| x == trimmed) {
                out.push(trimmed.to_string());
            }
        }
        out
    }

    fn library_aliases(&self, lib: &Library) -> HashMap<(String, String), Vec<String>> {
        let raw = self.props.all_aliases(&lib.id).unwrap_or_default();
        let mut all: HashMap<(String, String), Vec<String>> = HashMap::new();
        for ((b, p), names) in raw {
            let key = if b.is_empty() && !p.is_empty() && lib.kind != "notes" {
                self.resolve_from_node_id(&lib.id, &p)
                    .map(|t| (t.book_id.unwrap_or_default(), t.path))
                    .unwrap_or((b, p))
            } else {
                (b, p)
            };
            let entry = all.entry(key).or_default();
            *entry = Self::merge_string_lists(std::mem::take(entry), names);
        }
        if lib.kind == "folder" {
            if let Ok(f) = self.folder(lib) {
                for (rel, meta_aliases) in f.all_dir_meta_aliases() {
                    let key = (String::new(), rel);
                    let local = all.remove(&key).unwrap_or_default();
                    let merged = Self::merge_string_lists(meta_aliases, local);
                    if !merged.is_empty() {
                        all.insert(key, merged);
                    }
                }
            }
        }
        all
    }

    fn folder_node_aliases(&self, l: &Library, book_id: Option<&str>, path: &str) -> Vec<String> {
        let by_id = self
            .resolve_to_node_id(&l.id, book_id, path)
            .and_then(|nid| self.props.aliases_by_id(&l.id, &nid).ok())
            .unwrap_or_default();
        let by_path = self.props.aliases(&l.id, book_id, path).unwrap_or_default();
        let local = Self::merge_string_lists(by_id, by_path);
        if l.kind == "folder" {
            let meta = self.folder(l).map(|f| f.dir_meta_own_aliases(path)).unwrap_or_default();
            Self::merge_string_lists(meta, local)
        } else {
            local
        }
    }

    /// Merge any `props.db` entries (dims including `tags`, plus `aliases`) of
    /// a writable folder library into the corresponding `.meta.json` files and
    /// clear each migrated entry from `props.db` only after its `.meta.json`
    /// write succeeds. User-level marks (`marks.db`) stay in `marks.db` / sidecar.
    fn migrate_folder_props_to_meta_json(&self, l: &Library) -> Result<usize, String> {
        if self.db_degraded || l.kind != "folder" || !l.writable {
            return Ok(0);
        }
        let entries: Vec<(String, Dims)> = self
            .props
            .all(&l.id)?
            .into_iter()
            .filter(|(b, _, d)| b.is_empty() && !d.is_empty())
            .map(|(_, p, d)| (p, d))
            .collect();
        let alias_entries: Vec<(String, Vec<String>)> = self
            .props
            .all_aliases(&l.id)?
            .into_iter()
            .filter(|((b, _), names)| b.is_empty() && !names.is_empty())
            .map(|((_, p), names)| (p, names))
            .collect();
        if entries.is_empty() && alias_entries.is_empty() {
            return Ok(0);
        }
        let filter = folder::FolderFilter {
            exts: l.exts.clone(),
            max_mb: l.max_mb,
        };
        let f = FolderLibrary::open(Path::new(&l.source), filter)?.with_writable(true);
        let mut migrated_paths = Vec::new();
        for (raw_key, dims) in entries {
            let rel = if !raw_key.is_empty() && smart_library_core::node_id::is_hashed_node_id(&raw_key) {
                self.resolve_from_node_id(&l.id, &raw_key)
                    .map(|t| t.path)
                    .unwrap_or_else(|| raw_key.clone())
            } else {
                raw_key.clone()
            };
            let Ok(target) = f.abs(&rel) else {
                continue;
            };
            if !target.exists() {
                // Target file/dir may be temporarily missing (e.g. cloud sync still
                // pulling a subfolder); keep the `props.db` entry intact so metadata
                // is not permanently lost.
                continue;
            }
            let mut merged = f.dir_meta_own_dims(&rel);
            for (k, v) in dims {
                if k == "tags" {
                    let existing = merged.remove("tags").unwrap_or_default();
                    let unioned = Self::merge_string_lists(existing, v);
                    if !unioned.is_empty() {
                        merged.insert(k, unioned);
                    }
                } else {
                    merged.entry(k).or_insert(v);
                }
            }
            f.set_dir_meta_dims(&rel, &merged)?;
            self.props.set(&l.id, None, &raw_key, &Dims::new())?;
            migrated_paths.push(rel);
        }
        let mut migrated_aliases = false;
        for (raw_key, aliases) in alias_entries {
            let rel = if !raw_key.is_empty() && smart_library_core::node_id::is_hashed_node_id(&raw_key) {
                self.resolve_from_node_id(&l.id, &raw_key)
                    .map(|t| t.path)
                    .unwrap_or_else(|| raw_key.clone())
            } else {
                raw_key.clone()
            };
            let Ok(target) = f.abs(&rel) else {
                continue;
            };
            if !target.exists() {
                // Keep aliases in `props.db` when the target is temporarily absent.
                continue;
            }
            let merged = Self::merge_string_lists(f.dir_meta_own_aliases(&rel), aliases);
            f.set_dir_meta_aliases(&rel, &merged)?;
            self.props.set_aliases(&l.id, None, &raw_key, &[])?;
            if !migrated_paths.iter().any(|p| p == &rel) {
                migrated_paths.push(rel);
            }
            migrated_aliases = true;
        }
        if !migrated_paths.is_empty() || migrated_aliases {
            let _ = self.sidecar_write(l);
        }
        if migrated_aliases {
            self.titles.write().unwrap().remove(&l.id);
        }
        if !migrated_paths.is_empty() {
            let dir = self.index_dir(&l.id);
            if dir.join("smart-library-index.json").exists() {
                self.mark_dirty(
                    &l.id,
                    f.files()
                        .into_iter()
                        .filter(|file| migrated_paths.iter().any(|p| index_cmds::file_at_path(&file.rel, p)))
                        .map(|file| file.rel),
                );
            }
        }
        Ok(migrated_paths.len())
    }

    /// A folder library has just become read-write: what its file has and what
    /// we kept so far are put together, migrated into `.meta.json`, and the
    /// sidecar file is written.
    fn sidecar_enable(&self, l: &Library) -> Result<(), String> {
        let mut imported_props = false;
        if let Some(sc) = smart_library_core::sidecar::read(Path::new(&l.source), &l.id)? {
            for (p, d) in sc.props {
                if self.props.get(&l.id, None, &p)?.is_empty() {
                    self.props.set(&l.id, None, &p, &d)?;
                    imported_props = true;
                }
            }
            let marks: Vec<_> = sc.marks.into_iter().map(|mut m| { m.lib_title = l.title.clone(); m }).collect();
            self.marks.merge_lib(&l.id, &marks)?;
        }
        let migrated = self.migrate_folder_props_to_meta_json(l)?;
        self.sidecar_write(l)?;
        if imported_props && migrated == 0 {
            if let Ok(f) = self.folder(l) {
                let _ = self.queue_folder_property_changes(l, &f);
            }
        }
        Ok(())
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

/// `libraries.json`; or, the first time, the bookcase of the old single
/// setting (`config.json` / `SMART_LIBRARY_BOOKCASE`) bound with its 部類
/// tree as library `cbeta` (which keeps the existing index).
fn load_registry(config_dir: &Path) -> Vec<Library> {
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

fn filter_of(l: &Library) -> FolderFilter {
    FolderFilter { exts: l.exts.clone(), max_mb: l.max_mb }
}

/// Libraries whose documents are read as articles (paragraph view).
fn is_article(l: &Library) -> bool {
    l.kind != "cbeta"
}

/// The article of a document of an article-like library.
fn article_of(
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

fn open_bookcase_at(path: &str) -> Result<Bookcase, String> {
    let p = Path::new(path);
    let source: Box<dyn Source> = if p.is_dir() {
        Box::new(DirSource::open(p)?)
    } else {
        Box::new(ZipSource::open(p)?)
    };
    Bookcase::open(source)
}

fn same_path(a: &str, b: &str) -> bool {
    folder::strip_win_prefix(a)
        .replace('/', "\\")
        .eq_ignore_ascii_case(&folder::strip_win_prefix(b).replace('/', "\\"))
}

fn source_is_missing(lib: &Library) -> bool {
    match lib.kind.as_str() {
        "notes" => false,
        "folder" => !Path::new(&lib.source).is_dir(),
        _ => !Path::new(&lib.source).exists(),
    }
}

fn zim_version(path: &str) -> Result<String, String> {
    let m = std::fs::metadata(path).map_err(|e| e.to_string())?;
    let modified = m.modified().map_err(|e| e.to_string())?.duration_since(std::time::UNIX_EPOCH).map_err(|e| e.to_string())?;
    Ok(format!("{}-{}-{}-content3", m.len(), modified.as_secs(), modified.subsec_nanos()))
}

/// Is this ZIM still there and readable? Header only (see `Zim::probe`), so
/// the window's status call stays fast however large the archive is.
fn zim_probe_error(path: &str) -> Option<String> {
    smart_library_core::zim::Zim::probe(Path::new(path)).err()
}

fn find_library<'a>(libs: &'a [Library], id: &str) -> Option<&'a Library> {
    libs.iter()
        .find(|l| l.id == id)
        .or_else(|| libs.iter().find(|l| l.id_fallbacks.iter().any(|old| old == id)))
}

fn id_taken(libs: &[Library], id: &str, ignore_idx: Option<usize>) -> bool {
    libs.iter().enumerate().any(|(i, l)| {
        Some(i) != ignore_idx
            && (l.id.eq_ignore_ascii_case(id)
                || l.id_fallbacks.iter().any(|old| old.eq_ignore_ascii_case(id)))
    })
}

/// The directory that holds a library's own data, `<data>/repos/<id>`.
/// Validating here means a bad id can never make `join` leave `repos` (on
/// Windows `join` replaces the whole path when the argument is absolute).
fn repo_dir(data_dir: &Path, id: &str) -> Result<PathBuf, String> {
    if !is_valid_library_id(id) {
        return Err(format!("知识库 ID 不合法：{id}"));
    }
    Ok(data_dir.join("repos").join(id))
}

fn is_valid_library_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id.bytes().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && id
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'_')
}

/// `lz`, then `lz-2` … if taken.
fn new_id(base: &str, libs: &[Library]) -> String {
    let base: String = base.to_ascii_lowercase().bytes().filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-' || *c == b'_').map(char::from).take(50).collect();
    let base = base.trim_matches(['-', '_']);
    let base = if base.is_empty() { "lib" } else { base };
    if !id_taken(libs, base, None) {
        return base.to_string();
    }
    (2..).map(|n| format!("{}-{}", base, n)).find(|id| !id_taken(libs, id, None)).unwrap()
}

fn library_id(requested: Option<&str>, fallback: &str, libs: &[Library]) -> Result<String, String> {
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
    fn personal_data_exists_for_lib(&self, lib: &str) -> Result<bool, String> {
        Ok(self.props.has_lib(lib)?
            || self.marks.has_lib(lib)?
            || self.snapshots.has_lib(lib)?
            || self.history.has_lib(lib)?
            || self.ai_chat.has_lib(lib)?)
    }

    /// Rekey all five personal databases from `old_id` to `target_id`.
    /// Refuses if `target_id` already has any personal data, and rolls back
    /// previously rekeyed databases if a later one fails.
    fn rekey_personal_dbs(&self, old_id: &str, target_id: &str) -> Result<(), String> {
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

// ------------------------------------------------------------ status

#[derive(Serialize)]
pub struct LibraryDto {
    id: String,
    kind: String,
    title: String,
    source: String,
    tree: String,
    exts: Vec<String>,
    max_mb: u64,
    /// the library can be edited in the program (internal libraries; folders in read-write mode)
    writable: bool,
    /// remote git URL (non-empty for read-only git remote libraries)
    remote: String,
    /// true when this remote git library's local directory was cloned by the app
    cloned_by_app: bool,
    /// true when a local folder library's root contains a `.git` repository
    is_git_repo: bool,
    /// previous library IDs kept internally for compatibility
    id_fallbacks: Vec<String>,
    /// the source cannot be opened (moved, deleted …)
    error: Option<String>,
    data_version: Option<String>,
    index_ready: bool,
    /// index files exist but cannot be opened (usually a new INDEX_VERSION)
    index_outdated: bool,
    /// data version the index was built for (may differ from the source)
    index_data_version: Option<String>,
    /// number of skipped/metadata-only issues recorded in the latest index report
    index_issues: usize,
    building: bool,
}

#[derive(Serialize)]
pub struct StatusDto {
    libraries: Vec<LibraryDto>,
}

fn status_of(state: &AppState) -> StatusDto {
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
struct BindProgressDto {
    label: String,
    done: usize,
    total: usize,
}

fn bind_progress(app: &AppHandle, label: &str, done: usize, total: usize) {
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
    major: u16,
    minor: u16,
    entries: usize,
    clusters: usize,
    bytes: u64,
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
    id: String,
    title: String,
    /// `cbeta`, `html` or `other`
    group: String,
    /// `LZ`, `ZB` for html trees
    code: String,
    leaves: usize,
    /// id of the library that shows this tree now, if any
    bound_as: Option<String>,
}

#[derive(Serialize)]
pub struct SourceDto {
    path: String,
    version: String,
    data_version: String,
    trees: Vec<TreeChoiceDto>,
    /// the CBETA tree to preselect: the bound one, else 部類
    default_cbeta_tree: Option<String>,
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

fn unbind_library_inner(state: &AppState, id: &str, delete_local: bool) -> Result<StatusDto, String> {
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
    path: String,
    name: String,
    id: Option<String>,
    /// why it cannot be linked, if so
    conflict: Option<String>,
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

fn relink_library_inner(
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
fn check_dir_writable(dir: &Path) -> Result<(), String> {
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
fn assign_folder_node_ids(state: &AppState, l: &Library) -> bool {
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
fn assign_folder_node_ids_in(state: &AppState, l: &Library, dirs: &[String]) -> bool {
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
fn persist_folder_library_identity(state: &AppState, l: &Library) {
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
fn lock_registry_file(config_dir: &Path) -> Result<std::fs::File, String> {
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
fn add_notes_library(state: &AppState, title: &str, requested_id: Option<&str>) -> Result<Library, String> {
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

/// A place where a note can be added: a library's top or one of its notes.
#[derive(Serialize)]
pub struct NoteTargetDto {
    lib: String,
    /// `""` for the top of the library
    id: String,
    /// `library / folder / note`, as typed in the add dialog
    path: String,
    /// the note is a mind map
    mind: bool,
    /// the note is a whiteboard
    board: bool,
}

/// Internal-library places matching what the user types (every word must
/// appear in the path), for the add-note dialog.
#[tauri::command]
pub async fn note_targets(query: String, state: State<'_, AppState>) -> Result<Vec<NoteTargetDto>, String> {
    let words: Vec<String> = query
        .split(|c: char| c == '/' || c.is_whitespace())
        .filter(|w| !w.is_empty())
        .map(|w| w.to_lowercase())
        .collect();
    let libs: Vec<Library> = state.libraries.read().unwrap().iter().filter(|l| l.kind == "notes").cloned().collect();
    let mut out = Vec::new();
    for l in libs {
        let hit = |p: &str| {
            let p = p.to_lowercase();
            words.iter().all(|w| p.contains(w.as_str()))
        };
        if hit(&l.title) {
            out.push(NoteTargetDto { lib: l.id.clone(), id: String::new(), path: l.title.clone(), mind: false, board: false });
        }
        for r in state.notes(&l)?.rows()? {
            let mut parts = vec![l.title.clone()];
            parts.extend(r.folders.iter().cloned());
            parts.push(r.title.clone());
            let path = parts.join("/");
            if hit(&path) {
                out.push(NoteTargetDto { lib: l.id.clone(), id: r.id.to_string(), path, mind: r.content_type == smart_library_core::mindmap::TYPE, board: r.content_type == smart_library_core::whiteboard::TYPE });
            }
            if out.len() >= 30 {
                return Ok(out);
            }
        }
    }
    Ok(out)
}

#[derive(Serialize)]
pub struct NewNoteDto {
    lib: String,
    id: String,
    /// ids from the top of the library down to the new note
    chain: Vec<String>,
}

/// Add a note at `position` (`library/folder/folder`, or just folders for
/// `default_lib`); folders that do not exist yet are made. `kind` is `md`,
/// `mindmap` or `whiteboard`. Without a title the note is named `笔记 n`
/// (`脑图 n`, `白板 n`) after the first number no sibling uses.
#[tauri::command]
pub async fn create_note_at(
    default_lib: Option<String>,
    position: String,
    title: Option<String>,
    kind: Option<String>,
    state: State<'_, AppState>,
) -> Result<NewNoteDto, String> {
    let mut libs: Vec<Library> = state.libraries.read().unwrap().iter().filter(|l| l.kind == "notes").cloned().collect();
    if libs.is_empty() {
        // the first note needs a place: make a library for it
        libs.push(add_notes_library(&state, "我的笔记", None)?);
    }
    let mut parts: Vec<String> = position.split('/').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    // the first part names a library, else the default one (or the first that is not the diary)
    let lib = match parts.first().and_then(|p| libs.iter().find(|l| l.title.to_lowercase() == p.to_lowercase())) {
        Some(l) => {
            parts.remove(0);
            l.clone()
        }
        None => default_lib
            .and_then(|d| libs.iter().find(|l| l.id == d || l.id_fallbacks.contains(&d)))
            .or_else(|| libs.iter().find(|l| l.id != smart_library_core::diary::LIBRARY_ID && l.title != smart_library_core::diary::LIBRARY))
            .unwrap_or(&libs[0])
            .clone(),
    };
    state.titles.write().unwrap().remove(&lib.id);
    let store = state.notes(&lib)?;
    let parent = store.ensure_path(&parts)?;
    let kind = kind.as_deref().unwrap_or("md");
    let title = match title.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
        Some(t) => t.to_string(),
        None => store.free_title(parent, match kind { "mindmap" => "脑图", "whiteboard" => "白板", _ => "笔记" })?,
    };
    let id = match kind {
        "mindmap" => store.create_typed(parent, &title, &smart_library_core::mindmap::new_data(&title), smart_library_core::mindmap::TYPE)?,
        "whiteboard" => store.create_typed(parent, &title, &smart_library_core::whiteboard::new_data(), smart_library_core::whiteboard::TYPE)?,
        _ => store.create(parent, &title, "")?,
    };
    let chain: Vec<String> = store.chain(id)?.iter().map(|i| i.to_string()).collect();
    Ok(NewNoteDto { lib: lib.id, chain, id: id.to_string() })
}

#[derive(Serialize)]
pub struct DiaryDto {
    /// the library list (the diary library may have just been made)
    status: StatusDto,
    note: NewNoteDto,
}

/// The note of `date` (`YYYY-MM-DD`) in the diary library, made with its year
/// and month (and the library itself) when it is missing.
fn diary_note(state: &AppState, date: &str) -> Result<(Arc<NotesStore>, NewNoteDto), String> {
    use smart_library_core::diary;
    let titles = diary::path_of(date)?;
    let ids = diary::ids_of(date)?;
    let existing = {
        let libs = state.libraries.read().unwrap();
        libs.iter()
            .find(|l| l.kind == "notes" && l.id == diary::LIBRARY_ID)
            .or_else(|| libs.iter().find(|l| l.kind == "notes" && l.title == diary::LIBRARY))
            .cloned()
    };
    let lib = match existing {
        Some(l) => l,
        None => add_notes_library(state, diary::LIBRARY, Some(diary::LIBRARY_ID))?,
    };
    state.titles.write().unwrap().remove(&lib.id);
    let store = state.notes(&lib)?;
    let ensure_diary_folder = |fixed_id: i64, expected_parent: Option<i64>, expected_title: &str| -> Result<i64, String> {
        if let Some(existing) = store.get(fixed_id)? {
            if existing.parent == expected_parent {
                return Ok(fixed_id);
            }
            // A legacy note at another location already owns the year/month ID.
            if let Some(found) = store
                .children(expected_parent)?
                .into_iter()
                .find(|c| c.title == expected_title)
            {
                return Ok(found.id);
            }
            return store.create(expected_parent, expected_title, "");
        }
        store.create_with_id(fixed_id, expected_parent, expected_title, "", "md")
    };
    let year_id = ensure_diary_folder(ids[0], None, &titles[0])?;
    let month_id = ensure_diary_folder(ids[1], Some(year_id), &titles[1])?;
    let day_id = store.diary_day(ids[2], month_id, date, &titles[2])?;
    let dto = NewNoteDto { lib: lib.id, chain: store.chain(day_id)?.iter().map(|i| i.to_string()).collect(), id: day_id.to_string() };
    Ok((store, dto))
}

/// Today's diary (`date` is the user's local date): made when missing.
#[tauri::command]
pub async fn diary_today(date: String, state: State<'_, AppState>) -> Result<DiaryDto, String> {
    let (_, note) = diary_note(&state, &date)?;
    Ok(DiaryDto { status: status_of(&state), note })
}

/// The ids from the top of a library down to a note (itself last), to find it in the tree.
#[tauri::command]
pub async fn note_chain(lib: String, id: String, state: State<'_, AppState>) -> Result<Vec<String>, String> {
    let l = state.library(&lib)?;
    if l.kind != "notes" {
        return Err("这个知识库不是自建的".into());
    }
    let store = state.notes(&l)?;
    let id = note_id(&id)?;
    store.get(id)?.ok_or("笔记不存在")?;
    Ok(store.chain(id)?.iter().map(|i| i.to_string()).collect())
}

fn notes_of(state: &AppState, lib: &str) -> Result<Arc<NotesStore>, String> {
    let l = state.library(lib)?;
    if l.kind != "notes" {
        return Err("这个知识库是只读的".into());
    }
    // every call here edits the notes: the title list is out of date
    state.titles.write().unwrap().remove(lib);
    state.notes(&l)
}

fn note_id(s: &str) -> Result<i64, String> {
    s.parse().map_err(|_| format!("笔记编号不对：{}", s))
}

/// Add a note below `parent` (`None`: top of the library); returns its id.
#[tauri::command]
pub async fn create_note(lib: String, parent: Option<String>, title: String, state: State<'_, AppState>) -> Result<String, String> {
    let parent = match parent.filter(|p| !p.is_empty()) {
        Some(p) => Some(note_id(&p)?),
        None => None,
    };
    let id = notes_of(&state, &lib)?.create(parent, &title, "")?.to_string();
    Ok(id)
}

/// The files a path stands for: itself for a file, the files below it for a folder.
fn files_under(f: &FolderLibrary, rel: &str) -> Vec<String> {
    if f.abs(rel).map(|p| p.is_dir()).unwrap_or(false) {
        let prefix = format!("{}/", rel);
        f.files().into_iter().filter(|x| x.rel.starts_with(&prefix)).map(|x| x.rel).collect()
    } else {
        vec![rel.to_string()]
    }
}

/// Move a file or a folder of a read-write folder library into the folder
/// `parent` ("" for the top). Returns the new path.
#[tauri::command]
pub async fn move_folder_node(lib: String, rel: String, parent: String, state: State<'_, AppState>) -> Result<String, String> {
    let f = rw_folder(&state, &lib)?.ok_or("只有读写模式的外部文件夹可以这样移动")?;
    let before = files_under(&f, &rel);
    let new_rel = f.move_to(&rel, &parent)?;
    state.after_move(&lib, &rel, &new_rel, &before, None);
    Ok(new_rel)
}

/// Delete a folder of a read-write folder library with everything in it: it goes to
/// `.smart-library/trash`. Returns the number of documents that were in it.
#[tauri::command]
pub async fn delete_folder_dir(lib: String, rel: String, state: State<'_, AppState>) -> Result<usize, String> {
    let f = rw_folder(&state, &lib)?.ok_or("只有读写模式的外部文件夹可以这样删除")?;
    let before = files_under(&f, &rel);
    let pre_meta = if before.is_empty() {
        state.library(&lib).ok().map(|l| {
            let parent_dir = rel.rsplit_once('/').map_or("", |(d, _)| d);
            (l.clone(), index_cmds::capture_meta_stamps(&state, &l, &[parent_dir]))
        })
    } else {
        None
    };
    let (protected_pics, allow_forget) = folder_protected_pictures(&state, &lib);
    f.delete_dir_preserving(&rel, &protected_pics, allow_forget)?;
    if let Some(idx) = state.folder_node_indexes.write().unwrap().get_mut(&lib) {
        idx.remove_rel(&rel);
    }
    let prefix = format!("{}/", rel);
    {
        let mut stamps = state.stamps.lock().unwrap();
        stamps.retain(|k, _| !k.starts_with(&format!("{}|{}", lib, prefix)));
    }
    state.mark_dirty(&lib, before.iter().cloned());
    if let Some((l, pre)) = pre_meta {
        index_cmds::sync_folder_meta_only(&state, &l, &pre);
    }
    state.titles.write().unwrap().remove(&lib);
    let _ = state.props.remove_nodes(&lib, std::slice::from_ref(&rel));
    let _ = state.props.remove_nodes(&lib, &before);
    state.sidecar_sync(&lib);
    Ok(before.len())
}

#[derive(Serialize)]
pub struct TrashItemDto {
    pub entry: String,
    pub rel: String,
    pub kind: String,
    pub time: i64,
}

/// What is in the trash of a read-write local folder: deleted files and folders
/// (with the place they came from), newest first.
#[tauri::command]
pub async fn trash_list(lib: String, state: State<'_, AppState>) -> Result<Vec<TrashItemDto>, String> {
    let f = rw_folder(&state, &lib)?.ok_or("只有读写模式的外部文件夹有回收站")?;
    Ok(f.trash()?
        .into_iter()
        .map(|t| TrashItemDto { entry: t.entry, rel: t.rel, kind: t.kind, time: t.time })
        .collect())
}

/// Total number of cleanable files currently inside `.smart-library/trash`,
/// including trashed attachments hidden from the restorable document list.
#[tauri::command]
pub async fn trash_cleanable_count(lib: String, state: State<'_, AppState>) -> Result<usize, String> {
    let f = rw_folder(&state, &lib)?.ok_or("只有读写模式的外部文件夹有回收站")?;
    Ok(f.trash_file_count())
}

#[derive(Serialize)]
pub struct RestoreDto {
    pub rel: String,
    pub pictures: usize,
}

/// Put a trashed file or folder back where it was; the pictures its notes use
/// come back too. Returns the new path and how many pictures returned.
#[tauri::command]
pub async fn trash_restore(lib: String, entry: String, state: State<'_, AppState>) -> Result<RestoreDto, String> {
    let f = rw_folder(&state, &lib)?.ok_or("只有读写模式的外部文件夹有回收站")?;
    let pre_parent = f
        .trash()
        .ok()
        .and_then(|items| items.into_iter().find(|t| t.entry == entry))
        .and_then(|item| {
            let parent_dir = item.rel.rsplit_once('/').map_or("", |(d, _)| d).to_string();
            state.library(&lib).ok().map(|l| {
                let pre = index_cmds::capture_meta_stamps(&state, &l, &[parent_dir.as_str()]);
                (l, pre)
            })
        });
    let r = f.restore(&entry)?;
    if let Ok(l) = state.library(&lib) {
        state.refresh_folder_node_index(&l);
    }
    // what came back must be indexed when the full-text search next runs
    let files = files_under(&f, &r.rel);
    state.mark_dirty(&lib, files.iter().cloned());
    if files.is_empty() {
        if let Some((l, pre)) = pre_parent {
            index_cmds::sync_folder_meta_only(&state, &l, &pre);
        }
    }
    state.titles.write().unwrap().remove(&lib);
    Ok(RestoreDto { rel: r.rel, pictures: r.pictures })
}

/// Clean up what the program leaves behind: in every read-write local folder the trash
/// (`.smart-library/trash`) and the pictures no note refers to; in every internal library the
/// pictures no note refers to (those from the last minute are spared). Returns a sentence about what was removed.
#[derive(Serialize)]
pub struct DynastyDto {
    name: String,
    start: i32,
    end: i32,
    aliases: Vec<String>,
}

/// The table of periods in use (preset and the user's rows), for ordering and the editor.
#[tauri::command]
pub async fn dynasty_table(state: State<'_, AppState>) -> Result<Vec<DynastyDto>, String> {
    let user = std::fs::read_to_string(state.config_dir.join("dynasties.txt")).unwrap_or_default();
    Ok(smart_library_core::dynasty::merged(&user)
        .into_iter()
        .map(|d| DynastyDto { name: d.name, start: d.start, end: d.end, aliases: d.aliases })
        .collect())
}

/// `[the user's rows as text, the preset as text]`.
#[tauri::command]
pub async fn dynasty_text(state: State<'_, AppState>) -> Result<(String, String), String> {
    let user = std::fs::read_to_string(state.config_dir.join("dynasties.txt")).unwrap_or_default();
    Ok((user, smart_library_core::dynasty::preset_text().to_string()))
}

/// Keep the user's rows (an empty text removes them). Indexes built before show the old
/// names until they are built again.
#[tauri::command]
pub async fn set_dynasty_text(text: String, state: State<'_, AppState>) -> Result<usize, String> {
    std::fs::create_dir_all(&state.config_dir).map_err(|e| e.to_string())?;
    let path = state.config_dir.join("dynasties.txt");
    if text.trim().is_empty() {
        let _ = std::fs::remove_file(&path);
    } else {
        std::fs::write(&path, &text).map_err(|e| e.to_string())?;
    }
    smart_library_core::dynasty::set_user(&text);
    Ok(smart_library_core::dynasty::parse(&text).len())
}

/// Traditional -> simplified pairs, as one string `繁简繁简…` (for showing text in simplified characters).
#[tauri::command]
pub async fn t2s_pairs() -> String {
    smart_library_core::analyzer::simplified_pairs().into_iter().flat_map(|(a, b)| [a, b]).collect()
}

/// Extensions the renderer may read/write through the generic file helpers.
/// These commands only exist for files the user picked in a system dialog;
/// keeping them to text/export formats means a compromised renderer cannot
/// overwrite executables or read private key files.
const TEXT_READ_EXTS: &[&str] = &[
    "txt", "tsv", "csv", "md", "markdown", "json", "html", "htm", "xhtml", "xml",
];
const SAVE_BYTES_EXTS: &[&str] = &[
    "txt", "csv", "md", "markdown", "json", "html", "htm", "xhtml", "xml", "xmind",
    "zip", "smartbak", "smartdir", "smartlib",
];

fn check_file_ext(path: &str, allowed: &[&str], what: &str) -> Result<(), String> {
    let ext = Path::new(path)
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if !allowed.contains(&ext.as_str()) {
        return Err(format!(
            "{what}只支持 {} 文件",
            allowed.iter().map(|e| format!(".{e}")).collect::<Vec<_>>().join(" / ")
        ));
    }
    Ok(())
}

pub(crate) fn reject_internal_app_path(path: &Path, state: &AppState, what: &str) -> Result<(), String> {
    fn normalize_key(p: &Path) -> String {
        use std::path::Component;
        let abs = if p.is_absolute() {
            p.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(p))
                .unwrap_or_else(|_| p.to_path_buf())
        };
        // Resolve existing prefixes incrementally before applying `..` so symlinks
        // followed by `..` resolve through their real target rather than lexically.
        let mut cur = PathBuf::new();
        for c in abs.components() {
            match c {
                Component::Prefix(_) | Component::RootDir => {
                    cur.push(c.as_os_str());
                }
                Component::CurDir => {}
                Component::ParentDir => {
                    if let Ok(resolved) = std::fs::canonicalize(&cur) {
                        cur = resolved;
                    }
                    if !cur.pop() {
                        cur.push(c.as_os_str());
                    }
                }
                Component::Normal(seg) => {
                    cur.push(seg);
                    if let Ok(resolved) = std::fs::canonicalize(&cur) {
                        cur = resolved;
                    }
                }
            }
        }
        let mut s = cur.to_string_lossy().replace('\\', "/");
        if let Some(stripped) = s.strip_prefix("//?/") {
            s = stripped.to_string();
        }
        while s.len() > 1 && s.ends_with('/') {
            s.pop();
        }
        #[cfg(windows)]
        {
            s = s.to_ascii_lowercase();
        }
        s
    }
    let target = normalize_key(path);
    for forbidden in [&state.config_dir, &state.data_dir] {
        let base = normalize_key(forbidden);
        if target == base || target.starts_with(&format!("{base}/")) {
            return Err(format!("{what}不允许访问程序内部配置或数据目录"));
        }
    }
    Ok(())
}

/// The text of a file the user chose to import a table from.
#[tauri::command]
pub async fn read_text_file(path: String, state: State<'_, AppState>) -> Result<String, String> {
    check_file_ext(&path, TEXT_READ_EXTS, "读取文本")?;
    reject_internal_app_path(Path::new(&path), &state, "读取文本")?;
    let meta = std::fs::metadata(&path).map_err(|e| format!("{}: {}", path, e))?;
    if meta.len() > 32 * 1024 * 1024 {
        return Err(format!("{}: 文件超过 32 MB", path));
    }
    let bytes = std::fs::read(&path).map_err(|e| format!("{}: {}", path, e))?;
    Ok(String::from_utf8_lossy(&bytes).trim_start_matches('\u{feff}').to_string())
}

fn clean_data(state: &AppState, trash: bool, only_lib: Option<&str>) -> String {
    let libs: Vec<Library> = state
        .libraries
        .read()
        .unwrap()
        .iter()
        .filter(|l| only_lib.is_none_or(|id| l.id == id))
        .cloned()
        .collect();
    let (mut count, mut bytes) = (0, 0);
    let mut failed = Vec::new();
    for l in libs {
        let result = if l.kind == "folder" && l.writable {
            if source_is_missing(&l) { Err(format!("找不到资料源：{}", l.source)) }
            else if trash { state.folder(&l).and_then(|f| f.empty_trash()) }
            else if state.snapshots_degraded {
                Err("快照数据库处于降级模式，已跳过附件清理以防误删快照引用的图片".into())
            } else {
                state.snapshots.referenced_attachments(&l.id).and_then(|protected| {
                    state.folder(&l).and_then(|f| f.clean_pictures_excluding(&protected))
                })
            }
        } else if l.kind == "notes" && !trash && state.attachments_dir(&l.id).is_dir() {
            state.sweep_pictures(&l, 60)
        } else {
            continue;
        };
        match result {
            Ok((n, size)) => { count += n; bytes += size; }
            Err(e) => failed.push(format!("{}：{}", l.title, e)),
        }
    }
    let what = if trash { "回收站中的文件" } else { "未引用图片" };
    let mut msg = format!("已清理{} {} 项（{:.1} MB）。", what, count, bytes as f64 / 1_048_576.0);
    if !failed.is_empty() {
        msg.push_str(&format!("\n没有清理成功：{}", failed.join("；")));
    }
    msg
}

#[tauri::command]
pub async fn clean_unused_pictures(lib: Option<String>, state: State<'_, AppState>) -> Result<String, String> {
    Ok(clean_data(&state, false, lib.as_deref()))
}

#[tauri::command]
pub async fn empty_folder_trash(lib: Option<String>, state: State<'_, AppState>) -> Result<String, String> {
    Ok(clean_data(&state, true, lib.as_deref()))
}

/// The file that travels with a read-write folder was changed outside (git pull, a
/// synchronised copy): read it again. True when something was read.
#[tauri::command]
pub async fn sidecar_refresh(state: State<'_, AppState>) -> Result<bool, String> {
    let libs: Vec<Library> = state.libraries.read().unwrap().iter().filter(|l| l.kind == "folder" && l.writable).cloned().collect();
    let mut changed = false;
    for l in libs {
        let now = smart_library_core::sidecar::stamp(Path::new(&l.source));
        let seen = state.sidecar_seen.lock().unwrap().get(&l.id).cloned();
        if now.is_some() && now != seen {
            state.sidecar_load(&l)?;
            state.queue_folder_property_changes(&l, &*state.folder(&l)?)?;
            changed = true;
        }
    }
    Ok(changed)
}

/// Every folder of a read-write folder library (paths), to pick where to move something.
#[tauri::command]
pub async fn folder_dirs(lib: String, state: State<'_, AppState>) -> Result<Vec<String>, String> {
    let l = state.library(&lib)?;
    Ok(state.folder(&l)?.dirs())
}

/// The folder of a library in read-write mode; `None` for internal libraries.
/// A read-only folder is refused. The title list is out of date afterwards.
fn rw_folder(state: &AppState, lib: &str) -> Result<Option<Arc<FolderLibrary>>, String> {
    let l = state.library(lib)?;
    if l.kind != "folder" {
        return Ok(None);
    }
    if !l.writable {
        return Err("这个文件夹库是只读的".into());
    }
    state.titles.write().unwrap().remove(lib);
    Ok(Some(state.folder(&l)?))
}

/// Rename a note. For a file of a folder library `title` is the new file
/// name without its suffix (the rules are checked here); the result is the
/// note's id or path, which changes with a file name.
#[tauri::command]
pub async fn rename_note(lib: String, id: String, title: String, state: State<'_, AppState>) -> Result<String, String> {
    if let Some(f) = rw_folder(&state, &lib)? {
        let before = files_under(&f, &id);
        let new_rel = f.rename(&id, &title)?;
        let is_file = before.len() == 1 && before[0] == id;
        state.after_move(&lib, &id, &new_rel, &before, if is_file { Some(title.trim()) } else { None });
        return Ok(new_rel);
    }
    let store = notes_of(&state, &lib)?;
    let nid = note_id(&id)?;
    store.update(nid, Some(&title), None)?;
    Ok(id)
}

fn folder_protected_pictures(state: &AppState, lib: &str) -> (HashSet<String>, bool) {
    if state.snapshots_degraded {
        (HashSet::new(), false)
    } else {
        match state.snapshots.referenced_attachments(lib) {
            Ok(p) => (p, true),
            Err(_) => (HashSet::new(), false),
        }
    }
}

#[tauri::command]
pub async fn save_note(lib: String, id: String, content: String, expected_stamp: Option<String>, state: State<'_, AppState>) -> Result<Option<String>, String> {
    let _write_guard = state.doc_write_lock.lock().unwrap();
    let content = state.upgrade_smartlib_links_on_save(&lib, &content);
    if let Some(f) = rw_folder(&state, &lib)? {
        let key = format!("{}|{}", lib, id);
        let mut stamps = state.stamps.lock().unwrap();
        let seen = expected_stamp.as_ref().or_else(|| stamps.get(&key));
        // pictures: kept in the note's own folder, a Markdown note links to them (other programs show them too);
        // spare pictures still referenced by recoverable snapshots of this library.
        let (protected_pics, allow_forget) = folder_protected_pictures(&state, &lib);
        let stamp = f.save_edit_preserving(&id, &content, seen.map(String::as_str), &protected_pics, allow_forget)?;
        stamps.insert(key, stamp.clone());
        state.mark_dirty(&lib, [id]);
        return Ok(Some(stamp));
    }
    let next_stamp = notes_of(&state, &lib)?.update_checked(
        note_id(&id)?,
        None,
        Some(&content),
        expected_stamp.as_deref(),
    )?;
    Ok(Some(next_stamp))
}

#[tauri::command]
pub fn folder_file_stamp(lib: String, path: String, state: State<'_, AppState>) -> Result<Option<String>, String> {
    let l = state.library(&lib)?;
    if l.kind != "folder" {
        return Ok(None);
    }
    let f = state.folder(&l)?;
    Ok(f.stamp(&path).ok())
}

/// Add a Markdown note, mind map or whiteboard (`kind`: `md`, `mindmap`,
/// `whiteboard`) as a file in the folder `parent` of a read-write folder
/// library. Without a `title` the file is named `笔记 n` (`脑图 n`, `白板 n`).
#[tauri::command]
pub async fn create_folder_file(
    lib: String,
    parent: String,
    kind: Option<String>,
    title: Option<String>,
    state: State<'_, AppState>,
) -> Result<NewNoteDto, String> {
    let f = rw_folder(&state, &lib)?.ok_or("只有读写模式的外部文件夹可以这样新建")?;
    let pre_meta = state.library(&lib).ok().map(|l| {
        let pre = index_cmds::capture_meta_stamps(&state, &l, &[parent.as_str()]);
        (l, pre)
    });
    let rel = f.create(&parent, title.as_deref(), folder::EditKind::parse(kind.as_deref().unwrap_or("md")))?;
    if let Some(nid) = f.stored_node_id(&rel) {
        if let Some(idx) = state.folder_node_indexes.write().unwrap().get_mut(&lib) {
            idx.upsert(nid, rel.clone());
        }
    }
    if let Some((l, pre)) = pre_meta {
        index_cmds::sync_folder_meta_only(&state, &l, &pre);
    }
    state.mark_dirty(&lib, [rel.clone()]);
    state.titles.write().unwrap().remove(&lib);
    let mut chain = Vec::new();
    let mut cur = String::new();
    for part in rel.split('/') {
        if !cur.is_empty() {
            cur.push('/');
        }
        cur.push_str(part);
        chain.push(cur.clone());
    }
    Ok(NewNoteDto { lib, id: rel, chain })
}

/// Make a folder inside the folder `parent` (path, "" for the top) of a
/// read-write folder library, to organize the files. Returns its path.
#[tauri::command]
pub async fn create_folder_dir(lib: String, parent: String, name: String, state: State<'_, AppState>) -> Result<NewNoteDto, String> {
    let f = rw_folder(&state, &lib)?.ok_or("只有读写模式的外部文件夹可以新建文件夹")?;
    let pre_meta = state.library(&lib).ok().map(|l| {
        let pre = index_cmds::capture_meta_stamps(&state, &l, &[parent.as_str()]);
        (l, pre)
    });
    let rel = f.create_dir(&parent, &name)?;
    let mut chain = Vec::new();
    let mut cur = String::new();
    for part in rel.split('/') {
        if !cur.is_empty() {
            cur.push('/');
        }
        cur.push_str(part);
        chain.push(cur.clone());
    }
    if let Some(idx) = state.folder_node_indexes.write().unwrap().get_mut(&lib) {
        for c in &chain {
            if let Some(nid) = f.stored_node_id(c) {
                idx.upsert(nid, c.clone());
            }
        }
    }
    if let Some((l, mut pre)) = pre_meta {
        for c in &chain {
            pre.entry(c.clone()).or_insert(None);
        }
        index_cmds::sync_folder_meta_only(&state, &l, &pre);
    }
    state.titles.write().unwrap().remove(&lib);
    Ok(NewNoteDto { lib, id: rel, chain })
}

/// The rules for the names of local files, for the boxes that ask for one.
#[tauri::command]
pub async fn file_name_rules() -> Result<String, String> {
    Ok(folder::NAME_RULES.to_string())
}

/// Whether a path of folders typed in a box (`a/b\c`) is made of good names.
#[tauri::command]
pub async fn check_file_path(path: String) -> Result<(), String> {
    folder::split_path(&path).map(|_| ())
}

/// Whether a name (without its suffix) can be a local file name.
#[tauri::command]
pub async fn check_file_name(name: String) -> Result<(), String> {
    folder::check_name(name.trim())
}

/// Keep a picture pasted into a note: the request body is the picture, the
/// headers `lib` and `mime` say where and what. Returns the name to refer to
/// it as, `![](attach:<name>)`.
#[tauri::command]
pub async fn note_attach(request: tauri::ipc::Request<'_>, state: State<'_, AppState>) -> Result<String, String> {
    let tauri::ipc::InvokeBody::Raw(data) = request.body() else {
        return Err("没有图片数据".into());
    };
    let header = |k: &str| request.headers().get(k).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let l = state.library(&header("lib"))?;
    if l.kind == "folder" && l.writable {
        // kept in the folder of the note (the header `path` says which note)
        let note = percent_decode(&header("path"));
        return state.folder(&l)?.store_picture(&note, data, &header("mime"));
    }
    if l.kind != "notes" {
        return Err("只有自建知识库和读写模式的本地文件夹里的笔记可以放图片".into());
    }
    let name = smart_library_core::attach::store(&state.attachments_dir(&l.id), data, &header("mime"))?;
    state.notes(&l)?.register_picture(&name)?;
    Ok(name)
}

/// Write bytes to a file the user chose (the request body is the content,
/// the header `path` the percent-encoded path).
#[tauri::command]
pub async fn save_bytes(request: tauri::ipc::Request<'_>, state: State<'_, AppState>) -> Result<(), String> {
    let tauri::ipc::InvokeBody::Raw(data) = request.body() else {
        return Err("没有内容".into());
    };
    let path = percent_decode(request.headers().get("path").and_then(|v| v.to_str().ok()).unwrap_or(""));
    if path.is_empty() {
        return Err("没有文件路径".into());
    }
    if !Path::new(&path).is_absolute() {
        return Err("保存路径必须是绝对路径".into());
    }
    check_file_ext(&path, SAVE_BYTES_EXTS, "保存")?;
    reject_internal_app_path(Path::new(&path), &state, "保存")?;
    if data.len() > 512 * 1024 * 1024 {
        return Err("保存的内容超过 512 MB".into());
    }
    std::fs::write(&path, data).map_err(|e| format!("{}: {}", path, e))
}

/// The bytes of a picture kept for the notes of a library.
#[tauri::command]
pub async fn note_picture(lib: String, name: String, state: State<'_, AppState>) -> Result<tauri::ipc::Response, String> {
    let l = state.library(&lib)?;
    let file = if l.kind == "folder" {
        state.folder(&l)?.find_picture(&name)
    } else {
        smart_library_core::attach::path_of(&state.attachments_dir(&l.id), &name)
    }
    .ok_or("图片名不对")?;
    Ok(tauri::ipc::Response::new(std::fs::read(file).map_err(|e| e.to_string())?))
}

/// Atomically append Markdown text to a writable folder file under `doc_write_lock`,
/// re-reading the latest on-disk content and checking its stamp so concurrent appends
/// never overwrite each other.
pub(crate) fn folder_append_markdown(state: &AppState, lib: &str, rel: &str, text: &str) -> Result<(), String> {
    let _guard = state.doc_write_lock.lock().unwrap();
    let Some(f) = rw_folder(state, lib)? else {
        return Err("不是可写文件夹库".into());
    };
    let (existing_raw, stamp) = f.read_edit(rel)?;
    let base = existing_raw.trim_end();
    let next = if base.is_empty() {
        text.to_string()
    } else {
        format!("{}\n\n{}", base, text.trim_start())
    };
    let next = state.upgrade_smartlib_links_on_save(lib, &next);
    let (protected_pics, allow_forget) = folder_protected_pictures(state, lib);
    let new_stamp = f.save_edit_preserving(rel, &next, Some(&stamp), &protected_pics, allow_forget)?;
    state.stamps.lock().unwrap().insert(format!("{}|{}", lib, rel), new_stamp);
    state.mark_dirty(lib, [rel.to_string()]);
    Ok(())
}

/// Add a clipping to a mind map: a new child of its root (`link`: the place
/// it comes from, `tag`: what it is from).
#[tauri::command]
pub async fn mindmap_add_clips(lib: String, id: String, clips: Vec<MindmapClipDto>, state: State<'_, AppState>) -> Result<(), String> {
    let _guard = state.doc_write_lock.lock().unwrap();
    let store = notes_of(&state, &lib)?;
    let id = note_id(&id)?;
    let note = store.get(id)?.ok_or("笔记不存在")?;
    if note.content_type != smart_library_core::mindmap::TYPE {
        return Err("这篇笔记不是脑图".into());
    }
    let mut data = note.content;
    for clip in clips {
        data = smart_library_core::mindmap::add_clip(&data, &clip.topic, &clip.link, &clip.tag)?;
    }
    store.update(id, None, Some(&data))?;
    Ok(())
}

#[derive(Deserialize)]
pub struct MindmapClipDto {
    topic: String,
    link: String,
    tag: String,
}

/// Add text at the end of a note.
#[tauri::command]
pub async fn note_append(lib: String, id: String, text: String, state: State<'_, AppState>) -> Result<(), String> {
    notes_of(&state, &lib)?.append(note_id(&id)?, &text)?;
    Ok(())
}

/// Delete a note and everything below it; returns the number removed.
#[tauri::command]
pub async fn delete_note(lib: String, id: String, state: State<'_, AppState>) -> Result<usize, String> {
    if let Some(f) = rw_folder(&state, &lib)? {
        // a file of a folder library goes to the trash inside `.smart-library`;
        // spare pictures still referenced by recoverable snapshots of this library.
        let (protected_pics, allow_forget) = folder_protected_pictures(&state, &lib);
        f.delete_preserving(&id, &protected_pics, allow_forget)?;
        if let Some(idx) = state.folder_node_indexes.write().unwrap().get_mut(&lib) {
            idx.remove_rel(&id);
        }
        state.mark_dirty(&lib, [id.clone()]);
        state.titles.write().unwrap().remove(&lib);
        state.stamps.lock().unwrap().remove(&format!("{}|{}", lib, id));
        let _ = state.props.remove_nodes(&lib, &[id]);
        state.sidecar_sync(&lib);
        return Ok(1);
    }
    if state.snapshots_degraded {
        return Err("快照/回收站数据库未能打开，当前处于临时内存模式；为防止笔记永久丢失，已禁止删除。请重启或检查 snapshots.db 后再试。".into());
    }
    let _backup_guard = state.backup_gate.read().unwrap();
    let _backup_file_lock = smart_library_core::backup::lock_backup_shared(&state.data_dir)?;
    let store = notes_of(&state, &lib)?;
    let nid = note_id(&id)?;
    let note = store.get(nid)?.ok_or("笔记不存在")?;
    // keep the subtree as a `deleted` snapshot before it leaves the database;
    // refusing when that fails is better than losing the notes for good
    let root = store.subtree(nid)?;
    // properties, tags and other names go with the notes (they are removed below)
    let mut meta = Vec::new();
    collect_deleted_meta(&state, &lib, &root, &mut meta)?;
    let expected_fps = notes::subtree_fingerprints(&root);
    let gone: Vec<String> = expected_fps.iter().map(|(i, _)| i.to_string()).collect();
    let tree = notes::DeletedTree {
        format: notes::DELETED_FORMAT.to_string(),
        // where it stood, by titles: restoring rebuilds this path
        path: store.folders_of(nid)?,
        parent: None,
        ancestors: Vec::new(),
        meta,
        root,
    };
    let meta = state.snapshots.create_deleted(&lib, &id, &note.title, &tree.encode()?)?;
    // its pictures keep their files while it waits in the trash
    let _ = store.hold_deleted_pictures(meta.id, &tree);
    let n = match store.delete_matching_subtree(nid, &expected_fps) {
        Ok(n) => n,
        Err(e) => {
            // the notes stayed: the snapshot would only be a copy of them
            let _ = store.release_deleted_pictures(meta.id);
            let _ = state.snapshots.delete(meta.id);
            return Err(e);
        }
    };
    let _ = state.props.remove_nodes(&lib, &gone);
    Ok(n)
}

/// The properties and other names of every note in a deleted subtree.
/// Document tags live in `props` (`dims["tags"]`).
fn collect_deleted_meta(
    state: &AppState,
    lib: &str,
    node: &notes::DeletedNode,
    out: &mut Vec<notes::DeletedMeta>,
) -> Result<(), String> {
    let path = node.id.to_string();
    let props = state.props.get(lib, None, &path)?;
    let aliases = state.props.aliases(lib, None, &path)?;
    if !props.is_empty() || !aliases.is_empty() {
        out.push(notes::DeletedMeta { id: node.id, props, aliases, tags: Vec::new() });
    }
    for c in &node.children {
        collect_deleted_meta(state, lib, c, out)?;
    }
    Ok(())
}

#[derive(Serialize)]
pub struct DeletedNoteDto {
    /// the snapshot id
    pub id: i64,
    pub title: String,
    /// how many notes the subtree holds (the root included)
    pub count: usize,
    pub created_at: i64,
    pub size_bytes: usize,
}

#[derive(Serialize)]
pub struct RestoredNoteDto {
    pub lib: String,
    pub id: String,
    /// from the top of the library down to the restored note
    pub chain: Vec<String>,
    pub title: String,
    pub count: usize,
    /// parent titles that had to be made to rebuild the path
    pub created: Vec<String>,
    /// an entry of the first version whose parent was gone: it fell back (not used by new entries)
    pub relocated: bool,
}

/// Deleted notes of an internal library (its trash), newest first.
#[tauri::command]
pub async fn list_deleted_notes(lib: String, state: State<'_, AppState>) -> Result<Vec<DeletedNoteDto>, String> {
    let l = state.library(&lib)?;
    if l.kind != "notes" {
        return Err("只有默认知识库有笔记回收站".into());
    }
    let mut out = Vec::new();
    for m in state.snapshots.list_deleted(&lib)? {
        let count = state
            .snapshots
            .get(m.id)?
            .and_then(|r| notes::DeletedTree::decode(&r.content).ok())
            .map(|t| t.len())
            .unwrap_or(0);
        out.push(DeletedNoteDto { id: m.id, title: m.label, count, created_at: m.created_at, size_bytes: m.size_bytes });
    }
    Ok(out)
}

/// Put a deleted note (and everything below it) back where it was.
#[tauri::command]
pub async fn restore_deleted_note(lib: String, id: i64, state: State<'_, AppState>) -> Result<RestoredNoteDto, String> {
    let l = state.library(&lib)?;
    if l.kind != "notes" {
        return Err("只有默认知识库有笔记回收站".into());
    }
    let _backup_guard = state.backup_gate.read().unwrap();
    let _backup_file_lock = smart_library_core::backup::lock_backup_shared(&state.data_dir)?;
    let rec = state.snapshots.get(id)?.ok_or("回收站里没有这一项")?;
    if rec.kind != "deleted" || rec.lib != lib {
        return Err("这不是这个知识库的已删除笔记".into());
    }
    let tree = notes::DeletedTree::decode(&rec.content)?;
    if !tree.meta.is_empty() && state.props_degraded {
        return Err("属性数据库处于临时内存模式，恢复将丢失该笔记的标签与别名，已中止恢复。请重启或检查 props.db 后再试。".into());
    }
    let store = notes_of(&state, &lib)?;
    // only entries of the first version can fall back; a title path always rebuilds
    let relocated = if tree.path.is_empty() {
        let actual = store.deleted_parent(&tree)?;
        tree.parent.is_some() && actual != tree.parent
    } else {
        false
    };
    let (root, made, created) = store.restore_deleted(&tree)?;
    // properties and other names go back onto the notes (under their new ids);
    // legacy snapshots that stored document tags separately in `m.tags` are
    // merged into `props["tags"]`.
    if !tree.meta.is_empty() {
        let ids: std::collections::HashMap<i64, i64> = made.iter().copied().collect();
        for m in &tree.meta {
            let Some(&nid) = ids.get(&m.id) else { continue };
            let path = nid.to_string();
            let mut merged_props = m.props.clone();
            if !m.tags.is_empty() {
                let entry = merged_props.entry("tags".to_string()).or_default();
                for t in &m.tags {
                    if !t.is_empty() && !entry.iter().any(|x| x == t) {
                        entry.push(t.clone());
                    }
                }
            }
            if !merged_props.is_empty() {
                state.props.set(&lib, None, &path, &merged_props)?;
            }
            if !m.aliases.is_empty() {
                state.props.set_aliases(&lib, None, &path, &m.aliases)?;
            }
        }
    }
    let _ = store.release_deleted_pictures(id);
    state.titles.write().unwrap().remove(&lib);
    state.snapshots.delete(id)?;
    let note = store.get(root)?.ok_or("恢复后找不到笔记")?;
    Ok(RestoredNoteDto {
        lib,
        id: root.to_string(),
        chain: store.chain(root)?.iter().map(|i| i.to_string()).collect(),
        title: note.title,
        count: made.len(),
        created,
        relocated,
    })
}

/// Throw away every deleted note of an internal library; returns how many.
#[tauri::command]
pub async fn purge_deleted_notes(lib: String, state: State<'_, AppState>) -> Result<usize, String> {
    let l = state.library(&lib)?;
    if l.kind != "notes" {
        return Err("只有默认知识库有笔记回收站".into());
    }
    let store = state.notes(&l)?;
    for m in state.snapshots.list_deleted(&lib)? {
        let _ = store.release_deleted_pictures(m.id);
    }
    state.snapshots.purge_deleted(&lib)
}

#[derive(Serialize)]
pub struct MoveTargetDto {
    path: String,
    label: String,
}

#[tauri::command]
pub async fn note_move_targets(
    lib: String,
    id: String,
    state: State<'_, AppState>,
) -> Result<Vec<MoveTargetDto>, String> {
    let store = notes_of(&state, &lib)?;
    let nid = note_id(&id)?;
    let rows = store.rows()?;
    let current_parent = rows
        .iter()
        .find(|r| r.id == nid)
        .and_then(|r| r.ancestors.last().copied());
    let mut out = Vec::new();
    if current_parent.is_some() {
        out.push(MoveTargetDto {
            path: String::new(),
            label: "（知识库顶层）".to_string(),
        });
    }
    for r in rows {
        if r.id == nid || r.ancestors.contains(&nid) || Some(r.id) == current_parent {
            continue;
        }
        let label = if r.folders.is_empty() {
            r.title
        } else {
            format!("{} / {}", r.folders.join(" / "), r.title)
        };
        out.push(MoveTargetDto {
            path: r.id.to_string(),
            label,
        });
    }
    Ok(out)
}

#[tauri::command]
pub async fn move_note(
    lib: String,
    id: String,
    parent: Option<String>,
    index: usize,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let parent = match parent.filter(|p| !p.is_empty()) {
        Some(p) => Some(note_id(&p)?),
        None => None,
    };
    let store = notes_of(&state, &lib)?;
    let nid = note_id(&id)?;
    store.move_to(nid, parent, index)?;
    Ok(())
}

// ------------------------------------------------------------ tree

#[derive(Serialize)]
pub struct NodeDto {
    title: String,
    /// unified library-scoped node ID
    #[serde(skip_serializing_if = "Option::is_none")]
    node_id: Option<String>,
    /// CBETA: the book the leaf points to
    book_id: Option<String>,
    /// CBETA: first volume of a part of a big book (`T0220a`)
    start: Option<String>,
    /// CBETA: the book's table of contents file inside the data package
    toc: Option<String>,
    /// CBETA/HTML: the navigation file this level of the tree comes from
    nav: Option<String>,
    /// HTML libraries: the article (only when it can be read)
    path: Option<String>,
    /// original link
    href: Option<String>,
    /// folder libraries: path below the root
    rel: Option<String>,
    /// folder libraries: a folder whose children are not loaded yet
    lazy: bool,
    /// an internal library's mind map
    mind: bool,
    /// an internal library's whiteboard
    board: bool,
    children: Vec<NodeDto>,
}

fn node_dto(
    bc: &Bookcase,
    html: Option<&HtmlTree>,
    nav_ids: Option<&smart_library_core::node_id::NavIdMap>,
    nav_file: Option<&str>,
    key_prefix: &str,
    idx: usize,
    n: &NavNode,
) -> NodeDto {
    let key = format!("{key_prefix}/{idx}");
    match n {
        NavNode::Folder { title, children } => NodeDto {
            title: title.clone(),
            node_id: nav_ids.and_then(|m| m.id_for_key(&key).map(str::to_string)),
            book_id: None,
            start: None,
            toc: None,
            nav: nav_file.map(str::to_string),
            path: None,
            href: None,
            rel: None,
            lazy: false,
            mind: false,
            board: false,
            children: children
                .iter()
                .enumerate()
                .map(|(i, c)| node_dto(bc, html, nav_ids, nav_file, &key, i, c))
                .collect(),
        },
        NavNode::Leaf { href, text, children, .. } => {
            let children = children
                .iter()
                .enumerate()
                .map(|(i, c)| node_dto(bc, html, nav_ids, nav_file, &key, i, c))
                .collect();
            if let Some(t) = html {
                let p = href.split('#').next().unwrap_or("");
                let leaf_path = t.leaf(p).map(|l| l.path.clone());
                let nid = leaf_path
                    .as_deref()
                    .map(smart_library_core::node_id::derived_html_article_id)
                    .or_else(|| nav_ids.and_then(|m| m.id_for_key(&key).map(str::to_string)));
                return NodeDto {
                    title: text.clone(),
                    node_id: nid,
                    book_id: None,
                    start: None,
                    toc: None,
                    nav: None,
                    path: leaf_path,
                    href: Some(href.clone()),
                    rel: None,
                    lazy: false,
                    mind: false,
                    board: false,
                    children,
                };
            }
            let entry = bc.resolve_leaf(href, text);
            let toc = entry
                .as_ref()
                .filter(|e| e.start.is_none())
                .and_then(|e| bc.book_source_path(&e.book_id));
            let nid = entry
                .as_ref()
                .map(|e| {
                    if let Some(st) = &e.start {
                        smart_library_core::node_id::cbeta_node_id(Some(&e.book_id), st)
                            .unwrap_or_else(|| e.book_id.clone())
                    } else {
                        e.book_id.clone()
                    }
                })
                .or_else(|| {
                    let p = href.split('#').next().unwrap_or("");
                    if !p.is_empty() && !p.starts_with("XML/") {
                        Some(smart_library_core::node_id::derived_cbeta_help_id(p))
                    } else {
                        nav_ids.and_then(|m| m.id_for_key(&key).map(str::to_string))
                    }
                });
            NodeDto {
                title: match &entry {
                    Some(e) if !e.cloned => format!("{} {}", e.book_id, e.title),
                    Some(e) => e.title.clone(),
                    None => text.clone(),
                },
                node_id: nid,
                book_id: entry.as_ref().map(|e| e.book_id.clone()),
                start: entry.as_ref().and_then(|e| e.start.clone()),
                toc,
                nav: None,
                path: None,
                href: Some(href.clone()),
                rel: None,
                lazy: false,
                mind: false,
                board: false,
                children,
            }
        }
    }
}

fn navigation_nodes(state: &AppState, l: &Library) -> Result<Vec<NodeDto>, String> {
    let bc = state.bookcase_of(l)?;
    let html = if l.kind == "html" { Some(state.html_tree(l)?) } else { None };
    let doc = bc.nav(&l.tree)?;
    let nav_file = bc.trees.iter().find(|t| t.id == l.tree).map(|t| t.file.clone());
    let cbeta_nav = if l.kind == "cbeta" { state.cbeta_nav_ids(l) } else { None };
    let nav_ids = html
        .as_deref()
        .map(|h| &h.nav_ids)
        .or(cbeta_nav.as_deref());
    Ok(doc
        .items
        .iter()
        .enumerate()
        .map(|(i, n)| node_dto(&bc, html.as_deref(), nav_ids, nav_file.as_deref(), "", i, n))
        .collect())
}

fn navigation_ancestors(nodes: &[NodeDto]) -> HashMap<String, Vec<(String, String)>> {
    let mut map = HashMap::new();
    fn walk(nodes: &[NodeDto], prefix: &str, ancestors: &mut Vec<(String, String)>, map: &mut HashMap<String, Vec<(String, String)>>) {
        for (i, n) in nodes.iter().enumerate() {
            let key = format!("{prefix}/{i}");
            if let Some(doc) = n.book_id.as_ref().or(n.path.as_ref()) {
                let keys: &mut Vec<_> = map.entry(doc.clone()).or_default();
                for ancestor in ancestors.iter() { if !keys.contains(ancestor) { keys.push(ancestor.clone()); } }
            }
            let pushed_legacy = if let Some(path) = &n.path { (String::new(), path.clone()) }
                else if let Some(book) = &n.book_id { (book.clone(), String::new()) }
                else { (String::new(), format!("@nav{key}")) };
            ancestors.push(pushed_legacy.clone());
            let mut pushed_nid = false;
            if let Some(nid) = &n.node_id {
                let nid_key = (String::new(), nid.clone());
                if nid_key != pushed_legacy {
                    ancestors.push(nid_key);
                    pushed_nid = true;
                }
            }
            walk(&n.children, &key, ancestors, map);
            if pushed_nid {
                ancestors.pop();
            }
            ancestors.pop();
        }
    }
    walk(nodes, "", &mut Vec::new(), &mut map);
    map
}

fn find_nav_parent_title(nodes: &[NodeDto], target: &str, parent_title: Option<&str>) -> Option<String> {
    for n in nodes {
        let matches = n.book_id.as_deref() == Some(target)
            || n.path.as_deref() == Some(target)
            || n.node_id.as_deref() == Some(target);
        if matches {
            return parent_title.map(str::to_string);
        }
        if !n.children.is_empty() {
            if let Some(found) = find_nav_parent_title(&n.children, target, Some(&n.title)) {
                return Some(found);
            }
        }
    }
    None
}

fn nav_targets(state: &AppState, l: &Library, path: &str) -> Result<HashSet<String>, String> {
    let resolved_at_nav = if path.starts_with("nav_") {
        state
            .resolve_from_node_id(&l.id, path)
            .map(|t| t.path)
            .unwrap_or_else(|| path.to_string())
    } else {
        path.to_string()
    };
    let nodes = navigation_nodes(state, l)?;
    let mut list = nodes.as_slice();
    let mut selected = None;
    for part in resolved_at_nav.strip_prefix("@nav/").ok_or("目录节点 ID 无效")?.split('/') {
        let index: usize = part.parse().map_err(|_| "目录节点 ID 无效")?;
        let node = list.get(index).ok_or("目录节点不存在")?;
        selected = Some(node);
        list = &node.children;
    }
    fn gather(node: &NodeDto, kind: &str, out: &mut HashSet<String>) {
        if let Some(value) = if kind == "cbeta" { &node.book_id } else { &node.path } { out.insert(value.clone()); }
        for child in &node.children { gather(child, kind, out); }
    }
    let mut result = HashSet::new();
    gather(selected.ok_or("目录节点不存在")?, &l.kind, &mut result);
    Ok(result)
}

fn nav_document_targets(state: &AppState, l: &Library, document: &str) -> Result<HashSet<String>, String> {
    let nodes = navigation_nodes(state, l)?;
    fn walk(nodes: &[NodeDto], kind: &str, document: &str, inside: bool, out: &mut HashSet<String>) {
        for node in nodes {
            let id = if kind == "cbeta" { node.book_id.as_deref() } else { node.path.as_deref() };
            let included = inside || id == Some(document);
            if included { if let Some(id) = id { out.insert(id.to_string()); } }
            walk(&node.children, kind, document, included, out);
        }
    }
    let mut result = HashSet::new();
    walk(&nodes, &l.kind, document, false, &mut result);
    result.insert(document.to_string());
    Ok(result)
}

fn note_nodes(n: &NotesStore, parent: Option<i64>) -> Result<Vec<NodeDto>, String> {
    Ok(n.children(parent)?
        .into_iter()
        .map(|r| NodeDto {
            title: r.title,
            node_id: Some(r.id.to_string()),
            book_id: None,
            start: None,
            toc: None,
            nav: None,
            path: Some(r.id.to_string()),
            href: None,
            rel: Some(r.id.to_string()),
            lazy: r.has_children,
            mind: r.mind,
            board: r.board,
            children: Vec::new(),
        })
        .collect())
}

fn folder_nodes(state: &AppState, l: &Library, f: &FolderLibrary, rel: &str) -> Result<Vec<NodeDto>, String> {
    Ok(folder_entry_nodes(state, &l.id, f.children(rel)?))
}

fn folder_entry_nodes(state: &AppState, lib_id: &str, entries: Vec<folder::FolderEntry>) -> Vec<NodeDto> {
    entries
        .into_iter()
        .map(|e| {
            // in read-write mode a map or board shows with its own icon
            let kind = if !e.is_dir { folder::EditKind::of(&e.name) } else { None };
            let nid = state.resolve_to_node_id(lib_id, None, &e.rel);
            NodeDto {
                title: e.title,
                node_id: nid,
                book_id: None,
                start: None,
                toc: None,
                nav: None,
                path: if e.is_dir { None } else { Some(e.rel.clone()) },
                href: None,
                rel: Some(e.rel),
                lazy: e.is_dir,
                mind: kind == Some(folder::EditKind::MindMap),
                board: kind == Some(folder::EditKind::Whiteboard),
                children: Vec::new(),
            }
        })
        .collect()
}

#[derive(Serialize)]
pub struct FolderDirectoryDto {
    nodes: Vec<NodeDto>,
    excluded: Vec<folder::FolderIndexIssue>,
}

#[tauri::command]
pub async fn folder_directory(lib: String, rel: String, state: State<'_, AppState>) -> Result<FolderDirectoryDto, String> {
    let l = state.library(&lib)?;
    if l.kind != "folder" {
        return Err("只有文件夹知识库提供磁盘目录信息".into());
    }
    let (entries, excluded) = state.folder(&l)?.children_with_exclusions(&rel)?;
    Ok(FolderDirectoryDto { nodes: folder_entry_nodes(&state, &l.id, entries), excluded })
}

/// One level of a folder library, loaded when its folder is opened.
#[tauri::command]
pub async fn folder_children(lib: String, rel: String, state: State<'_, AppState>) -> Result<Vec<NodeDto>, String> {
    let l = state.library(&lib)?;
    if l.kind == "notes" {
        let parent = if rel.is_empty() { None } else { Some(rel.parse().map_err(|_| "笔记编号不对")?) };
        let n = state.notes(&l)?;
        return note_nodes(&n, parent);
    }
    let f = state.folder(&l)?;
    folder_nodes(&state, &l, &f, &rel)
}

#[tauri::command]
pub async fn tree(lib: String, state: State<'_, AppState>) -> Result<Vec<NodeDto>, String> {
    let l = state.library(&lib)?;
    if l.kind == "zim" { return Ok(Vec::new()); }
    if l.kind == "notes" {
        let n = state.notes(&l)?;
        return note_nodes(&n, None);
    }
    if l.kind == "folder" {
        let f = state.folder(&l)?;
        return folder_nodes(&state, &l, &f, "");
    }
    let bc = state.bookcase_of(&l)?;
    let nav_file = bc.trees.iter().find(|t| t.id == l.tree).map(|t| t.file.clone());
    if l.kind == "html" {
        let t = state.html_tree(&l)?;
        Ok(t.nav
            .items
            .iter()
            .enumerate()
            .map(|(i, n)| node_dto(&bc, Some(&t), Some(&t.nav_ids), nav_file.as_deref(), "", i, n))
            .collect())
    } else {
        let doc = bc.nav(&l.tree)?;
        let cbeta_nav = state.cbeta_nav_ids(&l);
        Ok(doc
            .items
            .iter()
            .enumerate()
            .map(|(i, n)| node_dto(&bc, None, cbeta_nav.as_deref(), nav_file.as_deref(), "", i, n))
            .collect())
    }
}

// ------------------------------------------------------------ reader

#[derive(Serialize)]
pub struct PartDto {
    t: String,
    /// highlighted (a hit of the current query)
    hl: bool,
}

#[derive(Serialize)]
pub struct LineDto {
    lb: String,
    parts: Vec<PartDto>,
}

#[derive(Serialize)]
pub struct VolumeItemDto {
    idx: u16,
    label: String,
    path: String,
    exists: bool,
}

#[derive(Serialize)]
pub struct ChapterDto {
    title: String,
    path: String,
    /// line (CBETA `0001c18`) or paragraph (`¶3`) to jump to
    lb: Option<String>,
    depth: usize,
}

/// Resolved display title of a document/node outside the directory tree.
/// `title` is the node's own display title; `parent` is `Some(...)` when the
/// node (directly or via inheritance) has `is_chapter = on` and has a parent
/// node whose display title should accompany it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub(crate) struct DisplayTitle {
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
}

impl DisplayTitle {
    pub(crate) fn pretty(&self) -> String {
        match self.parent.as_deref().filter(|p| !p.is_empty()) {
            Some(p) if !self.title.is_empty() => format!("{} - {}", p, self.title),
            Some(p) => p.to_string(),
            None => self.title.clone(),
        }
    }
}

impl AppState {
    /// Whether `is_chapter` is effectively enabled for `(l, book_id, path)`
    /// (checking the node's own `.meta.json` / `props.db` first, then inherited
    /// values from ancestor folders/notes/navigation groups).
    pub(crate) fn node_is_chapter(&self, l: &Library, book_id: Option<&str>, path: &str) -> bool {
        if l.kind == "zim" {
            return false;
        }
        let mut own_val: Option<String> = if l.kind == "folder" && l.writable {
            self.folder(l)
                .ok()
                .and_then(|f| f.dir_meta_own_dims(path).get("is_chapter").and_then(|v| v.first()).cloned())
        } else {
            None
        };
        if let Some(nid) = self.resolve_to_node_id(&l.id, book_id, path) {
            if let Ok(by_id) = self.props.get_by_id(&l.id, &nid) {
                if let Some(v) = by_id.get("is_chapter").and_then(|v| v.first()) {
                    own_val = Some(v.clone());
                }
            }
        }
        if own_val.is_none() {
            if let Ok(local_own) = self.props.get(&l.id, book_id, path) {
                if let Some(v) = local_own.get("is_chapter").and_then(|v| v.first()) {
                    own_val = Some(v.clone());
                }
            }
        }
        if let Some(v) = own_val {
            return v == "on";
        }
        let mut derived_val: Option<String> = if l.kind == "folder" {
            self.folder(l).ok().and_then(|f| {
                let m = if l.writable { f.dir_meta_inherited_dims(path) } else { f.dir_meta_dims(path) };
                m.and_then(|d| d.get("is_chapter").and_then(|v| v.first()).cloned())
            })
        } else {
            None
        };
        if book_id.is_some() || !path.is_empty() {
            if let Ok(overlay) = index_cmds::index_overlay(self, l) {
                let inherited = if l.kind == "folder" {
                    self.folder(l).ok().map(|f| f.inherited_properties(path, &overlay)).unwrap_or_default()
                } else {
                    let parents: Vec<(String, String)> = match l.kind.as_str() {
                        "cbeta" | "html" if path.starts_with("@nav/") => {
                            let mut current = "@nav".to_string();
                            let mut parts: Vec<_> = path.trim_start_matches("@nav/").split('/').collect();
                            parts.pop();
                            parts
                                .into_iter()
                                .map(|part| {
                                    current.push('/');
                                    current.push_str(part);
                                    (String::new(), current.clone())
                                })
                                .collect()
                        }
                        "cbeta" | "html" => overlay.nav_ancestors(book_id.unwrap_or(path)),
                        "notes" => self
                            .notes(l)
                            .ok()
                            .and_then(|s| s.rows().ok())
                            .and_then(|rows| rows.into_iter().find(|r| r.id.to_string() == path))
                            .map(|r| r.ancestors.into_iter().map(|id| (String::new(), id.to_string())).collect())
                            .unwrap_or_default(),
                        _ => Vec::new(),
                    };
                    overlay.merged(&parents)
                };
                if let Some(v) = inherited.get("is_chapter").and_then(|v| v.first()) {
                    derived_val = Some(v.clone());
                }
            }
        }
        derived_val.as_deref() == Some("on")
    }

    /// Resolve a leaf node's immediate parent display title when `is_chapter` is
    /// effectively enabled, or `None` otherwise. Never walks above the immediate
    /// parent; deduplicates to `None` when the immediate parent shares the leaf's title.
    pub(crate) fn chapter_parent_title(&self, l: &Library, book_id: Option<&str>, path: &str) -> Option<String> {
        if !self.node_is_chapter(l, book_id, path) {
            return None;
        }
        match l.kind.as_str() {
            "folder" => {
                if path.is_empty() {
                    return None;
                }
                let f = self.folder(l).ok()?;
                if f.abs(path).ok().is_some_and(|p| p.is_dir()) {
                    return None;
                }
                let self_title = f.display_title(path);
                let parent_rel = path.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
                let name = if parent_rel.is_empty() {
                    l.title.clone()
                } else {
                    f.display_title(parent_rel)
                };
                Some(name).filter(|s| !s.is_empty() && s.trim() != self_title.trim())
            }
            "notes" => {
                let store = self.notes(l).ok()?;
                let id: i64 = path.parse().ok()?;
                let self_title = store
                    .get(id)
                    .ok()
                    .flatten()
                    .map(|n| n.title)
                    .unwrap_or_default();
                let folders = store.folders_of(id).ok()?;
                folders
                    .last()
                    .cloned()
                    .or_else(|| Some(l.title.clone()))
                    .filter(|s| !s.is_empty() && s.trim() != self_title.trim())
            }
            "html" => {
                let ht = self.html_tree(l).ok()?;
                let leaf = ht.leaf(path)?;
                leaf.folders
                    .last()
                    .cloned()
                    .or_else(|| Some(l.title.clone()))
                    .filter(|s| !s.is_empty() && s.trim() != leaf.title.trim())
            }
            "cbeta" => {
                let target = book_id.unwrap_or(path);
                let self_title = self
                    .bookcase_of(l)
                    .ok()
                    .and_then(|bc| bc.book(target).map(|b| b.title.clone()))
                    .unwrap_or_default();
                let parent = navigation_nodes(self, l)
                    .ok()
                    .and_then(|nodes| find_nav_parent_title(&nodes, target, None));
                parent
                    .or_else(|| Some(l.title.clone()))
                    .filter(|s| !s.is_empty() && s.trim() != self_title.trim())
            }
            _ => None,
        }
    }

    /// Resolve a node's live display title and optional chapter parent title,
    /// falling back to `fallback_title` if the node cannot be read from source.
    pub(crate) fn resolve_display_title(
        &self,
        l: &Library,
        book_id: Option<&str>,
        path: &str,
        fallback_title: &str,
    ) -> DisplayTitle {
        let live_title = match l.kind.as_str() {
            "folder" if !path.is_empty() => self
                .folder(l)
                .ok()
                .filter(|f| f.abs(path).is_ok_and(|p| p.exists()))
                .map(|f| f.display_title(path))
                .filter(|t| !t.is_empty()),
            "notes" if !path.is_empty() => path
                .parse::<i64>()
                .ok()
                .and_then(|id| self.notes(l).ok().and_then(|s| s.get(id).ok().flatten()))
                .map(|n| n.title)
                .filter(|t| !t.is_empty()),
            _ => None,
        };
        let title = live_title.unwrap_or_else(|| fallback_title.to_string());
        let parent = self
            .chapter_parent_title(l, book_id, path)
            .filter(|p| p.trim() != title.trim());
        DisplayTitle { title, parent }
    }
}

#[derive(Serialize)]
pub struct ReaderDto {
    lib: String,
    kind: String,
    node_id: String,
    book_id: Option<String>,
    title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_title: Option<String>,
    author: String,
    path: String,
    juan: u16,
    label: String,
    /// CBETA: the volumes of the book; HTML: the articles of the same folder
    volumes: Vec<VolumeItemDto>,
    chapters: Vec<ChapterDto>,
    lines: Vec<LineDto>,
    /// structured view, hits wrapped in <mark>
    html: String,
    /// number of hits of the query in this document
    hits: usize,
    /// line of the first hit
    first_hit_lb: Option<String>,
    /// raw source (for editing, or read-only mindmap/whiteboard rendering)
    raw: Option<String>,
    /// whether this document can be edited in place
    writable: bool,
    /// folder libraries: file modification stamp (`<mtime_nanos>:<size>`) to detect external edits
    stamp: Option<String>,
    /// extensible per-document view metadata from reading history (e.g. mindmap direction)
    view_extra: Option<serde_json::Value>,
    /// `mindmap` / `whiteboard`, else empty
    content_type: String,
    attribution: Option<String>,
}

fn flatten_chapters(items: &[TocItem], depth: usize, out: &mut Vec<ChapterDto>) {
    for it in items {
        out.push(ChapterDto {
            title: it.link.text.clone(),
            path: it.link.file.clone(),
            lb: it.link.anchor.as_ref().map(|a| a.trim_start_matches('p').to_string()),
            depth,
        });
        flatten_chapters(&it.children, depth + 1, out);
    }
}

/// Hits of the query in a text: plain ranges, count, first line.
fn hits_of(vt: &VolumeText, query: Option<&str>, phrase: Option<bool>) -> (Vec<(usize, usize)>, usize, Option<String>) {
    match query.filter(|q| !q.trim().is_empty()) {
        Some(q) => {
            let mode = if phrase.unwrap_or(false) { MatchMode::Phrase } else { MatchMode::Loose };
            let occ = locate(vt, q, mode);
            let first = occ.first().map(|o| o.lb.clone());
            (occ.iter().map(|o| (o.from, o.to)).collect(), smart_library_core::search::match_region_count(&occ), first)
        }
        None => (Vec::new(), 0, None),
    }
}

/// The line view: the punctuated text cut into lines, hits marked.
fn line_view(vt: &VolumeText, ranges: &[(usize, usize)]) -> Vec<LineDto> {
    let text: Vec<char> = vt.text.chars().collect();
    let mut marks = vec![false; text.len()];
    for &(from, to) in ranges {
        let a = vt.plain_to_text[from] as usize;
        let b = vt.plain_to_text[to - 1] as usize;
        for m in &mut marks[a..=b] {
            *m = true;
        }
    }
    vt.line_spans()
        .into_iter()
        .map(|(lb, a, b)| {
            let mut parts: Vec<PartDto> = Vec::new();
            for i in a..b {
                match parts.last_mut() {
                    Some(p) if p.hl == marks[i] => p.t.push(text[i]),
                    _ => parts.push(PartDto {
                        t: text[i].to_string(),
                        hl: marks[i],
                    }),
                }
            }
            LineDto {
                lb: lb.unwrap_or("").to_string(),
                parts,
            }
        })
        .collect()
}

#[derive(Serialize)]
pub struct MarkdownPreviewDto {
    html: String,
    lines: Vec<LineDto>,
    hits: usize,
}

/// Render live Markdown draft text using the exact same read-only article pipeline
/// as `open_node` (paragraphs, kepan/verse structure, `attach:` images, footnotes).
#[tauri::command]
pub async fn render_markdown_preview(
    lib: String,
    markdown: String,
    query: Option<String>,
    phrase: Option<bool>,
    state: State<'_, AppState>,
) -> Result<MarkdownPreviewDto, String> {
    let l = state.library(&lib)?;
    let asset_prefix = format!("{}{}/", ASSET_PREFIX, l.id);
    let plain = notes::article(&markdown, None);
    let (ranges, hits, _) = hits_of(&plain.text, query.as_deref(), phrase);
    let a = notes::article(
        &markdown,
        Some(&RenderOptions {
            highlights: ranges.clone(),
            asset_prefix,
        }),
    );
    Ok(MarkdownPreviewDto {
        html: a.html.unwrap_or_default(),
        lines: line_view(&a.text, &ranges),
        hits,
    })
}

#[tauri::command]
pub async fn open_node(
    lib: String,
    book_id: Option<String>,
    path: Option<String>,
    node_id: Option<String>,
    query: Option<String>,
    phrase: Option<bool>,
    state: State<'_, AppState>,
) -> Result<ReaderDto, String> {
    let l = state.library(&lib)?;
    let (book_id, path) = if let Some(nid) = node_id.as_deref().filter(|s| !s.is_empty()) {
        if let Some(t) = state.resolve_from_node_id(&l.id, nid) {
            (
                t.book_id.or(book_id),
                if !t.path.is_empty() { Some(t.path) } else { path },
            )
        } else {
            // Never silently open a different file that now occupies the old path.
            let path_matches_nid = path
                .as_deref()
                .filter(|p| !p.is_empty())
                .and_then(|p| state.resolve_to_node_id(&l.id, book_id.as_deref(), p))
                .is_some_and(|cur| cur == nid);
            if !path_matches_nid {
                return Err(format!("找不到节点（{}）：文档可能已被删除或移动", nid));
            }
            (book_id, path)
        }
    } else {
        (book_id, path)
    };
    let mut dto = open_node_inner(&l, book_id, path, query, phrase, &state)?;
    // Always compute the canonical node_id from the resolved document (e.g., CBETA book -> first volume ID).
    let nid = state
        .resolve_to_node_id(&dto.lib, dto.book_id.as_deref(), &dto.path)
        .or_else(|| node_id.filter(|s| !s.is_empty()))
        .unwrap_or_default();
    if dto.view_extra.is_none() && !nid.is_empty() {
        dto.view_extra = state.history.get_extra_node(&dto.lib, &nid).ok().flatten();
    }
    dto.node_id = nid;
    Ok(dto)
}

fn open_node_inner(
    l: &Library,
    book_id: Option<String>,
    path: Option<String>,
    query: Option<String>,
    phrase: Option<bool>,
    state: &AppState,
) -> Result<ReaderDto, String> {
    let asset_prefix = format!("{}{}/", ASSET_PREFIX, l.id);
    let view_extra_book = book_id.clone();
    let view_extra = |p: &str| {
        state
            .resolve_to_node_id(&l.id, view_extra_book.as_deref(), p)
            .and_then(|nid| state.history.get_extra_node(&l.id, &nid).ok().flatten())
            .or_else(|| state.history.get_extra(&l.id, p).ok().flatten())
    };

    if l.kind == "zim" {
        let path = path.ok_or("没有指定文章")?;
        let z = state.zim(l)?;
        let (title, a, ranges, hits, first_hit_lb) = {
            let mut z = z.lock().unwrap();
            let i = z.entry_index(&path).ok_or("ZIM 文章不存在")?;
            let title = z.entry_title(i).ok_or("ZIM 文章不存在")?;
            let plain = z.article(i, None)?;
            let (ranges, hits, first_hit_lb) = hits_of(&plain.search_view(), query.as_deref(), phrase);
            let a = z.article(i, Some(&RenderOptions { highlights: ranges.clone(), asset_prefix }))?;
            (title, a, ranges, hits, first_hit_lb)
        };
        // Release the ZIM mutex BEFORE calling `view_extra(&path)` because
        // `view_extra -> resolve_to_node_id` locks the same ZIM mutex.
        return Ok(ReaderDto { lib: l.id.clone(), kind: l.kind.clone(), node_id: String::new(), book_id: None, title, parent_title: None, author: String::new(), path: path.clone(), juan: 0, label: String::new(), volumes: vec![],
            chapters: a.headings.iter().map(|h| ChapterDto { title: h.text.clone(), path: path.clone(), lb: Some(h.lb.clone()), depth: h.level.saturating_sub(1) as usize }).collect(),
            lines: line_view(&a.text, &ranges), html: a.html.unwrap_or_default(), hits, first_hit_lb, raw: None, writable: false, stamp: None, view_extra: view_extra(&path), content_type: String::new(), attribution: a.attribution });
    }

    if l.kind == "notes" {
        let store = state.notes(l)?;
        let path = path.ok_or("没有指定笔记")?;
        let id: i64 = path.parse().map_err(|_| format!("不是笔记：{}", path))?;
        let note = store.get(id)?.ok_or("笔记不存在")?;
        let note_stamp = notes::note_stamp(note.updated, &note.content);
        let parent_title = state.chapter_parent_title(l, None, &path);
        if note.content_type == smart_library_core::mindmap::TYPE || note.content_type == smart_library_core::whiteboard::TYPE {
            // a mind map or a whiteboard: the reader shows it with its own component
            return Ok(ReaderDto {
                lib: l.id.clone(),
                kind: l.kind.clone(),
                node_id: String::new(),
                book_id: None,
                title: note.title.clone(),
                parent_title,
                author: store.folders_of(id)?.join(" / "),
                path: path.clone(),
                juan: 0,
                label: String::new(),
                volumes: Vec::new(),
                chapters: Vec::new(),
                lines: Vec::new(),
                html: String::new(),
                hits: 0,
                first_hit_lb: None,
                raw: Some(note.content),
                writable: true,
                stamp: Some(note_stamp),
                view_extra: view_extra(&path),
                content_type: if note.content_type == smart_library_core::mindmap::TYPE { "mindmap" } else { "whiteboard" }.into(),
                attribution: None,
            });
        }
        let plain = notes::article(&note.content, None);
        let (ranges, hits, first_hit_lb) = hits_of(&plain.text, query.as_deref(), phrase);
        let a = notes::article(&note.content, Some(&RenderOptions { highlights: ranges.clone(), asset_prefix }));
        let siblings = store.children(note.parent)?;
        return Ok(ReaderDto {
            lib: l.id.clone(),
            kind: l.kind.clone(),
            node_id: String::new(),
            book_id: None,
            title: note.title.clone(),
            parent_title,
            author: store.folders_of(id)?.join(" / "),
            path: path.clone(),
            juan: 0,
            label: String::new(),
            volumes: siblings
                .iter()
                .enumerate()
                .map(|(i, s)| VolumeItemDto { idx: i as u16 + 1, label: s.title.clone(), path: s.id.to_string(), exists: true })
                .collect(),
            chapters: a
                .headings
                .iter()
                .map(|h| ChapterDto {
                    title: h.text.clone(),
                    path: path.clone(),
                    lb: Some(h.lb.clone()),
                    depth: h.level.saturating_sub(1) as usize,
                })
                .collect(),
            lines: line_view(&a.text, &ranges),
            html: a.html.unwrap_or_default(),
            hits,
            first_hit_lb,
            raw: Some(note.content),
            writable: true,
            stamp: Some(note_stamp),
            view_extra: view_extra(&path),
            content_type: String::new(),
            attribution: None,
        });
    }
    if l.kind == "folder" {
        let f = state.folder(l)?;
        let path = path.ok_or("没有指定文件")?;
        let name = path.rsplit('/').next().unwrap_or(&path);
        let file_kind = folder::EditKind::of(name);
        let edit_kind = if f.writable { file_kind } else { None };
        // an editable file: its text goes to the editor (`raw`), the stamp is kept to notice outside changes
        let (raw, stamp) = match edit_kind {
            Some(_) => {
                let (text, stamp) = f.read_edit(&path)?;
                state.stamps.lock().unwrap().insert(format!("{}|{}", l.id, path), stamp.clone());
                let raw = if edit_kind == Some(folder::EditKind::Markdown) { folder::to_editor(&text) } else { text };
                (Some(raw), Some(stamp))
            }
            None => (None, f.stamp(&path).ok()),
        };
        if matches!(file_kind, Some(folder::EditKind::MindMap) | Some(folder::EditKind::Whiteboard)) {
            let raw = match raw {
                Some(t) => Some(t),
                None => Some(f.read_raw(&path)?),
            };
            let parent_title = state.chapter_parent_title(l, None, &path);
            return Ok(ReaderDto {
                lib: l.id.clone(),
                kind: l.kind.clone(),
                node_id: String::new(),
                book_id: None,
                title: f.display_title(&path),
                parent_title,
                author: path.rsplit_once('/').map(|(d, _)| d.replace('/', " / ")).unwrap_or_default(),
                path: path.clone(),
                juan: 0,
                label: String::new(),
                volumes: Vec::new(),
                chapters: Vec::new(),
                lines: Vec::new(),
                html: String::new(),
                hits: 0,
                first_hit_lb: None,
                raw,
                writable: f.writable,
                stamp,
                view_extra: view_extra(&path),
                content_type: file_kind.unwrap().content_type().into(),
                attribution: None,
            });
        }
        let plain = f.article(&path, None)?;
        let (ranges, hits, first_hit_lb) = hits_of(&plain.text, query.as_deref(), phrase);
        let a = f.article(&path, Some(&RenderOptions { highlights: ranges.clone(), asset_prefix }))?;
        let title = f.display_title(&path);
        let parent_title = state.chapter_parent_title(l, None, &path);
        let dir = path.rsplit_once('/').map(|(d, _)| d.replace('/', " / ")).unwrap_or_default();
        return Ok(ReaderDto {
            lib: l.id.clone(),
            kind: l.kind.clone(),
            node_id: String::new(),
            book_id: None,
            title,
            parent_title,
            author: dir,
            path: path.clone(),
            juan: 0,
            label: String::new(),
            volumes: f
                .siblings(&path)
                .iter()
                .enumerate()
                .map(|(i, s)| VolumeItemDto {
                    idx: i as u16 + 1,
                    label: s.title.clone(),
                    path: s.rel.clone(),
                    exists: true,
                })
                .collect(),
            chapters: a
                .headings
                .iter()
                .map(|h| ChapterDto {
                    title: h.text.clone(),
                    path: path.clone(),
                    lb: Some(h.lb.clone()),
                    depth: h.level.saturating_sub(2) as usize,
                })
                .collect(),
            lines: line_view(&a.text, &ranges),
            html: a.html.unwrap_or_default(),
            hits,
            first_hit_lb,
            raw,
            writable: edit_kind.is_some(),
            stamp,
            view_extra: view_extra(&path),
            content_type: String::new(),
            attribution: None,
        });
    }
    let bc = state.bookcase_of(l)?;

    if l.kind == "html" {
        let t = state.html_tree(l)?;
        let path = path.ok_or("没有指定文章")?;
        let leaf = t.leaf(&path).ok_or_else(|| format!("目录里没有这篇文章：{}", path))?;
        let plain = bc.article(&path, None)?;
        let (ranges, hits, first_hit_lb) = hits_of(&plain.text, query.as_deref(), phrase);
        let a = bc.article(&path, Some(&RenderOptions { highlights: ranges.clone(), asset_prefix }))?;
        let siblings = t.siblings(&path);
        let parent_title = state.chapter_parent_title(l, None, &path);
        return Ok(ReaderDto {
            lib: l.id.clone(),
            kind: l.kind.clone(),
            node_id: String::new(),
            book_id: None,
            title: leaf.title.clone(),
            parent_title,
            author: if a.meta.authors.is_empty() {
                leaf.folders.join(" / ")
            } else {
                a.meta.authors.join("、")
            },
            path: path.clone(),
            juan: 0,
            label: String::new(),
            volumes: siblings
                .iter()
                .enumerate()
                .map(|(i, s)| VolumeItemDto {
                    idx: i as u16 + 1,
                    label: s.title.clone(),
                    path: s.path.clone(),
                    exists: true,
                })
                .collect(),
            chapters: a
                .headings
                .iter()
                .map(|h| ChapterDto {
                    title: h.text.clone(),
                    path: path.clone(),
                    lb: Some(h.lb.clone()),
                    depth: h.level.saturating_sub(2) as usize,
                })
                .collect(),
            lines: line_view(&a.text, &ranges),
            html: a.html.unwrap_or_default(),
            hits,
            first_hit_lb,
            raw: None,
            writable: false,
            stamp: None,
            view_extra: view_extra(&path),
            content_type: String::new(),
            attribution: None,
        });
    }

    let book_id = book_id.ok_or("没有指定经号")?;
    let book = bc.book(&book_id).ok_or_else(|| format!("没有这部经：{}", book_id))?;
    let vols = bc.volumes(&book_id);
    let vol = match &path {
        Some(p) => vols.iter().find(|v| &v.path == p),
        None => vols.iter().find(|v| v.exists),
    }
    .ok_or_else(|| format!("{} 没有可读的卷", book_id))?;
    let vt = bc.volume_text(&vol.path)?;
    let (ranges, hits, first_hit_lb) = hits_of(&vt, query.as_deref(), phrase);
    let lines = line_view(&vt, &ranges);
    let html = bc
        .volume_html(&vol.path, &RenderOptions { highlights: ranges, asset_prefix })?
        .html;
    let mut chapters = Vec::new();
    if let Some(toc) = bc.outline(&book_id) {
        flatten_chapters(&toc.chapters, 0, &mut chapters);
    }
    let parent_title = state.chapter_parent_title(l, Some(&book_id), &vol.path);
    Ok(ReaderDto {
        lib: l.id.clone(),
        kind: l.kind.clone(),
        node_id: String::new(),
        book_id: Some(book_id.clone()),
        title: book.title.clone(),
        parent_title,
        author: book.author_info.clone(),
        path: vol.path.clone(),
        juan: vol.idx,
        label: vol.label.clone(),
        volumes: vols
            .iter()
            .map(|v| VolumeItemDto {
                idx: v.idx,
                label: v.label.clone(),
                path: v.path.clone(),
                exists: v.exists,
            })
            .collect(),
        chapters,
        lines,
        html,
        hits,
        first_hit_lb,
        raw: None,
        writable: false,
        stamp: None,
        view_extra: view_extra(&vol.path),
        content_type: String::new(),
        attribution: None,
    })
}

#[derive(Serialize)]
pub struct RawDto {
    /// file, `<package>!/<path>`, or `library / note` for an internal note
    file: String,
    /// xml | html | markdown | json | text
    lang: String,
    text: String,
}

fn raw_lang(name: &str) -> &'static str {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "xml" => "xml",
        "html" | "htm" | "xhtml" => "html",
        "md" | "markdown" => "markdown",
        "json" => "json",
        _ => "text",
    }
}

/// The original text of a document, for the raw data window. Read-only: the
/// file as it is, without the reader's rendering.
#[tauri::command]
pub async fn raw_source(
    lib: String,
    path: Option<String>,
    book_id: Option<String>,
    state: State<'_, AppState>,
) -> Result<RawDto, String> {
    let l = state.library(&lib)?;
    match l.kind.as_str() {
        "notes" => {
            let id: i64 = path.ok_or("没有指定笔记")?.parse().map_err(|_| "笔记编号不对")?;
            let note = state.notes(&l)?.get(id)?.ok_or("笔记不存在")?;
            let lang = match note.content_type.as_str() {
                "mindmap" | "whiteboard" => "json",
                _ => "markdown",
            };
            Ok(RawDto { file: format!("{} / {}", l.title, note.title), lang: lang.to_string(), text: note.content })
        }
        "folder" => {
            let path = path.ok_or("没有指定文件")?;
            if folder::FolderLibrary::has_hidden_segment(&path) {
                return Err("不能访问隐藏或系统文件".into());
            }
            let p = state.folder(&l)?.abs(&path)?;
            let name = path.rsplit('/').next().unwrap_or(&path);
            let ext = name.rsplit_once('.').map(|(_, e)| e.to_lowercase()).unwrap_or_default();
            if smart_library_core::doctext::is_document(&ext) || !folder::is_text_file(name) {
                return Err(format!("{}：这是二进制文档，没有可显示的原始文本", name));
            }
            let bytes = std::fs::read(&p).map_err(|e| format!("{}: {}", p.display(), e))?;
            Ok(RawDto {
                file: p.display().to_string(),
                lang: raw_lang(name).to_string(),
                text: smart_library_core::text::decode_auto(&bytes),
            })
        }
        "cbeta" | "html" => {
            let bc = state.bookcase_of(&l)?;
            let path = match path {
                Some(p) => p,
                None if l.kind == "cbeta" => {
                    let book = book_id.ok_or("没有指定文档")?;
                    bc.first_existing_volume(&book).ok_or_else(|| format!("{} 没有可读的卷", book))?
                }
                None => return Err("没有指定文档".into()),
            };
            let bytes = bc.source.read(&path).ok_or_else(|| format!("{}：数据包里没有这个文件", path))?;
            Ok(RawDto {
                file: format!("{}!/{}", l.source, path),
                lang: raw_lang(&path).to_string(),
                text: smart_library_core::text::decode_auto(&bytes),
            })
        }
        "zim" => {
            let path = path.ok_or("没有指定条目")?;
            let z = state.zim(&l)?;
            let mut z = z.lock().unwrap();
            let index = z.entry_index(&path).ok_or_else(|| format!("没有这个条目：{}", path))?;
            let bytes = z.read(index)?;
            Ok(RawDto {
                file: format!("{}!/{}", l.source, path),
                lang: "html".to_string(),
                text: smart_library_core::text::decode_auto(&bytes),
            })
        }
        kind => Err(format!("这种知识库没有原始文本：{}", kind)),
    }
}

#[derive(Serialize)]
pub struct NodeIdDto {
    /// tab id: `<lib>|<node_id>` (falls back to `<lib>|<path>` if node_id unavailable)
    tab: String,
    lib: String,
    node_id: String,
    book_id: Option<String>,
    path: String,
    /// tab title, e.g. `妙法蓮華經 卷一`
    title: String,
}

#[derive(Serialize)]
pub struct ZimLinkDto {
    lib: Option<String>,
    path: Option<String>,
    lb: Option<String>,
    external_url: Option<String>,
}

#[tauri::command]
pub async fn resolve_zim_link(lib: String, path: String, href: String, state: State<'_, AppState>) -> Result<ZimLinkDto, String> {
    let l = state.library(&lib)?;
    if l.kind != "zim" { return Err("不是 ZIM 知识库".into()); }
    let (target_lib, source_path, target_href) = if let Some(url) = smart_library_core::zim::external_url(&href) {
        if let Some((wiki_id, _)) = smart_library_core::zim::wiki_url(&href) {
            let libraries = state.libraries.read().unwrap();
            let candidate = libraries.iter().find(|x| x.kind == "zim" && x.id == wiki_id)
                .or_else(|| libraries.iter().find(|x| x.kind == "zim" && x.tree == wiki_id)).cloned();
            drop(libraries);
            if let Some(target) = candidate {
                if let Ok(z) = state.zim(&target) {
                    let mut z = z.lock().unwrap();
                    let found = z.resolve_wiki_url(&href);
                    if let Ok((target_path, fragment)) = found {
                        let lb = if let Some(f) = &fragment {
                            z.entry_index(&target_path).and_then(|i| z.article(i, None).ok()).and_then(|a| a.anchors.get(f).cloned())
                        } else { None };
                        if fragment.is_none() || lb.is_some() {
                            return Ok(ZimLinkDto { lib: Some(target.id), path: Some(target_path), lb, external_url: None });
                        }
                    }
                }
            }
        }
        return Ok(ZimLinkDto { lib: None, path: None, lb: None, external_url: Some(url.to_string()) });
    } else { (l, path, href) };
    let z = state.zim(&target_lib)?;
    let mut z = z.lock().unwrap();
    let (path, fragment) = z.resolve_link(&source_path, &target_href)?;
    let lb = if let Some(fragment) = fragment {
        let i = z.entry_index(&path).ok_or("ZIM 文章不存在")?;
        let article = z.article(i, None)?;
        Some(article.anchors.get(&fragment).cloned().ok_or_else(|| format!("文章中没有找到章节：{fragment}"))?)
    } else { None };
    Ok(ZimLinkDto { lib: Some(target_lib.id), path: Some(path), lb, external_url: None })
}

fn open_external_url_sync(url: &str) -> Result<(), String> {
    let url = smart_library_core::zim::external_url(url).ok_or("不支持的外部链接")?;
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        let operation: Vec<u16> = std::ffi::OsStr::new("open").encode_wide().chain(Some(0)).collect();
        let target: Vec<u16> = std::ffi::OsStr::new(url.as_str()).encode_wide().chain(Some(0)).collect();
        let result = unsafe { ShellExecuteW(std::ptr::null_mut(), operation.as_ptr(), target.as_ptr(), std::ptr::null(), std::ptr::null(), 1) };
        if result as isize <= 32 { return Err("无法打开系统浏览器".into()); }
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(url.as_str())
            .spawn()
            .map_err(|_| "无法打开系统浏览器".to_string())?;
        Ok(())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(url.as_str())
            .spawn()
            .map_err(|_| "无法打开系统浏览器".to_string())?;
        Ok(())
    }
    #[cfg(not(any(windows, unix)))]
    { let _ = url; Err("当前系统暂不支持打开外部链接".into()) }
}

#[tauri::command]
pub async fn open_external_url(url: String) -> Result<(), String> {
    open_external_url_sync(&url)
}

#[tauri::command]
pub async fn open_in_file_manager(lib: String, rel: Option<String>, state: State<'_, AppState>) -> Result<(), String> {
    let l = state.library(&lib)?;
    if l.kind != "folder" {
        return Err("只有本地文件夹类型的知识库可以打开本地位置".into());
    }
    let f = state.folder(&l)?;
    let target = match rel.filter(|r| !r.is_empty()) {
        Some(r) => f.abs(&r)?,
        None => f.root.clone(),
    };
    if !target.exists() {
        return Err(format!("路径不存在：{}", target.display()));
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        if target.is_file() {
            let escaped = target.display().to_string().replace('"', "");
            std::process::Command::new("explorer")
                .raw_arg(format!("/select,\"{}\"", escaped))
                .spawn()
                .map_err(|e| format!("无法打开资源管理器：{}", e))?;
        } else {
            std::process::Command::new("explorer")
                .arg(&target)
                .spawn()
                .map_err(|e| format!("无法打开资源管理器：{}", e))?;
        }
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        let mut cmd = std::process::Command::new("open");
        if target.is_file() {
            cmd.arg("-R");
        }
        cmd.arg(&target)
            .spawn()
            .map_err(|e| format!("无法打开 Finder：{}", e))?;
        Ok(())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let dir = if target.is_file() { target.parent().unwrap_or(&target) } else { target.as_path() };
        std::process::Command::new("xdg-open")
            .arg(dir)
            .spawn()
            .map_err(|e| format!("无法打开文件管理器：{}", e))?;
        Ok(())
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = target;
        Err("当前系统暂不支持打开本地位置".into())
    }
}

fn external_context_menu_script(ai_on: bool, token: &str) -> String {
    let ai_flag = if ai_on { "true" } else { "false" };
    format!(
        r#"(function() {{
  if (window.__slExtMenuInstalled) return;
  window.__slExtMenuInstalled = true;
  const AI_ON = {ai_flag};
  const TOKEN = "{token}";
  const _enc = encodeURIComponent;
  const _stringify = JSON.stringify;
  const _createElement = document.createElement.bind(document);
  const clip = (s, n = 18) => s.length > n ? s.slice(0, n) + "…" : s;
  const pageVol = () => ({{ title: document.title || location.href, url: location.href }});
  const sendAction = (payload) => {{
    try {{
      location.href = "http://smartlib-action.localhost/?token=" + _enc(TOKEN) + "&data=" + _enc(_stringify(payload));
    }} catch (_) {{}}
  }};
  const copyStr = async (s) => {{
    try {{
      await navigator.clipboard.writeText(s);
    }} catch (_) {{
      try {{ document.execCommand("copy"); }} catch (_) {{}}
    }}
  }};

  let host = null;
  let shadow = null;
  let box = null;

  function ensureHost() {{
    if (host && document.documentElement.contains(host)) return;
    host = _createElement("div");
    host.id = "__sl_ext_ctx_host";
    host.style.cssText = "position:fixed;inset:0;z-index:2147483647;pointer-events:none;";
    shadow = host.attachShadow({{ mode: "closed" }});
    const style = _createElement("style");
    style.textContent = `
      .menu {{
        position: fixed;
        min-width: 210px;
        max-width: 320px;
        padding: 5px;
        border-radius: 8px;
        font: 13px/1.4 "Microsoft YaHei", "PingFang SC", system-ui, sans-serif;
        box-shadow: 0 8px 28px rgba(0,0,0,0.22);
        pointer-events: auto;
        user-select: none;
        background: #ffffff;
        color: #1f2328;
        border: 1px solid rgba(0,0,0,0.12);
      }}
      @media (prefers-color-scheme: dark) {{
        .menu {{
          background: #25262b;
          color: #e4e6eb;
          border-color: rgba(255,255,255,0.14);
        }}
      }}
      .item {{
        display: block;
        width: 100%;
        text-align: left;
        border: 0;
        background: transparent;
        color: inherit;
        font: inherit;
        padding: 6px 10px;
        border-radius: 5px;
        cursor: pointer;
        white-space: nowrap;
        overflow: hidden;
        text-overflow: ellipsis;
      }}
      .item:hover:not(:disabled) {{
        background: rgba(47, 117, 195, 0.14);
        color: #2f75c3;
      }}
      @media (prefers-color-scheme: dark) {{
        .item:hover:not(:disabled) {{
          background: rgba(96, 165, 250, 0.18);
          color: #60a5fa;
        }}
      }}
      .item:disabled {{
        opacity: 0.45;
        cursor: default;
      }}
      .sep {{
        height: 1px;
        margin: 4px 6px;
        background: rgba(128,128,128,0.22);
      }}
    `;
    box = _createElement("div");
    box.className = "menu";
    box.style.display = "none";
    shadow.appendChild(style);
    shadow.appendChild(box);
    (document.documentElement || document.body).appendChild(host);
  }}

  function closeMenu() {{
    if (box) box.style.display = "none";
    if (host) host.style.pointerEvents = "none";
  }}

  window.addEventListener("mousedown", (e) => {{
    if (e.target !== host) closeMenu();
  }}, true);
  window.addEventListener("keydown", (e) => {{
    if (e.key === "Escape") closeMenu();
  }}, true);
  window.addEventListener("scroll", closeMenu, true);
  window.addEventListener("blur", closeMenu);

  window.addEventListener("contextmenu", (e) => {{
    if (!e.isTrusted) return;
    e.preventDefault();
    e.stopPropagation();
    ensureHost();
    const text = (window.getSelection()?.toString() || "").trim();
    const items = [];
    if (text) {{
      const q = clip(text);
      items.push({{ label: "复制文字", action: () => copyStr(text) }});
      items.push("sep");
      items.push({{ label: "全文检索：" + q, action: () => sendAction({{ type: "search", text }}) }});
      items.push({{ label: "全文检索（精确检索）：" + q, action: () => sendAction({{ type: "phrase", text }}) }});
      items.push({{ label: "快捷检索（经名、作译者等）：" + q, action: () => sendAction({{ type: "quick", text }}) }});
      items.push({{ label: "页内查找：" + q, action: () => window.find && window.find(text, false, false, true) }});
      items.push("sep");
      items.push({{ label: "加入笔记…", action: () => sendAction({{ type: "note", text, vol: pageVol() }}) }});
      const d = new Date();
      const pad = (n) => String(n).padStart(2, "0");
      const today = `${{d.getFullYear()}}-${{pad(d.getMonth() + 1)}}-${{pad(d.getDate())}}`;
      items.push({{ label: `追加到今日记：${{today}}`, action: () => sendAction({{ type: "diary", text, vol: pageVol() }}) }});
      items.push({{ label: "追加到最近的笔记", action: () => sendAction({{ type: "note-last", text, vol: pageVol() }}) }});
      if (AI_ON) {{
        items.push("sep");
        items.push({{ label: "发给 AI 助手", action: () => sendAction({{ type: "ai-external", text, vol: pageVol(), autoSend: false }}) }});
        items.push({{ label: "AI 解释选中文字", action: () => sendAction({{ type: "ai-external", text, vol: pageVol(), prompt: "请用通俗准确的现代汉语解释以上引文，并说明其核心背景与要点。", autoSend: true }}) }});
      }}
    }} else {{
      items.push({{ label: "后退", action: () => history.back() }});
      items.push({{ label: "前进", action: () => history.forward() }});
      items.push({{ label: "刷新", action: () => location.reload() }});
      items.push("sep");
      items.push({{ label: "复制页面链接", action: () => copyStr(location.href) }});
      items.push({{ label: "在系统浏览器中打开", action: () => sendAction({{ type: "open-system-browser", url: location.href }}) }});
    }}

    box.innerHTML = "";
    for (const it of items) {{
      if (it === "sep") {{
        const s = _createElement("div");
        s.className = "sep";
        box.appendChild(s);
      }} else {{
        const b = _createElement("button");
        b.type = "button";
        b.className = "item";
        b.textContent = it.label;
        b.onclick = (ev) => {{
          if (!ev.isTrusted) return;
          ev.stopPropagation();
          closeMenu();
          it.action();
        }};
        box.appendChild(b);
      }}
    }}
    host.style.pointerEvents = "auto";
    box.style.display = "block";
    box.style.left = "0px";
    box.style.top = "0px";
    const r = box.getBoundingClientRect();
    const x = Math.max(6, Math.min(e.clientX, window.innerWidth - r.width - 8));
    const y = Math.max(6, Math.min(e.clientY, window.innerHeight - r.height - 8));
    box.style.left = x + "px";
    box.style.top = y + "px";
  }}, true);
}})();"#
    )
}

static EXT_WIN_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_external_token(seq: u64) -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let mut h1 = RandomState::new().build_hasher();
    h1.write_u64(seq);
    h1.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
    );
    let mut h2 = RandomState::new().build_hasher();
    h2.write_u64(h1.finish() ^ (std::process::id() as u64));
    format!("{:016x}{:016x}", h1.finish(), h2.finish())
}

fn parse_external_action_url(nav_url: &tauri::Url, expected_token: &str) -> Option<serde_json::Value> {
    if nav_url.scheme() != "http" || nav_url.host_str() != Some("smartlib-action.localhost") {
        return None;
    }
    let mut token_ok = false;
    let mut raw_data = None;
    for (k, v) in nav_url.query_pairs() {
        if k == "token" && v == expected_token && !expected_token.is_empty() {
            token_ok = true;
        } else if k == "data" {
            raw_data = Some(v.into_owned());
        }
    }
    if !token_ok {
        return None;
    }
    serde_json::from_str::<serde_json::Value>(&raw_data?).ok()
}

fn external_window_nav_allowed(nav_url: &tauri::Url) -> bool {
    if smart_library_core::zim::external_url(nav_url.as_str()).is_none() {
        return false;
    }
    let Some(host) = nav_url.host_str() else {
        return false;
    };
    let h = host.trim_matches(['[', ']']).to_ascii_lowercase();
    if h == "localhost" || h.ends_with(".localhost") {
        return false;
    }
    if let Ok(ip) = h.parse::<std::net::IpAddr>() {
        match ip {
            std::net::IpAddr::V4(v4) => {
                if v4.is_loopback() || v4.is_link_local() || v4.is_unspecified() {
                    return false;
                }
            }
            std::net::IpAddr::V6(v6) => {
                if v6.is_loopback()
                    || v6.is_unspecified()
                    || (v6.segments()[0] & 0xffc0) == 0xfe80
                    || v6.to_ipv4_mapped().is_some_and(|v4| {
                        v4.is_loopback() || v4.is_link_local() || v4.is_unspecified()
                    })
                {
                    return false;
                }
            }
        }
    }
    true
}

fn is_allowed_external_action_type(kind: &str) -> bool {
    matches!(
        kind,
        "search" | "phrase" | "quick" | "note" | "diary" | "note-last" | "ai-external" | "open-system-browser"
    )
}

fn create_external_window(app: &AppHandle, parsed: tauri::Url, ai_on: bool) -> Result<(), String> {
    if !external_window_nav_allowed(&parsed) {
        return Err("不支持在内置窗口中打开本机或受限地址".into());
    }
    let seq = EXT_WIN_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let label = format!("ext-{seq}");
    let token = next_external_token(seq);
    let expected_token = token.clone();
    let title = parsed.host_str().unwrap_or("外部链接").to_string();
    let app_for_nav = app.clone();
    let app_for_new = app.clone();
    tauri::WebviewWindowBuilder::new(app, &label, tauri::WebviewUrl::External(parsed))
        .title(&title)
        .inner_size(1100.0, 780.0)
        .min_inner_size(640.0, 480.0)
        .initialization_script(external_context_menu_script(ai_on, &token))
        .on_navigation(move |nav_url| {
            if nav_url.scheme() == "http" && nav_url.host_str() == Some("smartlib-action.localhost") {
                if let Some(payload) = parse_external_action_url(nav_url, &expected_token) {
                    let kind = payload.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    if is_allowed_external_action_type(kind) {
                        if kind == "open-system-browser" {
                            if let Some(u) = payload.get("url").and_then(|v| v.as_str()) {
                                let _ = open_external_url_sync(u);
                            }
                        } else {
                            let _ = app_for_nav.emit_to("main", "popout-action", payload);
                        }
                    }
                }
                return false;
            }
            external_window_nav_allowed(nav_url)
        })
        .on_new_window(move |new_url, _features| {
            if external_window_nav_allowed(&new_url) {
                let app_handle = app_for_new.clone();
                std::thread::spawn(move || {
                    let _ = create_external_window(&app_handle, new_url, ai_on);
                });
            }
            tauri::webview::NewWindowResponse::Deny
        })
        .build()
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub async fn open_external_window(url: String, ai_on: Option<bool>, app: AppHandle) -> Result<(), String> {
    let valid = smart_library_core::zim::external_url(&url).ok_or("不支持的外部链接")?;
    let parsed = tauri::Url::parse(valid.as_str()).map_err(|e| e.to_string())?;
    create_external_window(&app, parsed, ai_on.unwrap_or(false))
}

/// Which document a request means (the first readable volume of a book when
/// `path` is absent), without reading it: the tab id is `<lib>|<node_id>`.
#[tauri::command]
pub async fn resolve_node(
    lib: String,
    book_id: Option<String>,
    path: Option<String>,
    node_id: Option<String>,
    state: State<'_, AppState>,
) -> Result<NodeIdDto, String> {
    let l = state.library(&lib)?;
    let (book_id, path) = if let Some(nid) = node_id.as_deref().filter(|s| !s.is_empty()) {
        if let Some(t) = state.resolve_from_node_id(&l.id, nid) {
            (
                t.book_id.or(book_id),
                if !t.path.is_empty() { Some(t.path) } else { path },
            )
        } else {
            // Never silently open a different file that now occupies the old path.
            let path_matches_nid = path
                .as_deref()
                .filter(|p| !p.is_empty())
                .and_then(|p| state.resolve_to_node_id(&l.id, book_id.as_deref(), p))
                .is_some_and(|cur| cur == nid);
            if !path_matches_nid {
                return Err(format!("找不到节点（{}）：文档可能已被删除或移动", nid));
            }
            (book_id, path)
        }
    } else {
        (book_id, path)
    };
    let make_dto = |book_id: Option<String>, path: String, title: String| -> NodeIdDto {
        // Always derive canonical node_id from the resolved document (e.g. CBETA book -> first volume ID).
        let nid = state
            .resolve_to_node_id(&l.id, book_id.as_deref(), &path)
            .or_else(|| node_id.clone().filter(|s| !s.is_empty()))
            .unwrap_or_default();
        let key = if !nid.is_empty() { nid.as_str() } else { path.as_str() };
        NodeIdDto {
            tab: format!("{}|{}", l.id, key),
            lib: l.id.clone(),
            node_id: nid,
            book_id,
            path,
            title,
        }
    };
    if l.kind == "zim" {
        let path = path.ok_or("没有指定文章")?;
        let z = state.zim(&l)?;
        let mut z = z.lock().unwrap();
        let i = z.entry_index(&path).ok_or("ZIM 文章不存在")?;
        let title = z.entry_title(i).ok_or("ZIM 文章不存在")?;
        drop(z);
        return Ok(make_dto(None, path, title));
    }
    if l.kind == "notes" {
        let path = path.ok_or("没有指定笔记")?;
        let id: i64 = path.parse().map_err(|_| format!("不是笔记：{}", path))?;
        let note = state.notes(&l)?.get(id)?.ok_or("笔记不存在")?;
        return Ok(make_dto(None, path, note.title));
    }
    if l.kind == "folder" {
        let path = path.ok_or("没有指定文件")?;
        let title = state.folder(&l).map(|f| f.display_title(&path)).unwrap_or_else(|_| {
            folder::title_of(path.rsplit('/').next().unwrap_or(&path)).to_string()
        });
        return Ok(make_dto(None, path, title));
    }
    if l.kind == "html" {
        let t = state.html_tree(&l)?;
        let path = path.ok_or("没有指定文章")?;
        let leaf = t.leaf(&path).ok_or_else(|| format!("目录里没有这篇文章：{}", path))?;
        return Ok(make_dto(None, path, leaf.title.clone()));
    }
    let bc = state.bookcase_of(&l)?;
    let book_id = book_id.ok_or("没有指定经号")?;
    let book = bc.book(&book_id).ok_or_else(|| format!("没有这部经：{}", book_id))?;
    let vols = bc.volumes(&book_id);
    let vol = match &path {
        Some(p) => vols.iter().find(|v| &v.path == p),
        None => vols.iter().find(|v| v.exists),
    }
    .ok_or_else(|| format!("{} 没有可读的卷", book_id))?;
    Ok(make_dto(Some(book_id.clone()), vol.path.clone(), format!("{} {}", book.title, vol.label)))
}

// ------------------------------------------------------------ search

/// A node of the tree as a search range: its library and what is below it.
/// CBETA and HTML libraries list the books / articles (the front end has the
/// whole tree); folder and note libraries are loaded lazily, so only `rel`
/// (folder path / note id) comes and the files or notes are found here.
#[derive(Deserialize, Clone)]
pub struct WithinDto {
    lib: String,
    #[serde(default)]
    books: Vec<String>,
    #[serde(default)]
    paths: Vec<String>,
    /// the subtrees of folder / notes libraries (a folder path or a note id)
    #[serde(default)]
    rels: Vec<String>,
    rel: Option<String>,
    /// the whole library (a library root in the search range list)
    #[serde(default)]
    whole: bool,
}

fn resolve_within(state: &AppState, w: &WithinDto) -> Result<Within, String> {
    let l = state.library(&w.lib)?;
    let mut within = Within { books: w.books.clone(), paths: w.paths.clone() };
    let mut rels: Vec<&str> = w.rels.iter().map(|r| r.as_str()).collect();
    rels.extend(w.rel.as_deref());
    rels.retain(|r| !r.is_empty());
    if !rels.is_empty() {
        if l.kind == "folder" {
            let prefixes: Vec<String> = rels.iter().map(|r| format!("{}/", r)).collect();
            within.paths = state
                .folder(&l)?
                .files()
                .into_iter()
                .filter(|f| rels.contains(&f.rel.as_str()) || prefixes.iter().any(|p| f.rel.starts_with(p)))
                .map(|f| f.rel)
                .collect();
        } else if l.kind == "notes" {
            let store = state.notes(&l)?;
            let mut ids = std::collections::BTreeSet::new();
            for rel in &rels {
                let id: i64 = rel.parse().map_err(|_| "笔记编号不对")?;
                ids.extend(store.descendants(id)?);
            }
            within.paths = ids.iter().map(|i| i.to_string()).collect();
        }
    }
    Ok(within)
}

#[derive(Serialize)]
pub struct SnippetDto {
    lb: String,
    pos: usize,
    parts: Vec<PartDto>,
}

#[derive(Serialize)]
pub struct HitDto {
    lib: String,
    library_title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    node_id: Option<String>,
    book_id: Option<String>,
    title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_title: Option<String>,
    /// `卷三` for CBETA, the folder for articles
    subtitle: String,
    path: String,
    score: f32,
    occurrences: usize,
    snippets: Vec<SnippetDto>,
}

#[derive(Serialize)]
pub struct FacetValueDto {
    name: String,
    count: u64,
}

#[derive(Serialize)]
pub struct FacetDto {
    /// e.g. `/bulei`
    root: String,
    label: String,
    values: Vec<FacetValueDto>,
}

#[derive(Serialize)]
pub struct LibCountDto {
    id: String,
    title: String,
    count: usize,
}

#[derive(Serialize, Clone)]
pub struct UpdatingLibDto {
    id: String,
    title: String,
}

#[derive(Serialize)]
pub struct SearchDto {
    /// Hit counts of indexed libraries, plus the selected library if its index is unavailable.
    libraries: Vec<LibCountDto>,
    unavailable_libraries: Vec<String>,
    /// Libraries currently rebuilding/updating their index in the background;
    /// the frontend shows a non-blocking banner and auto-refreshes when done.
    updating_libraries: Vec<UpdatingLibDto>,
    /// The library whose results follow, or None for a merged page.
    lib: Option<String>,
    index_unavailable: bool,
    kind: String,
    total_volumes: usize,
    total_books: usize,
    page: usize,
    pages: usize,
    millis: f64,
    facets: Vec<FacetDto>,
    hits: Vec<HitDto>,
}

/// The search range list as one range per library (`None`: the whole library).
fn ranges_of(state: &AppState, withins: Vec<WithinDto>) -> Result<HashMap<String, Option<Within>>, String> {
    let mut ranges: HashMap<String, Option<Within>> = HashMap::new();
    for w in withins {
        let item = if w.whole { None } else { Some(resolve_within(state, &w)?) };
        match (ranges.get_mut(&w.lib), item) {
            (Some(None), _) => {}
            (Some(slot), None) => *slot = None,
            (Some(Some(have)), Some(more)) => {
                have.books.extend(more.books);
                have.paths.extend(more.paths);
            }
            (None, item) => {
                ranges.insert(w.lib.clone(), item);
            }
        }
    }
    Ok(ranges)
}

#[derive(Serialize)]
pub struct RandomDto {
    lib: String,
    book_id: Option<String>,
    title: String,
    subtitle: String,
    path: String,
    lb: String,
    sentence: String,
}

fn random_below(n: usize) -> usize {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1);
    let mut x = (t ^ SEQ.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed).wrapping_mul(0x2545_F491_4F6C_DD1D)) | 1;
    for _ in 0..3 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
    }
    (x % n.max(1) as u64) as usize
}

/// A random sentence ("I'm feeling lucky"): a random document of the search
/// range (and filters of the current library), a random sentence of it.
#[tauri::command]
pub async fn random_sentence(
    lib: Option<String>,
    filters: Option<Vec<FilterDto>>,
    withins: Option<Vec<WithinDto>>,
    state: State<'_, AppState>,
) -> Result<RandomDto, String> {
    let ranges = ranges_of(&state, withins.unwrap_or_default())?;
    let mut libs = state.libraries.read().unwrap().clone();
    if !ranges.is_empty() {
        libs.retain(|l| ranges.contains_key(&l.id));
    }
    if let Some(id) = lib.as_ref().filter(|id| libs.iter().any(|l| &l.id == *id)) {
        libs.retain(|l| &l.id == id);
    }
    let filters: Vec<Filter> = filters
        .unwrap_or_default()
        .into_iter()
        .filter(|f| !f.values.is_empty() && lib.is_some())
        .map(|f| Filter { root: f.root, values: f.values })
        .collect();
    // several tries: some documents have no sentence of a good length
    for _ in 0..8 {
        let mut counts = Vec::new();
        for l in &libs {
            if let Some(idx) = state.index(&l.id) {
                let mut r = SearchRequest::new("");
                r.within = ranges.get(&l.id).cloned().flatten();
                r.filters = filters.clone();
                counts.push((l.clone(), idx.count(&r)?));
            }
        }
        let total: usize = counts.iter().map(|c| c.1).sum();
        if total == 0 {
            return Err("范围内没有可搜索的文档（需要先建立索引）".into());
        }
        let mut k = random_below(total);
        let mut chosen = None;
        for (l, n) in &counts {
            if k < *n {
                chosen = Some(l.clone());
                break;
            }
            k -= n;
        }
        let l = chosen.ok_or("没有可用的知识库")?;
        let idx = state.index(&l.id).ok_or("索引不可用")?;
        let mut req = SearchRequest::new("");
        req.within = ranges.get(&l.id).cloned().flatten();
        req.filters = filters.clone();
        req.limit = 1;
        req.offset = k;
        let r = idx.search(&req)?;
        let Some(h) = r.hits.first() else { continue };
        let vt = if is_article(&l) {
            article_of(&state, &l, &h.path, None).map(|a| a.text)
        } else {
            state.bookcase_of(&l)?.volume_text(&h.path)
        };
        let Ok(vt) = vt else { continue };
        // sentences: cut after 。？！； of the punctuated text, 8-60 chars, mostly Chinese
        let mut sentences: Vec<String> = Vec::new();
        let mut cur = String::new();
        for c in vt.text.chars() {
            if c == '\n' {
                cur.clear();
                continue;
            }
            cur.push(c);
            if "。？！；".contains(c) {
                let t = cur.trim().to_string();
                let len = t.chars().count();
                let han = t.chars().filter(|c| ('\u{4e00}'..='\u{9fff}').contains(c)).count();
                if (8..=60).contains(&len) && han * 10 >= len * 7 {
                    sentences.push(t);
                }
                cur.clear();
            }
        }
        if sentences.is_empty() {
            continue;
        }
        let sentence = sentences[random_below(sentences.len())].clone();
        let lb = locate(&vt, &sentence, MatchMode::Phrase).first().map(|o| o.lb.clone()).unwrap_or_default();
        let subtitle = if is_article(&l) { String::new() } else { format!("卷{}", smart_library_core::bookcase::chinese_number(h.juan as u32)) };
        return Ok(RandomDto {
            lib: l.id.clone(),
            book_id: if is_article(&l) { None } else { Some(h.book.clone()) },
            title: h.title.clone(),
            subtitle,
            path: h.path.clone(),
            lb,
            sentence,
        });
    }
    Err("没有找到合适的句子，请再试一次".into())
}

/// One facet filter of the search page: one of the `values` of a dimension.
#[derive(Deserialize, Clone)]
pub struct FilterDto {
    root: String,
    values: Vec<String>,
}

/// Full-text search. `query` may be empty (everything, to browse); `filters`
/// are the ticked facet values (one of the values of every dimension);
/// `withins` the search range list: the union of its items, per library.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn search(
    query: String,
    phrase: bool,
    lib: Option<String>,
    filters: Option<Vec<FilterDto>>,
    withins: Option<Vec<WithinDto>>,
    page: Option<usize>,
    limit: Option<usize>,
    merge: Option<bool>,
    skip_dirty_sync: Option<bool>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<SearchDto, String> {
    let start = std::time::Instant::now();
    let mut req = SearchRequest::new(&query);
    req.mode = if phrase { MatchMode::Phrase } else { MatchMode::Loose };
    req.limit = limit.unwrap_or(20).clamp(1, 100);
    req.filters = filters
        .unwrap_or_default()
        .into_iter()
        .filter(|f| !f.values.is_empty())
        .map(|f| Filter { root: f.root, values: f.values })
        .collect();

    let libs = state.libraries.read().unwrap().clone();
    // Reconcile any dirty libraries before searching (unless caller explicitly opts out,
    // e.g. PropsDialog fetching autocomplete facet suggestions during continuous editing).
    let reconcile = if skip_dirty_sync.unwrap_or(false) {
        index_cmds::ReconcileOutcome::default()
    } else {
        state.reconcile_dirty_libraries(Some(&app), &libs, index_cmds::DirtySyncMode::BeforeSearch)
    };
    if reconcile.notes_synced {
        let _ = app.emit("note-index-synced", ());
    }
    let updating_libraries: Vec<UpdatingLibDto> = reconcile
        .rebuilding_libs
        .iter()
        .filter_map(|id| {
            libs.iter()
                .find(|l| &l.id == id)
                .map(|l| UpdatingLibDto {
                    id: l.id.clone(),
                    title: l.title.clone(),
                })
        })
        .collect();
    let mut indexed = Vec::new();
    let mut unavailable_libraries = Vec::new();
    for l in &libs {
        if let Some(idx) = state.index(&l.id) {
            indexed.push((l, idx));
        } else {
            unavailable_libraries.push(l.title.clone());
        }
    }
    if indexed.is_empty() {
        return Err("还没有可搜索的知识库：请先为知识库建立索引".into());
    }
    // Each indexed library has its own range. Libraries without a range are searched in full.
    let mut withins = withins.unwrap_or_default();
    withins.retain(|w| indexed.iter().any(|(lib, _)| lib.id == w.lib));
    let mut ranges = ranges_of(&state, withins)?;
    // Counts per library ignore attribute filters (those belong to the displayed library).
    let mut counts = Vec::new();
    for (l, idx) in &indexed {
        let mut r = SearchRequest::new(&query);
        r.mode = req.mode;
        r.within = ranges.get(&l.id).cloned().flatten();
        counts.push(LibCountDto {
            id: l.id.clone(),
            title: l.title.clone(),
            count: idx.count(&r)?,
        });
    }
    let page = page.unwrap_or(1).max(1);
    if let Some(requested) = lib.as_ref().filter(|id| merge == Some(false) && !counts.iter().any(|count| &count.id == *id)) {
        if let Some(library) = libs.iter().find(|item| &item.id == requested) {
            counts.push(LibCountDto { id: library.id.clone(), title: library.title.clone(), count: 0 });
            return Ok(SearchDto {
                libraries: counts,
                unavailable_libraries,
                updating_libraries,
                lib: Some(library.id.clone()),
                index_unavailable: true,
                kind: library.kind.clone(),
                total_volumes: 0,
                total_books: 0,
                page: 1,
                pages: 0,
                millis: start.elapsed().as_secs_f64() * 1000.0,
                facets: Vec::new(),
                hits: Vec::new(),
            });
        }
    }
    let merge_results = match (merge, lib.as_ref()) {
        (Some(true), None) => req.filters.is_empty(),
        (Some(false), Some(id)) => !libs.iter().any(|library| &library.id == id),
        _ => false,
    };
    if merge_results && counts.len() > 1 {
        let sizes: Vec<_> = counts.iter().map(|library| library.count).collect();
        let total_volumes = sizes.iter().sum::<usize>();
        let pages = total_volumes.div_ceil(req.limit);
        let page = page.min(pages.max(1));
        let slots = merged_search_slots(&sizes, (page - 1) * req.limit, req.limit);
        let mut slices = vec![None; indexed.len()];
        for &(source, rank) in &slots {
            slices[source].get_or_insert(rank..rank).end = rank + 1;
        }
        let mut by_library = Vec::with_capacity(indexed.len());
        for ((library, index), slice) in indexed.iter().zip(slices) {
            let mut hits = Vec::new();
            if let Some(slice) = slice {
                let mut request = SearchRequest::new(&query);
                request.mode = req.mode;
                request.within = ranges.remove(&library.id).flatten();
                request.offset = slice.start;
                request.limit = slice.len();
                hits = search_hit_dtos(&state, library, &request, &index.top_hits(&request)?)?;
            }
            by_library.push(hits.into_iter());
        }
        let hits = slots.into_iter().filter_map(|(source, _)| by_library[source].next()).collect();
        return Ok(SearchDto {
            libraries: counts,
            unavailable_libraries,
            updating_libraries,
            lib: None,
            index_unavailable: false,
            kind: String::new(),
            total_volumes,
            total_books: 0,
            page,
            pages,
            millis: start.elapsed().as_secs_f64() * 1000.0,
            facets: Vec::new(),
            hits,
        });
    }
    // the asked library, else the first one with hits
    let selected = lib.as_ref()
        .filter(|id| counts.iter().any(|c| &c.id == *id))
        .cloned()
        .or_else(|| counts.iter().find(|c| c.count > 0).map(|c| c.id.clone()))
        .unwrap_or_else(|| counts[0].id.clone());
    if lib.is_some_and(|id| id != selected) {
        req.filters.clear();
    }
    req.within = ranges.remove(&selected).flatten();
    let (l, idx) = indexed.iter().find(|(l, _)| l.id == selected).ok_or("索引不可用")?;
    req.offset = (page - 1) * req.limit;
    let r = idx.search(&req)?;
    let hits = search_hit_dtos(&state, l, &req, &r.hits)?;
    let facets = r
        .facets
        .iter()
        .map(|f| FacetDto {
            root: f.root.clone(),
            label: facet_label(&f.root).to_string(),
            values: f
                .values
                .iter()
                .map(|(n, c)| FacetValueDto {
                    name: n.clone(),
                    count: *c,
                })
                .collect(),
        })
        .collect();
    Ok(SearchDto {
        libraries: counts,
        unavailable_libraries,
        updating_libraries,
        lib: Some(selected),
        index_unavailable: false,
        kind: l.kind.clone(),
        total_volumes: r.total_volumes,
        total_books: r.total_books,
        page,
        pages: r.total_volumes.div_ceil(req.limit),
        millis: start.elapsed().as_secs_f64() * 1000.0,
        facets,
        hits,
    })
}

/// Interleave equal ranks in library order. Skip complete rounds before the page
/// using hit counts, so no earlier pages have to be fetched from any index.
fn merged_search_slots(sizes: &[usize], offset: usize, limit: usize) -> Vec<(usize, usize)> {
    let before = |rank| sizes.iter().map(|&size| size.min(rank)).sum::<usize>();
    let max_rank = sizes.iter().copied().max().unwrap_or(0);
    let (mut lo, mut hi) = (0, max_rank);
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if before(mid) <= offset {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let mut skip = offset - before(lo);
    let mut slots = Vec::new();
    for rank in lo..max_rank {
        for (source, _) in sizes.iter().enumerate().filter(|(_, size)| **size > rank) {
            if skip > 0 {
                skip -= 1;
            } else {
                slots.push((source, rank));
                if slots.len() == limit {
                    return slots;
                }
            }
        }
    }
    slots
}

#[cfg(test)]
mod merged_search_tests {
    use super::merged_search_slots;

    #[test]
    fn pages_interleave_ranked_hits_across_uneven_libraries() {
        let sizes = [4, 0, 2, 1];
        assert_eq!(merged_search_slots(&sizes, 0, 2), [(0, 0), (2, 0)]);
        assert_eq!(merged_search_slots(&sizes, 2, 2), [(3, 0), (0, 1)]);
        assert_eq!(merged_search_slots(&sizes, 4, 2), [(2, 1), (0, 2)]);
        assert_eq!(merged_search_slots(&sizes, 6, 2), [(0, 3)]);
        assert!(merged_search_slots(&sizes, 7, 2).is_empty());
    }
}

fn search_hit_dtos(state: &AppState, l: &Library, req: &SearchRequest, ranked: &[Hit]) -> Result<Vec<HitDto>, String> {
    let html = if l.kind == "html" && !ranked.is_empty() { Some(state.html_tree(l)?) } else { None };
    let browsing = req.query.trim().is_empty();
    let mut hits = Vec::with_capacity(ranked.len());
    for h in ranked {
        let text = if browsing {
            Err(String::new())
        } else if is_article(l) {
            article_of(state, l, &h.path, None).map(|a| a.search_view())
        } else {
            state.bookcase_of(l)?.volume_text(&h.path)
        };
        let (occurrences, sn) = match text {
            _ if browsing => (0, Vec::new()), // no words to show
            Ok(vt) => {
                let occ = locate(&vt, &req.query, req.mode);
                let sn = snippets(&vt, &occ, 24, 3)
                    .into_iter()
                    .map(|s| SnippetDto {
                        lb: s.lb,
                        pos: s.pos,
                        parts: s.parts.into_iter().map(|(t, hl)| PartDto { t, hl }).collect(),
                    })
                    .collect();
                (smart_library_core::search::match_region_count(&occ), sn)
            }
            Err(_) => (0, Vec::new()), // listed but unreadable: shown without snippets
        };
        let subtitle = match &html {
            Some(t) => t.leaf(&h.path).map(|x| x.folders.join(" / ")).unwrap_or_default(),
            None if l.kind == "notes" => h
                .path
                .parse::<i64>()
                .ok()
                .and_then(|id| state.notes(l).ok()?.folders_of(id).ok())
                .map(|f| f.join(" / "))
                .unwrap_or_default(),
            None if l.kind == "zim" => String::new(),
            None if l.kind == "folder" => h.path.rsplit_once('/').map(|(d, _)| d.replace('/', " / ")).unwrap_or_default(),
            None => format!("卷{}", smart_library_core::bookcase::chinese_number(h.juan as u32)),
        };
        let book_id = if is_article(l) { None } else { Some(h.book.clone()) };
        let dt = state.resolve_display_title(l, book_id.as_deref(), &h.path, &h.title);
        let node_id = state.resolve_to_node_id(&l.id, book_id.as_deref(), &h.path);
        hits.push(HitDto {
            lib: l.id.clone(),
            library_title: l.title.clone(),
            node_id,
            book_id,
            title: dt.title,
            parent_title: dt.parent,
            subtitle,
            path: h.path.clone(),
            score: h.score,
            occurrences,
            snippets: sn,
        });
    }
    Ok(hits)
}

// ------------------------------------------------------------ quick search

#[derive(Serialize)]
pub struct QuickItemDto {
    lib: String,
    /// `book`, `chapter`, `juan`, `article`; `cite` for a CBETA citation
    /// found in the query, `cite_missing` when it leads nowhere
    kind: &'static str,
    title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_title: Option<String>,
    /// the book of a chapter or juan, the folders of an article
    context: String,
    author: String,
    book_id: Option<String>,
    path: Option<String>,
    lb: Option<String>,
    /// citations: the quoted passage, highlighted when the volume opens
    quote: Option<String>,
}

#[derive(Serialize)]
pub struct QuickDto {
    /// matches in every library (also those not shown)
    libraries: Vec<LibCountDto>,
    total: usize,
    max_limit: usize,
    millis: f64,
    items: Vec<QuickItemDto>,
    /// large ZIM libraries whose disk title index is not ready yet
    #[serde(skip_serializing_if = "Vec::is_empty")]
    building: Vec<String>,
}

/// Title quick search (design-spec 8.7) in one library or, without `lib`, in
/// all of them (merged by match quality, then library order).
#[tauri::command]
pub async fn quick_search(
    query: String,
    lib: Option<String>,
    limit: Option<usize>,
    quote: Option<String>,
    within: Option<WithinDto>,
    pinyin: Option<bool>,
    state: State<'_, AppState>,
) -> Result<QuickDto, String> {
    let start = std::time::Instant::now();
    let limit = limit.unwrap_or(200).clamp(1, 5000);
    let use_pinyin = pinyin.unwrap_or(false);
    // `#...`: a command to go to a CBETA book, juan or line, nothing else
    let command = query.trim_start().starts_with('#');
    let words = query_words(&query);
    let libs = state.libraries.read().unwrap().clone();
    let within = match &within {
        Some(w) => Some((w.lib.clone(), resolve_within(&state, w)?)),
        None => None,
    };
    // When scoped to a single library via `within`, only load that library's
    // titles instead of preparing every library first.
    let target_libs: Vec<Library> = match &within {
        Some((wl, _)) => libs.iter().filter(|l| &l.id == wl).cloned().collect(),
        None => libs.clone(),
    };
    let (indexes, building) = titles_of(&state, &target_libs);
    let mut counts = Vec::new();
    enum QuickHit {
        Mem(usize),
        DiskZim { path: String, title: String },
    }
    let mut all: Vec<(smart_library_core::titles::Rank, usize, usize, QuickHit)> = Vec::new();
    let mut extra_total: usize = 0;
    for (n, (l, src)) in indexes.iter().enumerate() {
        match src {
            TitleSource::Mem(t) => {
                let mut m = if command { Vec::new() } else { t.search_with_pinyin(&words, use_pinyin) };
                if let Some((wl, w)) = &within {
                    if &l.id != wl {
                        m.clear();
                    } else {
                        let books: HashSet<&str> = w.books.iter().map(|s| s.as_str()).collect();
                        let paths: HashSet<&str> = w.paths.iter().map(|s| s.as_str()).collect();
                        m.retain(|(_, i)| {
                            let e = &t.entries[*i];
                            t.book_id(e).is_some_and(|b| books.contains(b)) || e.path.as_deref().is_some_and(|p| paths.contains(p))
                        });
                    }
                }
                counts.push(LibCountDto {
                    id: l.id.clone(),
                    title: l.title.clone(),
                    count: m.len(),
                });
                if lib.as_deref().is_none_or(|id| id == l.id) {
                    all.extend(m.into_iter().map(|(r, i)| (r, n, i, QuickHit::Mem(i))));
                }
            }
            TitleSource::DiskZim(store) => {
                let excluded = within.as_ref().is_some_and(|(wl, _)| &l.id != wl);
                let (cnt, mut m) = if command || excluded {
                    (0, Vec::new())
                } else {
                    let aliases = state.library_aliases(l);
                    store.search_with_pinyin(&words, &aliases, limit, use_pinyin)
                };
                if let Some((wl, w)) = &within {
                    if &l.id == wl {
                        let paths: HashSet<&str> = w.paths.iter().map(|s| s.as_str()).collect();
                        m.retain(|(_, p, _)| paths.contains(p.as_str()));
                    }
                }
                counts.push(LibCountDto {
                    id: l.id.clone(),
                    title: l.title.clone(),
                    count: if within.is_some() { m.len() } else { cnt },
                });
                if lib.as_deref().is_none_or(|id| id == l.id) {
                    if within.is_none() {
                        extra_total += cnt.saturating_sub(m.len());
                    }
                    all.extend(
                        m.into_iter()
                            .enumerate()
                            .map(|(ord, (r, path, title))| (r, n, ord, QuickHit::DiskZim { path, title })),
                    );
                }
            }
        }
    }
    // a `#` command, or a pasted CBETA citation `(CBETA 2025.Q1, T15, no.
    // 614, p. 269c29)`: its passage first, whatever library tab is chosen
    let mut cites = Vec::new();
    let citations = if command {
        let mut c: Vec<_> = parse_command(&query).into_iter().collect();
        if let Some(c) = c.first_mut() {
            c.quote = quote.filter(|q| !q.trim().is_empty());
        }
        c
    } else {
        parse_citations(&query)
    };
    if !citations.is_empty() {
        let cbeta = libs.iter().find(|l| l.kind == "cbeta");
        for c in citations {
            let target = cbeta.and_then(|l| state.bookcase_of(l).ok()).and_then(|bc| bc.resolve_citation(&c));
            cites.push(match (cbeta, target) {
                (Some(l), Some(t)) => QuickItemDto {
                    lib: l.id.clone(),
                    kind: "cite",
                    title: format!("{} {} {}", t.book_id, t.title, t.label).trim_end().to_string(),
                    parent_title: None,
                    context: c.text.clone(),
                    author: String::new(),
                    book_id: Some(t.book_id),
                    path: t.path,
                    lb: t.lb,
                    quote: c.quote.clone(),
                },
                _ => QuickItemDto {
                    lib: cbeta.map(|l| l.id.clone()).unwrap_or_default(),
                    kind: "cite_missing",
                    title: if cbeta.is_some() { "没有找到这部经、卷或行".into() } else { "没有绑定 CBETA，无法定位".into() },
                    parent_title: None,
                    context: c.text.clone(),
                    author: String::new(),
                    book_id: None,
                    path: None,
                    lb: None,
                    quote: None,
                },
            });
        }
    }
    let matched = all.len();
    let total = matched + extra_total;
    let items = if limit < matched {
        all.select_nth_unstable_by(limit, |a, b| (a.0, a.1, a.2).cmp(&(b.0, b.1, b.2)));
        &mut all[..limit]
    } else {
        &mut all[..]
    };
    items.sort_unstable_by_key(|a| (a.0, a.1, a.2));
    let items = items
        .iter()
        .map(|(_, n, _, hit)| {
            let (l, src) = &indexes[*n];
            match (src, hit) {
                (TitleSource::Mem(t), QuickHit::Mem(i)) => {
                    let e = &t.entries[*i];
                    let kind = e.kind.as_str();
                    let parent_title = if kind != "folder" {
                        e.path
                            .as_deref()
                            .and_then(|p| state.chapter_parent_title(l, t.book_id(e), p))
                    } else {
                        None
                    };
                    QuickItemDto {
                        lib: l.id.clone(),
                        kind,
                        title: e.title.clone(),
                        parent_title,
                        context: t.context(e).to_string(),
                        author: t.author(e).to_string(),
                        book_id: t.book_id(e).map(|s| s.to_string()),
                        path: e.path.clone(),
                        lb: e.lb.clone(),
                        quote: None,
                    }
                }
                (_, QuickHit::DiskZim { path, title }) => QuickItemDto {
                    lib: l.id.clone(),
                    kind: "article",
                    title: title.clone(),
                    parent_title: None,
                    context: l.title.clone(),
                    author: String::new(),
                    book_id: None,
                    path: Some(path.clone()),
                    lb: None,
                    quote: None,
                },
                _ => unreachable!(),
            }
        })
        .collect::<Vec<_>>();
    let total = total + cites.len();
    let items = cites.into_iter().chain(items).collect();
    Ok(QuickDto {
        libraries: counts,
        total,
        max_limit: 5000,
        millis: start.elapsed().as_secs_f64() * 1000.0,
        items,
        building,
    })
}

#[derive(Serialize)]
pub struct PastedCiteDto {
    /// `#T15, no. 614, p. 269c29`
    command: String,
    quote: Option<String>,
}

/// Pasted text with a CBETA citation: the `#` command it means and its quote.
#[tauri::command]
pub async fn citation_command(text: String) -> Result<Option<PastedCiteDto>, String> {
    Ok(parse_citations(&text).into_iter().next().map(|c| PastedCiteDto {
        command: c.command(),
        quote: c.quote,
    }))
}

enum TitleSource {
    Mem(Arc<TitleIndex>),
    DiskZim(Arc<smart_library_core::zim_titles::ZimTitleStore>),
}

/// The title lists of the libraries that can be read, built in parallel
/// the first time (a library that cannot be opened is left out).
/// Large ZIM libraries are never built synchronously here so quick search stays
/// responsive and never races with `prepare_titles`; unready large ZIM IDs are
/// returned in the second tuple element.
fn titles_of(state: &AppState, libs: &[Library]) -> (Vec<(Library, TitleSource)>, Vec<String>) {
    enum LoadResult {
        Ready(TitleSource),
        Building,
        Unavailable,
    }
    std::thread::scope(|s| {
        let jobs: Vec<_> = libs
            .iter()
            .map(|l| {
                s.spawn(move || {
                    if state.is_large_zim_lib(l) {
                        match state.zim_title_store_if_ready(l) {
                            Some(store) => LoadResult::Ready(TitleSource::DiskZim(store)),
                            None => LoadResult::Building,
                        }
                    } else {
                        match state.titles(l) {
                            Ok(t) => LoadResult::Ready(TitleSource::Mem(t)),
                            Err(_) => LoadResult::Unavailable,
                        }
                    }
                })
            })
            .collect();
        let mut ready = Vec::new();
        let mut building = Vec::new();
        for (l, j) in libs.iter().zip(jobs) {
            match j.join().unwrap_or(LoadResult::Unavailable) {
                LoadResult::Ready(t) => ready.push((l.clone(), t)),
                LoadResult::Building => building.push(l.id.clone()),
                LoadResult::Unavailable => {}
            }
        }
        (ready, building)
    })
}

#[tauri::command]
pub fn to_pinyin(text: String) -> String {
    smart_library_core::pinyin::to_pinyin(&text)
}

#[tauri::command]
pub fn pinyin_convert(text: String) -> smart_library_core::pinyin::PinyinResult {
    smart_library_core::pinyin::convert(&text)
}

#[tauri::command]
pub async fn pinyin_text(state: State<'_, AppState>) -> Result<String, String> {
    Ok(std::fs::read_to_string(state.config_dir.join("pinyin.txt")).unwrap_or_default())
}

#[tauri::command]
pub async fn set_pinyin_text(text: String, state: State<'_, AppState>) -> Result<usize, String> {
    std::fs::create_dir_all(&state.config_dir).map_err(|e| e.to_string())?;
    let path = state.config_dir.join("pinyin.txt");
    if text.trim().is_empty() {
        let _ = std::fs::remove_file(&path);
    } else {
        std::fs::write(&path, &text).map_err(|e| e.to_string())?;
    }
    let n = smart_library_core::pinyin::set_user(&text);
    for t in state.titles.read().unwrap().values() {
        t.invalidate_pinyin();
    }
    Ok(n)
}

#[derive(Serialize, Clone)]
struct TitlesProgressDto {
    lib: String,
    done: usize,
    total: usize,
}

#[derive(Serialize, Clone)]
struct TitlesDoneDto {
    lib: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

struct TitlesBuildingGuard<'a> {
    set: &'a Mutex<HashSet<String>>,
    id: String,
}

impl Drop for TitlesBuildingGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.set.lock() {
            guard.remove(&self.id);
        }
    }
}

/// Build the title lists in the background, so that the first quick search
/// does not wait. A big ZIM takes a while to open; the library's node in the
/// tree shows `titles-progress` until `titles-done` arrives.
#[tauri::command]
pub async fn prepare_titles(app: AppHandle) -> Result<(), String> {
    std::thread::spawn(move || {
        let state = app.state::<AppState>();
        let libs = state.libraries.read().unwrap().clone();
        let st: &AppState = &state;
        std::thread::scope(|s| {
            for l in &libs {
                let app = app.clone();
                s.spawn(move || {
                    if st.is_large_zim_lib(l) {
                        if st.zim_title_store_if_ready(l).is_some() {
                            return;
                        }
                        if !st.titles_building.lock().unwrap().insert(l.id.clone()) {
                            return;
                        }
                        let _guard = TitlesBuildingGuard {
                            set: &st.titles_building,
                            id: l.id.clone(),
                        };
                        let emit = |done: usize, total: usize| {
                            let _ = app.emit("titles-progress", TitlesProgressDto { lib: l.id.clone(), done, total });
                        };
                        emit(0, 0);
                        let err = st.zim_title_store_with(l, Some(&emit)).err();
                        if let Some(ref e) = err {
                            eprintln!("prepare_titles failed for large ZIM {}: {}", l.id, e);
                        }
                        drop(_guard);
                        let _ = app.emit("titles-done", TitlesDoneDto { lib: l.id.clone(), error: err });
                        return;
                    }
                    if st.titles.read().unwrap().contains_key(&l.id) {
                        return;
                    }
                    if !st.titles_building.lock().unwrap().insert(l.id.clone()) {
                        return; // another prepare_titles is building this one
                    }
                    let _guard = TitlesBuildingGuard {
                        set: &st.titles_building,
                        id: l.id.clone(),
                    };
                    let emit = |done: usize, total: usize| {
                        let _ = app.emit("titles-progress", TitlesProgressDto { lib: l.id.clone(), done, total });
                    };
                    emit(0, 0);
                    let err = st.titles_with(l, Some(&emit)).err();
                    if let Some(ref e) = err {
                        eprintln!("prepare_titles failed for {}: {}", l.id, e);
                    }
                    drop(_guard);
                    let _ = app.emit("titles-done", TitlesDoneDto { lib: l.id.clone(), error: err });
                });
            }
        });
    });
    Ok(())
}

#[derive(Serialize)]
pub struct BookRefTargetDto {
    pub lib: String,
    pub lib_title: String,
    pub is_current_lib: bool,
    pub kind: &'static str,
    pub title: String,
    pub context: String,
    pub author: String,
    pub book_id: Option<String>,
    pub path: Option<String>,
    pub folder_path: Option<String>,
    pub lb: Option<String>,
    pub is_alias: bool,
}

#[derive(Serialize)]
pub struct ResolveBookRefsDto {
    pub version: u64,
    pub pending: bool,
    pub matches: HashMap<String, Vec<BookRefTargetDto>>,
}

/// Resolve book titles mentioned inside an opened read-only document against
/// already-loaded title indexes (current library first, then other libraries,
/// script-folded via `TitleIndex::exact_matches`). Never blocks on large
/// libraries still building in `prepare_titles`; sets `pending = true` so the
/// reader can refresh once `titles-done` arrives.
#[tauri::command]
pub async fn resolve_book_refs(
    lib: String,
    path: Option<String>,
    book_id: Option<String>,
    titles: Vec<String>,
    state: State<'_, AppState>,
) -> Result<ResolveBookRefsDto, String> {
    let libs = state.libraries.read().unwrap().clone();
    let mut ready: Vec<(Library, TitleSource)> = Vec::with_capacity(libs.len());
    let mut pending = false;

    for l in &libs {
        if state.is_large_zim_lib(l) {
            if let Some(store) = state.zim_title_store_if_ready(l) {
                ready.push((l.clone(), TitleSource::DiskZim(store)));
                continue;
            }
            pending = true;
            continue;
        }
        if let Some(t) = state.titles.read().unwrap().get(&l.id).cloned() {
            ready.push((l.clone(), TitleSource::Mem(t)));
            continue;
        }
        let is_building = state.titles_building.lock().unwrap().contains(&l.id);
        let is_fast = matches!(l.kind.as_str(), "notes" | "folder") || l.id == lib;
        if !is_building && is_fast {
            if let Ok(t) = state.titles(l) {
                ready.push((l.clone(), TitleSource::Mem(t)));
                continue;
            }
        }
        pending = true;
    }

    let version = state.titles_version.load(Ordering::Relaxed);
    let mut matches: HashMap<String, Vec<BookRefTargetDto>> = HashMap::new();
    let mut seen_queries: HashSet<String> = HashSet::new();

    for raw in titles {
        let trimmed = raw.trim();
        if trimmed.is_empty() || !seen_queries.insert(trimmed.to_string()) {
            continue;
        }
        // (is_other_lib, is_folder, is_alias, lib_order, entry_order, dto)
        let mut hits: Vec<(u8, u8, u8, usize, usize, BookRefTargetDto)> = Vec::new();
        let mut seen_targets: HashSet<(String, Option<String>, Option<String>)> = HashSet::new();

        for (lib_order, (l, src)) in ready.iter().enumerate() {
            let is_current_lib = l.id == lib;
            let idx = match src {
                TitleSource::Mem(t) => t,
                TitleSource::DiskZim(store) => {
                    for (entry_order, (target_path, target_title)) in store.exact_matches(trimmed).into_iter().enumerate() {
                        if is_current_lib && path.as_deref() == Some(target_path.as_str()) {
                            continue;
                        }
                        let dedup_key = (l.id.clone(), None, Some(target_path.clone()));
                        if !seen_targets.insert(dedup_key) {
                            continue;
                        }
                        hits.push((
                            if is_current_lib { 0 } else { 1 },
                            0,
                            0,
                            lib_order,
                            entry_order,
                            BookRefTargetDto {
                                lib: l.id.clone(),
                                lib_title: l.title.clone(),
                                is_current_lib,
                                kind: "article",
                                title: target_title,
                                context: l.title.clone(),
                                author: String::new(),
                                book_id: None,
                                path: Some(target_path),
                                folder_path: None,
                                lb: None,
                                is_alias: false,
                            },
                        ));
                    }
                    continue;
                }
            };
            let raw_hits = idx.exact_matches(trimmed);

            // Collect matched article paths in this library first so a book folder that
            // already has a matched document directly inside it is not shown twice.
            let matched_article_paths: Vec<&str> = raw_hits
                .iter()
                .filter_map(|&(entry_idx, _)| {
                    let e = &idx.entries[entry_idx];
                    (e.kind == smart_library_core::titles::TitleKind::Article)
                        .then_some(e.path.as_deref())
                        .flatten()
                })
                .collect();

            for (entry_order, (entry_idx, is_alias)) in raw_hits.into_iter().enumerate() {
                let e = &idx.entries[entry_idx];
                let is_folder = e.kind == smart_library_core::titles::TitleKind::Folder;
                let target_book_id = idx.book_id(e).map(|s| s.to_string());
                let mut target_path = e.path.clone();
                let mut folder_path: Option<String> = None;
                let context = idx.context(e).to_string();

                if is_folder {
                    let Some(fp) = e.path.as_deref() else { continue };
                    let prefix = format!("{}/", fp.trim_end_matches('/'));
                    // Skip self-reference when the currently opened document is inside this book folder.
                    if is_current_lib && path.as_deref().is_some_and(|p| p == fp || p.starts_with(&prefix)) {
                        continue;
                    }
                    // Suppress redundant parent folder when a concrete document inside it already matched.
                    if matched_article_paths.iter().any(|p| p.starts_with(&prefix)) {
                        continue;
                    }
                    // Folders locate in the library tree rather than opening an arbitrary first file.
                    folder_path = Some(fp.to_string());
                    target_path = None;
                } else if is_current_lib {
                    // Skip self-reference to the currently opened document.
                    let same_book = target_book_id.is_some()
                        && target_book_id == book_id
                        && (target_path.is_none() || target_path == path);
                    let same_path = target_path.is_some() && target_path == path;
                    if same_book || same_path {
                        continue;
                    }
                }

                let dedup_key = (
                    l.id.clone(),
                    target_book_id.clone(),
                    target_path.clone().or_else(|| folder_path.clone()),
                );
                if !seen_targets.insert(dedup_key) {
                    continue;
                }

                hits.push((
                    if is_current_lib { 0 } else { 1 },
                    if is_folder { 1 } else { 0 },
                    if is_alias { 1 } else { 0 },
                    lib_order,
                    entry_order,
                    BookRefTargetDto {
                        lib: l.id.clone(),
                        lib_title: l.title.clone(),
                        is_current_lib,
                        kind: e.kind.as_str(),
                        title: e.title.clone(),
                        context,
                        author: idx.author(e).to_string(),
                        book_id: target_book_id,
                        path: target_path,
                        folder_path,
                        lb: e.lb.clone(),
                        is_alias,
                    },
                ));
            }
        }

        if !hits.is_empty() {
            hits.sort_by_key(|h| (h.0, h.1, h.2, h.3, h.4));
            matches.insert(trimmed.to_string(), hits.into_iter().map(|h| h.5).collect());
        }
    }

    Ok(ResolveBookRefsDto { version, pending, matches })
}

#[derive(Serialize)]
pub struct SiblingKepansDto {
    pub path: String,
    pub title: String,
    pub kepans: Vec<smart_library_core::article::KepanEntry>,
}

/// Extract ordered 科判 outlines across sibling documents in the same series
/// (`第n课`/`第n修法`…) or folder, ignoring `.json` files and `科判` docs.
#[tauri::command]
pub async fn sibling_kepans(
    lib: String,
    path: String,
    state: State<'_, AppState>,
) -> Result<Vec<SiblingKepansDto>, String> {
    let l = state.library(&lib)?;
    match l.kind.as_str() {
        "notes" => {
            let store = state.notes(&l)?;
            tauri::async_runtime::spawn_blocking(move || {
                let id: i64 = path.parse().map_err(|_| format!("不是笔记：{}", path))?;
                let note = store.get(id)?.ok_or("笔记不存在")?;
                let children = store.children(note.parent)?;
                let sibs: Vec<(String, String)> = children
                    .iter()
                    .filter(|s| !s.mind && !s.board)
                    .map(|s| (s.id.to_string(), s.title.clone()))
                    .collect();
                let selected = smart_library_core::article::select_kepan_siblings(&sibs, &path, &note.title);
                let opts = RenderOptions::default();
                let mut out = Vec::with_capacity(selected.len());
                for (sp, st) in selected {
                    if let Ok(sid) = sp.parse::<i64>() {
                        if let Ok(Some(sn)) = store.get(sid) {
                            let a = notes::article(&sn.content, Some(&opts));
                            out.push(SiblingKepansDto { path: sp, title: st, kepans: a.kepans });
                        }
                    }
                }
                Ok(out)
            })
            .await
            .map_err(|e| format!("读取兄弟笔记科判失败：{}", e))?
        }
        "folder" => {
            let f = state.folder(&l)?;
            tauri::async_runtime::spawn_blocking(move || {
                let cur_title = f.display_title(&path);
                let sibs: Vec<(String, String)> = f
                    .siblings(&path)
                    .into_iter()
                    .filter(|s| {
                        !matches!(
                            folder::EditKind::of(&s.name),
                            Some(folder::EditKind::MindMap) | Some(folder::EditKind::Whiteboard)
                        )
                    })
                    .map(|s| (s.rel, s.title))
                    .collect();
                let selected = smart_library_core::article::select_kepan_siblings(&sibs, &path, &cur_title);
                let opts = RenderOptions::default();
                let mut out = Vec::with_capacity(selected.len());
                for (sp, st) in selected {
                    if let Ok(a) = f.article(&sp, Some(&opts)) {
                        out.push(SiblingKepansDto { path: sp, title: st, kepans: a.kepans });
                    }
                }
                Ok(out)
            })
            .await
            .map_err(|e| format!("读取兄弟文档科判失败：{}", e))?
        }
        "html" => {
            let bc = state.bookcase_of(&l)?;
            let t = state.html_tree(&l)?;
            tauri::async_runtime::spawn_blocking(move || {
                let leaf = t.leaf(&path).ok_or_else(|| format!("目录里没有这篇文章：{}", path))?;
                let sibs: Vec<(String, String)> = t
                    .siblings(&path)
                    .iter()
                    .map(|s| (s.path.clone(), s.title.clone()))
                    .collect();
                let selected = smart_library_core::article::select_kepan_siblings(&sibs, &path, &leaf.title);
                let opts = RenderOptions::default();
                let mut out = Vec::with_capacity(selected.len());
                for (sp, st) in selected {
                    if let Ok(a) = bc.article(&sp, Some(&opts)) {
                        out.push(SiblingKepansDto { path: sp, title: st, kepans: a.kepans });
                    }
                }
                Ok(out)
            })
            .await
            .map_err(|e| format!("读取兄弟文章科判失败：{}", e))?
        }
        _ => Ok(Vec::new()),
    }
}

fn parse_para_lb_num(lb: &str) -> Option<usize> {
    lb.strip_prefix('¶')?.parse::<usize>().ok()
}

/// Extract detected 科判 (with in-doc + optional cross-sibling parent/child links)
/// and grouped 颂词/偈颂 from a document for AI / MCP tools.
pub async fn ai_doc_structure(
    lib: String,
    path: String,
    include_kepan: bool,
    include_verses: bool,
    include_siblings: bool,
    state: State<'_, AppState>,
) -> Result<serde_json::Value, String> {
    let l = state.library(&lib)?;
    let (title, kepans_raw, verses_raw) = match l.kind.as_str() {
        "notes" => {
            let store = state.notes(&l)?;
            let p = path.clone();
            tauri::async_runtime::spawn_blocking(move || {
                let id: i64 = p.parse().map_err(|_| format!("不是笔记：{}", p))?;
                let note = store.get(id)?.ok_or("笔记不存在")?;
                let a = notes::article(&note.content, Some(&RenderOptions::default()));
                Ok::<_, String>((note.title, a.kepans, a.verses))
            })
            .await
            .map_err(|e| format!("读取笔记结构失败：{}", e))??
        }
        "folder" => {
            let f = state.folder(&l)?;
            let p = path.clone();
            tauri::async_runtime::spawn_blocking(move || {
                let title = f.display_title(&p);
                let a = f.article(&p, Some(&RenderOptions::default()))?;
                Ok::<_, String>((title, a.kepans, a.verses))
            })
            .await
            .map_err(|e| format!("读取文档结构失败：{}", e))??
        }
        "html" => {
            let bc = state.bookcase_of(&l)?;
            let t = state.html_tree(&l)?;
            let p = path.clone();
            tauri::async_runtime::spawn_blocking(move || {
                let leaf = t.leaf(&p).ok_or_else(|| format!("目录里没有这篇文章：{}", p))?;
                let a = bc.article(&p, Some(&RenderOptions::default()))?;
                Ok::<_, String>((leaf.title.clone(), a.kepans, a.verses))
            })
            .await
            .map_err(|e| format!("读取文章结构失败：{}", e))??
        }
        other => {
            return Err(format!(
                "当前知识库类型（{}）暂不支持文档科判/偈颂结构识别（支持 folder / html / notes）",
                other
            ));
        }
    };

    let linked_kepans = if include_kepan {
        if include_siblings && !kepans_raw.is_empty() {
            let sibs = sibling_kepans(lib.clone(), path.clone(), state).await.unwrap_or_default();
            if sibs.iter().any(|s| s.path == path) {
                let doc_refs: Vec<(&str, &str, &[smart_library_core::article::KepanEntry])> = sibs
                    .iter()
                    .map(|s| (s.path.as_str(), s.title.as_str(), s.kepans.as_slice()))
                    .collect();
                smart_library_core::article::build_kepan_links(&doc_refs, &path)
            } else {
                smart_library_core::article::build_kepan_links(&[(&path, &title, &kepans_raw)], &path)
            }
        } else {
            smart_library_core::article::build_kepan_links(&[(&path, &title, &kepans_raw)], &path)
        }
    } else {
        Vec::new()
    };

    // Group contiguous verse paragraphs (consecutive ¶N) and attach nearest preceding kepan.
    let mut grouped_verses: Vec<serde_json::Value> = Vec::new();
    if include_verses && !verses_raw.is_empty() {
        let kepan_positions: Vec<(usize, &str, &str)> = linked_kepans
            .iter()
            .filter_map(|k| parse_para_lb_num(&k.lb).map(|n| (n, k.lb.as_str(), k.label.as_str())))
            .collect();
        let mut cur_lb = String::new();
        let mut cur_last_num: Option<usize> = None;
        let mut cur_lines: Vec<String> = Vec::new();

        let flush = |out: &mut Vec<serde_json::Value>,
                     lb: &mut String,
                     lines: &mut Vec<String>,
                     kpos: &[(usize, &str, &str)]| {
            if lines.is_empty() {
                return;
            }
            let start_num = parse_para_lb_num(lb);
            let nearest_kepan = start_num.and_then(|sn| kpos.iter().rev().find(|(kn, _, _)| *kn < sn));
            let mut obj = serde_json::Map::new();
            obj.insert("lb".into(), serde_json::json!(lb.clone()));
            obj.insert("text".into(), serde_json::json!(lines.join("\n")));
            if let Some((_, klb, klabel)) = nearest_kepan {
                obj.insert("kepan_lb".into(), serde_json::json!(klb));
                if !klabel.is_empty() {
                    obj.insert("kepan_label".into(), serde_json::json!(klabel));
                }
            }
            out.push(serde_json::Value::Object(obj));
            lb.clear();
            lines.clear();
        };

        for v in &verses_raw {
            let num = parse_para_lb_num(&v.lb);
            let contiguous = match (cur_last_num, num) {
                (Some(prev), Some(now)) => now == prev + 1,
                _ => false,
            };
            if !cur_lines.is_empty() && !contiguous {
                flush(&mut grouped_verses, &mut cur_lb, &mut cur_lines, &kepan_positions);
            }
            if cur_lines.is_empty() {
                cur_lb = v.lb.clone();
            }
            cur_lines.push(v.text.clone());
            cur_last_num = num;
        }
        flush(&mut grouped_verses, &mut cur_lb, &mut cur_lines, &kepan_positions);
    }

    let mut out = serde_json::Map::new();
    out.insert("lib".into(), serde_json::json!(lib));
    out.insert("path".into(), serde_json::json!(path));
    out.insert("title".into(), serde_json::json!(title));
    if include_kepan {
        out.insert("kepan_count".into(), serde_json::json!(linked_kepans.len()));
        out.insert("kepans".into(), serde_json::to_value(&linked_kepans).unwrap_or_default());
    }
    if include_verses {
        out.insert("verse_count".into(), serde_json::json!(grouped_verses.len()));
        out.insert("verses".into(), serde_json::Value::Array(grouped_verses));
    }
    Ok(serde_json::Value::Object(out))
}

/// Extract unique `《…》` book references from any document and optionally resolve
/// each title against loaded library title indexes (respecting `denied_libs`).
pub async fn ai_doc_book_refs(
    lib: String,
    book_id: Option<String>,
    path: Option<String>,
    resolve: bool,
    denied_libs: &std::collections::HashSet<String>,
    state: State<'_, AppState>,
) -> Result<serde_json::Value, String> {
    let dto = open_node(lib.clone(), book_id.clone(), path.clone(), None, None, None, state.clone()).await?;
    let owned_lines: Vec<(String, String)> = dto
        .lines
        .iter()
        .map(|l| (l.lb.clone(), l.parts.iter().map(|p| p.t.as_str()).collect::<String>()))
        .collect();
    let occs = smart_library_core::article::extract_book_refs(
        owned_lines.iter().map(|(lb, text)| (lb.as_str(), text.as_str())),
    );

    let (resolved_map, pending) = if resolve && !occs.is_empty() {
        let titles: Vec<String> = occs.iter().map(|o| o.title.clone()).collect();
        match resolve_book_refs(lib.clone(), Some(dto.path.clone()), dto.book_id.clone(), titles, state).await {
            Ok(res) => (res.matches, res.pending),
            Err(_) => (HashMap::new(), false),
        }
    } else {
        (HashMap::new(), false)
    };

    let refs: Vec<serde_json::Value> = occs
        .into_iter()
        .map(|o| {
            let mut obj = serde_json::Map::new();
            obj.insert("title".into(), serde_json::json!(o.title));
            obj.insert("count".into(), serde_json::json!(o.count));
            obj.insert("lbs".into(), serde_json::json!(o.lbs));
            if resolve {
                let targets: Vec<serde_json::Value> = resolved_map
                    .get(&o.title)
                    .map(|list| {
                        list.iter()
                            .filter(|t| !denied_libs.contains(&t.lib))
                            .map(|t| {
                                let mut tobj = serde_json::Map::new();
                                tobj.insert("lib".into(), serde_json::json!(t.lib));
                                tobj.insert("lib_title".into(), serde_json::json!(t.lib_title));
                                tobj.insert("kind".into(), serde_json::json!(t.kind));
                                tobj.insert("title".into(), serde_json::json!(t.title));
                                if let Some(ref b) = t.book_id {
                                    tobj.insert("book_id".into(), serde_json::json!(b));
                                }
                                if let Some(ref p) = t.path {
                                    tobj.insert("path".into(), serde_json::json!(p));
                                }
                                if let Some(ref fp) = t.folder_path {
                                    tobj.insert("folder_path".into(), serde_json::json!(fp));
                                }
                                if let Some(ref lb) = t.lb {
                                    tobj.insert("lb".into(), serde_json::json!(lb));
                                }
                                if !t.author.is_empty() {
                                    tobj.insert("author".into(), serde_json::json!(t.author));
                                }
                                serde_json::Value::Object(tobj)
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                obj.insert("targets".into(), serde_json::Value::Array(targets));
            }
            serde_json::Value::Object(obj)
        })
        .collect();

    Ok(serde_json::json!({
        "lib": dto.lib,
        "path": dto.path,
        "title": dto.title,
        "ref_count": refs.len(),
        "pending": pending,
        "refs": refs,
    }))
}

// ------------------------------------------------------------ citation

/// The place of a passage as a citation, to copy with the text: CBETA's own
/// format `(CBETA 2025.Q1, T15, no. 614, p. 269c29)`, else
/// `—— 《title》 · library · ¶3`.
#[tauri::command]
pub async fn cite_text(
    lib: String,
    path: String,
    book_id: Option<String>,
    lb: Option<String>,
    title: String,
    state: State<'_, AppState>,
) -> Result<String, String> {
    let l = state.library(&lib)?;
    if l.kind == "cbeta" {
        let bc = state.bookcase_of(&l)?;
        let vol = path.split('/').nth(2).unwrap_or("");
        let id = book_id.unwrap_or_default();
        let split = id.find(|c: char| c.is_ascii_digit()).unwrap_or(id.len());
        let number = id[split..].trim_start_matches('0');
        let mut s = format!("(CBETA {}, {}, no. {}", bc.data_version(), vol, if number.is_empty() { "0" } else { number });
        if let Some(lb) = lb.filter(|l| l.len() > 4 && l.is_char_boundary(4)) {
            let (page, rest) = lb.split_at(4);
            s.push_str(&format!(", p. {}{}", page.trim_start_matches('0'), rest));
        }
        s.push(')');
        return Ok(s);
    }
    let dt = state.resolve_display_title(&l, book_id.as_deref(), &path, &title);
    Ok(format!("—— 《{}》 · {}{}", dt.pretty(), l.title, lb.map(|b| format!(" · {}", b)).unwrap_or_default()))
}

// ------------------------------------------------------------ marks

#[derive(Serialize)]
pub struct MarkDto {
    id: i64,
    kind: String,
    lib: String,
    /// the library's title now, else the one saved with the mark
    lib_title: String,
    /// the library is still bound (the mark can be opened)
    available: bool,
    node_id: String,
    path: String,
    book_id: Option<String>,
    lb: Option<String>,
    quote: String,
    note: String,
    doc_title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_title: Option<String>,
    author: String,
    created: i64,
    tags: Vec<String>,
}

#[derive(Serialize)]
pub struct TagCountDto {
    tag: String,
    count: i64,
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn mark_add(
    kind: String,
    lib: String,
    path: String,
    node_id: Option<String>,
    book_id: Option<String>,
    lb: Option<String>,
    quote: String,
    note: String,
    doc_title: String,
    author: String,
    tags: String,
    state: State<'_, AppState>,
) -> Result<i64, String> {
    if state.marks_degraded {
        return Err("收藏数据库未能打开，当前处于临时内存模式，已禁止写入以防重启后丢失。请重启或检查 marks.db 后再试。".into());
    }
    let lib_info = state.library(&lib)?;
    let lib_id = lib_info.id.clone();
    let resolved_nid = node_id
        .filter(|s| !s.is_empty())
        .or_else(|| state.resolve_to_node_id(&lib_id, book_id.as_deref(), &path))
        .unwrap_or_default();
    let resolved_path = if !path.is_empty() {
        path
    } else if !resolved_nid.is_empty() {
        state
            .resolve_from_node_id(&lib_id, &resolved_nid)
            .map(|t| t.path)
            .unwrap_or_default()
    } else {
        String::new()
    };
    let id = state.marks.add(
        &MarkNew {
            kind,
            lib: lib_id.clone(),
            node_id: resolved_nid,
            path: resolved_path,
            book_id,
            lb,
            quote,
            note,
            doc_title,
            lib_title: lib_info.title,
            author,
        },
        &parse_tags(&tags),
    )?;
    state.sidecar_sync(&lib_id);
    Ok(id)
}

#[tauri::command]
pub async fn mark_update(id: i64, note: Option<String>, tags: Option<String>, state: State<'_, AppState>) -> Result<(), String> {
    if state.marks_degraded {
        return Err("收藏数据库处于临时内存模式，无法保存修改。请重启或检查 marks.db 后再试。".into());
    }
    let lib = state.marks.library_of(id)?;
    state.marks.update(id, note.as_deref(), tags.map(|t| parse_tags(&t)).as_deref())?;
    if let Some(lib) = lib { state.sidecar_sync(&lib); }
    Ok(())
}

#[tauri::command]
pub async fn mark_delete(id: i64, state: State<'_, AppState>) -> Result<(), String> {
    if state.marks_degraded {
        return Err("收藏数据库处于临时内存模式，无法删除收藏。请重启或检查 marks.db 后再试。".into());
    }
    let lib = state.marks.library_of(id)?;
    state.marks.delete(id)?;
    if let Some(lib) = lib { state.sidecar_sync(&lib); }
    Ok(())
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn mark_list(
    tag: Option<String>,
    text: Option<String>,
    lib: Option<String>,
    node_id: Option<String>,
    path: Option<String>,
    book_id: Option<String>,
    kinds: Option<Vec<String>>,
    limit: Option<usize>,
    state: State<'_, AppState>,
) -> Result<Vec<MarkDto>, String> {
    let libs = state.libraries.read().unwrap().clone();
    let lib_clean = lib.filter(|l| !l.is_empty()).map(|l| state.library(&l).map(|x| x.id).unwrap_or(l));
    let resolved_nid = node_id.filter(|s| !s.is_empty()).or_else(|| {
        let l = lib_clean.as_deref()?;
        let p = path.as_deref()?;
        state.resolve_to_node_id(l, book_id.as_deref(), p)
    });
    let rows = state.marks.list(
        &MarkFilter {
            tag: tag.filter(|t| !t.is_empty()),
            text: text.unwrap_or_default(),
            lib: lib_clean,
            node_id: resolved_nid,
            path,
            book_id,
            kinds: kinds.unwrap_or_default(),
        },
        limit.unwrap_or(500).clamp(1, 5000),
    )?;
    Ok(rows
        .into_iter()
        .map(|m| {
            let l = find_library(&libs, &m.lib);
            let lib_id = l.map(|l| l.id.clone()).unwrap_or_else(|| m.lib.clone());
            let nid = if !m.node_id.is_empty() {
                m.node_id.clone()
            } else {
                state
                    .resolve_to_node_id(&lib_id, m.book_id.as_deref(), &m.path)
                    .unwrap_or_default()
            };
            let live_path = if !nid.is_empty() {
                state
                    .resolve_from_node_id(&lib_id, &nid)
                    .map(|t| t.path)
                    .unwrap_or_else(|| m.path.clone())
            } else {
                m.path.clone()
            };
            let dt = l
                .map(|lib| state.resolve_display_title(lib, m.book_id.as_deref(), &live_path, &m.doc_title))
                .unwrap_or_else(|| DisplayTitle { title: m.doc_title.clone(), parent: None });
            MarkDto {
                available: l.is_some(),
                lib_title: l.map(|l| l.title.clone()).unwrap_or(m.lib_title),
                id: m.id,
                kind: m.kind,
                lib: lib_id,
                node_id: nid,
                path: live_path,
                book_id: m.book_id,
                lb: m.lb,
                quote: m.quote,
                note: m.note,
                doc_title: dt.title,
                parent_title: dt.parent,
                author: m.author,
                created: m.created,
                tags: m.tags,
            }
        })
        .collect())
}

#[tauri::command]
pub async fn mark_tags(state: State<'_, AppState>) -> Result<Vec<TagCountDto>, String> {
    Ok(state.marks.tags()?.into_iter().map(|(tag, count)| TagCountDto { tag, count }).collect())
}

// ------------------------------------------------------------ properties

#[derive(Serialize)]
pub struct PropsDto {
    /// what the user set on this node (a dimension with an empty list: set to nothing)
    pub(crate) own: Dims,
    /// what the data itself gives (before the user's properties)
    pub(crate) derived: Dims,
    pub(crate) tags: Vec<String>,
    /// other names (found by the title quick search)
    aliases: Vec<String>,
    /// a folder library node's own ID from `.meta.json` (None for other
    /// libraries, the root, and nodes that have not been given one yet)
    node_id: Option<String>,
}

/// The values the data gives a node, as facets say.
fn derived_dims(state: &AppState, l: &Library, book_id: Option<&str>, path: &str) -> Result<Dims, String> {
    use smart_library_core::library::cbeta_facets;
    let facets = match l.kind.as_str() {
        "cbeta" => match book_id {
            Some(b) => cbeta_facets(state.bookcase_of(l)?.as_ref(), b).unwrap_or_default(),
            None => Vec::new(),
        },
        "html" => {
            let t = state.html_tree(l)?;
            let bc = state.bookcase_of(l)?;
            let only: HashSet<String> = [path.to_string()].into_iter().collect();
            let (_, mut docs) = t.docs(&bc, Some(&only));
            docs.next().and_then(|d| d.ok()).map(|d| d.facets).unwrap_or_default()
        }
        "folder" => {
            let f = state.folder(l)?;
            let mut dims = Dims::new();
            let is_dir = f.abs(path).ok().is_some_and(|p| p.is_dir());
            if !is_dir && !path.is_empty() {
                let mut folders: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
                let name = folders.pop().unwrap_or("");
                let bulei: Vec<&str> = folders.into_iter().take(2).collect();
                if !bulei.is_empty() {
                    dims.insert("bulei".into(), vec![bulei.join("/")]);
                }
                let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
                if !ext.is_empty() {
                    dims.insert("kind".into(), vec![ext]);
                }
            }
            let meta_dims = if l.writable {
                f.dir_meta_inherited_dims(path)
            } else {
                f.dir_meta_dims(path)
            };
            if let Some(meta_dims) = meta_dims {
                for (k, v) in meta_dims {
                    if !v.is_empty() {
                        dims.insert(k, v);
                    }
                }
            }
            return Ok(dims);
        }
        "notes" => match path.parse::<i64>() {
            Ok(id) => {
                let mut bulei = vec!["bulei".to_string()];
                bulei.extend(state.notes(l)?.folders_of(id)?.into_iter().take(2));
                if bulei.len() > 1 { vec![bulei] } else { Vec::new() }
            }
            Err(_) => Vec::new(),
        },
        _ => Vec::new(),
    };
    Ok(props::dims_of(&facets))
}

/// The properties of a node, for the properties dialog.
#[tauri::command]
pub async fn props_get(lib: String, book_id: Option<String>, path: String, state: State<'_, AppState>) -> Result<PropsDto, String> {
    let l = state.library(&lib)?;
    let mut derived = derived_dims(&state, &l, book_id.as_deref(), &path).unwrap_or_default();
    if book_id.is_some() || !path.is_empty() {
        let overlay = index_overlay(&state, &l)?;
        let inherited = if l.kind == "folder" {
            state.folder(&l)?.inherited_properties(&path, &overlay)
        } else {
            let parents: Vec<(String, String)> = match l.kind.as_str() {
                "cbeta" | "html" if path.starts_with("@nav/") => {
                    let mut current = "@nav".to_string();
                    let mut parts: Vec<_> = path.trim_start_matches("@nav/").split('/').collect();
                    parts.pop();
                    parts.into_iter().map(|part| { current.push('/'); current.push_str(part); (String::new(), current.clone()) }).collect()
                }
                "cbeta" | "html" => overlay.nav_ancestors(book_id.as_deref().unwrap_or(&path)),
                "notes" => state.notes(&l)?.rows()?.into_iter().find(|r| r.id.to_string() == path)
                    .map(|r| r.ancestors.into_iter().map(|id| (String::new(), id.to_string())).collect()).unwrap_or_default(),
                _ => Vec::new(),
            };
            overlay.merged(&parents)
        };
        for (dim, values) in inherited {
            if props::is_dim(&dim) || dim == "index_content" || dim == "is_chapter" { derived.insert(dim, values); }
        }
    }
    let node_id = state.resolve_to_node_id(&l.id, book_id.as_deref(), &path);
    let mut own = if l.kind == "folder" && l.writable {
        state.folder(&l)?.dir_meta_own_dims(&path)
    } else {
        Dims::new()
    };
    if let Some(nid) = node_id.as_deref() {
        for (k, v) in state.props.get_by_id(&l.id, nid)? {
            own.insert(k, v);
        }
    }
    for (k, v) in state.props.get(&l.id, book_id.as_deref(), &path)? {
        own.entry(k).or_insert(v);
    }
    let tags = own
        .get("tags")
        .or_else(|| derived.get("tags"))
        .cloned()
        .unwrap_or_default();
    let mut aliases = state.folder_node_aliases(&l, book_id.as_deref(), &path);
    if aliases.is_empty() {
        if let Some(nid) = node_id.as_deref() {
            if let Ok(a) = state.props.aliases_by_id(&l.id, nid) {
                aliases = a;
            }
        }
    }
    Ok(PropsDto {
        own,
        derived,
        tags,
        aliases,
        node_id,
    })
}

/// Values a library already uses, per dimension, for the property dialog's
/// suggestions. Read from `props.db` and folder `.meta.json` only — the old
/// implementation searched the whole index for facets, which spun the CPU for
/// seconds on every dialog.
#[tauri::command]
pub async fn props_values(lib: String, state: State<'_, AppState>) -> Result<HashMap<String, Vec<String>>, String> {
    let l = state.library(&lib)?;
    let mut sets: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut add = |dims: Dims| {
        for (dim, values) in dims {
            if props::is_dim(&dim) {
                sets.entry(dim).or_default().extend(values);
            }
        }
    };
    for (_, _, dims) in state.props.all(&lib)? {
        add(dims);
    }
    if l.kind == "folder" {
        if let Ok(f) = state.folder(&l) {
            for dims in f.all_dir_meta_dims() {
                add(dims);
            }
        }
    }
    Ok(sets.into_iter().map(|(dim, values)| (dim, values.into_iter().collect())).collect())
}

// ------------------------------------------------------------ history

#[derive(Serialize)]
pub struct RecentDto {
    lib: String,
    lib_title: String,
    node_id: String,
    path: String,
    book_id: Option<String>,
    title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_title: Option<String>,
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
            Some(RecentDto {
                lib_title: l.title.clone(),
                lib: l.id.clone(),
                node_id: nid,
                path: live_path,
                book_id: e.book_id,
                title: dt.title,
                parent_title: dt.parent,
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

// ------------------------------------------------------------ workspace

/// The saved workspace (JSON written by the front end), or null.
#[tauri::command]
pub async fn load_workspace(state: State<'_, AppState>) -> Result<serde_json::Value, String> {
    match std::fs::read_to_string(&state.workspace_file) {
        Ok(s) => Ok(serde_json::from_str(&s).unwrap_or(serde_json::Value::Null)),
        Err(_) => Ok(serde_json::Value::Null),
    }
}

/// Save the workspace; written to a temporary file first so that a crash
/// never leaves half a file behind.
#[tauri::command]
pub async fn save_workspace(workspace: serde_json::Value, state: State<'_, AppState>) -> Result<(), String> {
    let file = &state.workspace_file;
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let tmp = file.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec(&workspace).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, file).map_err(|e| e.to_string())
}

// ------------------------------------------------------------ user settings

/// Load user settings from `<config_dir>/settings.json`, or `null` if the file does not exist yet.
/// Read failures and corrupt JSON return an error so the frontend never overwrites disk settings
/// with a stale WebView cache.
#[tauri::command]
pub async fn load_settings(state: State<'_, AppState>) -> Result<serde_json::Value, String> {
    let file = state.config_dir.join("settings.json");
    match std::fs::read_to_string(&file) {
        Ok(s) => serde_json::from_str(&s)
            .map_err(|e| format!("解析 settings.json 失败：{}", e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(serde_json::Value::Null),
        Err(e) => Err(format!("读取 settings.json 失败：{}", e)),
    }
}

/// Atomically persist user settings to `<config_dir>/settings.json` and broadcast
/// `settings-changed` so all open windows stay in sync.
#[tauri::command]
pub async fn save_settings(
    settings: serde_json::Value,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    {
        let _guard = state.settings_lock.lock().unwrap();
        std::fs::create_dir_all(&state.config_dir).map_err(|e| e.to_string())?;
        let file = state.config_dir.join("settings.json");
        let tmp = state.config_dir.join("settings.json.tmp");
        let bytes = serde_json::to_vec_pretty(&settings).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &file).map_err(|e| e.to_string())?;
    }
    let _ = app.emit("settings-changed", &settings);
    Ok(())
}

// ------------------------------------------------------------ program info, fonts, find

#[derive(Serialize)]
pub struct AppInfo {
    name: String,
    /// YY.MM.DD
    version: String,
    data_dir: String,
    config_dir: String,
    /// the address the `sl` protocol is reached by (pictures of notes)
    asset_prefix: String,
}

/// Cargo's version is semver (`26.11.8`); the program shows it as a date.
fn display_version() -> String {
    let v = env!("CARGO_PKG_VERSION");
    let p: Vec<&str> = v.split('.').collect();
    if p.len() == 3 {
        format!("{}.{:0>2}.{:0>2}", p[0], p[1], p[2])
    } else {
        v.to_string()
    }
}

#[tauri::command]
pub async fn app_info(state: State<'_, AppState>) -> Result<AppInfo, String> {
    Ok(AppInfo {
        name: "Smart Library".into(),
        version: display_version(),
        data_dir: state.data_dir.display().to_string(),
        config_dir: state.config_dir.display().to_string(),
        asset_prefix: ASSET_PREFIX.to_string(),
    })
}

#[derive(Serialize, Clone)]
pub struct FontDto {
    family: String,
    label: String,
    cjk: bool,
}

/// The fonts installed on this computer (made once per run).
#[tauri::command]
pub async fn list_fonts() -> Result<Vec<FontDto>, String> {
    static FONTS: std::sync::OnceLock<Vec<FontDto>> = std::sync::OnceLock::new();
    if let Some(f) = FONTS.get() {
        return Ok(f.clone());
    }
    let list = tauri::async_runtime::spawn_blocking(|| {
        crate::fonts::installed()
            .into_iter()
            .map(|f| FontDto { family: f.family, label: f.label, cjk: f.cjk })
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|e| e.to_string())?;
    Ok(FONTS.get_or_init(|| list).clone())
}

/// Open the browser's own find bar (what Ctrl+F does) by pressing the keys:
/// the page cannot do it, and the bar takes the selected text as its input.
#[tauri::command]
pub async fn find_in_page(window: tauri::WebviewWindow) -> Result<(), String> {
    #[cfg(windows)]
    {
        if !window.is_focused().unwrap_or(false) {
            let _ = window.set_focus();
            if !window.is_focused().unwrap_or(false) {
                return Err("当前窗口未处于活动焦点".into());
            }
        }
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
            GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP,
            VK_CONTROL, VK_MENU, VK_SHIFT,
        };
        fn key(vk: u16, up: bool) -> INPUT {
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT { wVk: vk, wScan: 0, dwFlags: if up { KEYEVENTF_KEYUP } else { 0 }, time: 0, dwExtraInfo: 0 },
                },
            }
        }
        let mut inputs = Vec::with_capacity(6);
        unsafe {
            if GetAsyncKeyState(VK_SHIFT as i32) < 0 {
                inputs.push(key(VK_SHIFT, true));
            }
            if GetAsyncKeyState(VK_MENU as i32) < 0 {
                inputs.push(key(VK_MENU, true));
            }
        }
        let f = b'F' as u16;
        inputs.extend_from_slice(&[key(VK_CONTROL, false), key(f, false), key(f, true), key(VK_CONTROL, true)]);
        let sent = unsafe { SendInput(inputs.len() as u32, inputs.as_ptr(), std::mem::size_of::<INPUT>() as i32) };
        if sent as usize == inputs.len() {
            return Ok(());
        }
        Err("无法发送按键".into())
    }
    #[cfg(not(windows))]
    {
        let _ = window;
        Err("不支持".into())
    }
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

// ------------------------------------------------------------ snapshots

impl AppState {
    pub fn sweep_expired_snapshots(&self) {
        let _ = self.snapshots.cleanup_expired_ai();
    }
}

pub(crate) fn read_writable_raw(state: &AppState, lib: &str, id: &str) -> Result<(String, String, String), String> {
    if let Some(f) = rw_folder(state, lib)? {
        let name = id.rsplit('/').next().unwrap_or(id);
        let title = f.display_title(id);
        let kind = folder::EditKind::of(name)
            .map(|k| k.content_type().to_string())
            .unwrap_or_else(|| "md".to_string());
        let (raw, stamp) = f.read_edit(id)?;
        state.stamps.lock().unwrap().insert(format!("{}|{}", lib, id), stamp);
        return Ok((title, kind, raw));
    }
    let note = notes_of(state, lib)?
        .get(note_id(id)?)?
        .ok_or_else(|| "笔记不存在".to_string())?;
    let ctype = if note.content_type.is_empty() {
        "md".to_string()
    } else {
        note.content_type
    };
    Ok((note.title, ctype, note.content))
}

#[tauri::command]
pub async fn list_snapshots(lib: String, doc_id: String, state: State<'_, AppState>) -> Result<Vec<SnapshotMeta>, String> {
    let lib = state.library(&lib).map(|l| l.id).unwrap_or(lib);
    let key = if state.resolve_from_node_id(&lib, &doc_id).is_some() {
        doc_id
    } else {
        state.resolve_to_node_id(&lib, None, &doc_id).unwrap_or(doc_id)
    };
    state.snapshots.list(&lib, &key)
}

#[tauri::command]
pub async fn create_snapshot(
    lib: String,
    doc_id: String,
    kind: Option<String>,
    label: Option<String>,
    content: Option<String>,
    state: State<'_, AppState>,
) -> Result<SnapshotMeta, String> {
    if state.snapshots_degraded {
        return Err("快照数据库未能打开，当前处于临时内存模式，已禁止创建快照以防重启后丢失。请重启或检查 snapshots.db 后再试。".into());
    }
    let lib = state.library(&lib).map(|l| l.id).unwrap_or(lib);
    let (live_path, store_key) = if let Some(t) = state.resolve_from_node_id(&lib, &doc_id) {
        (t.path, t.node_id)
    } else {
        let nid = state.resolve_to_node_id(&lib, None, &doc_id).unwrap_or_else(|| doc_id.clone());
        (doc_id, nid)
    };
    let (_, ctype, stored_raw) = read_writable_raw(&state, &lib, &live_path)?;
    let body = content.unwrap_or(stored_raw);
    let kind_str = kind.as_deref().unwrap_or("manual");
    let label_str = label.unwrap_or_else(|| {
        if kind_str == "ai" {
            "AI 修改前".to_string()
        } else {
            "手动快照".to_string()
        }
    });
    state.snapshots.create(&lib, &store_key, kind_str, &label_str, &ctype, &body)
}

#[tauri::command]
pub async fn get_snapshot(id: i64, state: State<'_, AppState>) -> Result<Option<SnapshotRecord>, String> {
    state.snapshots.get(id)
}

#[tauri::command]
pub async fn restore_snapshot(id: i64, state: State<'_, AppState>) -> Result<SnapshotRecord, String> {
    let rec = state
        .snapshots
        .get(id)?
        .ok_or_else(|| "快照不存在或已被删除".to_string())?;
    if rec.kind == "deleted" {
        return Err("已删除的笔记请在知识库的「回收站…」里恢复".into());
    }
    let live_path = state
        .resolve_from_node_id(&rec.lib, &rec.doc_id)
        .map(|t| t.path)
        .unwrap_or_else(|| rec.doc_id.clone());
    save_note(rec.lib.clone(), live_path, rec.content.clone(), None, state).await?;
    Ok(rec)
}

#[tauri::command]
pub async fn delete_snapshot(id: i64, state: State<'_, AppState>) -> Result<bool, String> {
    // throwing away a deleted note for good: its pictures are no longer held
    if let Some(rec) = state.snapshots.get(id)? {
        if rec.kind == "deleted" {
            if let Ok(l) = state.library(&rec.lib) {
                if l.kind == "notes" {
                    if let Ok(store) = state.notes(&l) {
                        let _ = store.release_deleted_pictures(id);
                    }
                }
            }
        }
    }
    state.snapshots.delete(id)
}

#[tauri::command]
pub async fn get_snapshot_policy(state: State<'_, AppState>) -> Result<SnapshotPolicy, String> {
    state.snapshots.policy()
}

#[tauri::command]
pub async fn set_snapshot_policy(
    ai_max_per_doc: usize,
    ai_ttl_days: u64,
    state: State<'_, AppState>,
) -> Result<SnapshotPolicy, String> {
    state.snapshots.set_policy(ai_max_per_doc, ai_ttl_days)
}

#[cfg(test)]
mod library_id_tests {
    use super::*;

    #[test]
    fn validates_unique_immutable_ids_and_safe_defaults() {
        let libs = vec![Library { id: "wikiquote".into(), kind: "zim".into(), title: "test".into(), source: String::new(), tree: String::new(), exts: vec![], max_mb: 0, writable: false, remote: String::new(), ..Default::default() }];
        assert_eq!(library_id(Some("wikipedia"), "zim", &libs).unwrap(), "wikipedia");
        assert!(library_id(Some("wikiquote"), "zim", &libs).is_err());
        assert!(library_id(Some("../private"), "zim", &libs).is_err());
        assert!(library_id(Some(".hidden"), "zim", &libs).is_err());
        assert!(library_id(Some("ABC"), "zim", &libs).is_err());
        assert_eq!(library_id(None, "wikiquote", &libs).unwrap(), "wikiquote-2");
        assert_eq!(library_id(None, "../坏", &libs).unwrap(), "lib");
    }

    #[test]
    fn unsafe_library_ids_never_reach_the_repo_directory() {
        let tmp = std::env::temp_dir().join(format!("sl_registry_ids_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let good = Library { id: "good-lib".into(), ..Default::default() };
        let absolute = Library { id: r"C:\Users\victim\Documents".into(), ..Default::default() };
        let dotdot = Library { id: "..".into(), ..Default::default() };
        std::fs::write(
            tmp.join("libraries.json"),
            serde_json::to_vec(&serde_json::json!({ "libraries": [&good, &absolute, &dotdot] })).unwrap(),
        )
        .unwrap();

        let libs = load_registry(&tmp);
        assert_eq!(libs.len(), 1);
        assert_eq!(libs[0].id, "good-lib");
        assert!(tmp.join("libraries.json.invalid").is_file(), "the original registry is kept for the user");

        assert!(repo_dir(&tmp, "good-lib").unwrap().ends_with(Path::new("repos").join("good-lib")));
        assert!(repo_dir(&tmp, "..").is_err());
        assert!(repo_dir(&tmp, r"C:\Windows").is_err());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn one_damaged_registry_entry_keeps_the_other_bindings() {
        let tmp = std::env::temp_dir().join(format!("sl_registry_damaged_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(
            tmp.join("libraries.json"),
            r#"{"libraries":[
                {"id":"good-lib","kind":"notes","title":"好的","source":"","tree":""},
                {"id":"broken-lib"}
            ]}"#,
        )
        .unwrap();

        let libs = load_registry(&tmp);
        assert_eq!(libs.len(), 1);
        assert_eq!(libs[0].id, "good-lib");
        assert!(tmp.join("libraries.json.invalid").is_file());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn raw_lang_follows_the_file_suffix() {
        assert_eq!(raw_lang("XML/T/T01/T01n0004_001.xml"), "xml");
        assert_eq!(raw_lang("a/x.html"), "html");
        assert_eq!(raw_lang("notes/readme.md"), "markdown");
        assert_eq!(raw_lang("a.map.json"), "json");
        assert_eq!(raw_lang("plain.txt"), "text");
        assert_eq!(raw_lang("noext"), "text");
    }

    #[test]
    fn navigation_groups_inherit_properties_and_descendants_override() {
        fn node(path: Option<&str>, children: Vec<NodeDto>) -> NodeDto {
            NodeDto { title: "".into(), node_id: None, book_id: None, start: None, toc: None, nav: None, path: path.map(str::to_string), href: None, rel: None, lazy: false, mind: false, board: false, children }
        }
        let nodes = vec![node(None, vec![node(Some("article"), vec![node(Some("child"), vec![])])])];
        let props = Props::memory().unwrap();
        props.set("lib", None, "@nav/0", &[("index_content".into(), vec!["off".into()])].into_iter().collect()).unwrap();
        props.set("lib", None, "article", &[("index_content".into(), vec!["on".into()])].into_iter().collect()).unwrap();
        let mut overlay = props.overlay("lib").unwrap();
        overlay.set_nav_ancestors(navigation_ancestors(&nodes));
        let mut doc = smart_library_core::library::IndexDoc { path: "child".into(), book: "".into(), juan: 0, title: "标题".into(), text: "正文".into(), facets: vec![], keys: vec![(String::new(), "child".into())], aliases: vec![] };
        overlay.apply(&mut doc);
        assert_eq!(doc.text, "正文");
        let mut sibling = doc.clone(); sibling.path = "article".into(); sibling.keys = vec![(String::new(), "article".into())];
        props.set("lib", None, "article", &Default::default()).unwrap();
        let mut overlay = props.overlay("lib").unwrap(); overlay.set_nav_ancestors(navigation_ancestors(&nodes));
        overlay.apply(&mut sibling);
        assert!(sibling.text.is_empty());
    }

    #[test]
    fn folder_index_follows_rename_after_restart_before_focus_scan() {
        let tmp = std::env::temp_dir().join(format!("sl_folder_restart_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let root = tmp.join("folder");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("Before.md"), "雪岭梅香").unwrap();
        let lib = Library {
            id: "folder-1".into(),
            kind: "folder".into(),
            title: "测试文件夹".into(),
            source: root.to_string_lossy().into_owned(),
            tree: String::new(),
            exts: vec!["md".into()],
            max_mb: 0,
            writable: true,
            remote: String::new(),
            ..Default::default()
        };
        let open = || AppState::new(tmp.join("cfg"), tmp.join("data"));
        {
            let state = open();
            let f = state.folder(&lib).unwrap();
            let files = f.files();
            let overlay = props::Overlay::default();
            let dir = state.index_dir(&lib.id);
            smart_library_core::search::build_index(
                &dir, serde_json::json!({"data_version": f.fingerprint(&files)}),
                files.len(), f.docs(&files), &overlay, |_, _| {},
            ).unwrap();
            save_folder_snapshot(&dir, &folder_snapshot_map(&f, &files, &overlay));
            let new = f.rename("Before.md", "After").unwrap();
            state.after_move(&lib.id, "Before.md", &new, &["Before.md".into()], Some("After"));
        }
        {
            let state = open();
            state.flush_dirty(std::slice::from_ref(&lib));
            let index = SearchIndex::open(&state.index_dir(&lib.id)).unwrap();
            let result = index.search(&SearchRequest::new("雪岭梅香")).unwrap();
            assert_eq!(result.hits.len(), 1);
            assert_eq!(result.hits[0].path, "After.md");
        }
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn folder_index_flush_includes_external_changes() {
        let tmp = std::env::temp_dir().join(format!("sl_folder_index_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let root = tmp.join("folder");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("local.md"), "原来甲文").unwrap();
        std::fs::write(root.join("external.md"), "原来乙文").unwrap();
        let state = AppState::new(tmp.join("cfg"), tmp.join("data"));
        let lib = Library {
            id: "folder-1".into(),
            kind: "folder".into(),
            title: "测试文件夹".into(),
            source: root.to_string_lossy().into_owned(),
            tree: String::new(),
            exts: vec!["md".into()],
            max_mb: 0,
            writable: true,
            remote: String::new(),
            ..Default::default()
        };
        let folder = state.folder(&lib).unwrap();
        let files = folder.files();
        let dir = state.index_dir(&lib.id);
        smart_library_core::search::build_index(
            &dir, serde_json::json!({"data_version": folder.fingerprint(&files)}),
            files.len(), folder.docs(&files), &Default::default(), |_, _| {},
        ).unwrap();
        save_folder_snapshot(&dir, &folder_snapshot_map(&folder, &files, &Default::default()));

        std::fs::write(root.join("local.md"), "内部正文改写").unwrap();
        std::fs::write(root.join("external.md"), "外部正文改写").unwrap();
        state.mark_dirty(&lib.id, ["local.md".into()]);
        state.flush_dirty(std::slice::from_ref(&lib));

        {
            let index = SearchIndex::open(&dir).unwrap();
            for text in ["内部正文改写", "外部正文改写"] {
                assert_eq!(index.count(&SearchRequest::new(text)).unwrap(), 1);
            }
            assert_eq!(index.count(&SearchRequest::new("原来乙文")).unwrap(), 0);
        }
        assert_eq!(SearchIndex::data_version(&dir), Some(folder.fingerprint(&folder.files())));
        drop(state);
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn imported_folder_properties_refresh_index_without_file_edits() {
        let tmp = std::env::temp_dir().join(format!("sl_sidecar_index_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let root = tmp.join("folder");
        std::fs::create_dir_all(root.join("专题")).unwrap();
        std::fs::write(root.join("专题/文章.md"), "受影响的文章").unwrap();
        std::fs::write(root.join("其他.md"), "其他文章").unwrap();
        let lib = Library {
            id: "folder-1".into(),
            kind: "folder".into(),
            title: "测试文件夹".into(),
            source: root.to_string_lossy().into_owned(),
            tree: String::new(),
            exts: vec!["md".into()],
            max_mb: 0,
            writable: true,
            remote: String::new(),
            ..Default::default()
        };
        let open = || AppState::new(tmp.join("cfg"), tmp.join("data"));
        let version;
        {
            let state = open();
            let folder = state.folder(&lib).unwrap();
            let files = folder.files();
            let overlay = props::Overlay::default();
            let dir = state.index_dir(&lib.id);
            version = folder.fingerprint(&files);
            smart_library_core::search::build_index(
                &dir, serde_json::json!({"data_version": version}), files.len(),
                folder.docs(&files), &overlay, |_, _| {},
            ).unwrap();
            save_folder_snapshot(&dir, &folder_snapshot_map(&folder, &files, &overlay));
        }
        let props = vec![("专题".into(), Dims::from([("period".into(), vec!["唐".into()])]))];
        smart_library_core::sidecar::write(
            &root, &smart_library_core::sidecar::Sidecar { props, marks: vec![] },
        ).unwrap();
        {
            let state = open();
            state.flush_dirty(std::slice::from_ref(&lib));
            let dir = state.index_dir(&lib.id);
            assert_eq!(SearchIndex::data_version(&dir), Some(version));
            let mut req = SearchRequest::new("");
            req.filters = vec![Filter { root: "period".into(), values: vec!["唐".into()] }];
            let result = SearchIndex::open(&dir).unwrap().search(&req).unwrap();
            assert_eq!(result.hits.len(), 1);
            assert_eq!(result.hits[0].path, "专题/文章.md");
        }
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn old_folder_index_recovers_people_from_more_specific_source_metadata() {
        let tmp = std::env::temp_dir().join(format!("sl_layered_props_test_{}", std::process::id()));
        let root = tmp.join("folder");
        std::fs::create_dir_all(root.join("专题")).unwrap();
        for path in ["默认.md", "专题/目录.md", "专题/条目.md", "专题/编辑.md"] {
            std::fs::write(root.join(path), "正文").unwrap();
        }
        std::fs::write(
            root.join("专题/.meta.json"),
            r#"{"*":{"person":"目录人物"},"list":[{"name":"条目.md","person":"条目人物"},{"name":"编辑.md","person":"资料原值"}]}"#,
        ).unwrap();
        let lib = Library {
            id: "folder".into(),
            kind: "folder".into(),
            title: "测试文件夹".into(),
            source: root.to_string_lossy().into_owned(),
            tree: String::new(),
            exts: vec!["md".into()],
            max_mb: 0,
            writable: false,
            remote: String::new(),
            ..Default::default()
        };
        let open = || AppState::new(tmp.join("cfg"), tmp.join("data"));
        {
            let state = open();
            for (path, name) in [("", "默认人物"), ("专题/编辑.md", "本地编辑")] {
                state.props.set(&lib.id, None, path, &Dims::from([("person".into(), vec![name.into()])])).unwrap();
            }
            let folder = state.folder(&lib).unwrap();
            let files = folder.files();
            let overlay = state.props.overlay(&lib.id).unwrap();
            let dir = state.index_dir(&lib.id);
            smart_library_core::search::build_index(
                &dir, serde_json::json!({"data_version": folder.fingerprint(&files)}),
                files.len(), folder.docs(&files), &overlay, |_, _| {},
            ).unwrap();
            let mut old = serde_json::to_value(folder_snapshot_map(&folder, &files, &overlay)).unwrap();
            old.as_object_mut().unwrap().remove("layered_properties");
            std::fs::write(dir.join("folder-snapshot.json"), serde_json::to_vec(&old).unwrap()).unwrap();
        }
        {
            let state = open();
            state.flush_dirty(std::slice::from_ref(&lib));
            let dir = state.index_dir(&lib.id);
            let index = SearchIndex::open(&dir).unwrap();
            for (name, path) in [
                ("默认人物", "默认.md"),
                ("目录人物", "专题/目录.md"),
                ("条目人物", "专题/条目.md"),
                ("本地编辑", "专题/编辑.md"),
            ] {
                let mut req = SearchRequest::new("");
                req.filters = vec![Filter { root: "person".into(), values: vec![name.into()] }];
                let result = index.search(&req).unwrap();
                assert_eq!(result.hits.len(), 1, "{name}");
                assert_eq!(result.hits[0].path, path);
            }
        }
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn legacy_folder_snapshot_without_properties_does_not_dirty_untagged_folder() {
        let tmp = std::env::temp_dir().join(format!("sl_legacy_snap_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let root = tmp.join("folder");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.md"), "正文内容").unwrap();
        let lib = Library {
            id: "folder-legacy".into(),
            kind: "folder".into(),
            title: "旧快照文件夹".into(),
            source: root.to_string_lossy().into_owned(),
            tree: String::new(),
            exts: vec!["md".into()],
            max_mb: 0,
            writable: false,
            remote: String::new(),
            ..Default::default()
        };
        let state = AppState::new(tmp.join("cfg"), tmp.join("data"));
        let folder = state.folder(&lib).unwrap();
        let files = folder.files();
        let dir = state.index_dir(&lib.id);
        smart_library_core::search::build_index(
            &dir, serde_json::json!({"data_version": folder.fingerprint(&files)}), files.len(),
            folder.docs(&files), &props::Overlay::default(), |_, _| {},
        ).unwrap();
        // A snapshot of the current format without the `properties` field
        // (older writers): still read, treated as "no properties yet".
        std::fs::write(
            dir.join("folder-snapshot.json"),
            serde_json::to_vec(&serde_json::json!({ "version": 1, "files": { "a.md": [12, 0] }, "metas": {} })).unwrap(),
        ).unwrap();

        state.queue_folder_property_changes(&lib, &folder).unwrap();
        assert!(state.dirty.lock().unwrap().get(&lib.id).is_none_or(|s| s.is_empty()));
        // Snapshot should now record the empty properties map.
        let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("folder-snapshot.json")).unwrap()).unwrap();
        assert_eq!(saved["properties"], serde_json::json!({}));
        drop(state);
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn sidecar_enable_queues_imported_properties_for_cached_folder() {
        let tmp = std::env::temp_dir().join(format!("sl_sidecar_enable_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let root = tmp.join("folder");
        std::fs::create_dir_all(root.join("专题")).unwrap();
        std::fs::write(root.join("专题/文章.md"), "受影响的文章").unwrap();
        let mut lib = Library {
            id: "folder-enable".into(),
            kind: "folder".into(),
            title: "切换读写文件夹".into(),
            source: root.to_string_lossy().into_owned(),
            tree: String::new(),
            exts: vec!["md".into()],
            max_mb: 0,
            writable: false,
            remote: String::new(),
            ..Default::default()
        };
        let state = AppState::new(tmp.join("cfg"), tmp.join("data"));
        let folder = state.folder(&lib).unwrap(); // cached while read-only
        let files = folder.files();
        let dir = state.index_dir(&lib.id);
        let overlay = props::Overlay::default();
        smart_library_core::search::build_index(
            &dir, serde_json::json!({"data_version": folder.fingerprint(&files)}), files.len(),
            folder.docs(&files), &overlay, |_, _| {},
        ).unwrap();
        save_folder_snapshot(&dir, &folder_snapshot_map(&folder, &files, &overlay));

        let props = vec![("专题".into(), Dims::from([("period".into(), vec!["宋".into()])]))];
        smart_library_core::sidecar::write(
            &root, &smart_library_core::sidecar::Sidecar { props, marks: vec![] },
        ).unwrap();

        lib.writable = true;
        state.sidecar_enable(&lib).unwrap();
        // Migrated into `.meta.json` and cleared from `props.db`
        let meta: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(root.join("专题/.meta.json")).unwrap(),
        ).unwrap();
        assert_eq!(meta["."]["period"], "宋");
        assert!(state.props.all(&lib.id).unwrap().is_empty());

        state.flush_dirty(std::slice::from_ref(&lib));
        let mut req = SearchRequest::new("");
        req.filters = vec![Filter { root: "period".into(), values: vec!["宋".into()] }];
        let result = SearchIndex::open(&dir).unwrap().search(&req).unwrap();
        assert_eq!(result.hits.len(), 1);
        assert_eq!(result.hits[0].path, "专题/文章.md");
        drop(state);
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn going_read_write_gives_every_node_an_id_without_making_the_index_stale() {
        let tmp = std::env::temp_dir().join(format!("sl_node_ids_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let root = tmp.join("folder");
        std::fs::create_dir_all(root.join("专题")).unwrap();
        std::fs::write(root.join("专题/文章.md"), "正文").unwrap();
        std::fs::write(root.join("另一篇.md"), "正文").unwrap();
        let lib = Library {
            id: "folder-ids".into(),
            kind: "folder".into(),
            title: "节点 ID".into(),
            source: root.to_string_lossy().into_owned(),
            exts: vec!["md".into()],
            max_mb: 0,
            writable: true,
            ..Default::default()
        };
        let state = AppState::new(tmp.join("cfg"), tmp.join("data"));
        state.libraries.write().unwrap().push(lib.clone());
        // the index as it is before any node ID exists
        let folder = state.folder(&lib).unwrap();
        let files = folder.files();
        let dir = state.index_dir(&lib.id);
        let overlay = props::Overlay::default();
        let before = folder.fingerprint(&files);
        smart_library_core::search::build_index(
            &dir, serde_json::json!({"data_version": before}), files.len(),
            folder.docs(&files), &overlay, |_, _| {},
        ).unwrap();
        save_folder_snapshot(&dir, &folder_snapshot_map(&folder, &files, &overlay));

        super::prepare_writable_folder(&state, &lib);

        assert!(folder.stored_node_id("专题").is_some());
        assert!(folder.stored_node_id("专题/文章.md").is_some());
        assert_eq!(folder.stored_node_id("另一篇.md").unwrap(), FolderLibrary::derived_node_id("另一篇.md"));
        // only `.meta.json` changed: the index is current, not stale
        let files = folder.files();
        assert_eq!(SearchIndex::data_version(&dir).as_deref(), Some(folder.fingerprint(&files).as_str()));
        drop(state);
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn startup_walks_the_library_only_without_a_usable_snapshot() {
        let tmp = std::env::temp_dir().join(format!("sl_node_ids_startup_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let root = tmp.join("folder");
        std::fs::create_dir_all(root.join("专题")).unwrap();
        std::fs::create_dir_all(root.join("空")).unwrap(); // no file anywhere below it
        std::fs::write(root.join("专题/文章.md"), "正文").unwrap();
        let lib = Library {
            id: "folder-startup-ids".into(),
            kind: "folder".into(),
            title: "启动补齐".into(),
            source: root.to_string_lossy().into_owned(),
            exts: vec!["md".into()],
            max_mb: 0,
            writable: true,
            ..Default::default()
        };
        let state = AppState::new(tmp.join("cfg"), tmp.join("data"));
        state.libraries.write().unwrap().push(lib.clone());
        let folder = state.folder(&lib).unwrap();
        let dir = state.index_dir(&lib.id);
        let overlay = props::Overlay::default();

        // no snapshot at all: one whole-library pass
        assert!(!super::index_cmds::snapshot_is_current(&state, &lib));
        super::startup_writable_folder(&state, &lib);
        assert!(folder.stored_node_id("专题/文章.md").is_some());
        assert!(folder.stored_node_id("空").is_some());

        // a snapshot of the current format the rebuild would write; it now
        // records every folder, also the empty subtree
        std::fs::create_dir_all(&dir).unwrap();
        save_folder_snapshot(&dir, &folder_snapshot_map(&folder, &folder.files(), &overlay));
        assert!(super::index_cmds::snapshot_is_current(&state, &lib));
        let text = std::fs::read_to_string(dir.join("folder-snapshot.json")).unwrap();
        assert!(text.contains("\"空\""), "every folder is recorded: {text}");

        // with a usable snapshot startup does not walk the library: an ID the
        // external edit dropped is left to the focus check, which targets the
        // folder whose `.meta.json` stamp no longer matches
        std::fs::remove_file(root.join("空/.meta.json")).unwrap();
        assert!(folder.stored_node_id("空").is_none());
        super::startup_writable_folder(&state, &lib);
        assert!(folder.stored_node_id("空").is_none());
        assert!(super::assign_folder_node_ids_in(&state, &lib, &["空".to_string()]));
        assert!(folder.stored_node_id("空").is_some());

        // a snapshot of an older format is no reference point either
        std::fs::write(dir.join("folder-snapshot.json"), "{\"files\":{},\"metas\":{}}").unwrap();
        assert!(!super::index_cmds::snapshot_is_current(&state, &lib));
        drop(state);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn startup_migrates_existing_writable_folder_props_to_meta_json() {
        let tmp = std::env::temp_dir().join(format!("sl_upgrade_meta_mig_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let root = tmp.join("folder");
        std::fs::create_dir_all(root.join("专题")).unwrap();
        std::fs::write(root.join("专题/文章.md"), "内容").unwrap();
        std::fs::write(
            root.join("专题/.meta.json"),
            r#"{"*": {"canon": "原文集"}, "list": [{"name": "文章.md", "kind": "论"}]}"#,
        ).unwrap();
        let cfg = tmp.join("cfg");
        let data = tmp.join("data");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let lib = Library {
            id: "folder-upgrade".into(),
            kind: "folder".into(),
            title: "升级测试库".into(),
            source: root.to_string_lossy().into_owned(),
            tree: String::new(),
            exts: vec!["md".into()],
            max_mb: 0,
            writable: true,
            remote: String::new(),
            ..Default::default()
        };
        std::fs::write(
            cfg.join("libraries.json"),
            serde_json::to_vec(&serde_json::json!({ "libraries": [&lib] })).unwrap(),
        ).unwrap();
        {
            let props = Props::open(&data.join("props.db")).unwrap();
            props.set(
                &lib.id,
                None,
                "专题/文章.md",
                &Dims::from([("person".into(), vec!["旧版维护作者".into()])]),
            ).unwrap();
        }
        // Opening AppState simulates upgrading to the new version
        let state = AppState::new(cfg, data);
        let meta: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(root.join("专题/.meta.json")).unwrap(),
        ).unwrap();
        assert_eq!(meta["*"]["canon"], "原文集");
        assert_eq!(meta["list"][0]["name"], "文章.md");
        assert_eq!(meta["list"][0]["kind"], "论");
        assert_eq!(meta["list"][0]["person"], "旧版维护作者");
        assert!(state.props.all(&lib.id).unwrap().is_empty());
        drop(state);
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn sync_folder_library_identity_updates_id_with_fallbacks_and_preserves_custom_title() {
        let tmp = std::env::temp_dir().join(format!("sl_id_fallback_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let root1 = tmp.join("repo-one");
        let root2 = tmp.join("repo-two");
        std::fs::create_dir_all(&root1).unwrap();
        std::fs::create_dir_all(&root2).unwrap();
        std::fs::write(
            root1.join(".meta.json"),
            r#"{"." : {"id": "std-lib", "title": "标准公共库"}}"#,
        ).unwrap();
        std::fs::write(
            root2.join(".meta.json"),
            r#"{"." : {"id": "std-lib-2", "title": "标准库二"}}"#,
        ).unwrap();

        let cfg = tmp.join("cfg");
        let data = tmp.join("data");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::create_dir_all(data.join("repos/remote/index")).unwrap();
        std::fs::write(data.join("repos/remote/index/smart-library-index.json"), b"{}").unwrap();

        let lib1 = Library {
            id: "remote".into(),
            kind: "folder".into(),
            title: "repo-one".into(),
            source: root1.to_string_lossy().into_owned(),
            remote: "https://example.com/org/repo-one.git".into(),
            ..Default::default()
        };
        let lib2 = Library {
            id: "remote-2".into(),
            kind: "folder".into(),
            title: "我的自定义名".into(),
            source: root2.to_string_lossy().into_owned(),
            remote: "https://example.com/org/repo-two.git".into(),
            custom_title: true,
            ..Default::default()
        };
        std::fs::write(
            cfg.join("libraries.json"),
            serde_json::to_vec(&serde_json::json!({ "libraries": [&lib1, &lib2] })).unwrap(),
        ).unwrap();

        let state = AppState::new(cfg, data.clone());
        // lib1 adopted standard ID + title, recorded old ID in id_fallbacks, renamed repos/remote -> repos/std-lib
        let got1 = state.library("std-lib").unwrap();
        assert_eq!(got1.id, "std-lib");
        assert_eq!(got1.title, "标准公共库");
        assert_eq!(got1.id_fallbacks, vec!["remote".to_string()]);
        // Subsequent upstream `.meta.json` title updates keep syncing when custom_title is false.
        std::fs::write(
            root1.join(".meta.json"),
            r#"{"." : {"id": "std-lib", "title": "标准公共库 V2"}}"#,
        ).unwrap();
        let sync2 = state.sync_folder_library_identity("std-lib").unwrap();
        assert!(sync2.title_changed);
        assert_eq!(state.library("std-lib").unwrap().title, "标准公共库 V2");
        // Old ID still resolves via id_fallbacks!
        assert_eq!(state.library("remote").unwrap().id, "std-lib");
        assert!(!data.join("repos/remote").exists());
        assert!(data.join("repos/std-lib/index/rebuild-required").exists());

        // lib2 adopted standard ID, but kept user's custom title
        let got2 = state.library("std-lib-2").unwrap();
        assert_eq!(got2.title, "我的自定义名");
        assert_eq!(state.library("remote-2").unwrap().id, "std-lib-2");

        drop(state);
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn sync_folder_library_identity_migrates_personal_data_and_renames_open_index() {
        let tmp = std::env::temp_dir().join(format!("sl_id_migrate_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let root = tmp.join("repo");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.md"), "hello world\n").unwrap();

        let cfg = tmp.join("cfg");
        let data = tmp.join("data");
        std::fs::create_dir_all(&cfg).unwrap();
        let lib = Library {
            id: "remote".into(),
            kind: "folder".into(),
            title: "repo".into(),
            source: root.to_string_lossy().into_owned(),
            exts: vec!["md".into()],
            remote: "https://example.com/org/repo.git".into(),
            ..Default::default()
        };
        std::fs::write(
            cfg.join("libraries.json"),
            serde_json::to_vec(&serde_json::json!({ "libraries": [&lib] })).unwrap(),
        )
        .unwrap();

        let state = AppState::new(cfg, data.clone());
        // Build a real Tantivy index and hold it open in `state.indexes`.
        let dir = state.index_dir("remote");
        let f = state.folder(&lib).unwrap();
        let files = f.files();
        let meta = serde_json::json!({ "kind": "folder", "data_version": f.fingerprint(&files) });
        let docs = f.docs_with_properties(&files, None, |_| {});
        smart_library_core::search::build_index_with_stage(
            &dir,
            meta,
            files.len(),
            docs,
            &props::Overlay::default(),
            |_, _| {},
            &mut |_: &str| {},
        )
        .unwrap();
        assert!(state.index("remote").is_some());

        // Add personal data under the old ID.
        let mut dims = props::Dims::new();
        dims.insert("tags".into(), vec!["重要".into()]);
        state.props.set("remote", None, "a.md", &dims).unwrap();
        state.props.set_aliases("remote", None, "a.md", &["旧别名".into()]).unwrap();
        state.marks.set_node_tags("remote", None, "a.md", "a", "repo", &["书签标签".into()]).unwrap();
        state.history.touch("remote", "a.md", None, "a").unwrap();
        state.snapshots.create("remote", "a.md", "manual", "v1", "md", "hello").unwrap();

        // Upstream adds a standard ID in root `.meta.json`.
        std::fs::write(root.join(".meta.json"), r#"{"." : {"id": "std-migrated"}}"#).unwrap();
        let sync = state.sync_folder_library_identity("remote").unwrap();
        assert!(sync.id_changed);
        assert_eq!(sync.new_id, "std-migrated");

        // Index directory must have been renamed cleanly even on Windows.
        assert!(!data.join("repos/remote").exists());
        assert!(data.join("repos/std-migrated/index/rebuild-required").exists());

        // Personal data must be accessible under the new ID.
        assert_eq!(state.props.get("std-migrated", None, "a.md").unwrap().get("tags"), Some(&vec!["重要".to_string()]));
        assert_eq!(state.props.aliases("std-migrated", None, "a.md").unwrap(), vec!["旧别名"]);
        assert_eq!(state.marks.node_tags("std-migrated", None, "a.md").unwrap(), vec!["书签标签"]);
        assert!(state.history.list("", 10).unwrap().iter().any(|h| h.lib == "std-migrated" && h.path == "a.md"));
        assert_eq!(state.snapshots.list("std-migrated", "a.md").unwrap().len(), 1);

        drop(state);
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn sync_folder_library_identity_skips_migration_when_target_has_personal_data() {
        let tmp = std::env::temp_dir().join(format!("sl_id_conflict_skip_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let root = tmp.join("repo-copy");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.md"), "hello\n").unwrap();
        std::fs::write(root.join(".meta.json"), r#"{".": {"id": "abc"}}"#).unwrap();

        let cfg = tmp.join("cfg");
        let data = tmp.join("data");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let lib = Library {
            id: "abc-2".into(),
            kind: "folder".into(),
            title: "repo-copy".into(),
            source: root.to_string_lossy().into_owned(),
            exts: vec!["md".into()],
            ..Default::default()
        };
        std::fs::write(
            cfg.join("libraries.json"),
            serde_json::to_vec(&serde_json::json!({ "libraries": [&lib] })).unwrap(),
        )
        .unwrap();

        // Pre-populate personal data for both `abc` (left behind after unbinding) and `abc-2`.
        let props_db = props::Props::open(&data.join("props.db")).unwrap();
        let mut dims_abc = props::Dims::new();
        dims_abc.insert("tags".into(), vec!["旧库标签".into()]);
        props_db.set("abc", None, "a.md", &dims_abc).unwrap();
        let mut dims_abc2 = props::Dims::new();
        dims_abc2.insert("tags".into(), vec!["副本标签".into()]);
        props_db.set("abc-2", None, "a.md", &dims_abc2).unwrap();
        drop(props_db);

        let marks_db = Marks::open(&data.join("marks.db")).unwrap();
        marks_db.set_node_tags("abc", None, "a.md", "a", "abc", &["旧收藏".into()]).unwrap();
        marks_db.set_node_tags("abc-2", None, "a.md", "a", "abc-2", &["副本收藏".into()]).unwrap();
        drop(marks_db);

        // AppState::new runs startup identity sync; it must NOT overwrite `abc`'s data.
        let state = AppState::new(cfg, data);
        assert_eq!(state.libraries.read().unwrap()[0].id, "abc-2");
        assert_eq!(
            state.props.get("abc", None, "a.md").unwrap().get("tags"),
            Some(&vec!["旧库标签".to_string()])
        );
        // `abc-2`'s personal data stays under `abc-2` (may be keyed by migrated node_id).
        let abc2_props = state.props.all("abc-2").unwrap();
        assert!(
            abc2_props
                .iter()
                .any(|(_, _, d)| d.get("tags").is_some_and(|t| t.iter().any(|v| v == "副本标签"))),
            "abc-2 tags missing: {:?}",
            abc2_props
        );
        assert_eq!(state.marks.node_tags("abc", None, "a.md").unwrap(), vec!["旧收藏"]);

        // Direct `props.rekey_lib` must fail instead of silently overwriting a conflicting key.
        state.props.set("abc-2", None, "a.md", &dims_abc2).unwrap();
        assert!(state.props.rekey_lib("abc-2", "abc").is_err());
        assert_eq!(
            state.props.get("abc", None, "a.md").unwrap().get("tags"),
            Some(&vec!["旧库标签".to_string()])
        );

        drop(state);
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn sync_folder_library_identity_rolls_back_dbs_and_repo_when_save_registry_fails() {
        let tmp = std::env::temp_dir().join(format!("sl_id_save_fail_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let root = tmp.join("repo");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.md"), "hello\n").unwrap();

        let cfg = tmp.join("cfg");
        let data = tmp.join("data");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let lib = Library {
            id: "remote".into(),
            kind: "folder".into(),
            title: "repo".into(),
            source: root.to_string_lossy().into_owned(),
            exts: vec!["md".into()],
            ..Default::default()
        };
        std::fs::write(
            cfg.join("libraries.json"),
            serde_json::to_vec(&serde_json::json!({ "libraries": [&lib] })).unwrap(),
        )
        .unwrap();

        let state = AppState::new(cfg.clone(), data.clone());
        let repo_dir = data.join("repos").join("remote").join("index");
        std::fs::create_dir_all(&repo_dir).unwrap();
        std::fs::write(repo_dir.join("smart-library-index.json"), b"{}").unwrap();

        let mut dims = props::Dims::new();
        dims.insert("tags".into(), vec!["个人标签".into()]);
        state.props.set("remote", None, "a.md", &dims).unwrap();
        state.marks.set_node_tags("remote", None, "a.md", "a", "repo", &["书签".into()]).unwrap();
        state.history.touch("remote", "a.md", None, "a").unwrap();
        state.snapshots.create("remote", "a.md", "manual", "v1", "md", "hello").unwrap();

        // Pre-populate MCP `denied_libs` with `std-rollback` only (not `remote`).
        // Rolling back a failed migration must NOT move `std-rollback` onto `remote`.
        let mcp_cfg = crate::mcp_server::McpConfig {
            denied_libs: vec!["std-rollback".into()],
            ..Default::default()
        };
        mcp_cfg.save(&cfg).unwrap();

        // Inject a real `save_registry()` write failure by turning `libraries.json.tmp` into a directory.
        let blocker = cfg.join("libraries.json.tmp");
        std::fs::create_dir_all(&blocker).unwrap();

        std::fs::write(root.join(".meta.json"), r#"{".": {"id": "std-rollback", "title": "新标题"}}"#).unwrap();
        assert!(state.sync_folder_library_identity("remote").is_err());

        // Everything must be rolled back to `remote` so personal data is never orphaned,
        // and MCP `denied_libs` must remain untouched.
        assert_eq!(
            crate::mcp_server::McpConfig::load(&cfg).denied_libs,
            vec!["std-rollback".to_string()]
        );
        assert_eq!(state.libraries.read().unwrap()[0].id, "remote");
        assert_eq!(state.libraries.read().unwrap()[0].title, "repo");
        assert!(!state.props.has_lib("std-rollback").unwrap());
        assert!(!state.marks.has_lib("std-rollback").unwrap());
        assert!(!state.history.has_lib("std-rollback").unwrap());
        assert!(!state.snapshots.has_lib("std-rollback").unwrap());
        assert_eq!(
            state.props.get("remote", None, "a.md").unwrap().get("tags"),
            Some(&vec!["个人标签".to_string()])
        );
        assert_eq!(state.marks.node_tags("remote", None, "a.md").unwrap(), vec!["书签"]);
        assert!(data.join("repos/remote/index/smart-library-index.json").is_file());
        assert!(!data.join("repos/remote/index/rebuild-required").exists());
        assert!(!data.join("repos/std-rollback").exists());

        // Once the disk issue clears, retrying migration succeeds cleanly.
        std::fs::remove_dir_all(&blocker).unwrap();
        let sync = state.sync_folder_library_identity("remote").unwrap();
        assert!(sync.id_changed);
        assert_eq!(sync.new_id, "std-rollback");
        assert_eq!(
            state.props.get("std-rollback", None, "a.md").unwrap().get("tags"),
            Some(&vec!["个人标签".to_string()])
        );

        drop(state);
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn sync_folder_meta_only_advances_data_version_for_library_rename() {
        let tmp = std::env::temp_dir().join(format!("sl_meta_only_sync_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let root = tmp.join("notes");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.md"), "hello\n").unwrap();

        let cfg = tmp.join("cfg");
        let data = tmp.join("data");
        std::fs::create_dir_all(&cfg).unwrap();
        let lib = Library {
            id: "rwlib".into(),
            kind: "folder".into(),
            title: "notes".into(),
            source: root.to_string_lossy().into_owned(),
            exts: vec!["md".into()],
            writable: true,
            ..Default::default()
        };
        std::fs::write(
            cfg.join("libraries.json"),
            serde_json::to_vec(&serde_json::json!({ "libraries": [&lib] })).unwrap(),
        )
        .unwrap();

        let state = AppState::new(cfg, data);
        let dir = state.index_dir("rwlib");
        let f = state.folder(&lib).unwrap();
        let files = f.files();
        let overlay = state.props.overlay("rwlib").unwrap();
        let meta = serde_json::json!({ "kind": "folder", "data_version": f.fingerprint(&files) });
        let docs = f.docs_with_properties(&files, Some(&overlay), |_| {});
        smart_library_core::search::build_index_with_stage(
            &dir,
            meta,
            files.len(),
            docs,
            &props::Overlay::default(),
            |_, _| {},
            &mut |_: &str| {},
        )
        .unwrap();
        let snap = index_cmds::folder_snapshot_map(&f, &files, &overlay);
        index_cmds::save_folder_snapshot(&dir, &snap);

        // Simulate renaming the writable library (writes root `.meta.json` with both id and title).
        let mut renamed = lib.clone();
        renamed.title = "重命名后的库".into();
        super::persist_folder_library_identity(&state, &renamed);
        let new_ver = f.fingerprint(&f.files());
        assert_eq!(SearchIndex::data_version(&dir).as_deref(), Some(new_ver.as_str()));
        let meta = folder::read_library_meta(&root);
        assert_eq!(meta.id.as_deref(), Some("rwlib"));
        assert_eq!(meta.title.as_deref(), Some("重命名后的库"));

        drop(state);
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn prepare_writable_folder_persists_library_id_and_title_in_empty_root() {
        let tmp = std::env::temp_dir().join(format!("sl_writable_root_meta_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let root = tmp.join("local-git-repo");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let lib = Library {
            id: "public-notes".into(),
            kind: "folder".into(),
            title: "公共笔记库".into(),
            source: root.to_string_lossy().into_owned(),
            exts: vec!["md".into()],
            writable: true,
            ..Default::default()
        };
        let state = AppState::new(tmp.join("cfg"), tmp.join("data"));
        state.libraries.write().unwrap().push(lib.clone());

        super::prepare_writable_folder(&state, &lib);

        assert!(root.join(".meta.json").is_file());
        let meta = folder::read_library_meta(&root);
        assert_eq!(meta.id.as_deref(), Some("public-notes"));
        assert_eq!(meta.title.as_deref(), Some("公共笔记库"));

        drop(state);
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn resolve_display_title_uses_chapter_parent_and_respects_override() {
        let tmp = std::env::temp_dir().join(format!("sl_display_title_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let root = tmp.join("books");
        std::fs::create_dir_all(root.join("book1")).unwrap();
        std::fs::write(root.join("book1/00.md"), "序言\n").unwrap();
        std::fs::write(root.join("book1/appendix.md"), "附录\n").unwrap();
        std::fs::write(
            root.join("book1/.meta.json"),
            r#"{"." : {"title": "大圆满心性休息", "is_chapter": true}, "list": [{"name": "00.md", "title": "序"}, {"name": "appendix.md", "title": "独立附录", "is_chapter": false}]}"#,
        )
        .unwrap();

        let lib = Library {
            id: "books-lib".into(),
            kind: "folder".into(),
            title: "典籍".into(),
            source: root.to_string_lossy().into_owned(),
            exts: vec!["md".into()],
            writable: true,
            ..Default::default()
        };
        let state = AppState::new(tmp.join("cfg"), tmp.join("data"));
        state.libraries.write().unwrap().push(lib.clone());

        let ch = state.resolve_display_title(&lib, None, "book1/00.md", "fallback");
        assert_eq!(ch.title, "序");
        assert_eq!(ch.parent.as_deref(), Some("大圆满心性休息"));
        assert_eq!(ch.pretty(), "大圆满心性休息 - 序");

        let ov = state.resolve_display_title(&lib, None, "book1/appendix.md", "fallback");
        assert_eq!(ov.title, "独立附录");
        assert_eq!(ov.parent, None);
        assert_eq!(ov.pretty(), "独立附录");

        drop(state);
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn note_index_recovers_saved_changes_after_restart() {
        let tmp = std::env::temp_dir().join(format!("sl_notes_index_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let lib = Library {
            id: "notes-1".into(),
            kind: "notes".into(),
            title: "测试笔记".into(),
            source: String::new(),
            tree: String::new(),
            exts: vec![],
            max_mb: 0,
            writable: true,
            remote: String::new(),
            ..Default::default()
        };
        let open = || AppState::new(tmp.join("cfg"), tmp.join("data"));
        {
            let state = open();
            let store = state.notes(&lib).unwrap();
            let parent = store.create(None, "原分类", "").unwrap();
            let child = store.create(Some(parent), "子文档", "原始正文").unwrap();
            let gone = store.create(Some(parent), "已删文档", "删除样本").unwrap();
            store.create(Some(parent), "未改动子文档", "其他正文").unwrap();
            let batch = store.index_changes(None).unwrap().unwrap();
            let docs = notes::docs(&batch.rows, &lib.title);
            smart_library_core::search::build_index(
                &state.index_dir(&lib.id),
                serde_json::json!({"data_version": "4:123:12"}),
                docs.len(), docs.into_iter().map(Ok), &Default::default(), |_, _| {},
            ).unwrap();
            state.sync_notes_index(&lib, &state.index_dir(&lib.id)).unwrap();
            store.update(parent, Some("新分类"), None).unwrap();
            store.update(child, None, Some("保存正文")).unwrap();
            store.delete(gone).unwrap();
        }
        {
            let state = open();
            let dir = state.index_dir(&lib.id);
            assert!(state.flush_dirty(std::slice::from_ref(&lib)));
            assert!(!state.flush_dirty(std::slice::from_ref(&lib)));
            let index = SearchIndex::open(&dir).unwrap();
            for text in ["保存正文", "其他正文"] {
                let result = index.search(&SearchRequest::new(text)).unwrap();
                assert_eq!(result.hits.len(), 1);
                assert_eq!(result.hits[0].book, "新分类");
            }
            for text in ["原始正文", "删除样本"] {
                assert_eq!(index.count(&SearchRequest::new(text)).unwrap(), 0);
            }
        }
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn flush_dirty_preserves_paths_while_building() {
        let tmp = std::env::temp_dir().join(format!("sl_flush_dirty_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let state = AppState::new(tmp.join("cfg"), tmp.join("data"));
        let lib = Library {
            id: "folder-1".into(),
            kind: "folder".into(),
            title: "测试文件夹".into(),
            source: String::new(),
            tree: String::new(),
            exts: vec![],
            max_mb: 0,
            writable: true,
            remote: String::new(),
            ..Default::default()
        };
        // Simulate an existing index directory and an in-flight build
        let idx_dir = state.index_dir(&lib.id);
        std::fs::create_dir_all(&idx_dir).unwrap();
        std::fs::write(idx_dir.join("smart-library-index.json"), "{}").unwrap();
        state.building.lock().unwrap().insert(lib.id.clone());
        state.mark_dirty(&lib.id, ["42".to_string()]);

        // Calling flush_dirty while building must NOT discard the dirty path
        state.flush_dirty(std::slice::from_ref(&lib));
        assert!(state.dirty.lock().unwrap().get(&lib.id).is_some_and(|s| s.contains("42")));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn degraded_db_never_overwrites_sidecar_meta() {
        let tmp = std::env::temp_dir().join(format!("sl_degraded_db_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let folder_root = tmp.join("folder");
        std::fs::create_dir_all(&folder_root).unwrap();
        let mut dims = Dims::new();
        dims.insert("period".into(), vec!["唐".into()]);
        smart_library_core::sidecar::write(
            &folder_root,
            &smart_library_core::sidecar::Sidecar {
                props: vec![("doc.md".into(), dims)],
                marks: vec![],
            },
        )
        .unwrap();

        let mut state = AppState::new(tmp.join("cfg"), tmp.join("data"));
        state.db_degraded = true;
        state.marks_degraded = true;
        state.props_degraded = true;
        let lib = Library {
            id: "folder-1".into(),
            kind: "folder".into(),
            title: "文件夹".into(),
            source: folder_root.to_string_lossy().into_owned(),
            tree: String::new(),
            exts: vec!["md".into()],
            max_mb: 0,
            writable: true,
            remote: String::new(),
            ..Default::default()
        };
        state.libraries.write().unwrap().push(lib.clone());
        state.sidecar_sync(&lib.id);
        assert!(state.sidecar_write(&lib).is_err());

        // Existing meta.json on disk must still contain the original property
        let sc = smart_library_core::sidecar::read(&folder_root, &lib.id).unwrap().unwrap();
        assert_eq!(sc.props.len(), 1);
        assert_eq!(sc.props[0].0, "doc.md");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn external_action_url_requires_matching_token() {
        let token = next_external_token(1);
        let forged = tauri::Url::parse("http://smartlib-action.localhost/?data=%7B%22type%22%3A%22diary%22%7D").unwrap();
        assert!(parse_external_action_url(&forged, &token).is_none());

        let wrong = tauri::Url::parse("http://smartlib-action.localhost/?token=wrong&data=%7B%22type%22%3A%22diary%22%7D").unwrap();
        assert!(parse_external_action_url(&wrong, &token).is_none());

        let valid = tauri::Url::parse(&format!(
            "http://smartlib-action.localhost/?token={token}&data=%7B%22type%22%3A%22search%22%2C%22text%22%3A%22%E5%9B%9B%E8%B0%9B%22%7D"
        ))
        .unwrap();
        let parsed = parse_external_action_url(&valid, &token).unwrap();
        assert_eq!(parsed.get("type").and_then(|v| v.as_str()), Some("search"));
        assert_eq!(parsed.get("text").and_then(|v| v.as_str()), Some("四谛"));
    }

    #[test]
    fn sidecar_enable_migrates_aliases_and_tags_dim_while_keeping_user_marks() {
        let tmp = std::env::temp_dir().join(format!("sl_alias_tag_mig_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let root = tmp.join("folder");
        std::fs::create_dir_all(root.join("专题")).unwrap();
        std::fs::write(root.join("专题/文章.md"), "内容").unwrap();
        std::fs::write(
            root.join("专题/.meta.json"),
            r#"{"list": [{"name": "文章.md", "aliases": ["旧别名"]}]}"#,
        )
        .unwrap();

        let mut lib = Library {
            id: "folder-meta-at".into(),
            kind: "folder".into(),
            title: "别名标签迁移库".into(),
            source: root.to_string_lossy().into_owned(),
            tree: String::new(),
            exts: vec!["md".into()],
            max_mb: 0,
            writable: false,
            remote: String::new(),
            ..Default::default()
        };
        let state = AppState::new(tmp.join("cfg"), tmp.join("data"));
        // Document-level props (`tags` dim) and `aliases` set while read-only
        state.props.set(&lib.id, None, "专题", &Dims::from([("tags".into(), vec!["禅宗".into()])])).unwrap();
        state.props.set_aliases(&lib.id, None, "专题/文章.md", &["本地别名".into()]).unwrap();
        // User-level marks (personal node mark + bookmark)
        state.marks.set_node_tags(&lib.id, None, "专题/文章.md", "文章", &lib.title, &["待读".into()]).unwrap();
        state.marks.add(
            &smart_library_core::marks::MarkNew {
                kind: "bookmark".into(),
                lib: lib.id.clone(),
                node_id: String::new(),
                path: "专题/文章.md".into(),
                book_id: None,
                lb: Some("1".into()),
                quote: String::new(),
                note: "我的书签".into(),
                doc_title: "文章".into(),
                lib_title: lib.title.clone(),
                author: String::new(),
            },
            &["个人书签标签".into()],
        ).unwrap();

        // Read-only merges `.meta.json` + local DB for aliases
        assert_eq!(
            state.folder_node_aliases(&lib, None, "专题/文章.md"),
            vec!["旧别名".to_string(), "本地别名".to_string()]
        );
        assert_eq!(
            state.library_aliases(&lib).get(&(String::new(), "专题/文章.md".to_string())),
            Some(&vec!["旧别名".to_string(), "本地别名".to_string()])
        );

        // Switch read-only -> writable: `tags` dim & `aliases` migrate into `.meta.json`,
        // while user-level marks (both `node` and `bookmark`) stay in `marks.db` and `.smart-library/meta.json`
        lib.writable = true;
        state.sidecar_enable(&lib).unwrap();

        let meta: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(root.join("专题/.meta.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(meta["."]["tags"], "禅宗");
        assert_eq!(meta["list"][0]["aliases"], serde_json::json!(["旧别名", "本地别名"]));
        assert!(state.props.all(&lib.id).unwrap().is_empty());
        assert!(state.props.all_aliases(&lib.id).unwrap().is_empty());
        assert_eq!(state.marks.node_tags(&lib.id, None, "专题/文章.md").unwrap(), vec!["待读"]);

        let sc = smart_library_core::sidecar::read(&root, &lib.id).unwrap().unwrap();
        assert!(sc.props.is_empty());
        assert_eq!(sc.marks.len(), 2);

        // Fresh read-only clone sees the synced `aliases` and inherited `tags` dim from `.meta.json`
        let clone_state = AppState::new(tmp.join("cfg2"), tmp.join("data2"));
        let clone_lib = Library {
            id: "clone-lib".into(),
            writable: false,
            remote: "https://example.com/org/repo.git".into(),
            ..lib.clone()
        };
        assert_eq!(
            clone_state.folder_node_aliases(&clone_lib, None, "专题/文章.md"),
            vec!["旧别名".to_string(), "本地别名".to_string()]
        );
        let clone_folder = clone_state.folder(&clone_lib).unwrap();
        assert_eq!(
            clone_folder.dir_meta_dims("专题/文章.md").unwrap().get("tags"),
            Some(&vec!["禅宗".to_string()])
        );

        drop(clone_state);
        drop(state);
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn snapshots_degraded_blocks_destructive_picture_sweep() {
        let tmp = std::env::temp_dir().join(format!("sl-snap-degraded-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let cfg = tmp.join("config");
        let data = tmp.join("data");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        // Make snapshots.db a directory so SnapshotStore::open fails and degrades to in-memory
        std::fs::create_dir_all(data.join("snapshots.db")).unwrap();

        let state = AppState::new(cfg, data);
        assert!(state.snapshots_degraded, "snapshots_degraded must be true when snapshots.db fails to open");
        let lib = Library {
            id: "notes-1".into(),
            title: "笔记".into(),
            kind: "notes".into(),
            writable: true,
            ..Default::default()
        };
        assert!(state.sweep_pictures(&lib, 0).is_err());

        drop(state);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn writable_folder_lock_prevents_concurrent_mount_across_instances() {
        let tmp = std::env::temp_dir().join(format!("sl-folder-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let folder_dir = tmp.join("shared-folder");
        std::fs::create_dir_all(&folder_dir).unwrap();
        std::fs::write(folder_dir.join("note.md"), "# 共享目录").unwrap();

        let s1 = AppState::new(tmp.join("cfg1"), tmp.join("data1"));
        let s2 = AppState::new(tmp.join("cfg2"), tmp.join("data2"));
        let lib = Library {
            id: "f1".into(),
            kind: "folder".into(),
            title: "共享".into(),
            source: folder_dir.to_string_lossy().into_owned(),
            writable: true,
            ..Default::default()
        };

        assert!(s1.folder(&lib).is_ok(), "first instance mounts writable folder");
        let err = s2.folder(&lib).err().expect("second instance must be blocked while first holds lock");
        assert!(err.contains("已有另一个 Smart Library 实例"), "unexpected err: {err}");

        // Releasing the lock (as on unbind or switching to read-only) unblocks instance 2
        s1.release_folder_lock(&lib.id);
        assert!(s2.folder(&lib).is_ok(), "second instance succeeds after lock release");

        drop(s2);
        drop(s1);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn relink_supports_in_place_reload_and_sibling_bookcase_upgrade() {
        let tmp = std::env::temp_dir().join(format!("sl-relink-upgrade-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let write_bookcase = |dir: &Path, version: &str| {
            std::fs::create_dir_all(dir.join("a/LZ")).unwrap();
            std::fs::write(
                dir.join("index.xml"),
                format!("<root><metadata><version>{version}</version><date>2026-01-01</date></metadata></root>"),
            )
            .unwrap();
            std::fs::write(dir.join("bookdata.txt"), "T\t大正藏\n").unwrap();
            std::fs::write(dir.join("catalog.txt"), "T01,T0001,1,長阿含經,1\n").unwrap();
            std::fs::write(dir.join("spine.txt"), "T01n0001_001.xml\n").unwrap();
            let bulei_nav = r#"<nav><span>部類</span><ol><li><a href="XML/T/T01/T01n0001_001.xml">長阿含經</a></li></ol></nav>"#;
            let lz_nav = r#"<nav><span>LZ</span><ol><li><a href="a/LZ/doc1.html">文章一</a></li></ol></nav>"#;
            let menu_nav = r#"<nav><span>目錄</span><ol><li><a href="bulei_nav.xhtml">部類目錄</a></li><li><a href="lz_nav.xhtml">LZ 典籍</a></li></ol></nav>"#;
            std::fs::write(dir.join("bulei_nav.xhtml"), bulei_nav).unwrap();
            std::fs::write(dir.join("simple_nav.xhtml"), bulei_nav).unwrap();
            std::fs::write(dir.join("advance_nav.xhtml"), bulei_nav).unwrap();
            std::fs::write(dir.join("lz_nav.xhtml"), lz_nav).unwrap();
            std::fs::write(dir.join("menu_nav.xhtml"), menu_nav).unwrap();
            std::fs::write(dir.join("a/LZ/doc1.html"), "<html><body>内容</body></html>").unwrap();
        };
        let bc_v1 = tmp.join("bookcase-v1");
        let bc_v2 = tmp.join("bookcase-v2");
        write_bookcase(&bc_v1, "2024.R1");
        write_bookcase(&bc_v2, "2026.R1");
        let v1_str = folder::strip_win_prefix(&std::fs::canonicalize(&bc_v1).unwrap().to_string_lossy());
        let v2_str = folder::strip_win_prefix(&std::fs::canonicalize(&bc_v2).unwrap().to_string_lossy());

        let state = AppState::new(tmp.join("cfg"), tmp.join("data"));
        {
            let mut libs = state.libraries.write().unwrap();
            libs.push(Library {
                id: "cbeta".into(),
                kind: "cbeta".into(),
                title: "部類目錄".into(),
                source: v1_str.clone(),
                tree: "bulei".into(),
                ..Default::default()
            });
            libs.push(Library {
                id: "lz".into(),
                kind: "html".into(),
                title: "LZ 典籍".into(),
                source: v1_str.clone(),
                tree: "lz".into(),
                ..Default::default()
            });
        }
        state.save_registry().unwrap();
        state.history.touch("cbeta", "T01n0001_001", Some("T0001"), "長阿含經").unwrap();

        // Seed existing index + titles cache
        for id in ["cbeta", "lz"] {
            let repo = tmp.join("data/repos").join(id);
            std::fs::create_dir_all(repo.join("index")).unwrap();
            std::fs::write(repo.join("index/smart-library-index.json"), b"{}").unwrap();
            std::fs::write(repo.join("titles.bin"), b"old-titles").unwrap();
        }

        // 1. In-place upgrade at the same path reloads the bookcase and invalidates caches
        write_bookcase(&bc_v1, "2025.R1");
        let updated = relink_library_inner(&state, "cbeta", &v1_str, true).unwrap();
        assert_eq!(updated, vec!["cbeta".to_string(), "lz".to_string()]);
        assert!(!tmp.join("data/repos/cbeta/titles.bin").exists());
        assert!(!tmp.join("data/repos/lz/titles.bin").exists());
        assert!(tmp.join("data/repos/cbeta/index/rebuild-required").is_file());
        assert!(tmp.join("data/repos/lz/index/rebuild-required").is_file());
        assert_eq!(state.source(&v1_str).unwrap().version, "2025.R1");

        // 2. Relink to a new path upgrades both primary CBETA and sibling HTML library together
        let updated2 = relink_library_inner(&state, "cbeta", &v2_str, true).unwrap();
        assert_eq!(updated2, vec!["cbeta".to_string(), "lz".to_string()]);
        assert_eq!(state.library("cbeta").unwrap().source, v2_str);
        assert_eq!(state.library("lz").unwrap().source, v2_str);
        assert!(state.history.list("", 10).unwrap().iter().any(|h| h.lib == "cbeta"));

        drop(state);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn relink_folder_syncs_root_meta_id_and_migrates_references_immediately() {
        let tmp = std::env::temp_dir().join(format!("sl_relink_folder_meta_id_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let old_dir = tmp.join("old-folder");
        let new_dir = tmp.join("new-folder");
        std::fs::create_dir_all(&old_dir).unwrap();
        std::fs::create_dir_all(&new_dir).unwrap();
        std::fs::write(old_dir.join("note.md"), "# 旧内容\n").unwrap();
        std::fs::write(new_dir.join("note.md"), "# 新内容\n").unwrap();
        std::fs::write(
            new_dir.join(".meta.json"),
            r#"{".":{"id":"longzlib","title":"乾隆大藏经h5"}}"#,
        )
        .unwrap();

        let old_src = folder::canonical(&old_dir.to_string_lossy()).unwrap();
        let new_src = folder::canonical(&new_dir.to_string_lossy()).unwrap();

        let state = AppState::new(tmp.join("cfg"), tmp.join("data"));
        {
            let mut libs = state.libraries.write().unwrap();
            libs.push(Library {
                id: "remote".into(),
                kind: "folder".into(),
                title: "old-folder".into(),
                source: old_src.clone(),
                writable: true,
                ..Default::default()
            });
        }
        state.save_registry().unwrap();
        // Seed personal records and repo dir under old ID `remote`.
        state.history.touch("remote", "note.md", None, "旧内容").unwrap();
        state
            .marks
            .set_node_tags("remote", None, "note.md", "旧内容", "old-folder", &["重要".into()])
            .unwrap();
        state
            .snapshots
            .create("remote", "note.md", "manual", "v1", "md", "# 旧内容\n")
            .unwrap();
        let old_repo = tmp.join("data/repos/remote/index");
        std::fs::create_dir_all(&old_repo).unwrap();
        std::fs::write(old_repo.join("smart-library-index.json"), b"{}").unwrap();

        // Relink to new directory containing `.meta.json` with `"id": "longzlib"`.
        let updated = relink_library_inner(&state, "remote", &new_src, false).unwrap();
        assert_eq!(updated, vec!["longzlib".to_string()]);

        // Immediately (without restart) the registry, fallback, personal DBs, repo dir,
        // and writable folder instance lock are all migrated to `longzlib`.
        let lib = state.library("longzlib").unwrap();
        assert_eq!(lib.id, "longzlib");
        assert_eq!(lib.source, new_src);
        assert_eq!(lib.id_fallbacks, vec!["remote".to_string()]);
        assert_eq!(state.library("remote").unwrap().id, "longzlib");
        assert!(state.history.list("", 10).unwrap().iter().all(|h| h.lib == "longzlib"));
        assert!(state
            .marks
            .list(&smart_library_core::marks::MarkFilter::default(), 10)
            .unwrap()
            .iter()
            .all(|m| m.lib == "longzlib"));
        let note_nid = state.resolve_to_node_id("longzlib", None, "note.md").unwrap();
        assert!(
            !state.snapshots.list("longzlib", &note_nid).unwrap().is_empty()
                || !state.snapshots.list("longzlib", "note.md").unwrap().is_empty()
        );
        assert!(!tmp.join("data/repos/remote").exists());
        assert!(tmp.join("data/repos/longzlib/index/rebuild-required").is_file());
        {
            let locks = state.folder_locks.lock().unwrap();
            assert!(!locks.contains_key("remote"));
            assert!(locks.contains_key("longzlib"));
        }

        drop(state);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn reject_internal_app_path_blocks_nonexistent_nested_dirs_and_traversal() {
        let tmp = std::env::temp_dir().join(format!(
            "smart-library-internal-path-guard-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let cfg = tmp.join("cfg");
        let data = tmp.join("data");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let mut state = AppState::new(cfg.clone(), data.clone());

        assert!(reject_internal_app_path(&data.join("newsub").join("deep").join("out.smartbak"), &state, "备份").is_err());
        assert!(reject_internal_app_path(&cfg.join("nested").join("mcp.json"), &state, "导出").is_err());
        assert!(reject_internal_app_path(&tmp.join("outside").join("..").join("data").join("nested").join("x.smartlib"), &state, "导出").is_err());
        assert!(reject_internal_app_path(&tmp.join("exports").join("ok.smartlib"), &state, "导出").is_ok());

        // Relative paths must anchor against current_dir rather than bypassing the check.
        let prev_cfg = std::mem::replace(&mut state.config_dir, std::env::current_dir().unwrap());
        assert!(reject_internal_app_path(Path::new("nonexistent-sub/out.smartbak"), &state, "备份").is_err());
        state.config_dir = prev_cfg;

        // Symlink pointing inside data_dir followed by `..` must still resolve inside data_dir.
        let inner_sub = data.join("sub");
        std::fs::create_dir_all(&inner_sub).unwrap();
        let link_path = tmp.join("link_to_data_sub");
        #[cfg(unix)]
        let link_res = std::os::unix::fs::symlink(&inner_sub, &link_path);
        #[cfg(windows)]
        let link_res = std::os::windows::fs::symlink_dir(&inner_sub, &link_path);
        if link_res.is_ok() {
            assert!(
                reject_internal_app_path(&link_path.join("..").join("settings.json"), &state, "读取文本").is_err(),
                "symlink into internal dir followed by `..` must be blocked"
            );
        }

        drop(state);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn external_window_nav_allowed_blocks_ipv4_mapped_and_link_local_ipv6() {
        for blocked in [
            "http://localhost:3000/",
            "http://127.0.0.1:8080/",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::1]:8080/",
            "http://[::ffff:127.0.0.1]:8080/",
            "http://[::ffff:169.254.169.254]/",
            "http://[fe80::1]/",
        ] {
            let url = tauri::Url::parse(blocked).unwrap();
            assert!(!external_window_nav_allowed(&url), "must block {blocked}");
        }
        for allowed in [
            "https://example.com/path",
            "https://[2606:2800:220:1:248:1893:25c8:1946]/",
        ] {
            let url = tauri::Url::parse(allowed).unwrap();
            assert!(external_window_nav_allowed(&url), "must allow {allowed}");
        }
    }

    #[test]
    fn zim_title_store_with_rejects_unbound_library_without_caching() {
        let tmp = std::env::temp_dir().join(format!(
            "smart-library-zim-unbound-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let cfg = tmp.join("cfg");
        let data = tmp.join("data");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let state = AppState::new(cfg, data.clone());
        let lib = Library {
            id: "gone-zim".into(),
            kind: "zim".into(),
            title: "Gone ZIM".into(),
            source: tmp.join("missing.zim").to_string_lossy().into_owned(),
            tree: String::new(),
            exts: Vec::new(),
            max_mb: 0,
            writable: false,
            remote: String::new(),
            cloned_by_app: false,
            id_fallbacks: Vec::new(),
            custom_title: false,
        };
        assert!(state.zim_title_store_with(&lib, None).is_err());
        assert!(!state.zim_title_stores.read().unwrap().contains_key("gone-zim"));
        assert!(!data.join("repos").join("gone-zim").exists());

        drop(state);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn unbind_library_preserves_personal_data_when_registry_save_fails() {
        let tmp = std::env::temp_dir().join(format!(
            "smart-library-unbind-rollback-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let cfg = tmp.join("cfg");
        let data = tmp.join("data");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let state = AppState::new(cfg.clone(), data.clone());
        let lib = Library {
            id: "notes-keep".into(),
            kind: "notes".into(),
            title: "My Notes".into(),
            source: String::new(),
            tree: String::new(),
            exts: Vec::new(),
            max_mb: 0,
            writable: true,
            remote: String::new(),
            cloned_by_app: false,
            id_fallbacks: Vec::new(),
            custom_title: false,
        };
        state.libraries.write().unwrap().push(lib);
        state.save_registry().unwrap();

        let mut dims = props::Dims::new();
        dims.insert("tags".into(), vec!["个人标签".into()]);
        state.props.set("notes-keep", None, "1", &dims).unwrap();
        state.history.touch("notes-keep", "1", None, "笔记一").unwrap();
        state.snapshots.create("notes-keep", "1", "manual", "v1", "md", "body").unwrap();

        // Force `save_registry()` to fail.
        let blocker = cfg.join("libraries.json.tmp");
        std::fs::create_dir_all(&blocker).unwrap();

        assert!(unbind_library_inner(&state, "notes-keep", false).is_err());
        assert!(state.library("notes-keep").is_ok(), "library must stay in memory on save failure");
        assert!(!state.history.list("", 10).unwrap().is_empty(), "history must not be deleted");
        assert!(!state.snapshots.list("notes-keep", "1").unwrap().is_empty(), "snapshots must not be deleted");
        assert!(!state.props.get("notes-keep", None, "1").unwrap().is_empty(), "props must not be deleted");

        let _ = std::fs::remove_dir_all(&blocker);
        drop(state);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn sync_folder_library_identity_preserves_source_overlapping_repos_dir() {
        let tmp = std::env::temp_dir().join(format!(
            "smart-library-id-overlap-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let cfg = tmp.join("cfg");
        let data = tmp.join("data");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let state = AppState::new(cfg.clone(), data.clone());

        let old_repo = data.join("repos").join("old-overlap");
        let src_dir = old_repo.join("user-docs");
        let old_idx = old_repo.join("index");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&old_idx).unwrap();
        std::fs::write(src_dir.join("a.md"), "# 原文档\n").unwrap();
        std::fs::write(src_dir.join(".meta.json"), r#"{".": {"id": "new-overlap"}}"#).unwrap();
        std::fs::write(old_idx.join("smart-library-index.json"), b"{}").unwrap();

        state.libraries.write().unwrap().push(Library {
            id: "old-overlap".into(),
            kind: "folder".into(),
            title: "Overlap".into(),
            source: src_dir.to_string_lossy().into_owned(),
            tree: String::new(),
            exts: Vec::new(),
            max_mb: 0,
            writable: false,
            remote: String::new(),
            cloned_by_app: false,
            id_fallbacks: Vec::new(),
            custom_title: false,
        });
        state.save_registry().unwrap();

        let sync = state.sync_folder_library_identity("old-overlap").unwrap();
        assert!(sync.id_changed);
        assert_eq!(sync.new_id, "new-overlap");
        // User source directory inside `repos/old-overlap` MUST stay untouched at its original path.
        assert!(src_dir.join("a.md").is_file(), "user source inside repos/<old_id> must not be moved");
        // App-owned index cache was migrated to `repos/new-overlap/index`.
        assert!(data.join("repos").join("new-overlap").join("index").join("smart-library-index.json").is_file());

        drop(state);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn register_remote_library_rolls_back_memory_when_registry_save_fails() {
        let tmp = std::env::temp_dir().join(format!(
            "smart-library-git-reg-rollback-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let cfg = tmp.join("cfg");
        let data = tmp.join("data");
        let repo_dir = tmp.join("cloned-repo");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&repo_dir).unwrap();
        std::fs::write(repo_dir.join("doc.md"), "# Doc\n").unwrap();

        let state = AppState::new(cfg.clone(), data.clone());
        let blocker = cfg.join("libraries.json.tmp");
        std::fs::create_dir_all(&blocker).unwrap();

        let res = git_cmds::register_remote_library(
            &state,
            repo_dir.to_string_lossy().into_owned(),
            Some("Remote Repo"),
            Vec::new(),
            0,
            Some("remote-fail"),
            "https://example.com/repo.git".into(),
            true,
        );
        assert!(res.is_err());
        assert!(
            state.libraries.read().unwrap().is_empty(),
            "failed register_remote_library must not leave stale binding in memory"
        );

        let _ = std::fs::remove_dir_all(&blocker);
        drop(state);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn sync_and_unbind_preserve_source_named_index_inside_repos_dir() {
        let tmp = std::env::temp_dir().join(format!(
            "smart-library-index-source-overlap-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let cfg = tmp.join("cfg");
        let data = tmp.join("data");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let state = AppState::new(cfg.clone(), data.clone());

        // Bind a folder library whose source directory is literally `data/repos/old-idx/index`.
        let src_dir = data.join("repos").join("old-idx").join("index");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(src_dir.join("a.md"), "# 用户原文档\n").unwrap();
        std::fs::write(src_dir.join(".meta.json"), r#"{".": {"id": "new-idx"}}"#).unwrap();

        state.libraries.write().unwrap().push(Library {
            id: "old-idx".into(),
            kind: "folder".into(),
            title: "Index Source".into(),
            source: src_dir.to_string_lossy().into_owned(),
            tree: String::new(),
            exts: Vec::new(),
            max_mb: 0,
            writable: false,
            remote: String::new(),
            cloned_by_app: false,
            id_fallbacks: Vec::new(),
            custom_title: false,
        });
        state.save_registry().unwrap();

        // 1. ID migration must NOT move `repos/old-idx/index` as a cache directory.
        let sync = state.sync_folder_library_identity("old-idx").unwrap();
        assert!(sync.id_changed);
        assert_eq!(sync.new_id, "new-idx");
        assert!(src_dir.join("a.md").is_file(), "source named `index` must remain at original path");
        assert!(!data.join("repos").join("new-idx").join("index").exists());

        // 2. Normal unbind (`delete_local = false`) must also never delete `repos/old-idx/index`.
        unbind_library_inner(&state, "new-idx", false).unwrap();
        assert!(src_dir.join("a.md").is_file(), "normal unbind must never delete user source named `index`");

        drop(state);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn check_index_dirs_blocks_source_overlapping_index_dir() {
        let tmp = std::env::temp_dir().join(format!(
            "smart-library-index-guard-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let cfg = tmp.join("cfg");
        let data = tmp.join("data");
        let src_dir = data.join("repos").join("lib-a").join("index");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::create_dir_all(&src_dir).unwrap();
        let state = AppState::new(cfg, data.clone());
        state.libraries.write().unwrap().push(Library {
            id: "lib-a".into(),
            kind: "folder".into(),
            title: "Lib A".into(),
            source: src_dir.to_string_lossy().into_owned(),
            tree: String::new(),
            exts: Vec::new(),
            max_mb: 0,
            writable: false,
            remote: String::new(),
            cloned_by_app: false,
            id_fallbacks: Vec::new(),
            custom_title: false,
        });
        assert!(
            index_cmds::check_index_dirs_not_overlapping_sources(&state, &src_dir).is_err(),
            "index build must refuse when index dir overlaps a bound source"
        );
        drop(state);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn add_notes_library_rolls_back_on_registry_save_failure_and_retry_succeeds() {
        let tmp = std::env::temp_dir().join(format!(
            "smart-library-add-notes-rollback-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let cfg = tmp.join("cfg");
        let data = tmp.join("data");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let state = AppState::new(cfg.clone(), data.clone());

        let blocker = cfg.join("libraries.json.tmp");
        std::fs::create_dir_all(&blocker).unwrap();
        assert!(add_notes_library(&state, "我的笔记", Some("my-notes")).is_err());
        assert!(state.libraries.read().unwrap().is_empty());
        assert!(!data.join("repos").join("my-notes").exists());

        // Clear the write failure and retry with the exact same title & ID.
        std::fs::remove_dir_all(&blocker).unwrap();
        let created = add_notes_library(&state, "我的笔记", Some("my-notes")).unwrap();
        assert_eq!(created.id, "my-notes");
        assert!(data.join("repos").join("my-notes").join("notes.db").is_file());

        drop(state);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}

/// Restart into the build that was just installed. On Windows the NSIS
/// installer launches and the running process exits inside `install()`, but on
/// macOS and Linux the updater only replaces the bundle under the running app,
/// so the update dialog asks for this restart once `install()` returns.
#[tauri::command]
pub fn relaunch_after_update(app: AppHandle) {
    if !cfg!(windows) {
        app.restart();
    }
}
