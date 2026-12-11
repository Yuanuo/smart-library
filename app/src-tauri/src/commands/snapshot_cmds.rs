//! Document snapshot commands.

use super::*;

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
