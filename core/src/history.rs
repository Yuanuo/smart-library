//! Reading history (the "Recent" list): every document ever opened, with the
//! last reading position. SQLite, one small table; the file is user data
//! (`<data>/history.db`) but losing it costs nothing but the list.

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{Map, Value};
use std::path::Path;
use std::sync::Mutex;

pub const SCHEMA_VERSION: u32 = 1;

pub struct History {
    conn: Mutex<Connection>,
}

#[derive(Debug, Clone)]
pub struct HistoryEntry {
    pub lib: String,
    pub node_id: String,
    pub path: String,
    pub book_id: Option<String>,
    pub title: String,
    /// line / paragraph at the top of the view when last read
    pub lb: Option<String>,
    pub mode: Option<String>,
    /// last opened, unix seconds
    pub opened: i64,
    pub visits: i64,
    /// extensible per-document view metadata (JSON object)
    pub extra: Option<Value>,
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn err(e: rusqlite::Error) -> String {
    format!("历史记录出错：{}", e)
}

/// Merge two JSON object strings (`keep` takes precedence over `fallback`).
fn merge_extra_json(keep: Option<&str>, fallback: Option<&str>) -> Option<String> {
    match (keep, fallback) {
        (Some(k), Some(f)) => {
            let mut merged = serde_json::from_str::<Value>(f)
                .ok()
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            if let Some(ko) = serde_json::from_str::<Value>(k)
                .ok()
                .and_then(|v| v.as_object().cloned())
            {
                for (key, val) in ko {
                    merged.insert(key, val);
                }
            }
            if merged.is_empty() {
                Some(k.to_string())
            } else {
                serde_json::to_string(&Value::Object(merged)).ok().or_else(|| Some(k.to_string()))
            }
        }
        (Some(k), None) => Some(k.to_string()),
        (None, Some(f)) => Some(f.to_string()),
        (None, None) => None,
    }
}

/// Merge `src_id` into `dst_id` (preserving `dst`'s fields when present,
/// filling missing `lb`/`mode`/`extra`, summing `visits`, taking max `opened`),
/// then delete `src_id`.
fn merge_history_rows(tx: &Connection, dst_id: i64, src_id: i64) -> Result<(), String> {
    let (d_lb, d_mode, d_opened, d_visits, d_extra): (Option<String>, Option<String>, i64, i64, Option<String>) = tx
        .query_row(
            "SELECT lb, mode, opened, visits, extra FROM history WHERE id = ?1",
            params![dst_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .map_err(err)?;
    let (s_lb, s_mode, s_opened, s_visits, s_extra): (Option<String>, Option<String>, i64, i64, Option<String>) = tx
        .query_row(
            "SELECT lb, mode, opened, visits, extra FROM history WHERE id = ?1",
            params![src_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .map_err(err)?;
    let merged_lb = d_lb.filter(|s| !s.is_empty()).or(s_lb);
    let merged_mode = d_mode.filter(|s| !s.is_empty()).or(s_mode);
    let merged_opened = d_opened.max(s_opened);
    let merged_visits = d_visits.saturating_add(s_visits);
    let merged_extra = merge_extra_json(d_extra.as_deref(), s_extra.as_deref());
    tx.execute(
        "UPDATE history SET lb = ?2, mode = ?3, opened = ?4, visits = ?5, extra = ?6 WHERE id = ?1",
        params![dst_id, merged_lb, merged_mode, merged_opened, merged_visits, merged_extra],
    )
    .map_err(err)?;
    tx.execute("DELETE FROM history WHERE id = ?1", params![src_id]).map_err(err)?;
    Ok(())
}

impl History {
    pub fn open(path: &Path) -> Result<History, String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        Self::init(Connection::open(path).map_err(err)?)
    }

    pub fn memory() -> Result<History, String> {
        Self::init(Connection::open_in_memory().map_err(err)?)
    }

    fn init(mut conn: Connection) -> Result<History, String> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS history (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 lib TEXT NOT NULL,
                 node_id TEXT NOT NULL DEFAULT '',
                 path TEXT NOT NULL,
                 book_id TEXT,
                 title TEXT NOT NULL,
                 lb TEXT,
                 mode TEXT,
                 opened INTEGER NOT NULL,
                 visits INTEGER NOT NULL DEFAULT 1,
                 extra TEXT
             );
             CREATE INDEX IF NOT EXISTS history_opened ON history(opened DESC);",
        )
        .map_err(err)?;
        // Upgrade older databases that don't yet have `extra` or `node_id`.
        let _ = conn.execute("ALTER TABLE history ADD COLUMN extra TEXT", []);
        let _ = conn.execute("ALTER TABLE history ADD COLUMN node_id TEXT NOT NULL DEFAULT ''", []);

        // Rebuild legacy tables that still have `PRIMARY KEY (lib, path)` so two
        // distinct `node_id`s that share a recycled path never collide or steal
        // each other's reading progress.
        let table_sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'history'",
                [],
                |r| r.get(0),
            )
            .unwrap_or_default();
        if table_sql.contains("PRIMARY KEY (lib, path)") {
            let tx = conn.transaction().map_err(err)?;
            tx.execute_batch(
                "CREATE TABLE history_v2 (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     lib TEXT NOT NULL,
                     node_id TEXT NOT NULL DEFAULT '',
                     path TEXT NOT NULL,
                     book_id TEXT,
                     title TEXT NOT NULL,
                     lb TEXT,
                     mode TEXT,
                     opened INTEGER NOT NULL,
                     visits INTEGER NOT NULL DEFAULT 1,
                     extra TEXT
                 );
                 INSERT INTO history_v2 (lib, node_id, path, book_id, title, lb, mode, opened, visits, extra)
                 SELECT lib, node_id, path, book_id, title, lb, mode, opened, visits, extra FROM history;
                 DROP TABLE history;
                 ALTER TABLE history_v2 RENAME TO history;
                 CREATE INDEX IF NOT EXISTS history_opened ON history(opened DESC);",
            )
            .map_err(err)?;
            tx.commit().map_err(err)?;
        }

        // Losslessly merge any pre-existing duplicate `(lib, node_id)` rows (keeping the most
        // recently opened row as primary) before creating the unique index.
        {
            let tx = conn.transaction().map_err(err)?;
            let dup_groups: Vec<(String, String)> = {
                let mut st = tx
                    .prepare(
                        "SELECT lib, node_id FROM history WHERE node_id != ''
                         GROUP BY lib, node_id HAVING COUNT(*) > 1",
                    )
                    .map_err(err)?;
                let rows = st
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                    .map_err(err)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(err)?;
                rows
            };
            for (lib, nid) in dup_groups {
                let ids: Vec<i64> = {
                    let mut st = tx
                        .prepare(
                            "SELECT id FROM history WHERE lib = ?1 AND node_id = ?2
                             ORDER BY opened DESC, id DESC",
                        )
                        .map_err(err)?;
                    let rows = st
                        .query_map(params![lib, nid], |r| r.get::<_, i64>(0))
                        .map_err(err)?
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(err)?;
                    rows
                };
                if let Some((&keep_id, rest)) = ids.split_first() {
                    for &drop_id in rest {
                        merge_history_rows(&tx, keep_id, drop_id)?;
                    }
                }
            }
            tx.commit().map_err(err)?;
        }
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS history_node ON history(lib, node_id);
             CREATE UNIQUE INDEX IF NOT EXISTS history_by_node
                 ON history(lib, node_id) WHERE node_id != '';
             CREATE UNIQUE INDEX IF NOT EXISTS history_legacy_path
                 ON history(lib, path) WHERE node_id = '';",
        )
        .map_err(err)?;
        Ok(History { conn: Mutex::new(conn) })
    }

    pub fn user_version(&self) -> Result<u32, String> {
        let c = self.conn.lock().unwrap();
        c.query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0)).map_err(err)
    }

    pub fn set_user_version(&self, v: u32) -> Result<(), String> {
        let c = self.conn.lock().unwrap();
        c.execute_batch(&format!("PRAGMA user_version = {v};")).map_err(err)
    }

    /// Libraries that still have unmigrated (`node_id = ''`) history rows.
    pub fn unmigrated_libs(&self) -> Vec<String> {
        let c = self.conn.lock().unwrap();
        let Ok(mut st) = c.prepare("SELECT DISTINCT lib FROM history WHERE node_id = ''") else {
            return Vec::new();
        };
        let Ok(rows) = st.query_map([], |r| r.get::<_, String>(0)) else {
            return Vec::new();
        };
        rows.flatten().collect()
    }

    /// A document was opened, keyed strictly by `(lib, node_id)` so a new node
    /// at a recycled path never hijacks an older node's reading state.
    pub fn touch_node(
        &self,
        lib: &str,
        node_id: &str,
        path: &str,
        book_id: Option<&str>,
        title: &str,
    ) -> Result<(), String> {
        if node_id.is_empty() {
            return self.touch(lib, path, book_id, title);
        }
        let c = self.conn.lock().unwrap();
        let ts = now();
        let updated = c
            .execute(
                "UPDATE history SET path = ?3, book_id = ?4, title = ?5, opened = ?6, visits = visits + 1
                 WHERE lib = ?1 AND node_id = ?2",
                params![lib, node_id, path, book_id, title, ts],
            )
            .map_err(err)?;
        if updated == 0 {
            c.execute(
                "INSERT INTO history (lib, node_id, path, book_id, title, opened)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![lib, node_id, path, book_id, title, ts],
            )
            .map_err(err)?;
        }
        Ok(())
    }

    pub fn bump_node(&self, lib: &str, node_id: &str) -> Result<usize, String> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "UPDATE history SET opened = ?3 WHERE lib = ?1 AND node_id = ?2",
            params![lib, node_id, now()],
        )
        .map_err(err)
    }

    pub fn set_progress_node(&self, lib: &str, node_id: &str, lb: &str, mode: Option<&str>) -> Result<usize, String> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "UPDATE history SET lb = ?3, mode = COALESCE(?4, mode) WHERE lib = ?1 AND node_id = ?2",
            params![lib, node_id, lb, mode],
        )
        .map_err(err)
    }

    pub fn get_extra_node(&self, lib: &str, node_id: &str) -> Result<Option<Value>, String> {
        let c = self.conn.lock().unwrap();
        let raw: Option<Option<String>> = c
            .query_row("SELECT extra FROM history WHERE lib = ?1 AND node_id = ?2", params![lib, node_id], |r| r.get(0))
            .optional()
            .map_err(err)?;
        Ok(raw.flatten().and_then(|s| serde_json::from_str::<Value>(&s).ok()).filter(|v| v.is_object()))
    }

    pub fn patch_extra_node(
        &self,
        lib: &str,
        node_id: &str,
        path: &str,
        patch: &Value,
        title: Option<&str>,
    ) -> Result<(), String> {
        if node_id.is_empty() {
            return self.patch_extra(lib, path, patch, title);
        }
        let Some(patch_obj) = patch.as_object() else {
            return Err("extra 必须是 JSON 对象".into());
        };
        let c = self.conn.lock().unwrap();
        let cur: Option<Option<String>> = c
            .query_row("SELECT extra FROM history WHERE lib = ?1 AND node_id = ?2", params![lib, node_id], |r| r.get(0))
            .optional()
            .map_err(err)?;
        let mut map: Map<String, Value> = cur
            .as_ref()
            .and_then(|opt| opt.as_deref())
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        for (k, v) in patch_obj {
            if v.is_null() {
                map.remove(k);
            } else {
                map.insert(k.clone(), v.clone());
            }
        }
        let next = if map.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&Value::Object(map)).map_err(|e| e.to_string())?)
        };
        if cur.is_some() {
            c.execute("UPDATE history SET extra = ?3 WHERE lib = ?1 AND node_id = ?2", params![lib, node_id, next])
                .map_err(err)?;
        } else if let Some(t) = title {
            c.execute(
                "INSERT INTO history (lib, node_id, path, title, opened, extra) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![lib, node_id, path, t, now(), next],
            )
            .map_err(err)?;
        }
        Ok(())
    }

    pub fn remove_node(&self, lib: &str, node_id: &str) -> Result<usize, String> {
        let c = self.conn.lock().unwrap();
        c.execute("DELETE FROM history WHERE lib = ?1 AND node_id = ?2", params![lib, node_id])
            .map_err(err)
    }

    /// Re-associate a node ID to a new authoritative ID (merging if target exists).
    pub fn rekey_node_id(&self, lib: &str, old_id: &str, new_id: &str) -> Result<usize, String> {
        if old_id.is_empty() || new_id.is_empty() || old_id == new_id {
            return Ok(0);
        }
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction().map_err(err)?;
        let old_rowid: Option<i64> = tx
            .query_row(
                "SELECT id FROM history WHERE lib = ?1 AND node_id = ?2 LIMIT 1",
                params![lib, old_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(err)?;
        let Some(old_rowid) = old_rowid else {
            return Ok(0);
        };
        let new_rowid: Option<i64> = tx
            .query_row(
                "SELECT id FROM history WHERE lib = ?1 AND node_id = ?2 LIMIT 1",
                params![lib, new_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(err)?;
        if let Some(new_rowid) = new_rowid {
            if new_rowid != old_rowid {
                merge_history_rows(&tx, new_rowid, old_rowid)?;
            }
        } else {
            tx.execute(
                "UPDATE history SET node_id = ?2 WHERE id = ?1",
                params![old_rowid, new_id],
            )
            .map_err(err)?;
        }
        tx.commit().map_err(err)?;
        Ok(1)
    }

    /// Populate `node_id` on legacy rows (`node_id = ''`) using `resolver(lib, book_id, path)`.
    pub fn migrate_to_node_ids(
        &self,
        only_lib: Option<&str>,
        resolver: impl Fn(&str, Option<&str>, &str) -> Option<String>,
    ) -> Result<usize, String> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction().map_err(err)?;
        let rows: Vec<(String, String, Option<String>)> = {
            let mut st = if only_lib.is_some() {
                tx.prepare("SELECT lib, path, book_id FROM history WHERE node_id = '' AND lib = ?1")
                    .map_err(err)?
            } else {
                tx.prepare("SELECT lib, path, book_id FROM history WHERE node_id = ''")
                    .map_err(err)?
            };
            let mapper = |r: &rusqlite::Row<'_>| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?));
            if let Some(lib) = only_lib {
                st.query_map(params![lib], mapper).map_err(err)?.collect::<Result<Vec<_>, _>>().map_err(err)?
            } else {
                st.query_map([], mapper).map_err(err)?.collect::<Result<Vec<_>, _>>().map_err(err)?
            }
        };
        let mut updated = 0usize;
        for (lib, path, book_id) in rows {
            let Some(nid) = resolver(&lib, book_id.as_deref(), &path).filter(|s| !s.is_empty()) else {
                continue;
            };
            let legacy_id: Option<i64> = tx
                .query_row(
                    "SELECT id FROM history WHERE lib = ?1 AND node_id = '' AND path = ?2 LIMIT 1",
                    params![lib, path],
                    |r| r.get(0),
                )
                .optional()
                .map_err(err)?;
            let Some(src_id) = legacy_id else { continue };
            let target_id: Option<i64> = tx
                .query_row(
                    "SELECT id FROM history WHERE lib = ?1 AND node_id = ?2 LIMIT 1",
                    params![lib, nid],
                    |r| r.get(0),
                )
                .optional()
                .map_err(err)?;
            if let Some(dst_id) = target_id {
                merge_history_rows(&tx, dst_id, src_id)?;
            } else {
                tx.execute(
                    "UPDATE history SET node_id = ?2 WHERE id = ?1",
                    params![src_id, nid],
                )
                .map_err(err)?;
            }
            updated += 1;
        }
        if only_lib.is_none() {
            tx.execute_batch(&format!("PRAGMA user_version = {};", SCHEMA_VERSION))
                .map_err(err)?;
        }
        tx.commit().map_err(err)?;
        Ok(updated)
    }

    /// A document was opened (legacy path-only entry, `node_id = ''`).
    pub fn touch(&self, lib: &str, path: &str, book_id: Option<&str>, title: &str) -> Result<(), String> {
        let c = self.conn.lock().unwrap();
        let ts = now();
        let updated = c
            .execute(
                "UPDATE history SET title = ?3, book_id = ?4, opened = ?5, visits = visits + 1
                 WHERE lib = ?1 AND node_id = '' AND path = ?2",
                params![lib, path, title, book_id, ts],
            )
            .map_err(err)?;
        if updated == 0 {
            c.execute(
                "INSERT INTO history (lib, node_id, path, book_id, title, opened) VALUES (?1, '', ?2, ?3, ?4, ?5)",
                params![lib, path, book_id, title, ts],
            )
            .map_err(err)?;
        }
        Ok(())
    }

    /// Legacy fallback that ONLY touches unmigrated rows (`node_id = ''`).
    pub fn bump_legacy(&self, lib: &str, path: &str) -> Result<(), String> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "UPDATE history SET opened = ?3 WHERE lib = ?1 AND node_id = '' AND path = ?2",
            params![lib, path, now()],
        )
        .map_err(err)?;
        Ok(())
    }

    /// Legacy fallback that ONLY touches unmigrated rows (`node_id = ''`).
    pub fn set_progress_legacy(&self, lib: &str, path: &str, lb: &str, mode: Option<&str>) -> Result<(), String> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "UPDATE history SET lb = ?3, mode = COALESCE(?4, mode) WHERE lib = ?1 AND node_id = '' AND path = ?2",
            params![lib, path, lb, mode],
        )
        .map_err(err)?;
        Ok(())
    }

    /// Legacy fallback that ONLY deletes unmigrated rows (`node_id = ''`).
    pub fn remove_legacy(&self, lib: &str, path: &str) -> Result<(), String> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "DELETE FROM history WHERE lib = ?1 AND node_id = '' AND path = ?2",
            params![lib, path],
        )
        .map_err(err)?;
        Ok(())
    }

    /// Update only the last-accessed timestamp (e.g. when a document tab is closed).
    pub fn bump(&self, lib: &str, path: &str) -> Result<(), String> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "UPDATE history SET opened = ?3 WHERE lib = ?1 AND path = ?2",
            params![lib, path, now()],
        )
        .map_err(err)?;
        Ok(())
    }

    /// The reading position of a document (no change if it is not listed).
    pub fn set_progress(&self, lib: &str, path: &str, lb: &str, mode: Option<&str>) -> Result<(), String> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "UPDATE history SET lb = ?3, mode = COALESCE(?4, mode) WHERE lib = ?1 AND path = ?2",
            params![lib, path, lb, mode],
        )
        .map_err(err)?;
        Ok(())
    }

    /// Read the extensible per-document extra JSON object, if any.
    pub fn get_extra(&self, lib: &str, path: &str) -> Result<Option<Value>, String> {
        let c = self.conn.lock().unwrap();
        let raw: Option<Option<String>> = c
            .query_row("SELECT extra FROM history WHERE lib = ?1 AND path = ?2", params![lib, path], |r| r.get(0))
            .optional()
            .map_err(err)?;
        Ok(raw.flatten().and_then(|s| serde_json::from_str::<Value>(&s).ok()).filter(|v| v.is_object()))
    }

    /// Merge keys from `patch` (must be a JSON object) into a document's `extra` JSON.
    /// Keys with `null` values are removed. Creates the history row if missing and `title` is given.
    pub fn patch_extra(&self, lib: &str, path: &str, patch: &Value, title: Option<&str>) -> Result<(), String> {
        let Some(patch_obj) = patch.as_object() else {
            return Err("extra 必须是 JSON 对象".into());
        };
        let c = self.conn.lock().unwrap();
        let cur: Option<Option<String>> = c
            .query_row("SELECT extra FROM history WHERE lib = ?1 AND path = ?2", params![lib, path], |r| r.get(0))
            .optional()
            .map_err(err)?;
        let mut map: Map<String, Value> = cur
            .as_ref()
            .and_then(|opt| opt.as_deref())
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        for (k, v) in patch_obj {
            if v.is_null() {
                map.remove(k);
            } else {
                map.insert(k.clone(), v.clone());
            }
        }
        let next = if map.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&Value::Object(map)).map_err(|e| e.to_string())?)
        };
        if cur.is_some() {
            c.execute("UPDATE history SET extra = ?3 WHERE lib = ?1 AND path = ?2", params![lib, path, next])
                .map_err(err)?;
        } else if let Some(t) = title {
            c.execute(
                "INSERT INTO history (lib, path, title, opened, extra) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![lib, path, t, now(), next],
            )
            .map_err(err)?;
        }
        Ok(())
    }

    /// Newest first; `filter` keeps titles containing it (case-insensitive).
    pub fn list(&self, filter: &str, limit: usize) -> Result<Vec<HistoryEntry>, String> {
        let c = self.conn.lock().unwrap();
        let like = format!("%{}%", filter.trim().replace('%', "\\%").replace('_', "\\_"));
        let mut st = c
            .prepare(
                "SELECT lib, node_id, path, book_id, title, lb, mode, opened, visits, extra FROM history
                 WHERE title LIKE ?1 ESCAPE '\\' ORDER BY opened DESC LIMIT ?2",
            )
            .map_err(err)?;
        let rows = st
            .query_map(params![like, limit as i64], |r| {
                let raw_extra: Option<String> = r.get(9)?;
                Ok(HistoryEntry {
                    lib: r.get(0)?,
                    node_id: r.get(1)?,
                    path: r.get(2)?,
                    book_id: r.get(3)?,
                    title: r.get(4)?,
                    lb: r.get(5)?,
                    mode: r.get(6)?,
                    opened: r.get(7)?,
                    visits: r.get(8)?,
                    extra: raw_extra.and_then(|s| serde_json::from_str::<Value>(&s).ok()).filter(|v| v.is_object()),
                })
            })
            .map_err(err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(err)?;
        Ok(rows)
    }

    /// What was ever opened in a library: `(path, book id)` pairs.
    pub fn opened(&self, lib: &str) -> Result<Vec<(String, Option<String>)>, String> {
        let c = self.conn.lock().unwrap();
        let mut st = c.prepare("SELECT path, book_id FROM history WHERE lib = ?1").map_err(err)?;
        let rows = st.query_map(params![lib], |r| Ok((r.get(0)?, r.get(1)?))).map_err(err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(err)
    }

    pub fn remove(&self, lib: &str, path: &str) -> Result<(), String> {
        let c = self.conn.lock().unwrap();
        c.execute("DELETE FROM history WHERE lib = ?1 AND path = ?2", params![lib, path]).map_err(err)?;
        Ok(())
    }

    /// A document or folder was renamed or moved: its entries follow, and the
    /// document itself gets `title`.
    pub fn rekey(&self, lib: &str, from: &str, to: &str, title: Option<&str>) -> Result<(), String> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "UPDATE OR REPLACE history SET path = ?3 || substr(path, ?4)
             WHERE lib = ?1 AND (path = ?2 OR substr(path, 1, ?4) = ?2 || '/')",
            params![lib, from, to, from.chars().count() as i64 + 1],
        )
        .map_err(err)?;
        if let Some(t) = title {
            c.execute("UPDATE history SET title = ?3 WHERE lib = ?1 AND path = ?2", params![lib, to, t]).map_err(err)?;
        }
        Ok(())
    }

    /// Forget a whole library (when it is unbound).
    pub fn remove_lib(&self, lib: &str) -> Result<(), String> {
        let c = self.conn.lock().unwrap();
        c.execute("DELETE FROM history WHERE lib = ?1", params![lib]).map_err(err)?;
        Ok(())
    }

    /// Re-associate all history entries from `old_lib` to `new_lib`.
    /// Whether any history record exists for `lib`.
    pub fn has_lib(&self, lib: &str) -> Result<bool, String> {
        let c = self.conn.lock().unwrap();
        let exists: i64 = c
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM history WHERE lib = ?1)",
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
            "UPDATE history SET lib = ?2 WHERE lib = ?1",
            params![old_lib, new_lib],
        )
        .map_err(err)?;
        Ok(())
    }

    pub fn clear(&self) -> Result<(), String> {
        let c = self.conn.lock().unwrap();
        c.execute("DELETE FROM history", []).map_err(err)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_opens_and_progress() {
        let h = History::memory().unwrap();
        h.touch("cbeta", "XML/T/T01/T01n0001_001.xml", Some("T0001"), "長阿含經 卷一").unwrap();
        h.touch("zb", "a/ZB/z/1.html", None, "童年的梦").unwrap();
        h.set_progress("cbeta", "XML/T/T01/T01n0001_001.xml", "0003a05", Some("para")).unwrap();
        h.set_progress("nobody", "x", "1", None).unwrap(); // not listed: ignored
        // opening again counts a visit and moves it to the top
        std::thread::sleep(std::time::Duration::from_millis(1100));
        h.touch("cbeta", "XML/T/T01/T01n0001_001.xml", Some("T0001"), "長阿含經 卷一").unwrap();
        let l = h.list("", 10).unwrap();
        assert_eq!(l.len(), 2);
        assert_eq!(l[0].lib, "cbeta");
        assert_eq!(l[0].visits, 2);
        assert_eq!(l[0].lb.as_deref(), Some("0003a05"));
        assert_eq!(h.list("童年", 10).unwrap().len(), 1);
        assert_eq!(h.opened("cbeta").unwrap(), vec![("XML/T/T01/T01n0001_001.xml".to_string(), Some("T0001".to_string()))]);
        h.remove_lib("zb").unwrap();
        assert_eq!(h.list("", 10).unwrap().len(), 1);
        h.clear().unwrap();
        assert!(h.list("", 10).unwrap().is_empty());
    }

    #[test]
    fn stores_and_merges_extra_metadata() {
        let h = History::memory().unwrap();
        h.touch("pub", "a/b.map.json", None, "科判").unwrap();
        assert_eq!(h.get_extra("pub", "a/b.map.json").unwrap(), None);

        h.patch_extra("pub", "a/b.map.json", &serde_json::json!({ "mindmapDirection": 1 }), None).unwrap();
        assert_eq!(
            h.get_extra("pub", "a/b.map.json").unwrap(),
            Some(serde_json::json!({ "mindmapDirection": 1 }))
        );

        h.patch_extra("pub", "a/b.map.json", &serde_json::json!({ "zoom": 1.25 }), None).unwrap();
        assert_eq!(
            h.get_extra("pub", "a/b.map.json").unwrap(),
            Some(serde_json::json!({ "mindmapDirection": 1, "zoom": 1.25 }))
        );

        h.patch_extra("pub", "a/b.map.json", &serde_json::json!({ "zoom": null }), None).unwrap();
        assert_eq!(
            h.get_extra("pub", "a/b.map.json").unwrap(),
            Some(serde_json::json!({ "mindmapDirection": 1 }))
        );

        // rekey preserves extra
        h.rekey("pub", "a/b.map.json", "a/c.map.json", Some("新科判")).unwrap();
        assert_eq!(
            h.get_extra("pub", "a/c.map.json").unwrap(),
            Some(serde_json::json!({ "mindmapDirection": 1 }))
        );
    }

    #[test]
    fn distinct_node_ids_sharing_recycled_path_never_hijack_history() {
        let h = History::memory().unwrap();
        h.touch_node("lib", "n1111111111111111", "a.md", None, "旧文档").unwrap();
        h.set_progress_node("lib", "n1111111111111111", "42", Some("para")).unwrap();

        // A new node takes the recycled path `a.md`.
        h.touch_node("lib", "n2222222222222222", "a.md", None, "新文档").unwrap();
        h.set_progress_node("lib", "n2222222222222222", "5", Some("line")).unwrap();

        let all = h.list("", 10).unwrap();
        assert_eq!(all.len(), 2);
        let old_row = all.iter().find(|e| e.node_id == "n1111111111111111").unwrap();
        let new_row = all.iter().find(|e| e.node_id == "n2222222222222222").unwrap();
        assert_eq!(old_row.lb.as_deref(), Some("42"));
        assert_eq!(old_row.title, "旧文档");
        assert_eq!(new_row.lb.as_deref(), Some("5"));
        assert_eq!(new_row.title, "新文档");

        // Removing the new node by ID must leave the old node intact.
        assert_eq!(h.remove_node("lib", "n2222222222222222").unwrap(), 1);
        let remaining = h.list("", 10).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].node_id, "n1111111111111111");
    }

    #[test]
    fn migrate_to_node_ids_merges_legacy_row_into_existing_node_row() {
        let h = History::memory().unwrap();
        // Legacy unmigrated row (e.g. library was offline during startup migration)
        h.touch("lib", "doc.md", None, "旧标题").unwrap();
        h.set_progress("lib", "doc.md", "128", Some("para")).unwrap();
        h.patch_extra("lib", "doc.md", &serde_json::json!({ "zoom": 1.5, "keep": true }), None).unwrap();

        // After the library comes back online, the user opens the doc before migration runs,
        // creating a new row with `node_id` set (no lb/mode yet, different extra key).
        h.touch_node("lib", "n1111111111111111", "doc.md", None, "新标题").unwrap();
        h.patch_extra_node("lib", "n1111111111111111", "doc.md", &serde_json::json!({ "zoom": 2.0 }), None).unwrap();

        assert_eq!(h.unmigrated_libs(), vec!["lib".to_string()]);
        let updated = h
            .migrate_to_node_ids(Some("lib"), |_, _, p| {
                if p == "doc.md" { Some("n1111111111111111".into()) } else { None }
            })
            .unwrap();
        assert_eq!(updated, 1);
        assert!(h.unmigrated_libs().is_empty());

        let rows = h.list("", 10).unwrap();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.node_id, "n1111111111111111");
        assert_eq!(row.visits, 2, "visits must be summed across merged rows");
        assert_eq!(row.lb.as_deref(), Some("128"), "missing lb must be filled from legacy row");
        assert_eq!(row.mode.as_deref(), Some("para"), "missing mode must be filled from legacy row");
        assert_eq!(
            row.extra,
            Some(serde_json::json!({ "zoom": 2.0, "keep": true })),
            "extra JSON must merge keys with newer row winning conflicts"
        );
    }

    #[test]
    fn rekey_node_id_merges_reading_state_when_target_exists() {
        let h = History::memory().unwrap();
        h.touch_node("lib", "n_old", "a.md", None, "旧").unwrap();
        h.set_progress_node("lib", "n_old", "42", Some("para")).unwrap();
        h.patch_extra_node("lib", "n_old", "a.md", &serde_json::json!({ "keep": true }), None).unwrap();

        h.touch_node("lib", "n_new", "a.md", None, "新").unwrap();
        assert_eq!(h.rekey_node_id("lib", "n_old", "n_new").unwrap(), 1);

        let rows = h.list("", 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].node_id, "n_new");
        assert_eq!(rows[0].lb.as_deref(), Some("42"));
        assert_eq!(rows[0].mode.as_deref(), Some("para"));
        assert_eq!(rows[0].visits, 2);
        assert_eq!(rows[0].extra, Some(serde_json::json!({ "keep": true })));
    }
}
