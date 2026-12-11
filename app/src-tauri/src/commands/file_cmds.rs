//! Folder-library file operations, attachments, deleted-note recovery and moves.

use super::*;

pub(crate) fn clean_data(state: &AppState, trash: bool, only_lib: Option<&str>) -> String {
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
pub(crate) fn rw_folder(state: &AppState, lib: &str) -> Result<Option<Arc<FolderLibrary>>, String> {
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

pub(crate) fn folder_protected_pictures(state: &AppState, lib: &str) -> (HashSet<String>, bool) {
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
    pub(crate) topic: String,
    pub(crate) link: String,
    pub(crate) tag: String,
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
pub(crate) fn collect_deleted_meta(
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
    pub(crate) path: String,
    pub(crate) label: String,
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
