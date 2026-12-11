//! Rename and delete, plus the trash storage primitives.

use super::*;

impl FolderLibrary {
    /// Where the pictures of the notes are kept (read-write libraries).
    pub fn attach_dir(&self) -> PathBuf {
        self.root.join(SIDECAR_DIR).join("attachments")
    }

    /// Give an editable file or a folder another name (a file keeps its
    /// suffix); returns its new path. Valid cross-platform names rename on disk;
    /// names with restricted characters keep the disk path and persist `title` in `.meta.json`.
    pub fn rename(&self, rel: &str, main: &str) -> Result<String, String> {
        self.need_writable()?;
        if !rel.is_empty() && self.abs(rel)?.is_dir() {
            return self.rename_dir(rel, main);
        }
        let (path, kind) = self.editable(rel)?;
        let main = main.trim();
        if main.is_empty() {
            return Err("名称不能为空".into());
        }
        if main.contains('/') {
            return Err("名称不能包含「/」".into());
        }
        if check_name(main).is_err() {
            self.set_dir_meta_title(rel, Some(main))?;
            return Ok(rel.to_string());
        }
        let parent = rel.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
        let file = format!("{}{}", main, kind.suffix());
        let new_rel = if parent.is_empty() { file.clone() } else { format!("{}/{}", parent, file) };
        let old_name = rel.rsplit('/').next().unwrap_or(rel);
        let parent_dir = path.parent().unwrap_or(&self.root);
        if old_name == file {
            self.set_dir_meta_title(rel, None)?;
            return Ok(rel.to_string());
        }
        // a change of case only is the same file
        if old_name.to_lowercase() != file.to_lowercase() && Self::taken(parent_dir, &file) {
            return Err(format!("这里已经有叫「{}」的文件", file));
        }
        let new_path = self.abs(&new_rel)?;
        std::fs::rename(&path, &new_path).map_err(|e| format!("{}: {}", rel, e))?;
        if let Err(e) = rename_list_meta_entry(&parent_dir.join(DIR_META_FILE), old_name, &file, true) {
            let _ = std::fs::rename(&new_path, &path);
            return Err(e);
        }
        Ok(new_rel)
    }

    /// Take an editable file out of the folder: it is moved into
    /// `.smart-library/trash/` (not deleted for good). The pictures only it used go too.
    pub fn delete(&self, rel: &str) -> Result<(), String> {
        let empty = std::collections::HashSet::new();
        self.delete_preserving(rel, &empty, true)
    }

    /// Same as [`FolderLibrary::delete`], but spares pictures in `protected_pics`
    /// (e.g. pictures still referenced by recoverable snapshots) from being moved to trash.
    pub fn delete_preserving(
        &self,
        rel: &str,
        protected_pics: &std::collections::HashSet<String>,
        allow_forget: bool,
    ) -> Result<(), String> {
        let (path, _) = self.editable(rel)?;
        let names = self.referenced_pictures(rel)?;
        let parent_dir = path.parent().unwrap_or(&self.root).to_path_buf();
        let file_name = rel.rsplit('/').next().unwrap_or(rel).to_string();
        let saved_meta = peek_list_meta_entry_with_pos(&parent_dir.join(DIR_META_FILE), &file_name);
        self.to_trash(&path, rel, "file", saved_meta)?;
        let _ = remove_list_meta_entry(&parent_dir.join(DIR_META_FILE), &file_name);
        if allow_forget {
            let unused = names
                .into_iter()
                .filter(|name| !protected_pics.contains(name))
                .collect();
            self.forget_pictures(&unused);
        }
        Ok(())
    }

    /// Take a folder with everything in it out of the library (into the trash).
    pub fn delete_dir(&self, rel: &str) -> Result<(), String> {
        let empty = std::collections::HashSet::new();
        self.delete_dir_preserving(rel, &empty, true)
    }

    /// Same as [`FolderLibrary::delete_dir`], but spares pictures in `protected_pics`.
    pub fn delete_dir_preserving(
        &self,
        rel: &str,
        protected_pics: &std::collections::HashSet<String>,
        allow_forget: bool,
    ) -> Result<(), String> {
        self.need_writable()?;
        if rel.is_empty() || rel.split('/').any(|p| p.starts_with('.')) {
            return Err("不能删除这个文件夹".into());
        }
        let path = self.abs(rel)?;
        if !path.is_dir() {
            return Err(format!("文件夹不存在：{}", rel));
        }
        let names = self.referenced_pictures(rel)?;
        let parent_dir = path.parent().unwrap_or(&self.root).to_path_buf();
        let dir_name = rel.rsplit('/').next().unwrap_or(rel).to_string();
        let saved_meta = peek_list_meta_entry_with_pos(&parent_dir.join(DIR_META_FILE), &dir_name);
        self.to_trash(&path, rel, "dir", saved_meta)?;
        let _ = remove_list_meta_entry(&parent_dir.join(DIR_META_FILE), &dir_name);
        if allow_forget {
            let unused = names
                .into_iter()
                .filter(|name| !protected_pics.contains(name))
                .collect();
            self.forget_pictures(&unused);
        }
        Ok(())
    }

    pub(super) fn trash_dir(&self) -> PathBuf {
        self.root.join(SIDECAR_DIR).join("trash")
    }

    pub(super) fn trash_file(&self) -> PathBuf {
        self.root.join(SIDECAR_DIR).join(TRASH_FILE)
    }

    /// The entries of the trash index (empty when there is none or it cannot be read;
    pub(super) fn safe_trash_entry(entry: &str) -> bool {
        !entry.is_empty()
            && entry != "."
            && entry != ".."
            && !entry.contains('/')
            && !entry.contains('\\')
            && !entry.contains(':')
            && !entry.contains('\0')
    }

    /// the files themselves are still listed from the folder).
    pub(super) fn read_trash(&self) -> Vec<TrashItem> {
        let Ok(text) = std::fs::read_to_string(self.trash_file()) else { return Vec::new() };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else { return Vec::new() };
        v["items"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|i| {
                        let entry = i["entry"].as_str()?.to_string();
                        if !Self::safe_trash_entry(&entry) {
                            return None;
                        }
                        let meta = i.get("meta").filter(|m| !m.is_null()).cloned();
                        let meta_pos = i.get("meta_pos").and_then(|p| p.as_u64()).map(|p| p as usize);
                        Some(TrashItem {
                            entry,
                            rel: i["rel"].as_str().unwrap_or("").to_string(),
                            kind: i["kind"].as_str().unwrap_or("file").to_string(),
                            time: i["time"].as_i64().unwrap_or(0),
                            meta,
                            meta_pos,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(super) fn write_trash(&self, items: &[TrashItem]) -> Result<(), String> {
        let dir = self.root.join(SIDECAR_DIR);
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {}", dir.display(), e))?;
        let out = serde_json::json!({
            "format": "smart-library-trash",
            "version": 1,
            "items": items.iter().map(|t| {
                let mut obj = serde_json::Map::new();
                obj.insert("entry".into(), serde_json::Value::String(t.entry.clone()));
                obj.insert("rel".into(), serde_json::Value::String(t.rel.clone()));
                obj.insert("kind".into(), serde_json::Value::String(t.kind.clone()));
                obj.insert("time".into(), serde_json::Value::Number(t.time.into()));
                if let Some(meta) = &t.meta {
                    obj.insert("meta".into(), meta.clone());
                }
                if let Some(pos) = t.meta_pos {
                    obj.insert("meta_pos".into(), serde_json::Value::Number((pos as u64).into()));
                }
                serde_json::Value::Object(obj)
            }).collect::<Vec<_>>(),
        });
        let text = serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?;
        let path = self.trash_file();
        let tmp = dir.join(format!(".{}.tmp", TRASH_FILE));
        std::fs::write(&tmp, text.as_bytes()).map_err(|e| format!("{}: {}", tmp.display(), e))?;
        std::fs::rename(&tmp, &path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("{}: {}", path.display(), e)
        })
    }

    /// Move something into the trash and remember where it came from.
    pub(super) fn to_trash(
        &self,
        path: &Path,
        rel: &str,
        kind: &str,
        saved_meta: Option<(serde_json::Value, usize)>,
    ) -> Result<(), String> {
        let trash = self.trash_dir();
        std::fs::create_dir_all(&trash).map_err(|e| format!("{}: {}", trash.display(), e))?;
        let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let mut target = trash.join(format!("{}-{}", secs, name));
        let mut n = 1;
        while target.exists() {
            n += 1;
            target = trash.join(format!("{}-{}-{}", secs, n, name));
        }
        std::fs::rename(path, &target).map_err(|e| format!("{}: {}", path.display(), e))?;
        // the index is only a help for restoring: a failure must not undo the move
        let entry = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let (meta, meta_pos) = match saved_meta {
            Some((m, p)) => (Some(m), Some(p)),
            None => (None, None),
        };
        let mut items = self.read_trash();
        items.push(TrashItem {
            entry,
            rel: rel.to_string(),
            kind: kind.to_string(),
            time: secs as i64,
            meta,
            meta_pos,
        });
        if let Err(e) = self.write_trash(&items) {
            let _ = std::fs::rename(&target, path);
            return Err(e);
        }
        Ok(())
    }

    /// A picture (by its canonical name) into the trash, remembering its path.
    pub(super) fn trash_picture(&self, path: &Path, name: &str) -> Result<(), String> {
        let rel = path
            .strip_prefix(&self.root)
            .map(|r| r.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| format!("{}/attachments/{}", SIDECAR_DIR, name));
        self.to_trash(path, &rel, "picture", None)
    }
}
