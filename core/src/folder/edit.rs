//! Editing (read-write mode): create, rename, move, directory listing.

use super::*;

impl FolderLibrary {
    // ------------------------------------------------------------ editing (read-write mode)

    pub(super) fn need_writable(&self) -> Result<(), String> {
        if self.writable { Ok(()) } else { Err("这个文件夹库是只读的".into()) }
    }

    /// An editable file: its path on disk and its kind.
    pub(super) fn editable(&self, rel: &str) -> Result<(PathBuf, EditKind), String> {
        self.need_writable()?;
        if Self::has_hidden_segment(rel) {
            return Err("不能编辑系统隐藏目录中的文件".into());
        }
        let name = rel.rsplit('/').next().unwrap_or(rel);
        let kind = EditKind::of(name).ok_or_else(|| format!("不能编辑这种文件：{}", name))?;
        Ok((self.abs(rel)?, kind))
    }

    /// Changes whenever the file does (modification time and size); to notice edits made outside.
    pub fn stamp(&self, rel: &str) -> Result<String, String> {
        let m = std::fs::metadata(self.abs(rel)?).map_err(|e| format!("{}: {}", rel, e))?;
        let t = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        Ok(format!("{}:{}", t, m.len()))
    }

    /// The decoded text of a file (also in read-only mode, e.g. to render a mind map or whiteboard).
    pub fn read_raw(&self, rel: &str) -> Result<String, String> {
        let path = self.abs(rel)?;
        let bytes = std::fs::read(&path).map_err(|e| format!("{}: {}", rel, e))?;
        Ok(decode_auto(&bytes))
    }

    /// The text of an editable file and its stamp.
    pub fn read_edit(&self, rel: &str) -> Result<(String, String), String> {
        let (path, _) = self.editable(rel)?;
        let stamp = self.stamp(rel)?;
        let bytes = std::fs::read(&path).map_err(|e| format!("{}: {}", rel, e))?;
        Ok((decode_auto(&bytes), stamp))
    }

    /// Replace the text of an editable file (through a temporary file, so a
    /// failure leaves the old one). `expect`: the stamp the caller last saw;
    /// when the file is different now it was changed outside and nothing is
    /// written. Returns the new stamp.
    pub fn write_edit(&self, rel: &str, content: &str, expect: Option<&str>) -> Result<String, String> {
        let (path, _) = self.editable(rel)?;
        if !path.is_file() {
            return Err(format!("文件已不存在：{}", rel));
        }
        if let Some(e) = expect {
            if self.stamp(rel)? != e {
                return Err(external_edit_error());
            }
        }
        let name = rel.rsplit('/').next().unwrap_or(rel);
        let tmp = path.with_file_name(format!(".{}.sl-tmp", name));
        std::fs::write(&tmp, content.as_bytes()).map_err(|e| format!("{}: {}", rel, e))?;
        if let Err(e) = std::fs::rename(&tmp, &path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("{}: {}", rel, e));
        }
        self.stamp(rel)
    }

    /// Whether `dir` has an entry called `name` (ignoring case).
    pub(super) fn taken(dir: &Path, name: &str) -> bool {
        let low = name.to_lowercase();
        std::fs::read_dir(dir)
            .map(|rd| rd.flatten().any(|e| e.file_name().to_string_lossy().to_lowercase() == low))
            .unwrap_or(false)
    }

    /// The first `笔记 1`, `笔记 2` … that no file in the folder uses.
    pub fn free_name(&self, parent: &str, kind: EditKind) -> Result<String, String> {
        let dir = self.abs(parent)?;
        (1..)
            .map(|n| format!("{} {}", kind.base_name(), n))
            .find(|m| !Self::taken(&dir, &format!("{}{}", m, kind.suffix())))
            .ok_or_else(|| "没有可用的名称".to_string())
    }

    /// A new file in the folder `parent`; returns its path below the root.
    /// `main`: the name without the suffix (automatic when `None`).
    pub(super) fn free_disk_stem(dir: &Path, stem: &str, suffix: &str) -> Result<String, String> {
        let first = format!("{}{}", stem, suffix);
        if !Self::taken(dir, &first) {
            return Ok(stem.to_string());
        }
        for n in 2..10000 {
            let cand = format!("{}-{}", stem, n);
            if !Self::taken(dir, &format!("{}{}", cand, suffix)) {
                return Ok(cand);
            }
        }
        Err("没有可用的文件名".into())
    }

    pub fn create(&self, parent: &str, main: Option<&str>, kind: EditKind) -> Result<String, String> {
        self.need_writable()?;
        if Self::has_hidden_segment(parent) {
            return Err("不能在系统隐藏目录中新建文件".into());
        }
        let dir = self.abs(parent)?;
        if !dir.is_dir() {
            return Err(format!("文件夹不存在：{}", parent));
        }
        let raw_title = match main.map(str::trim).filter(|m| !m.is_empty()) {
            Some(m) => m.to_string(),
            None => self.free_name(parent, kind)?,
        };
        let (disk_stem, custom_title) = if check_name(&raw_title).is_ok() {
            let file = format!("{}{}", raw_title, kind.suffix());
            if Self::taken(&dir, &file) {
                return Err(format!("这里已经有叫「{}」的文件", file));
            }
            (raw_title.clone(), None)
        } else {
            let safe = sanitize_disk_name(&raw_title, kind.base_name());
            let stem = Self::free_disk_stem(&dir, &safe, kind.suffix())?;
            (stem, Some(raw_title.clone()))
        };
        let file = format!("{}{}", disk_stem, kind.suffix());
        if custom_title.is_some() {
            read_meta_object_strict(&dir.join(DIR_META_FILE))?;
        }
        let target_path = dir.join(&file);
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target_path)
            .map_err(|e| format!("{}: {}", file, e))?;
        if let Err(e) = std::io::Write::write_all(&mut f, kind.initial(&raw_title).as_bytes()) {
            drop(f);
            let _ = std::fs::remove_file(&target_path);
            return Err(format!("{}: {}", file, e));
        }
        drop(f);
        let rel = if parent.is_empty() { file } else { format!("{}/{}", parent, file) };
        if let Some(t) = custom_title {
            if let Err(e) = self.set_dir_meta_title(&rel, Some(&t)) {
                let _ = std::fs::remove_file(&target_path);
                return Err(e);
            }
        }
        let _ = self.assign_id_for_new_file(parent, &rel);
        Ok(rel)
    }

    /// New folders in the folder `parent`; `path` may name several levels
    /// (`甲/乙/丙` or `甲\乙`), the missing ones are made. Returns the path of the
    /// last one, below the root.
    pub fn create_dir(&self, parent: &str, path: &str) -> Result<String, String> {
        self.need_writable()?;
        if Self::has_hidden_segment(parent) {
            return Err("不能在系统隐藏目录中新建文件夹".into());
        }
        let parts: Vec<String> = path.split(['/', '\\']).map(|p| p.trim().to_string()).collect();
        if parts.is_empty() || parts.iter().any(|p| p.is_empty()) {
            return Err("名称不能为空".into());
        }
        let mut rel = parent.to_string();
        let mut made = false;
        let mut created_dirs: Vec<String> = Vec::new();
        for part in parts {
            let dir = self.abs(&rel)?;
            if !dir.is_dir() {
                return Err(format!("文件夹不存在：{}", rel));
            }
            if check_name(&part).is_ok() {
                let next = if rel.is_empty() { part.clone() } else { format!("{}/{}", rel, part) };
                if Self::taken(&dir, &part) {
                    if !self.abs(&next)?.is_dir() {
                        return Err(format!("这里已经有叫「{}」的文件", part));
                    }
                } else {
                    std::fs::create_dir(dir.join(&part)).map_err(|e| format!("{}: {}", part, e))?;
                    made = true;
                    created_dirs.push(next.clone());
                }
                rel = next;
            } else {
                // Reuse an existing child folder whose display title already matches `part`
                if let Ok(existing) = self.children(&rel) {
                    if let Some(found) = existing.into_iter().find(|e| e.is_dir && e.title == part) {
                        rel = found.rel;
                        continue;
                    }
                }
                let safe = sanitize_disk_name(&part, "文件夹");
                let disk_name = Self::free_disk_stem(&dir, &safe, "")?;
                let next = if rel.is_empty() { disk_name.clone() } else { format!("{}/{}", rel, disk_name) };
                std::fs::create_dir(dir.join(&disk_name)).map_err(|e| format!("{}: {}", disk_name, e))?;
                self.set_dir_meta_title(&next, Some(&part))?;
                made = true;
                created_dirs.push(next.clone());
                rel = next;
            }
        }
        if !made {
            return Err(format!("这里已经有叫「{}」的文件夹", path.trim()));
        }
        if !created_dirs.is_empty() {
            let _ = self.assign_node_ids_in(&created_dirs, false);
        }
        Ok(rel)
    }

    /// Give a folder another name; returns its new path.
    /// Valid cross-platform names rename the directory on disk; names with
    /// restricted characters keep the disk path and persist `title` in `.meta.json`.
    pub(super) fn rename_dir(&self, rel: &str, name: &str) -> Result<String, String> {
        if rel.is_empty() || Self::has_hidden_segment(rel) {
            return Err(format!("不能重命名系统或隐藏目录：{}", rel));
        }
        let name = name.trim();
        if name.is_empty() {
            return Err("名称不能为空".into());
        }
        if name.starts_with('.') {
            return Err("名称不能以「.」开头".into());
        }
        if name.contains('/') {
            return Err("名称不能包含「/」".into());
        }
        let path = self.abs(rel)?;
        let parent = rel.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
        let old_name = rel.rsplit('/').next().unwrap_or(rel);
        if check_name(name).is_err() {
            self.set_dir_meta_title(rel, Some(name))?;
            return Ok(rel.to_string());
        }
        if old_name == name {
            self.set_dir_meta_title(rel, None)?;
            return Ok(rel.to_string());
        }
        let parent_dir = path.parent().unwrap_or(&self.root);
        if old_name.to_lowercase() != name.to_lowercase() && Self::taken(parent_dir, name) {
            return Err(format!("这里已经有叫「{}」的文件或文件夹", name));
        }
        let new_rel = if parent.is_empty() { name.to_string() } else { format!("{}/{}", parent, name) };
        let new_path = self.abs(&new_rel)?;
        std::fs::rename(&path, &new_path).map_err(|e| format!("{}: {}", rel, e))?;
        if let Err(e) = rename_list_meta_entry(&parent_dir.join(DIR_META_FILE), old_name, name, false) {
            let _ = std::fs::rename(&new_path, &path);
            return Err(e);
        }
        let _ = self.set_dir_meta_title(&new_rel, None);
        Ok(new_rel)
    }

    /// Move an editable file or a folder into the folder `parent` ("" for the
    /// top); returns its new path. A folder cannot go into itself.
    pub fn move_to(&self, rel: &str, parent: &str) -> Result<String, String> {
        self.need_writable()?;
        if rel.is_empty() {
            return Err("不能移动整个知识库".into());
        }
        if Self::has_hidden_segment(rel) {
            return Err(format!("不能移动系统或隐藏项：{}", rel));
        }
        let path = self.abs(rel)?;
        let is_dir = path.is_dir();
        if is_dir {
            if parent == rel || parent.starts_with(&format!("{}/", rel)) {
                return Err("不能把文件夹移到它自己里面".into());
            }
        } else {
            self.editable(rel)?;
        }
        if parent.split('/').any(|p| p.starts_with('.')) {
            return Err(format!("不能移到这里：{}", parent));
        }
        let dest = self.abs(parent)?;
        if !dest.is_dir() {
            return Err(format!("文件夹不存在：{}", parent));
        }
        let name = rel.rsplit('/').next().unwrap_or(rel);
        let here = rel.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
        if here == parent {
            return Ok(rel.to_string());
        }
        if Self::taken(&dest, name) {
            return Err(format!("目标文件夹里已经有叫「{}」的文件或文件夹", name));
        }
        let src_dir = path.parent().unwrap_or(&self.root).to_path_buf();
        let src_meta = src_dir.join(DIR_META_FILE);
        let dest_meta = dest.join(DIR_META_FILE);
        let src_entry = peek_list_meta_entry_with_pos(&src_meta, name).map(|(v, _)| v);
        let carry_entry = src_entry.as_ref().and_then(|v| v.as_object()).filter(|o| o.keys().any(|k| k != "name")).cloned();
        if carry_entry.is_some() {
            // Validate destination `.meta.json` before touching disk so corrupt JSON is never overwritten.
            read_meta_object_strict(&dest_meta)?;
        }
        let dest_path = dest.join(name);
        std::fs::rename(&path, &dest_path).map_err(|e| format!("{}: {}", rel, e))?;
        // Carry any `.meta.json` list entry from the old parent dir to the destination dir.
        // Write destination first; if that fails, roll back the rename so source metadata is never lost.
        if let Some(entry) = carry_entry {
            if let Err(e) = upsert_list_meta_entry(&dest_meta, name, entry) {
                let _ = std::fs::rename(&dest_path, &path);
                return Err(e);
            }
            let _ = remove_list_meta_entry(&src_meta, name);
        } else if src_entry.is_some() {
            let _ = remove_list_meta_entry(&src_meta, name);
        }
        // the links of a note to its pictures are relative: they are written again for the new place
        let new_rel = if parent.is_empty() { name.to_string() } else { format!("{}/{}", parent, name) };
        if is_dir {
            let prefix = format!("{}/", new_rel);
            for f in self.files().into_iter().filter(|f| f.rel.starts_with(&prefix)) {
                self.relink(&f.rel);
            }
        } else {
            self.relink(&new_rel);
        }
        Ok(new_rel)
    }

    /// Every folder below the root, as paths, in order (to pick a place to move to).
    pub fn dirs(&self) -> Vec<String> {
        let mut out = Vec::new();
        fn walk(lib: &FolderLibrary, rel: &str, depth: usize, out: &mut Vec<String>) {
            if depth > MAX_DIR_DEPTH {
                return;
            }
            let Ok(list) = lib.children(rel) else { return };
            for e in list.into_iter().filter(|e| e.is_dir) {
                out.push(e.rel.clone());
                if out.len() < 5000 {
                    walk(lib, &e.rel, depth + 1, out);
                }
            }
        }
        walk(self, "", 0, &mut out);
        out
    }
}
