//! AppState: ZIM handles, title stores and caches.

use super::*;

impl AppState {
    pub(crate) fn zim(&self, lib: &Library) -> Result<Arc<Mutex<smart_library_core::zim::Zim>>, String> {
        self.zim_with(lib, None)
    }

    /// Open (or reuse) a ZIM. Parsing a big archive takes a while; `progress`
    /// gets `(done, total)` entries while it happens, and what was parsed is
    /// kept on disk so the next open does not parse the archive again.
    pub(crate) fn zim_with(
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
    pub(crate) fn zim_cache_path(&self, id: &str) -> PathBuf {
        self.data_dir.join("repos").join(id).join("zim.bin")
    }

    /// Disk-backed SQLite title index for large ZIM archives.
    pub(crate) fn zim_titles_db_path(&self, id: &str) -> PathBuf {
        self.data_dir.join("repos").join(id).join("titles.db")
    }

    pub(crate) fn is_large_zim_lib(&self, lib: &Library) -> bool {
        lib.kind == "zim"
            && smart_library_core::zim::Zim::probe(Path::new(&lib.source))
                .is_ok_and(|info| info.entries >= smart_library_core::zim::LARGE_ZIM_ENTRIES)
    }

    pub(crate) fn zim_title_stamp(&self, lib: &Library) -> Option<String> {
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
    pub(crate) fn zim_title_store_with(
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

    pub(crate) fn write_zim_cache(&self, id: &str, z: &smart_library_core::zim::Zim, source: &str) {
        let path = self.zim_cache_path(id);
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
            let tmp = path.with_extension("bin.tmp");
            if std::fs::write(&tmp, z.store_entries(source)).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        }
    }
}
