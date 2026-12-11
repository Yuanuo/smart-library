//! Folder package import into notes libraries.

use super::*;

pub(super) fn is_forbidden_dir_segment(seg: &str) -> bool {
    let trimmed = seg.trim_end_matches(['.', ' ']).to_ascii_lowercase();
    if trimmed == ".git" {
        return true;
    }
    if let Some(rest) = trimmed.strip_prefix("git~") {
        if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
            return true;
        }
    }
    false
}

/// Import a `.smartdir` package into an internal notes library (SQLite).
/// Extracts to a temporary folder, reads via `FolderLibrary` (preserving `.meta.json` order
/// and properties, mind maps, whiteboards, attachments, and converting other documents to Markdown).
pub fn import_dir_into_notes(
    store: &NotesStore,
    pkg: &mut Package,
    parent: Option<i64>,
    wrap: bool,
    attach: &mut AttachFn<'_>,
    props: &mut dyn FnMut(i64, &Dims),
) -> Result<usize, String> {
    import_dir_into_notes_with_meta(store, pkg, parent, wrap, attach, props, &mut |_, _| {})
}

pub fn import_dir_into_notes_with_meta(
    store: &NotesStore,
    pkg: &mut Package,
    parent: Option<i64>,
    wrap: bool,
    attach: &mut AttachFn<'_>,
    props: &mut dyn FnMut(i64, &Dims),
    aliases: &mut dyn FnMut(i64, &[String]),
) -> Result<usize, String> {
    import_dir_into_notes_with_meta_policy(
        store,
        pkg,
        parent,
        wrap,
        ConflictPolicy::KeepBoth,
        attach,
        props,
        aliases,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn import_dir_into_notes_with_meta_policy(
    store: &NotesStore,
    pkg: &mut Package,
    parent: Option<i64>,
    wrap: bool,
    policy: ConflictPolicy,
    attach: &mut AttachFn<'_>,
    props: &mut dyn FnMut(i64, &Dims),
    aliases: &mut dyn FnMut(i64, &[String]),
) -> Result<usize, String> {
    if !pkg.is_dir_package() {
        return Err("这不是文件夹数据包（.smartdir）".into());
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = std::env::temp_dir().join(format!("smart-library-dir-import-{}-{}", std::process::id(), stamp));
    std::fs::create_dir_all(&tmp).map_err(|e| format!("无法创建临时目录：{}", e))?;
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(tmp.clone());

    extract_dir_package(pkg, &tmp)?;
    let filter = pkg.dir_filter();
    let folder = crate::folder::FolderLibrary::open(&tmp, filter)?;

    // Copy all attachments into the target internal library's attachment store
    fn walk_attachments(dir: &Path, attach: &mut AttachFn<'_>, depth: usize) -> Result<(), String> {
        if depth > crate::folder::MAX_DIR_DEPTH {
            return Err(format!(
                "附件目录层级超过 {} 层：{}",
                crate::folder::MAX_DIR_DEPTH,
                dir.display()
            ));
        }
        let Ok(rd) = std::fs::read_dir(dir) else { return Ok(()) };
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                walk_attachments(&e.path(), attach, depth + 1)?;
            } else if ft.is_file() {
                let name = e.file_name().to_string_lossy().into_owned();
                if crate::attach::is_name(&name) {
                    let bytes = std::fs::read(e.path()).map_err(|err| err.to_string())?;
                    attach(&name, bytes)?;
                }
            }
        }
        Ok(())
    }
    walk_attachments(&tmp.join(crate::folder::SIDECAR_DIR).join("attachments"), attach, 0)?;

    #[allow(clippy::too_many_arguments)]
    fn import_folder_children(
        folder: &crate::folder::FolderLibrary,
        rel: &str,
        store: &NotesStore,
        parent: Option<i64>,
        policy: ConflictPolicy,
        n: &mut usize,
        props: &mut dyn FnMut(i64, &Dims),
        aliases: &mut dyn FnMut(i64, &[String]),
        depth: usize,
    ) -> Result<(), String> {
        if depth > crate::folder::MAX_DIR_DEPTH {
            return Err(format!(
                "目录层级超过 {} 层，无法导入：{}",
                crate::folder::MAX_DIR_DEPTH,
                rel
            ));
        }
        for e in folder.children(rel)? {
            let resolved = if e.is_dir {
                let dir_title = if e.title.trim().is_empty() { e.name.as_str() } else { e.title.as_str() };
                resolve_note_conflict(store, parent, dir_title, "", "md", policy)?
            } else {
                let fallback_title = match crate::folder::EditKind::of(&e.name) {
                    Some(crate::folder::EditKind::MindMap) => e.name.strip_suffix(".map.json").unwrap_or(&e.name),
                    Some(crate::folder::EditKind::Whiteboard) => e.name.strip_suffix(".wbd.json").unwrap_or(&e.name),
                    _ => e.name.rsplit_once('.').map(|(s, _)| s).filter(|s| !s.is_empty()).unwrap_or(&e.name),
                };
                let title = if e.title.trim().is_empty() { fallback_title } else { e.title.as_str() };
                let (body, ctype) = match crate::folder::EditKind::of(&e.name) {
                    Some(crate::folder::EditKind::MindMap) => {
                        let text = std::fs::read_to_string(folder.abs(&e.rel)?).map_err(|err| err.to_string())?;
                        (text, crate::mindmap::TYPE)
                    }
                    Some(crate::folder::EditKind::Whiteboard) => {
                        let text = std::fs::read_to_string(folder.abs(&e.rel)?).map_err(|err| err.to_string())?;
                        (text, crate::whiteboard::TYPE)
                    }
                    Some(crate::folder::EditKind::Markdown) => {
                        let text = folder.read_raw(&e.rel)?;
                        (crate::folder::to_editor(&text), "md")
                    }
                    None => {
                        let md = match folder.article(&e.rel, Some(&crate::render::RenderOptions::default())) {
                            Ok(a) => html_to_md(&a.html.unwrap_or_default()),
                            Err(_) => continue,
                        };
                        (md, "md")
                    }
                };
                resolve_note_conflict(store, parent, title, &body, ctype, policy)?
            };
            let Some(id) = resolved else {
                continue;
            };
            *n += 1;
            if let Some(dims) = folder.dir_meta_dims(&e.rel) {
                let cleaned = crate::props::clean(&dims);
                if !cleaned.is_empty() {
                    props(id, &cleaned);
                }
            }
            let names = folder.dir_meta_own_aliases(&e.rel);
            if !names.is_empty() {
                aliases(id, &names);
            }
            if e.is_dir {
                import_folder_children(folder, &e.rel, store, Some(id), policy, n, props, aliases, depth + 1)?;
            }
        }
        Ok(())
    }

    let mut n = 0;
    store.begin()?;
    let done = (|| {
        let mut parent = parent;
        if wrap {
            match resolve_note_conflict(store, parent, &pkg.title(), "", "md", policy)? {
                Some(root) => {
                    let names = folder.dir_meta_own_aliases("");
                    if !names.is_empty() {
                        aliases(root, &names);
                    }
                    parent = Some(root);
                    n += 1;
                }
                None => return Ok(()),
            }
        }
        import_folder_children(&folder, "", store, parent, policy, &mut n, props, aliases, 0)
    })();
    match done {
        Ok(()) => store.commit()?,
        Err(e) => {
            store.rollback();
            return Err(e);
        }
    }
    Ok(n)
}
