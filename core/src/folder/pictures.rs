//! Pictures and saving edited documents.

use super::*;

impl FolderLibrary {
    // ------------------------------------------------------------ pictures

    /// Where a picture is kept: `.smart-library/attachments/<2 hex>/<2 hex>/<name>`
    /// (the first characters of the fingerprint name spread the files over folders).
    pub(super) fn picture_path(&self, name: &str) -> Option<PathBuf> {
        crate::attach::sharded(&self.attach_dir(), name)
    }

    /// A picture pasted into a note: a file of its own under a name made of the fingerprint of
    /// its content and some more digits. Returns its name.
    pub fn store_picture(&self, note_rel: &str, bytes: &[u8], mime: &str) -> Result<String, String> {
        self.editable(note_rel)?;
        // every paste is a file of its own, so a picture goes with the note (or the reference) that has it
        let name = crate::attach::unique_name(bytes, mime)?;
        let path = self.picture_path(&name).ok_or("图片名不对")?;
        let dir = path.parent().unwrap_or(&self.root);
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {}", dir.display(), e))?;
        // the same content may be kept already (same fingerprint, another end): the new file is a hard
        // link to it, so a picture used by many notes takes the space once and still goes with each note
        let (fp, ext) = (&name[..32], name.rsplit('.').next().unwrap_or("png"));
        let same = std::fs::read_dir(dir).ok().and_then(|rd| {
            rd.flatten().map(|e| e.path()).find(|p| {
                p.is_file() && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(fp) && n.ends_with(&format!(".{}", ext)))
            })
        });
        match same {
            Some(src) => {
                if std::fs::hard_link(&src, &path).is_err() {
                    std::fs::copy(&src, &path).map_err(|e| format!("{}: {}", path.display(), e))?;
                }
            }
            None => std::fs::write(&path, bytes).map_err(|e| format!("{}: {}", path.display(), e))?,
        }
        Ok(name)
    }

    /// The file of a picture. Earlier versions kept them flat in the attachments
    /// folder, or beside the note in `<file>.assets`; those are found too.
    pub fn find_picture(&self, name: &str) -> Option<PathBuf> {
        let p = self.picture_path(name)?;
        if p.is_file() {
            return Some(p);
        }
        let flat = self.attach_dir().join(name);
        if flat.is_file() {
            return Some(flat);
        }
        if let Some(f) = self.find_in_assets(&self.root, name) {
            return Some(f);
        }
        // a picture the trash still has (an undo in the editor brings back a link whose file was taken away)
        let tail = format!("-{}", name);
        let trash = self.root.join(SIDECAR_DIR).join("trash");
        std::fs::read_dir(trash)
            .ok()?
            .flatten()
            .find(|e| e.file_name().to_string_lossy().ends_with(&tail) && e.path().is_file())
            .map(|e| e.path())
    }

    pub(super) fn find_in_assets(&self, dir: &Path, name: &str) -> Option<PathBuf> {
        for e in std::fs::read_dir(dir).ok()?.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if n.starts_with('.') || !e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let p = e.path();
            if is_assets_dir(&n) {
                if p.join(name).is_file() {
                    return Some(p.join(name));
                }
            } else if let Some(f) = self.find_in_assets(&p, name) {
                return Some(f);
            }
        }
        None
    }

    /// The text of an editable file as it is written to disk. A Markdown note gets
    /// relative links to its pictures (`![](../.smart-library/attachments/5c/99/<名>.png)`,
    /// so other programs show them), the data of a map or board keeps `attach:<名>`.
    /// Restore referenced pictures from the trash or earlier storage layouts.
    pub(super) fn prepare_save(&self, rel: &str, content: &str, names: &[String]) -> Result<String, String> {
        let (_, kind) = self.editable(rel)?;
        for n in names {
            let Some(dst) = self.picture_path(n) else { continue };
            if !dst.exists() {
                if let Some(src) = self.find_picture(n) {
                    let dir = dst.parent().unwrap_or(&self.root);
                    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {}", dir.display(), e))?;
                    std::fs::copy(&src, &dst).map_err(|e| format!("{}: {}", dst.display(), e))?;
                }
            }
        }
        Ok(if kind == EditKind::Markdown { attach_to_links(content, rel) } else { content.to_string() })
    }

    /// Commit the note before removing pictures referenced by the old text.
    pub fn save_edit(&self, rel: &str, content: &str, expected: Option<&str>) -> Result<String, String> {
        let empty = std::collections::HashSet::new();
        self.save_edit_preserving(rel, content, expected, &empty, true)
    }

    /// Commit the note and move newly unreferenced pictures to trash, except
    /// any picture listed in `protected_pics` (for example, pictures still
    /// referenced by recoverable document snapshots). When `allow_forget` is
    /// false (e.g. `snapshots.db` is degraded), no pictures are moved to trash.
    pub fn save_edit_preserving(
        &self,
        rel: &str,
        content: &str,
        expected: Option<&str>,
        protected_pics: &std::collections::HashSet<String>,
        allow_forget: bool,
    ) -> Result<String, String> {
        let (previous, stamp) = self.read_edit(rel)?;
        if expected.is_some_and(|value| value != stamp) {
            return Err(external_edit_error());
        }
        let names = crate::attach::refs(content);
        let prepared = self.prepare_save(rel, content, &names)?;
        let saved = self.write_edit(rel, &prepared, Some(&stamp))?;
        if allow_forget {
            let unused = crate::attach::refs(&to_editor(&previous))
                .into_iter()
                .filter(|name| !names.contains(name) && !protected_pics.contains(name))
                .collect();
            self.forget_pictures(&unused);
        }
        Ok(saved)
    }

    /// A Markdown note is somewhere else now: its links to pictures are relative to it, so they are written again.
    pub(super) fn relink(&self, rel: &str) {
        let Ok(path) = self.abs(rel) else { return };
        if EditKind::of(rel.rsplit('/').next().unwrap_or(rel)) != Some(EditKind::Markdown) {
            return;
        }
        let Ok(bytes) = std::fs::read(&path) else { return };
        let text = decode_auto(&bytes);
        if !text.contains(".smart-library/attachments/") && !text.contains(".assets/") {
            return;
        }
        // Rewrite the links *and* move old `.assets/` or flat pictures into the
        // sharded attachment store, so the file on disk stays valid in git and
        // other editors (not only through `find_picture`'s fallback).
        let editor = to_editor(&text);
        let names = crate::attach::refs(&editor);
        let new = match self.prepare_save(rel, &editor, &names) {
            Ok(next) => next,
            Err(_) => attach_to_links(&editor, rel),
        };
        if new != text {
            let _ = std::fs::write(&path, new.as_bytes());
        }
    }

    /// The pictures the editable files below `rel` ("" for all) refer to.
    /// Any unreadable file or folder is an error: treating it as "no pictures"
    /// would let the cleanup delete pictures that are still referenced.
    pub(super) fn referenced_pictures(&self, rel: &str) -> Result<std::collections::HashSet<String>, String> {
        fn walk(
            lib: &FolderLibrary,
            rel: &str,
            depth: usize,
            out: &mut std::collections::HashSet<String>,
        ) -> Result<(), String> {
            if depth > MAX_DIR_DEPTH {
                return Err(format!("目录层级超过 {} 层：{}", MAX_DIR_DEPTH, rel));
            }
            let path = lib.abs(rel)?;
            if !rel.is_empty() && path.is_file() {
                if EditKind::of(rel.rsplit('/').next().unwrap_or(rel)).is_some() {
                    let bytes = std::fs::read(&path)
                        .map_err(|e| format!("{}: {}", path.display(), e))?;
                    out.extend(crate::attach::refs(&to_editor(&decode_auto(&bytes))));
                }
                return Ok(());
            }
            for e in lib.children(rel)? {
                if e.is_dir {
                    walk(lib, &e.rel, depth + 1, out)?;
                } else if EditKind::of(&e.name).is_some() {
                    let path = lib.abs(&e.rel)?;
                    let bytes = std::fs::read(&path)
                        .map_err(|err| format!("{}: {}", path.display(), err))?;
                    out.extend(crate::attach::refs(&to_editor(&decode_auto(&bytes))));
                }
            }
            Ok(())
        }
        let mut out = std::collections::HashSet::new();
        walk(self, rel, 0, &mut out)?;
        Ok(out)
    }

    /// After a note or folder has been taken out: the pictures it used that no other note uses go to the trash too.
    pub(super) fn forget_pictures(&self, names: &std::collections::HashSet<String>) {
        if names.is_empty() {
            return;
        }
        // A failed scan must not delete anything: keep every picture.
        let Ok(still) = self.referenced_pictures("") else { return };
        for n in names.iter().filter(|n| !still.contains(*n)) {
            if let Some(p) = self.picture_path(n).filter(|p| p.is_file()) {
                let _ = self.trash_picture(&p, n);
            }
        }
    }

    /// Delete pictures that no note refers to (recently saved pictures are spared).
    pub fn clean_pictures(&self) -> Result<(usize, u64), String> {
        let empty = std::collections::HashSet::new();
        self.clean_pictures_excluding(&empty)
    }

    /// The pictures referenced by editable documents currently sitting in this
    /// folder library's trash (`.smart-library/trash`), so cleaning unused
    /// pictures never breaks images that a trashed note still needs on restore.
    pub(super) fn trashed_referenced_pictures(&self) -> Result<std::collections::HashSet<String>, String> {
        fn walk_trash(
            dir: &Path,
            depth: usize,
            out: &mut std::collections::HashSet<String>,
        ) -> Result<(), String> {
            if depth > MAX_DIR_DEPTH {
                return Err(format!("回收站目录层级超过 {} 层：{}", MAX_DIR_DEPTH, dir.display()));
            }
            let rd = match std::fs::read_dir(dir) {
                Ok(rd) => rd,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(format!("{}: {}", dir.display(), e)),
            };
            for e in rd {
                let e = e.map_err(|err| format!("{}: {}", dir.display(), err))?;
                let p = e.path();
                let ft = e.file_type().map_err(|err| format!("{}: {}", p.display(), err))?;
                if ft.is_symlink() {
                    continue;
                }
                if ft.is_dir() {
                    walk_trash(&p, depth + 1, out)?;
                } else if ft.is_file() {
                    let name = e.file_name().to_string_lossy().into_owned();
                    if EditKind::of(&name).is_some() {
                        let bytes = std::fs::read(&p)
                            .map_err(|err| format!("{}: {}", p.display(), err))?;
                        out.extend(crate::attach::refs(&to_editor(&decode_auto(&bytes))));
                    }
                }
            }
            Ok(())
        }
        let mut out = std::collections::HashSet::new();
        walk_trash(&self.trash_dir(), 0, &mut out)?;
        Ok(out)
    }

    /// Same as [`FolderLibrary::clean_pictures`], but spares any picture in
    /// `protected_pics` (such as pictures still referenced by document snapshots)
    /// as well as pictures referenced by notes currently in the folder trash.
    pub fn clean_pictures_excluding(
        &self,
        protected_pics: &std::collections::HashSet<String>,
    ) -> Result<(usize, u64), String> {
        self.need_writable()?;
        let mut removed = (0, 0);
        let mut still = self.referenced_pictures("")?;
        still.extend(self.trashed_referenced_pictures()?);
        still.extend(protected_pics.iter().cloned());
        let recent = std::time::Duration::from_secs(60);
        fn walk(dir: &Path, still: &std::collections::HashSet<String>, recent: std::time::Duration, removed: &mut (usize, u64)) -> Result<(), String> {
            let rd = match std::fs::read_dir(dir) {
                Ok(rd) => rd,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(format!("{}: {}", dir.display(), e)),
            };
            for e in rd.flatten() {
                let p = e.path();
                let n = e.file_name().to_string_lossy().into_owned();
                if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    walk(&p, still, recent, removed)?;
                    let _ = std::fs::remove_dir(&p); // only when it is empty now
                } else if crate::attach::is_name(&n) && !still.contains(&n) {
                    let fresh = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|a| a < recent);
                    if !fresh {
                        let bytes = e.metadata().map(|m| m.len()).unwrap_or(0);
                        std::fs::remove_file(&p).map_err(|e| format!("{}: {}", p.display(), e))?;
                        removed.0 += 1;
                        removed.1 += bytes;
                    }
                }
            }
            Ok(())
        }
        walk(&self.attach_dir(), &still, recent, &mut removed)?;
        Ok(removed)
    }
}
