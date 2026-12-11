//! Trash listing, emptying and restore.

use super::*;

impl FolderLibrary {
    /// Count all files currently sitting in `.smart-library/trash` (including
    /// hidden trashed pictures) so the UI knows whether emptying trash will free space.
    pub fn trash_file_count(&self) -> usize {
        let trash = self.root.join(SIDECAR_DIR).join("trash");
        fn count(dir: &Path, total: &mut usize) {
            let Ok(rd) = std::fs::read_dir(dir) else { return };
            for e in rd.flatten() {
                if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    count(&e.path(), total);
                } else {
                    *total += 1;
                }
            }
        }
        let mut total = 0usize;
        count(&trash, &mut total);
        total
    }

    pub fn empty_trash(&self) -> Result<(usize, u64), String> {
        self.need_writable()?;
        let mut removed = (0, 0);
        let trash = self.root.join(SIDECAR_DIR).join("trash");
        fn count(dir: &Path, removed: &mut (usize, u64)) {
            let Ok(rd) = std::fs::read_dir(dir) else { return };
            for e in rd.flatten() {
                if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    count(&e.path(), removed);
                } else {
                    removed.0 += 1;
                    removed.1 += e.metadata().map(|m| m.len()).unwrap_or(0);
                }
            }
        }
        count(&trash, &mut removed);
        if trash.exists() {
            std::fs::remove_dir_all(&trash).map_err(|e| format!("{}: {}", trash.display(), e))?;
        }
        // the index goes with the trash it describes (a failure leaves an empty one at worst)
        let _ = std::fs::remove_file(self.trash_file());
        Ok(removed)
    }

    /// The deleted documents and folders, newest first. Pictures are left out:
    /// they come back with the notes that use them. Entries of an earlier version
    /// (a flat `<time>-<name>`, no index) are listed too, with the top as their place.
    pub fn trash(&self) -> Result<Vec<TrashItem>, String> {
        let dir = self.trash_dir();
        let Ok(rd) = std::fs::read_dir(&dir) else { return Ok(Vec::new()) };
        let mut index = self.read_trash();
        let mut out = Vec::new();
        let mut present = std::collections::HashSet::new();
        for e in rd.flatten() {
            let entry = e.file_name().to_string_lossy().into_owned();
            present.insert(entry.clone());
            let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
            let rec = index.iter().find(|t| t.entry == entry);
            let (rel, kind, time, meta, meta_pos) = match rec {
                Some(t) => (t.rel.clone(), t.kind.clone(), t.time, t.meta.clone(), t.meta_pos),
                None => {
                    let name = original_name(&entry).to_string();
                    if is_dir {
                        (name, "dir".to_string(), entry_time(&entry), None, None)
                    } else if crate::attach::is_name(&name) {
                        (String::new(), "picture".to_string(), entry_time(&entry), None, None)
                    } else {
                        (name, "file".to_string(), entry_time(&entry), None, None)
                    }
                }
            };
            if kind == "picture" {
                continue;
            }
            out.push(TrashItem { entry, rel, kind, time, meta, meta_pos });
        }
        let before = index.len();
        index.retain(|t| present.contains(&t.entry));
        if index.len() != before {
            let _ = self.write_trash(&index);
        }
        out.sort_by(|a, b| b.time.cmp(&a.time).then_with(|| a.rel.cmp(&b.rel)));
        Ok(out)
    }

    /// Put a trashed file or folder back where it came from (a free name next to
    /// the original when that place is taken). Pictures the restored notes use
    /// come back too. Returns where it went and how many pictures returned.
    pub fn restore(&self, entry: &str) -> Result<RestoreReport, String> {
        self.need_writable()?;
        if !Self::safe_trash_entry(entry) {
            return Err("回收站条目不对".into());
        }
        let src = self.trash_dir().join(entry);
        if !src.exists() {
            return Err("回收站里没有这一项".into());
        }
        let mut index = self.read_trash();
        let rec = index.iter().find(|t| t.entry == entry).cloned();
        let kind = rec
            .as_ref()
            .map(|r| r.kind.clone())
            .unwrap_or_else(|| if src.is_dir() { "dir".into() } else { "file".into() });
        if kind == "picture" {
            return Err("图片不单独恢复，它会随使用它的笔记一起回来".into());
        }
        // the indexed place, else the name the old scheme kept; never something
        // that would land outside the library (an empty rel above all)
        let rel = match rec.as_ref().map(|r| r.rel.clone()).filter(|r| safe_trash_rel(r)) {
            Some(r) => r,
            None => original_name(entry).to_string(),
        };
        if !safe_trash_rel(&rel) {
            return Err("这一项没有可以恢复的名称".into());
        }
        let want = self.abs(&rel)?;
        let saved_meta = rec.as_ref().and_then(|r| r.meta.clone());
        if saved_meta.is_some() {
            let want_parent = want.parent().unwrap_or(&self.root);
            read_meta_object_strict(&want_parent.join(DIR_META_FILE))?;
        }
        let merged_into_existing = src.is_dir() && want.is_dir();
        let dst = if merged_into_existing {
            // the folder is there again (restoring the note inside it recreated it,
            // or a new one was made): put its contents back into it instead of
            // making `b 2`; only names that already exist get a number
            self.merge_dir(&src, &want)?;
            let _ = std::fs::remove_dir(&src);
            want
        } else {
            let dst = self.free_path(want, src.is_dir())?;
            if let Some(parent) = dst.parent() {
                std::fs::create_dir_all(parent).map_err(|e| format!("{}: {}", parent.display(), e))?;
            }
            std::fs::rename(&src, &dst).map_err(|e| format!("{}: {}", src.display(), e))?;
            dst
        };
        let rel = dst.strip_prefix(&self.root).unwrap_or(&dst).to_string_lossy().replace('\\', "/");
        if let Some(meta_entry) = saved_meta {
            let parent_dir = dst.parent().unwrap_or(&self.root);
            if let Some(restored_name) = dst.file_name().and_then(|n| n.to_str()) {
                let meta_pos = rec.as_ref().and_then(|r| r.meta_pos);
                if let Err(e) = insert_list_meta_entry_at(
                    &parent_dir.join(DIR_META_FILE),
                    restored_name,
                    meta_entry,
                    meta_pos,
                ) {
                    if !merged_into_existing {
                        let _ = std::fs::rename(&dst, &src);
                    }
                    return Err(e);
                }
            }
        }
        index.retain(|t| t.entry != entry);
        let mut pictures = 0;
        for name in self.refs_at(&dst) {
            let Some(target) = self.picture_path(&name) else { continue };
            if target.is_file() {
                continue; // still there, or shared with a note that was not deleted
            }
            let (pos, from) = match index
                .iter()
                .position(|t| t.kind == "picture" && Self::safe_trash_entry(&t.entry) && rel_name(&t.rel) == name)
            {
                Some(i) => (Some(i), self.trash_dir().join(&index[i].entry)),
                None => match legacy_picture(&self.trash_dir(), &name) {
                    Some(p) => (None, p),
                    None => continue,
                },
            };
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).map_err(|e| format!("{}: {}", parent.display(), e))?;
            }
            if std::fs::rename(&from, &target).is_ok() {
                pictures += 1;
                if let Some(i) = pos {
                    index.remove(i);
                }
            }
        }
        // the files are back; a failed index write only loses the help for the
        // next restore (the trash folder is still scanned, the entry is gone)
        let _ = self.write_trash(&index);
        Ok(RestoreReport { rel, pictures })
    }

    /// `dst` itself, or the first free `name 2`, `name 3` … next to it when its
    /// name is taken (a folder is not numbered unless a *file* has its name).
    pub(super) fn free_path(&self, dst: PathBuf, is_dir: bool) -> Result<PathBuf, String> {
        let parent = dst.parent().map(Path::to_path_buf).unwrap_or_else(|| self.root.clone());
        let name = dst.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if !Self::taken(&parent, &name) {
            return Ok(dst);
        }
        let (stem, ext) = if is_dir {
            (name.as_str(), "")
        } else if let Some(k) = EditKind::of(&name) {
            let split = name.len().saturating_sub(k.suffix().len());
            (&name[..split], &name[split..])
        } else {
            match name.rfind('.') {
                Some(i) if i > 0 => (&name[..i], &name[i..]),
                _ => (name.as_str(), ""),
            }
        };
        for n in 2..10000 {
            let cand = format!("{} {}{}", stem, n, ext);
            if !Self::taken(&parent, &cand) {
                return Ok(parent.join(cand));
            }
        }
        Err("没有可用的名称".into())
    }

    /// Move the contents of `src` into the folder `dst` that is there already,
    /// folder by folder; a name taken in `dst` gets a number (no file is replaced).
    /// Entries from `src/.meta.json` are merged into `dst/.meta.json` under their
    /// final restored filenames instead of creating `.meta 2.json`.
    pub(super) fn merge_dir(&self, src: &Path, dst: &Path) -> Result<(), String> {
        let _guard = meta_io_lock();
        self.merge_dir_inner(src, dst)
    }

    pub(super) fn merge_dir_inner(&self, src: &Path, dst: &Path) -> Result<(), String> {
        let src_meta = src.join(DIR_META_FILE);
        let dst_meta = dst.join(DIR_META_FILE);
        let has_src_meta = src_meta.is_file();
        if has_src_meta && dst_meta.exists() {
            // Validate destination `.meta.json` before moving any files so corrupt JSON
            // aborts cleanly without losing source metadata.
            read_meta_object_strict(&dst_meta)?;
        }
        let rd = std::fs::read_dir(src).map_err(|e| format!("{}: {}", src.display(), e))?;
        let mut renamed: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        for e in rd {
            let e = e.map_err(|err| format!("{}: {}", src.display(), err))?;
            let from = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            if name == DIR_META_FILE {
                continue;
            }
            let to = dst.join(&name);
            let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
            if is_dir && to.is_dir() {
                self.merge_dir_inner(&from, &to)?;
                let _ = std::fs::remove_dir(&from); // empty now
                renamed.insert(name.clone(), name);
            } else {
                let target = self.free_path(to, is_dir)?;
                let final_name = target
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| name.clone());
                std::fs::rename(&from, &target).map_err(|e| format!("{}: {}", from.display(), e))?;
                renamed.insert(name, final_name);
            }
        }
        if has_src_meta {
            if !dst_meta.exists() {
                // Fast path: destination had no `.meta.json`, rename directly if no file names changed.
                let any_renamed = renamed.iter().any(|(a, b)| a != b);
                if !any_renamed {
                    std::fs::rename(&src_meta, &dst_meta)
                        .map_err(|e| format!("{}: {}", src_meta.display(), e))?;
                    return Ok(());
                }
            }
            let src_root = read_meta_object_strict(&src_meta)?;
            // Merge directory-level `.` (or legacy `*`) properties for keys missing in destination.
            if let Some(src_dot) = src_root
                .get(".")
                .or_else(|| src_root.get("*"))
                .and_then(|v| v.as_object())
            {
                let mut dst_root = read_meta_object_strict(&dst_meta)?;
                let mut dst_dot = dst_root
                    .get(".")
                    .or_else(|| dst_root.get("*"))
                    .and_then(|v| v.as_object())
                    .cloned()
                    .unwrap_or_default();
                let mut changed = false;
                for (k, v) in src_dot {
                    if !dst_dot.contains_key(k) {
                        dst_dot.insert(k.clone(), v.clone());
                        changed = true;
                    }
                }
                if changed {
                    dst_root.remove("*");
                    dst_root.insert(".".into(), serde_json::Value::Object(dst_dot));
                    write_or_remove_meta_json(&dst_meta, dst_root)?;
                }
            }
            if let Some(src_list) = src_root.get("list").and_then(|v| v.as_array()) {
                for item in src_list {
                    let old_name = match item {
                        serde_json::Value::Object(o) => o.get("name").and_then(|v| v.as_str()),
                        serde_json::Value::String(s) => Some(s.as_str()),
                        _ => None,
                    };
                    let Some(old_name) = old_name else { continue };
                    let final_name = renamed.get(old_name).map(String::as_str).unwrap_or(old_name);
                    insert_list_meta_entry_at_unlocked(&dst_meta, final_name, item.clone(), None)?;
                }
            }
            std::fs::remove_file(&src_meta)
                .map_err(|e| format!("{}: {}", src_meta.display(), e))?;
        }
        Ok(())
    }

    /// The pictures the notes at `path` (a file or a folder) refer to.
    pub(super) fn refs_at(&self, path: &Path) -> Vec<String> {
        fn walk(p: &Path, out: &mut Vec<String>) {
            let Ok(meta) = std::fs::metadata(p) else { return };
            if meta.is_dir() {
                if let Ok(rd) = std::fs::read_dir(p) {
                    for e in rd.flatten() {
                        walk(&e.path(), out);
                    }
                }
            } else if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                if EditKind::of(name).is_none() {
                    return;
                }
                if let Ok(bytes) = std::fs::read(p) {
                    for n in crate::attach::refs(&to_editor(&decode_auto(&bytes))) {
                        if !out.contains(&n) {
                            out.push(n);
                        }
                    }
                }
            }
        }
        let mut out = Vec::new();
        walk(path, &mut out);
        out
    }
}
