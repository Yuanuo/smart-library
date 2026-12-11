//! Notes, diary, folder node moves and trash commands.

use super::*;

/// A place where a note can be added: a library's top or one of its notes.
#[derive(Serialize)]
pub struct NoteTargetDto {
    pub(crate) lib: String,
    /// `""` for the top of the library
    pub(crate) id: String,
    /// `library / folder / note`, as typed in the add dialog
    pub(crate) path: String,
    /// the note is a mind map
    pub(crate) mind: bool,
    /// the note is a whiteboard
    pub(crate) board: bool,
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
    pub(crate) lib: String,
    pub(crate) id: String,
    /// ids from the top of the library down to the new note
    pub(crate) chain: Vec<String>,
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
    pub(crate) status: StatusDto,
    pub(crate) note: NewNoteDto,
}

/// The note of `date` (`YYYY-MM-DD`) in the diary library, made with its year
/// and month (and the library itself) when it is missing.
pub(crate) fn diary_note(state: &AppState, date: &str) -> Result<(Arc<NotesStore>, NewNoteDto), String> {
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

pub(crate) fn notes_of(state: &AppState, lib: &str) -> Result<Arc<NotesStore>, String> {
    let l = state.library(lib)?;
    if l.kind != "notes" {
        return Err("这个知识库是只读的".into());
    }
    // every call here edits the notes: the title list is out of date
    state.titles.write().unwrap().remove(lib);
    state.notes(&l)
}

pub(crate) fn note_id(s: &str) -> Result<i64, String> {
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
pub(crate) fn files_under(f: &FolderLibrary, rel: &str) -> Vec<String> {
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
