use super::*;

#[derive(Serialize)]
pub struct AiDocDto {
    pub lib: String,
    pub lib_title: String,
    pub book_id: Option<String>,
    pub path: String,
    pub title: String,
    pub content_type: String,
    pub text: String,
}

#[derive(Serialize)]
pub struct AiSessionDto {
    pub id: i64,
    pub scope_kind: String,
    pub lib: String,
    pub node_id: String,
    pub path: String,
    pub book_id: Option<String>,
    pub title: String,
    pub doc_title: String,
    pub messages_json: String,
    pub refs_json: String,
    pub updated: i64,
}

#[derive(Serialize)]
pub struct AiSessionSummaryDto {
    pub id: i64,
    pub scope_kind: String,
    pub lib: String,
    pub node_id: String,
    pub path: String,
    pub book_id: Option<String>,
    pub title: String,
    pub doc_title: String,
    pub updated: i64,
}

#[tauri::command]
pub async fn ai_stream(
    req_id: String,
    config: crate::ai::AiModelConfig,
    system: Option<String>,
    messages: Vec<crate::ai::AiMessage>,
    reasoning_effort: Option<String>,
    tools: Option<Vec<serde_json::Value>>,
    app: AppHandle,
) -> Result<(), String> {
    crate::ai::stream_chat(app, req_id, config, system, messages, reasoning_effort, tools).await
}

#[tauri::command]
pub fn ai_tool_definitions() -> Vec<serde_json::Value> {
    crate::ai_tools::tool_definitions()
}

#[tauri::command]
pub async fn ai_exec_tool(
    name: String,
    arguments: String,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<crate::ai_tools::AiToolResult, String> {
    Ok(crate::ai_tools::exec_tool(&name, &arguments, &app, state).await)
}

/// Whether a tool modifies a library (the UI asks the user before running one).
#[tauri::command]
pub fn ai_tool_is_write(name: String) -> bool {
    crate::ai_tools::is_write_tool(&name)
}

#[tauri::command]
pub fn ai_abort(req_id: String) {
    crate::ai::abort(&req_id);
}

#[tauri::command]
pub async fn ai_test(config: crate::ai::AiModelConfig) -> Result<String, String> {
    crate::ai::test_connection(config).await
}

#[tauri::command]
pub async fn ai_fetch_models(
    format: String,
    base_url: String,
    api_key: String,
) -> Result<Vec<String>, String> {
    crate::ai::fetch_models(format, base_url, api_key).await
}

#[tauri::command]
pub async fn ai_summarize_title(
    config: crate::ai::AiModelConfig,
    user_text: String,
    assistant_text: String,
) -> Result<String, String> {
    crate::ai::summarize_title(config, user_text, assistant_text).await
}

#[tauri::command]
pub async fn ai_summarize_note_title(
    config: crate::ai::AiModelConfig,
    content: String,
) -> Result<String, String> {
    crate::ai::summarize_note_title(config, content).await
}

#[tauri::command]
pub fn ai_mindmap_parse(input: String, fallback_title: Option<String>) -> Result<String, String> {
    smart_library_core::mindmap::from_outline_or_json(&input, fallback_title.as_deref().unwrap_or("脑图"))
}

/// Read the plain text (or Markdown representation) of a document so it can be
/// referenced in an AI conversation without modifying the document.
#[tauri::command]
pub async fn ai_doc_text(
    lib: String,
    book_id: Option<String>,
    path: Option<String>,
    node_id: Option<String>,
    state: State<'_, AppState>,
) -> Result<AiDocDto, String> {
    let l = state.library(&lib)?;
    let (book_id, path) = if let Some(nid) = node_id.as_deref().filter(|s| !s.is_empty()) {
        if let Some(t) = state.resolve_from_node_id(&l.id, nid) {
            (
                t.book_id.or(book_id),
                if !t.path.is_empty() { Some(t.path) } else { path },
            )
        } else {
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
    if l.kind == "zim" {
        let path = path.ok_or("没有指定文章")?;
        let z = state.zim(&l)?;
        let mut z = z.lock().unwrap();
        let i = z.entry_index(&path).ok_or("ZIM 文章不存在")?;
        let title = z.entry_title(i).ok_or("ZIM 文章不存在")?;
        let plain = z.article(i, None)?;
        return Ok(AiDocDto {
            lib: l.id,
            lib_title: l.title,
            book_id: None,
            path,
            title,
            content_type: "html".into(),
            text: plain.text.text,
        });
    }
    if l.kind == "notes" {
        let store = state.notes(&l)?;
        let path = path.ok_or("没有指定笔记")?;
        let id: i64 = path.parse().map_err(|_| format!("不是笔记：{}", path))?;
        let note = store.get(id)?.ok_or("笔记不存在")?;
        let text = if note.content_type == smart_library_core::mindmap::TYPE {
            smart_library_core::mindmap::to_markdown(&note.content)
        } else if note.content_type == smart_library_core::whiteboard::TYPE {
            smart_library_core::whiteboard::to_markdown(&note.content)
        } else {
            note.content.clone()
        };
        let title = state.resolve_display_title(&l, None, &path, &note.title).pretty();
        return Ok(AiDocDto {
            lib: l.id,
            lib_title: l.title,
            book_id: None,
            path,
            title,
            content_type: if note.content_type.is_empty() { "markdown".into() } else { note.content_type },
            text,
        });
    }
    if l.kind == "folder" {
        let f = state.folder(&l)?;
        let path = path.ok_or("没有指定文件")?;
        if folder::FolderLibrary::has_hidden_segment(&path) {
            return Err("不能访问隐藏或系统文件".into());
        }
        let name = path.rsplit('/').next().unwrap_or(&path);
        let title = state.resolve_display_title(&l, None, &path, &f.display_title(&path)).pretty();
        let edit_kind = folder::EditKind::of(name);
        if matches!(edit_kind, Some(folder::EditKind::MindMap) | Some(folder::EditKind::Whiteboard)) {
            let raw = f.read_raw(&path)?;
            let text = if edit_kind == Some(folder::EditKind::MindMap) {
                smart_library_core::mindmap::to_markdown(&raw)
            } else {
                smart_library_core::whiteboard::to_markdown(&raw)
            };
            return Ok(AiDocDto {
                lib: l.id,
                lib_title: l.title,
                book_id: None,
                path,
                title,
                content_type: edit_kind.unwrap().content_type().into(),
                text,
            });
        }
        let plain = f.article(&path, None)?;
        return Ok(AiDocDto {
            lib: l.id,
            lib_title: l.title,
            book_id: None,
            path,
            title,
            content_type: "text".into(),
            text: plain.text.text,
        });
    }
    let bc = state.bookcase_of(&l)?;
    if l.kind == "html" {
        let t = state.html_tree(&l)?;
        let path = path.ok_or("没有指定文章")?;
        let leaf = t.leaf(&path).ok_or_else(|| format!("目录里没有这篇文章：{}", path))?;
        let plain = bc.article(&path, None)?;
        return Ok(AiDocDto {
            lib: l.id,
            lib_title: l.title,
            book_id: None,
            path,
            title: leaf.title.clone(),
            content_type: "html".into(),
            text: plain.text.text,
        });
    }
    let book_id = book_id.ok_or("没有指定经号")?;
    let book = bc.book(&book_id).ok_or_else(|| format!("没有这部经：{}", book_id))?;
    let vols = bc.volumes(&book_id);
    let vol = match &path {
        Some(p) if !p.is_empty() => vols.iter().find(|v| &v.path == p),
        _ => vols.iter().find(|v| v.exists),
    }
    .ok_or_else(|| format!("{} 没有可读的卷", book_id))?;
    let vt = bc.volume_text(&vol.path)?;
    let full_title = if vol.label.is_empty() {
        book.title.clone()
    } else {
        format!("{} {}", book.title, vol.label)
    };
    Ok(AiDocDto {
        lib: l.id,
        lib_title: l.title,
        book_id: Some(book_id),
        path: vol.path.clone(),
        title: full_title,
        content_type: "cbeta".into(),
        text: vt.text,
    })
}

fn to_session_dto(s: smart_library_core::ai_chat::AiSession) -> AiSessionDto {
    AiSessionDto {
        id: s.id,
        scope_kind: s.scope_kind,
        lib: s.lib,
        node_id: s.node_id,
        path: s.path,
        book_id: s.book_id,
        title: s.title,
        doc_title: s.doc_title,
        messages_json: s.messages_json,
        refs_json: s.refs_json,
        updated: s.updated,
    }
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn ai_session_save(
    id: Option<i64>,
    scope_kind: String,
    lib: Option<String>,
    node_id: Option<String>,
    path: Option<String>,
    book_id: Option<String>,
    title: String,
    doc_title: Option<String>,
    messages_json: String,
    refs_json: Option<String>,
    previous_messages_json: Option<String>,
    previous_refs_json: Option<String>,
    state: State<'_, AppState>,
) -> Result<i64, String> {
    let lib_str = lib.as_deref().unwrap_or("");
    let path_str = path.as_deref().unwrap_or("");
    let resolved_nid = node_id
        .filter(|s| !s.is_empty())
        .or_else(|| {
            if !lib_str.is_empty() && !path_str.is_empty() {
                state.resolve_to_node_id(lib_str, book_id.as_deref(), path_str)
            } else {
                None
            }
        })
        .unwrap_or_default();
    if state.ai_chat_degraded {
        return Err("AI 对话数据库未能打开，当前处于临时内存模式，已禁止保存以防重启后丢失。请重启或检查 ai_chat.db 后再试。".into());
    }
    state.ai_chat.save_session_checked(
        id,
        &scope_kind,
        lib_str,
        &resolved_nid,
        path_str,
        book_id.as_deref(),
        &title,
        doc_title.as_deref().unwrap_or(""),
        &messages_json,
        refs_json.as_deref().unwrap_or("[]"),
        previous_messages_json.as_deref().zip(previous_refs_json.as_deref()),
    )
}

#[tauri::command]
pub async fn ai_session_get(id: i64, state: State<'_, AppState>) -> Result<Option<AiSessionDto>, String> {
    Ok(state.ai_chat.get_session(id)?.map(to_session_dto))
}

#[tauri::command]
pub async fn ai_session_latest(
    lib: String,
    path: String,
    node_id: Option<String>,
    state: State<'_, AppState>,
) -> Result<Option<AiSessionDto>, String> {
    let nid = node_id
        .filter(|s| !s.is_empty())
        .or_else(|| state.resolve_to_node_id(&lib, None, &path));
    if let Some(nid) = nid {
        if let Some(s) = state.ai_chat.latest_for_node(&lib, &nid)? {
            return Ok(Some(to_session_dto(s)));
        }
    }
    Ok(state.ai_chat.latest_for_legacy_doc(&lib, &path)?.map(to_session_dto))
}

#[tauri::command]
pub async fn ai_session_list(
    lib: Option<String>,
    path: Option<String>,
    node_id: Option<String>,
    limit: Option<usize>,
    state: State<'_, AppState>,
) -> Result<Vec<AiSessionSummaryDto>, String> {
    let lim = limit.unwrap_or(100).clamp(1, 500);
    let lib_opt = lib.as_deref().filter(|s| !s.is_empty());
    let path_opt = path.as_deref().filter(|s| !s.is_empty());
    let resolved_nid = node_id
        .filter(|s| !s.is_empty())
        .or_else(|| match (lib_opt, path_opt) {
            (Some(l), Some(p)) => state.resolve_to_node_id(l, None, p),
            _ => None,
        });
    let rows = if let (Some(l), Some(nid)) = (lib_opt, resolved_nid.as_deref()) {
        let by_id = state.ai_chat.list_for_node(l, nid, lim)?;
        if !by_id.is_empty() {
            by_id
        } else if let Some(p) = path_opt {
            state.ai_chat.list_for_legacy_doc(l, p, lim)?
        } else {
            Vec::new()
        }
    } else if let (Some(l), Some(p)) = (lib_opt, path_opt) {
        state.ai_chat.list_for_legacy_doc(l, p, lim)?
    } else {
        state.ai_chat.list_sessions(lib_opt, path_opt, lim)?
    };
    Ok(rows
        .into_iter()
        .map(|s| AiSessionSummaryDto {
            id: s.id,
            scope_kind: s.scope_kind,
            lib: s.lib,
            node_id: s.node_id,
            path: s.path,
            book_id: s.book_id,
            title: s.title,
            doc_title: s.doc_title,
            updated: s.updated,
        })
        .collect())
}

#[tauri::command]
pub async fn ai_session_delete(id: i64, state: State<'_, AppState>) -> Result<(), String> {
    if state.ai_chat_degraded {
        return Err("AI 对话数据库处于临时内存模式，无法删除会话。请重启或检查 ai_chat.db 后再试。".into());
    }
    state.ai_chat.delete_session(id)
}

#[tauri::command]
pub async fn ai_session_rename(id: i64, title: String, state: State<'_, AppState>) -> Result<(), String> {
    if state.ai_chat_degraded {
        return Err("AI 对话数据库处于临时内存模式，无法重命名会话。请重启或检查 ai_chat.db 后再试。".into());
    }
    state.ai_chat.rename_session(id, &title)
}

#[tauri::command]
pub async fn ai_session_clear(state: State<'_, AppState>) -> Result<usize, String> {
    if state.ai_chat_degraded {
        return Err("AI 对话数据库处于临时内存模式，无法清空会话。请重启或检查 ai_chat.db 后再试。".into());
    }
    state.ai_chat.clear()
}
