//! AI assistant chat history (`<data>/ai_chat.db`): keeps conversations per
//! document `(lib, path)` or as standalone / search chats, without touching
//! the documents themselves. Can be listed, restored, deleted or cleared.

use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;
use std::sync::Mutex;

pub const SCHEMA_VERSION: u32 = 1;

pub struct AiChatStore {
    conn: Mutex<Connection>,
}

#[derive(Debug, Clone)]
pub struct AiSession {
    pub id: i64,
    /// `doc` | `search` | `chat`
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

#[derive(Debug, Clone)]
pub struct AiSessionSummary {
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

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn err(e: rusqlite::Error) -> String {
    format!("AI 会话记录出错：{}", e)
}

impl AiChatStore {
    pub fn open(path: &Path) -> Result<AiChatStore, String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        Self::init(Connection::open(path).map_err(err)?)
    }

    pub fn memory() -> Result<AiChatStore, String> {
        Self::init(Connection::open_in_memory().map_err(err)?)
    }

    fn init(conn: Connection) -> Result<AiChatStore, String> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS ai_sessions (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 scope_kind TEXT NOT NULL DEFAULT 'doc',
                 lib TEXT NOT NULL DEFAULT '',
                 node_id TEXT NOT NULL DEFAULT '',
                 path TEXT NOT NULL DEFAULT '',
                 book_id TEXT,
                 title TEXT NOT NULL,
                 doc_title TEXT NOT NULL DEFAULT '',
                 messages_json TEXT NOT NULL DEFAULT '[]',
                 refs_json TEXT NOT NULL DEFAULT '[]',
                 updated INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS ai_sessions_doc ON ai_sessions(lib, path, updated DESC);
             CREATE INDEX IF NOT EXISTS ai_sessions_updated ON ai_sessions(updated DESC);",
        )
        .map_err(err)?;
        let _ = conn.execute("ALTER TABLE ai_sessions ADD COLUMN node_id TEXT NOT NULL DEFAULT ''", []);
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS ai_sessions_node ON ai_sessions(lib, node_id, updated DESC);",
        )
        .map_err(err)?;
        Ok(AiChatStore { conn: Mutex::new(conn) })
    }

    pub fn user_version(&self) -> Result<u32, String> {
        let c = self.conn.lock().unwrap();
        c.query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0)).map_err(err)
    }

    pub fn set_user_version(&self, v: u32) -> Result<(), String> {
        let c = self.conn.lock().unwrap();
        c.execute_batch(&format!("PRAGMA user_version = {v};")).map_err(err)
    }

    /// Create (`id <= 0` or `None`) or update an AI chat session; returns its `id`.
    #[allow(clippy::too_many_arguments)]
    pub fn save_session(
        &self,
        id: Option<i64>,
        scope_kind: &str,
        lib: &str,
        path: &str,
        book_id: Option<&str>,
        title: &str,
        doc_title: &str,
        messages_json: &str,
        refs_json: &str,
    ) -> Result<i64, String> {
        self.save_session_with_node(id, scope_kind, lib, "", path, book_id, title, doc_title, messages_json, refs_json)
    }

    /// Create or update an AI chat session with an explicit `node_id`.
    #[allow(clippy::too_many_arguments)]
    pub fn save_session_with_node(
        &self,
        id: Option<i64>,
        scope_kind: &str,
        lib: &str,
        node_id: &str,
        path: &str,
        book_id: Option<&str>,
        title: &str,
        doc_title: &str,
        messages_json: &str,
        refs_json: &str,
    ) -> Result<i64, String> {
        self.save_session_checked(id, scope_kind, lib, node_id, path, book_id, title, doc_title, messages_json, refs_json, None)
    }

    /// Continue the loaded conversation. If another window continued it first,
    /// store this window's version as a separate conversation and return its ID.
    #[allow(clippy::too_many_arguments)]
    pub fn save_session_checked(
        &self, id: Option<i64>, scope_kind: &str, lib: &str, node_id: &str,
        path: &str, book_id: Option<&str>, title: &str, doc_title: &str,
        messages_json: &str, refs_json: &str, previous: Option<(&str, &str)>,
    ) -> Result<i64, String> {
        let c = self.conn.lock().unwrap();
        let ts = now();
        if let Some(existing_id) = id.filter(|&x| x > 0) {
            let n = c
                .execute(
                    "UPDATE ai_sessions
                     SET scope_kind = ?2, lib = ?3, node_id = ?4, path = ?5, book_id = ?6,
                         title = ?7, doc_title = ?8, messages_json = ?9, refs_json = ?10, updated = ?11
                     WHERE id = ?1 AND (?12 IS NULL OR (messages_json = ?12 AND refs_json = ?13))",
                    params![existing_id, scope_kind, lib, node_id, path, book_id, title, doc_title, messages_json, refs_json, ts,
                        previous.map(|p| p.0), previous.map(|p| p.1)],
                )
                .map_err(err)?;
            if n > 0 {
                return Ok(existing_id);
            }
        }
        c.execute(
            "INSERT INTO ai_sessions (scope_kind, lib, node_id, path, book_id, title, doc_title, messages_json, refs_json, updated)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![scope_kind, lib, node_id, path, book_id, title, doc_title, messages_json, refs_json, ts],
        )
        .map_err(err)?;
        Ok(c.last_insert_rowid())
    }

    pub fn get_session(&self, id: i64) -> Result<Option<AiSession>, String> {
        let c = self.conn.lock().unwrap();
        c.query_row(
            "SELECT id, scope_kind, lib, node_id, path, book_id, title, doc_title, messages_json, refs_json, updated
             FROM ai_sessions WHERE id = ?1",
            params![id],
            |r| {
                Ok(AiSession {
                    id: r.get(0)?,
                    scope_kind: r.get(1)?,
                    lib: r.get(2)?,
                    node_id: r.get(3)?,
                    path: r.get(4)?,
                    book_id: r.get(5)?,
                    title: r.get(6)?,
                    doc_title: r.get(7)?,
                    messages_json: r.get(8)?,
                    refs_json: r.get(9)?,
                    updated: r.get(10)?,
                })
            },
        )
        .optional()
        .map_err(err)
    }

    pub fn latest_for_doc(&self, lib: &str, path: &str) -> Result<Option<AiSession>, String> {
        let c = self.conn.lock().unwrap();
        c.query_row(
            "SELECT id, scope_kind, lib, node_id, path, book_id, title, doc_title, messages_json, refs_json, updated
             FROM ai_sessions WHERE lib = ?1 AND path = ?2 ORDER BY updated DESC, id DESC LIMIT 1",
            params![lib, path],
            |r| {
                Ok(AiSession {
                    id: r.get(0)?,
                    scope_kind: r.get(1)?,
                    lib: r.get(2)?,
                    node_id: r.get(3)?,
                    path: r.get(4)?,
                    book_id: r.get(5)?,
                    title: r.get(6)?,
                    doc_title: r.get(7)?,
                    messages_json: r.get(8)?,
                    refs_json: r.get(9)?,
                    updated: r.get(10)?,
                })
            },
        )
        .optional()
        .map_err(err)
    }

    pub fn latest_for_node(&self, lib: &str, node_id: &str) -> Result<Option<AiSession>, String> {
        let c = self.conn.lock().unwrap();
        c.query_row(
            "SELECT id, scope_kind, lib, node_id, path, book_id, title, doc_title, messages_json, refs_json, updated
             FROM ai_sessions WHERE lib = ?1 AND node_id = ?2 ORDER BY updated DESC, id DESC LIMIT 1",
            params![lib, node_id],
            |r| {
                Ok(AiSession {
                    id: r.get(0)?,
                    scope_kind: r.get(1)?,
                    lib: r.get(2)?,
                    node_id: r.get(3)?,
                    path: r.get(4)?,
                    book_id: r.get(5)?,
                    title: r.get(6)?,
                    doc_title: r.get(7)?,
                    messages_json: r.get(8)?,
                    refs_json: r.get(9)?,
                    updated: r.get(10)?,
                })
            },
        )
        .optional()
        .map_err(err)
    }

    /// Fallback lookup strictly for unmigrated legacy rows (`node_id = ''`) at `(lib, path)`.
    /// Never matches sessions already bound to another `node_id`.
    pub fn latest_for_legacy_doc(&self, lib: &str, path: &str) -> Result<Option<AiSession>, String> {
        let c = self.conn.lock().unwrap();
        c.query_row(
            "SELECT id, scope_kind, lib, node_id, path, book_id, title, doc_title, messages_json, refs_json, updated
             FROM ai_sessions WHERE lib = ?1 AND node_id = '' AND path = ?2 ORDER BY updated DESC, id DESC LIMIT 1",
            params![lib, path],
            |r| {
                Ok(AiSession {
                    id: r.get(0)?,
                    scope_kind: r.get(1)?,
                    lib: r.get(2)?,
                    node_id: r.get(3)?,
                    path: r.get(4)?,
                    book_id: r.get(5)?,
                    title: r.get(6)?,
                    doc_title: r.get(7)?,
                    messages_json: r.get(8)?,
                    refs_json: r.get(9)?,
                    updated: r.get(10)?,
                })
            },
        )
        .optional()
        .map_err(err)
    }

    /// List session summaries; when `lib` and `path` are given (non-empty),
    /// only sessions for that document are returned; otherwise all sessions.
    pub fn list_sessions(&self, lib: Option<&str>, path: Option<&str>, limit: usize) -> Result<Vec<AiSessionSummary>, String> {
        let c = self.conn.lock().unwrap();
        let row_map = |r: &rusqlite::Row<'_>| {
            Ok(AiSessionSummary {
                id: r.get(0)?,
                scope_kind: r.get(1)?,
                lib: r.get(2)?,
                node_id: r.get(3)?,
                path: r.get(4)?,
                book_id: r.get(5)?,
                title: r.get(6)?,
                doc_title: r.get(7)?,
                updated: r.get(8)?,
            })
        };
        match (lib.filter(|s| !s.is_empty()), path.filter(|s| !s.is_empty())) {
            (Some(l), Some(p)) => {
                let mut st = c
                    .prepare(
                        "SELECT id, scope_kind, lib, node_id, path, book_id, title, doc_title, updated
                         FROM ai_sessions WHERE lib = ?1 AND path = ?2 ORDER BY updated DESC, id DESC LIMIT ?3",
                    )
                    .map_err(err)?;
                let rows = st.query_map(params![l, p, limit as i64], row_map).map_err(err)?;
                rows.collect::<Result<Vec<_>, _>>().map_err(err)
            }
            _ => {
                let mut st = c
                    .prepare(
                        "SELECT id, scope_kind, lib, node_id, path, book_id, title, doc_title, updated
                         FROM ai_sessions ORDER BY updated DESC, id DESC LIMIT ?1",
                    )
                    .map_err(err)?;
                let rows = st.query_map(params![limit as i64], row_map).map_err(err)?;
                rows.collect::<Result<Vec<_>, _>>().map_err(err)
            }
        }
    }

    pub fn list_for_node(&self, lib: &str, node_id: &str, limit: usize) -> Result<Vec<AiSessionSummary>, String> {
        let c = self.conn.lock().unwrap();
        let mut st = c
            .prepare(
                "SELECT id, scope_kind, lib, node_id, path, book_id, title, doc_title, updated
                 FROM ai_sessions WHERE lib = ?1 AND node_id = ?2 ORDER BY updated DESC, id DESC LIMIT ?3",
            )
            .map_err(err)?;
        let rows = st
            .query_map(params![lib, node_id, limit as i64], |r| {
                Ok(AiSessionSummary {
                    id: r.get(0)?,
                    scope_kind: r.get(1)?,
                    lib: r.get(2)?,
                    node_id: r.get(3)?,
                    path: r.get(4)?,
                    book_id: r.get(5)?,
                    title: r.get(6)?,
                    doc_title: r.get(7)?,
                    updated: r.get(8)?,
                })
            })
            .map_err(err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(err)
    }

    /// Fallback listing strictly for unmigrated legacy rows (`node_id = ''`) at `(lib, path)`.
    pub fn list_for_legacy_doc(
        &self,
        lib: &str,
        path: &str,
        limit: usize,
    ) -> Result<Vec<AiSessionSummary>, String> {
        let c = self.conn.lock().unwrap();
        let mut st = c
            .prepare(
                "SELECT id, scope_kind, lib, node_id, path, book_id, title, doc_title, updated
                 FROM ai_sessions WHERE lib = ?1 AND node_id = '' AND path = ?2 ORDER BY updated DESC, id DESC LIMIT ?3",
            )
            .map_err(err)?;
        let rows = st
            .query_map(params![lib, path, limit as i64], |r| {
                Ok(AiSessionSummary {
                    id: r.get(0)?,
                    scope_kind: r.get(1)?,
                    lib: r.get(2)?,
                    node_id: r.get(3)?,
                    path: r.get(4)?,
                    book_id: r.get(5)?,
                    title: r.get(6)?,
                    doc_title: r.get(7)?,
                    updated: r.get(8)?,
                })
            })
            .map_err(err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(err)
    }

    /// Return distinct library IDs that still have unmigrated (`node_id = ''`)
    /// document sessions or cross-library references inside `refs_json`.
    pub fn unmigrated_libs(&self) -> Vec<String> {
        let c = self.conn.lock().unwrap();
        let mut libs = std::collections::BTreeSet::new();
        if let Ok(mut st) = c.prepare(
            "SELECT DISTINCT lib FROM ai_sessions WHERE node_id = '' AND lib != '' AND path != ''",
        ) {
            if let Ok(rows) = st.query_map([], |r| r.get::<_, String>(0)) {
                for l in rows.flatten() {
                    libs.insert(l);
                }
            }
        }
        if let Ok(mut st) =
            c.prepare("SELECT refs_json FROM ai_sessions WHERE refs_json != '[]' AND refs_json != ''")
        {
            if let Ok(rows) = st.query_map([], |r| r.get::<_, String>(0)) {
                for raw in rows.flatten() {
                    let Ok(arr) = serde_json::from_str::<Vec<serde_json::Value>>(&raw) else {
                        continue;
                    };
                    for item in arr {
                        let Some(obj) = item.as_object() else { continue };
                        let has_nid = obj
                            .get("node_id")
                            .and_then(|v| v.as_str())
                            .is_some_and(|s| !s.is_empty());
                        if has_nid {
                            continue;
                        }
                        if let Some(r_lib) = obj
                            .get("lib")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                        {
                            libs.insert(r_lib.to_string());
                        }
                    }
                }
            }
        }
        libs.into_iter().collect()
    }

    pub fn delete_session(&self, id: i64) -> Result<(), String> {
        let c = self.conn.lock().unwrap();
        c.execute("DELETE FROM ai_sessions WHERE id = ?1", params![id]).map_err(err)?;
        Ok(())
    }

    pub fn rename_session(&self, id: i64, title: &str) -> Result<(), String> {
        let trimmed = title.trim();
        if trimmed.is_empty() {
            return Err("标题不能为空".into());
        }
        let c = self.conn.lock().unwrap();
        c.execute(
            "UPDATE ai_sessions SET title = ?2 WHERE id = ?1",
            params![id, trimmed],
        )
        .map_err(err)?;
        Ok(())
    }

    pub fn rekey(&self, lib: &str, from: &str, to: &str, title: Option<&str>) -> Result<(), String> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "UPDATE ai_sessions SET path = ?3 || substr(path, ?4)
             WHERE lib = ?1 AND (path = ?2 OR substr(path, 1, ?4) = ?2 || '/')",
            params![lib, from, to, from.chars().count() as i64 + 1],
        )
        .map_err(err)?;
        if let Some(t) = title {
            c.execute("UPDATE ai_sessions SET doc_title = ?3 WHERE lib = ?1 AND path = ?2", params![lib, to, t])
                .map_err(err)?;
        }
        Ok(())
    }

    pub fn remove_lib(&self, lib: &str) -> Result<(), String> {
        let c = self.conn.lock().unwrap();
        c.execute("DELETE FROM ai_sessions WHERE lib = ?1", params![lib]).map_err(err)?;
        Ok(())
    }

    /// Re-associate all AI chat sessions from `old_lib` to `new_lib`.
    /// Whether any AI session record exists for `lib`.
    pub fn has_lib(&self, lib: &str) -> Result<bool, String> {
        let c = self.conn.lock().unwrap();
        let exists: i64 = c
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM ai_sessions WHERE lib = ?1)",
                params![lib],
                |r| r.get(0),
            )
            .map_err(err)?;
        Ok(exists != 0)
    }

    pub fn rekey_lib(&self, old_lib: &str, new_lib: &str) -> Result<(), String> {
        if old_lib == new_lib {
            return Ok(());
        }
        let c = self.conn.lock().unwrap();
        c.execute(
            "UPDATE ai_sessions SET lib = ?2 WHERE lib = ?1",
            params![old_lib, new_lib],
        )
        .map_err(err)?;
        Ok(())
    }

    /// Re-associate `old_id` to `new_id` in both `node_id` column and `refs_json`.
    pub fn rekey_node_id(&self, lib: &str, old_id: &str, new_id: &str) -> Result<usize, String> {
        if old_id.is_empty() || new_id.is_empty() || old_id == new_id {
            return Ok(0);
        }
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction().map_err(err)?;
        let mut moved = tx
            .execute(
                "UPDATE ai_sessions SET node_id = ?3 WHERE lib = ?1 AND node_id = ?2",
                params![lib, old_id, new_id],
            )
            .map_err(err)?;
        let rows: Vec<(i64, String)> = {
            let mut st = tx
                .prepare("SELECT id, refs_json FROM ai_sessions WHERE refs_json LIKE ?1")
                .map_err(err)?;
            let like = format!("%{old_id}%");
            let out = st
                .query_map(params![like], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(err)?;
            out
        };
        for (id, raw) in rows {
            if let Ok(mut arr) = serde_json::from_str::<Vec<serde_json::Value>>(&raw) {
                let mut changed = false;
                for item in &mut arr {
                    if let Some(obj) = item.as_object_mut() {
                        if obj.get("lib").and_then(|v| v.as_str()) == Some(lib)
                            && obj.get("node_id").and_then(|v| v.as_str()) == Some(old_id)
                        {
                            obj.insert("node_id".into(), serde_json::Value::String(new_id.to_string()));
                            changed = true;
                        }
                    }
                }
                if changed {
                    if let Ok(next) = serde_json::to_string(&arr) {
                        tx.execute("UPDATE ai_sessions SET refs_json = ?2 WHERE id = ?1", params![id, next])
                            .map_err(err)?;
                        moved += 1;
                    }
                }
            }
        }
        tx.commit().map_err(err)?;
        Ok(moved)
    }

    /// Populate `node_id` on legacy sessions and inside `refs_json`.
    pub fn migrate_to_node_ids(
        &self,
        only_lib: Option<&str>,
        resolver: impl Fn(&str, Option<&str>, &str) -> Option<String>,
    ) -> Result<usize, String> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction().map_err(err)?;
        let mut updated = 0usize;
        let rows: Vec<(i64, String, String, Option<String>, String, String)> = {
            let mut st = if only_lib.is_some() {
                tx.prepare(
                    "SELECT id, lib, node_id, book_id, path, refs_json FROM ai_sessions WHERE lib = ?1 OR refs_json != '[]'",
                )
                .map_err(err)?
            } else {
                tx.prepare("SELECT id, lib, node_id, book_id, path, refs_json FROM ai_sessions")
                    .map_err(err)?
            };
            let mapper = |r: &rusqlite::Row<'_>| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                ))
            };
            if let Some(lib) = only_lib {
                st.query_map(params![lib], mapper).map_err(err)?.collect::<Result<Vec<_>, _>>().map_err(err)?
            } else {
                st.query_map([], mapper).map_err(err)?.collect::<Result<Vec<_>, _>>().map_err(err)?
            }
        };
        for (id, lib, node_id, book_id, path, refs_json) in rows {
            if node_id.is_empty() && !lib.is_empty() && !path.is_empty() && only_lib.is_none_or(|l| l == lib) {
                if let Some(nid) = resolver(&lib, book_id.as_deref(), &path).filter(|s| !s.is_empty()) {
                    tx.execute("UPDATE ai_sessions SET node_id = ?2 WHERE id = ?1", params![id, nid])
                        .map_err(err)?;
                    updated += 1;
                }
            }
            if refs_json != "[]" {
                if let Ok(mut arr) = serde_json::from_str::<Vec<serde_json::Value>>(&refs_json) {
                    let mut changed = false;
                    for item in &mut arr {
                        let Some(obj) = item.as_object_mut() else { continue };
                        let has_nid = obj
                            .get("node_id")
                            .and_then(|v| v.as_str())
                            .is_some_and(|s| !s.is_empty());
                        if has_nid {
                            continue;
                        }
                        let r_lib = obj.get("lib").and_then(|v| v.as_str()).unwrap_or("");
                        let r_path = obj.get("path").and_then(|v| v.as_str()).unwrap_or("");
                        let r_book = obj.get("book_id").or_else(|| obj.get("bookId")).and_then(|v| v.as_str());
                        if !r_lib.is_empty() && only_lib.is_none_or(|l| l == r_lib) {
                            if let Some(nid) = resolver(r_lib, r_book, r_path).filter(|s| !s.is_empty()) {
                                obj.insert("node_id".into(), serde_json::Value::String(nid));
                                changed = true;
                            }
                        }
                    }
                    if changed {
                        if let Ok(next) = serde_json::to_string(&arr) {
                            tx.execute("UPDATE ai_sessions SET refs_json = ?2 WHERE id = ?1", params![id, next])
                                .map_err(err)?;
                            updated += 1;
                        }
                    }
                }
            }
        }
        if only_lib.is_none() {
            tx.execute_batch(&format!("PRAGMA user_version = {};", SCHEMA_VERSION))
                .map_err(err)?;
        }
        tx.commit().map_err(err)?;
        Ok(updated)
    }

    pub fn clear(&self) -> Result<usize, String> {
        let c = self.conn.lock().unwrap();
        c.execute("DELETE FROM ai_sessions", []).map_err(err)
    }

    /// Highest positive non-reserved numeric document ID still referenced by AI
    /// chat sessions for `lib` (checking both `node_id` and `path`), used as a
    /// floor so upgraded internal notes libraries never reuse an ID and inherit
    /// old private conversations.
    pub fn max_numeric_doc_id(&self, lib: &str) -> Result<Option<i64>, String> {
        let c = self.conn.lock().unwrap();
        let mut st = c
            .prepare("SELECT node_id, path FROM ai_sessions WHERE lib = ?1")
            .map_err(err)?;
        let rows = st
            .query_map(params![lib], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(err)?;
        let mut best: Option<i64> = None;
        for row in rows {
            let (node_id, path) = row.map_err(err)?;
            for raw in [node_id, path] {
                if let Ok(id) = raw.trim().parse::<i64>() {
                    if id > 0 && !crate::diary::is_reserved_id(id) {
                        best = Some(best.map_or(id, |b| b.max(id)));
                    }
                }
            }
        }
        Ok(best)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_windows_can_continue_the_same_conversation_without_losing_a_turn() {
        let store = AiChatStore::memory().unwrap();
        let save = |id, messages, previous: Option<(&str, &str)>| {
            store.save_session_checked(id, "chat", "", "", "", None, "讨论", "", messages, "[]", previous).unwrap()
        };
        let initial = r#"["开始"]"#;
        let first = r#"["开始","第一种方案"]"#;
        let second = r#"["开始","第二种方案"]"#;
        let id = save(None, initial, None);
        assert_eq!(save(Some(id), first, Some((initial, "[]"))), id);
        let other = save(Some(id), second, Some((initial, "[]")));
        assert_ne!(other, id);
        assert_eq!(store.get_session(id).unwrap().unwrap().messages_json, first);
        assert_eq!(store.get_session(other).unwrap().unwrap().messages_json, second);
        assert_eq!(save(Some(other), r#"["开始","第二种方案","继续"]"#, Some((second, "[]"))), other);
    }

    #[test]
    fn saves_lists_and_clears_sessions() {
        let store = AiChatStore::memory().unwrap();
        let id1 = store
            .save_session(
                None,
                "doc",
                "cbeta",
                "XML/T/T01/T01n0001_001.xml",
                Some("T0001"),
                "关于阿含经的提问",
                "長阿含經 卷一",
                r#"[{"role":"user","content":"你好"}]"#,
                "[]",
            )
            .unwrap();
        let _id2 = store
            .save_session(
                None,
                "chat",
                "",
                "",
                None,
                "独立对话",
                "",
                r#"[{"role":"user","content":"总结"}]"#,
                r#"[{"lib":"cbeta","path":"XML/T/T01/T01n0001_001.xml","title":"長阿含經"}]"#,
            )
            .unwrap();

        let s1 = store.get_session(id1).unwrap().unwrap();
        assert_eq!(s1.title, "关于阿含经的提问");
        assert_eq!(s1.doc_title, "長阿含經 卷一");

        // update existing session
        let id1_again = store
            .save_session(
                Some(id1),
                "doc",
                "cbeta",
                "XML/T/T01/T01n0001_001.xml",
                Some("T0001"),
                "更新后的标题",
                "長阿含經 卷一",
                r#"[{"role":"user","content":"你好"},{"role":"assistant","content":"您好"}]"#,
                "[]",
            )
            .unwrap();
        assert_eq!(id1, id1_again);
        assert_eq!(store.latest_for_doc("cbeta", "XML/T/T01/T01n0001_001.xml").unwrap().unwrap().title, "更新后的标题");

        // list by doc vs all
        assert_eq!(store.list_sessions(Some("cbeta"), Some("XML/T/T01/T01n0001_001.xml"), 20).unwrap().len(), 1);
        assert_eq!(store.list_sessions(None, None, 20).unwrap().len(), 2);

        // rekey
        store.rekey("cbeta", "XML/T/T01/T01n0001_001.xml", "XML/T/T01/moved.xml", Some("新题")).unwrap();
        assert_eq!(store.latest_for_doc("cbeta", "XML/T/T01/moved.xml").unwrap().unwrap().doc_title, "新题");

        store.delete_session(id1).unwrap();
        assert_eq!(store.list_sessions(None, None, 20).unwrap().len(), 1);
        assert_eq!(store.clear().unwrap(), 1);
        assert!(store.list_sessions(None, None, 20).unwrap().is_empty());
    }

    #[test]
    fn max_numeric_doc_id_tracks_node_id_and_path_ignoring_diary_ids() {
        let store = AiChatStore::memory().unwrap();
        assert_eq!(store.max_numeric_doc_id("notes-1").unwrap(), None);
        store
            .save_session_with_node(None, "doc", "notes-1", "", "42", None, "旧笔记", "旧笔记", "[]", "[]")
            .unwrap();
        store
            .save_session_with_node(None, "doc", "notes-1", "105", "105", None, "新笔记", "新笔记", "[]", "[]")
            .unwrap();
        // Diary reserved ID (e.g. 20261202) and non-numeric paths must be ignored
        store
            .save_session_with_node(None, "doc", "notes-1", "20261202", "20261202", None, "日记", "日记", "[]", "[]")
            .unwrap();
        store
            .save_session_with_node(None, "doc", "notes-1", "abc", "foo/bar.md", None, "非数字", "非数字", "[]", "[]")
            .unwrap();
        assert_eq!(store.max_numeric_doc_id("notes-1").unwrap(), Some(105));
    }
}
