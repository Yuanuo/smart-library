//! Document snapshots: manual and temporary AI snapshots for any writable
//! document (`notes` or `rw_folder`, across `md`, `mindmap`, `whiteboard`).
//! Stored in `<data>/snapshots.db`.

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Mutex;

pub const SCHEMA_VERSION: u32 = 1;

pub struct SnapshotStore {
    conn: Mutex<Connection>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotMeta {
    pub id: i64,
    pub lib: String,
    pub doc_id: String,
    /// `"manual"` or `"ai"`
    pub kind: String,
    pub label: String,
    pub content_type: String,
    pub size_bytes: usize,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotRecord {
    pub id: i64,
    pub lib: String,
    pub doc_id: String,
    pub kind: String,
    pub label: String,
    pub content_type: String,
    pub content: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct SnapshotPolicy {
    pub ai_max_per_doc: usize,
    pub ai_ttl_days: u64,
}

impl Default for SnapshotPolicy {
    fn default() -> Self {
        Self {
            ai_max_per_doc: 10,
            ai_ttl_days: 7,
        }
    }
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn err(e: rusqlite::Error) -> String {
    format!("快照数据库出错：{}", e)
}

impl SnapshotStore {
    pub fn open(path: &Path) -> Result<Self, String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("无法创建快照目录：{}", e))?;
        }
        let conn = Connection::open(path).map_err(err)?;
        Self::init(conn)
    }

    pub fn memory() -> Result<Self, String> {
        let conn = Connection::open_in_memory().map_err(err)?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self, String> {
        conn.execute_batch(
            "PRAGMA busy_timeout = 5000;
             PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS snapshots (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 lib TEXT NOT NULL,
                 doc_id TEXT NOT NULL,
                 kind TEXT NOT NULL,
                 label TEXT NOT NULL DEFAULT '',
                 content_type TEXT NOT NULL DEFAULT 'md',
                 content TEXT NOT NULL,
                 created_at INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_snapshots_doc ON snapshots(lib, doc_id, created_at DESC, id DESC);
             CREATE INDEX IF NOT EXISTS idx_snapshots_ai_time ON snapshots(kind, created_at);
             CREATE TABLE IF NOT EXISTS snapshot_policy (
                 id INTEGER PRIMARY KEY CHECK (id = 1),
                 ai_max_per_doc INTEGER NOT NULL DEFAULT 10,
                 ai_ttl_days INTEGER NOT NULL DEFAULT 7
             );
             INSERT OR IGNORE INTO snapshot_policy (id, ai_max_per_doc, ai_ttl_days) VALUES (1, 10, 7);",
        )
        .map_err(err)?;
        Ok(Self { conn: Mutex::new(conn) })
    }

    pub fn user_version(&self) -> Result<u32, String> {
        let c = self.conn.lock().unwrap();
        c.query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0)).map_err(err)
    }

    pub fn set_user_version(&self, v: u32) -> Result<(), String> {
        let c = self.conn.lock().unwrap();
        c.execute_batch(&format!("PRAGMA user_version = {v};")).map_err(err)
    }

    /// Re-associate non-deleted document snapshots from `old_id` to `new_id`.
    pub fn rekey_node_id(&self, lib: &str, old_id: &str, new_id: &str) -> Result<usize, String> {
        if old_id.is_empty() || new_id.is_empty() || old_id == new_id {
            return Ok(0);
        }
        let c = self.conn.lock().unwrap();
        c.execute(
            "UPDATE snapshots SET doc_id = ?3 WHERE lib = ?1 AND doc_id = ?2 AND kind != 'deleted'",
            params![lib, old_id, new_id],
        )
        .map_err(err)
    }

    /// Migrate legacy path-keyed `doc_id`s (non-deleted snapshots) to `node_id`.
    pub fn migrate_to_node_ids(
        &self,
        only_lib: Option<&str>,
        resolver: impl Fn(&str, Option<&str>, &str) -> Option<String>,
    ) -> Result<usize, String> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction().map_err(err)?;
        let rows: Vec<(String, String)> = {
            let mut st = if only_lib.is_some() {
                tx.prepare("SELECT DISTINCT lib, doc_id FROM snapshots WHERE kind != 'deleted' AND lib = ?1")
                    .map_err(err)?
            } else {
                tx.prepare("SELECT DISTINCT lib, doc_id FROM snapshots WHERE kind != 'deleted'")
                    .map_err(err)?
            };
            let mapper = |r: &rusqlite::Row<'_>| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?));
            if let Some(lib) = only_lib {
                st.query_map(params![lib], mapper).map_err(err)?.collect::<Result<Vec<_>, _>>().map_err(err)?
            } else {
                st.query_map([], mapper).map_err(err)?.collect::<Result<Vec<_>, _>>().map_err(err)?
            }
        };
        let mut updated = 0usize;
        for (lib, doc_id) in rows {
            if doc_id.is_empty() || crate::node_id::is_hashed_node_id(&doc_id) {
                continue;
            }
            let Some(nid) = resolver(&lib, None, &doc_id).filter(|s| !s.is_empty()) else {
                continue;
            };
            if nid == doc_id {
                continue;
            }
            updated += tx
                .execute(
                    "UPDATE snapshots SET doc_id = ?3 WHERE lib = ?1 AND doc_id = ?2 AND kind != 'deleted'",
                    params![lib, doc_id, nid],
                )
                .map_err(err)?;
        }
        if only_lib.is_none() {
            tx.execute_batch(&format!("PRAGMA user_version = {};", SCHEMA_VERSION))
                .map_err(err)?;
        }
        tx.commit().map_err(err)?;
        Ok(updated)
    }

    /// Return distinct library IDs that still have potentially unmigrated non-deleted
    /// snapshots (e.g. folder paths skipped while the library was offline).
    pub fn unmigrated_libs(&self) -> Vec<String> {
        self.unmigrated_libs_with_kind(|_| None)
    }

    pub fn unmigrated_libs_with_kind(&self, kind_of: impl Fn(&str) -> Option<String>) -> Vec<String> {
        let c = self.conn.lock().unwrap();
        let Ok(mut st) =
            c.prepare("SELECT DISTINCT lib, doc_id FROM snapshots WHERE kind != 'deleted'")
        else {
            return Vec::new();
        };
        let Ok(rows) = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        else {
            return Vec::new();
        };
        let mut libs = std::collections::BTreeSet::new();
        for (lib, doc_id) in rows.flatten() {
            if doc_id.is_empty() || crate::node_id::is_hashed_node_id(&doc_id) {
                continue;
            }
            let kind = kind_of(&lib);
            if kind.as_deref() == Some("notes") && doc_id.chars().all(|ch| ch.is_ascii_digit()) {
                continue;
            }
            if kind.as_deref() == Some("cbeta")
                && (doc_id.starts_with("nav_")
                    || crate::node_id::cbeta_volume_path(&doc_id).is_some()
                    || !doc_id.contains('/'))
            {
                continue;
            }
            libs.insert(lib);
        }
        libs.into_iter().collect()
    }

    fn read_policy_locked(c: &Connection) -> Result<SnapshotPolicy, String> {
        let row = c
            .query_row(
                "SELECT ai_max_per_doc, ai_ttl_days FROM snapshot_policy WHERE id = 1",
                [],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )
            .optional()
            .map_err(err)?;
        Ok(match row {
            Some((m, d)) => SnapshotPolicy {
                ai_max_per_doc: (m.max(1) as usize).min(100),
                ai_ttl_days: (d.max(1) as u64).min(365),
            },
            None => SnapshotPolicy::default(),
        })
    }

    /// Collect all attachment file names referenced by any non-deleted snapshot
    /// (manual or AI) of `lib`, so attachment GC does not delete images still
    /// needed to restore an existing snapshot (for both internal notes and
    /// writable folder libraries).
    pub fn referenced_attachments(&self, lib: &str) -> Result<std::collections::HashSet<String>, String> {
        let c = self.conn.lock().unwrap();
        let mut st = c
            .prepare("SELECT content FROM snapshots WHERE lib = ?1 AND kind != 'deleted'")
            .map_err(err)?;
        let rows = st.query_map(params![lib], |r| r.get::<_, String>(0)).map_err(err)?;
        let mut refs = std::collections::HashSet::new();
        for row in rows {
            let content = row.map_err(err)?;
            let normalized = crate::folder::to_editor(&content);
            for name in crate::attach::refs(&normalized) {
                refs.insert(name);
            }
        }
        Ok(refs)
    }

    /// Highest non-diary numeric `doc_id` ever recorded in snapshots for `lib`
    /// (including manual, AI, and deleted snapshots — as well as all descendant
    /// node IDs stored inside deleted subtree JSON). Used to raise `note_id_seq`
    /// when upgrading legacy `notes.db` files so previously deleted IDs are never
    /// reassigned to new notes.
    pub fn max_numeric_doc_id(&self, lib: &str) -> Result<Option<i64>, String> {
        fn record_id(id: i64, max_id: &mut Option<i64>) {
            if id > 0 && !crate::diary::is_reserved_id(id) {
                *max_id = Some(max_id.map_or(id, |m| m.max(id)));
            }
        }
        fn walk_deleted(node: &crate::notes::DeletedNode, max_id: &mut Option<i64>) {
            record_id(node.id, max_id);
            for child in &node.children {
                walk_deleted(child, max_id);
            }
        }
        let c = self.conn.lock().unwrap();
        let mut st = c
            .prepare("SELECT doc_id, kind, content FROM snapshots WHERE lib = ?1")
            .map_err(err)?;
        let rows = st
            .query_map(params![lib], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .map_err(err)?;
        let mut max_id: Option<i64> = None;
        for row in rows {
            let (doc_id, kind, content) = row.map_err(err)?;
            if let Ok(id) = doc_id.parse::<i64>() {
                record_id(id, &mut max_id);
            }
            if kind == "deleted" {
                if let Ok(tree) = crate::notes::DeletedTree::decode(&content) {
                    walk_deleted(&tree.root, &mut max_id);
                }
            }
        }
        Ok(max_id)
    }

    pub fn policy(&self) -> Result<SnapshotPolicy, String> {
        let c = self.conn.lock().unwrap();
        Self::read_policy_locked(&c)
    }

    pub fn set_policy(&self, ai_max_per_doc: usize, ai_ttl_days: u64) -> Result<SnapshotPolicy, String> {
        let max = ai_max_per_doc.clamp(1, 100);
        let days = ai_ttl_days.clamp(1, 365);
        let c = self.conn.lock().unwrap();
        c.execute(
            "INSERT INTO snapshot_policy (id, ai_max_per_doc, ai_ttl_days) VALUES (1, ?1, ?2)
             ON CONFLICT(id) DO UPDATE SET ai_max_per_doc = excluded.ai_max_per_doc, ai_ttl_days = excluded.ai_ttl_days",
            params![max as i64, days as i64],
        )
        .map_err(err)?;
        Ok(SnapshotPolicy {
            ai_max_per_doc: max,
            ai_ttl_days: days,
        })
    }

    pub fn create(
        &self,
        lib: &str,
        doc_id: &str,
        kind: &str,
        label: &str,
        content_type: &str,
        content: &str,
    ) -> Result<SnapshotMeta, String> {
        let kind = if kind == "ai" { "ai" } else { "manual" };
        self.insert(lib, doc_id, kind, label, content_type, content)
    }

    /// A deleted note and its subtree, kept for the library's trash (`kind =
    /// deleted`). It is not shown among a document's snapshots and never expires.
    pub fn create_deleted(&self, lib: &str, doc_id: &str, label: &str, content: &str) -> Result<SnapshotMeta, String> {
        self.insert(lib, doc_id, "deleted", label, "tree", content)
    }

    fn insert(
        &self,
        lib: &str,
        doc_id: &str,
        kind: &str,
        label: &str,
        content_type: &str,
        content: &str,
    ) -> Result<SnapshotMeta, String> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.savepoint().map_err(err)?;

        if kind == "ai" {
            let latest: Option<(i64, String, String, String, String, String, i64)> = tx
                .query_row(
                    "SELECT id, lib, doc_id, kind, label, content_type, content, created_at
                     FROM snapshots WHERE lib = ?1 AND doc_id = ?2 AND kind != 'deleted'
                     ORDER BY created_at DESC, id DESC LIMIT 1",
                    params![lib, doc_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(6)?, r.get(7)?)),
                )
                .optional()
                .map_err(err)?;
            if let Some((id, l, d, k, lbl, prev_content, ts)) = latest {
                if prev_content == content {
                    tx.commit().map_err(err)?;
                    return Ok(SnapshotMeta {
                        id,
                        lib: l,
                        doc_id: d,
                        kind: k,
                        label: lbl,
                        content_type: content_type.to_string(),
                        size_bytes: content.len(),
                        created_at: ts,
                    });
                }
            }
        }

        let ts = now();
        tx.execute(
            "INSERT INTO snapshots (lib, doc_id, kind, label, content_type, content, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![lib, doc_id, kind, label, content_type, content, ts],
        )
        .map_err(err)?;
        let id = tx.last_insert_rowid();

        if kind == "ai" {
            let policy = Self::read_policy_locked(&tx)?;
            tx.execute(
                "DELETE FROM snapshots
                 WHERE lib = ?1 AND doc_id = ?2 AND kind = 'ai'
                   AND id NOT IN (
                       SELECT id FROM snapshots
                       WHERE lib = ?1 AND doc_id = ?2 AND kind = 'ai'
                       ORDER BY created_at DESC, id DESC
                       LIMIT ?3
                   )",
                params![lib, doc_id, policy.ai_max_per_doc as i64],
            )
            .map_err(err)?;
        }

        tx.commit().map_err(err)?;
        Ok(SnapshotMeta {
            id,
            lib: lib.to_string(),
            doc_id: doc_id.to_string(),
            kind: kind.to_string(),
            label: label.to_string(),
            content_type: content_type.to_string(),
            size_bytes: content.len(),
            created_at: ts,
        })
    }

    pub fn list(&self, lib: &str, doc_id: &str) -> Result<Vec<SnapshotMeta>, String> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c
            .prepare(
                "SELECT id, lib, doc_id, kind, label, content_type, LENGTH(CAST(content AS BLOB)), created_at
                 FROM snapshots WHERE lib = ?1 AND doc_id = ?2 AND kind != 'deleted'
                 ORDER BY created_at DESC, id DESC",
            )
            .map_err(err)?;
        let rows = stmt
            .query_map(params![lib, doc_id], |r| {
                Ok(SnapshotMeta {
                    id: r.get(0)?,
                    lib: r.get(1)?,
                    doc_id: r.get(2)?,
                    kind: r.get(3)?,
                    label: r.get(4)?,
                    content_type: r.get(5)?,
                    size_bytes: r.get::<_, i64>(6)?.max(0) as usize,
                    created_at: r.get(7)?,
                })
            })
            .map_err(err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(err)?);
        }
        Ok(out)
    }

    /// The deleted subtrees of a library (its trash), newest first.
    pub fn list_deleted(&self, lib: &str) -> Result<Vec<SnapshotMeta>, String> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c
            .prepare(
                "SELECT id, lib, doc_id, kind, label, content_type, LENGTH(CAST(content AS BLOB)), created_at
                 FROM snapshots WHERE lib = ?1 AND kind = 'deleted'
                 ORDER BY created_at DESC, id DESC",
            )
            .map_err(err)?;
        let rows = stmt
            .query_map(params![lib], |r| {
                Ok(SnapshotMeta {
                    id: r.get(0)?,
                    lib: r.get(1)?,
                    doc_id: r.get(2)?,
                    kind: r.get(3)?,
                    label: r.get(4)?,
                    content_type: r.get(5)?,
                    size_bytes: r.get::<_, i64>(6)?.max(0) as usize,
                    created_at: r.get(7)?,
                })
            })
            .map_err(err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(err)?);
        }
        Ok(out)
    }

    /// Throw away every deleted subtree of a library for good; returns how many.
    pub fn purge_deleted(&self, lib: &str) -> Result<usize, String> {
        let c = self.conn.lock().unwrap();
        let n = c
            .execute("DELETE FROM snapshots WHERE lib = ?1 AND kind = 'deleted'", params![lib])
            .map_err(err)?;
        Ok(n)
    }

    /// Move document snapshots to the new library-relative path.
    pub fn rekey(&self, lib: &str, from: &str, to: &str) -> Result<(), String> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "UPDATE snapshots SET doc_id = ?3 || substr(doc_id, ?4)
             WHERE lib = ?1 AND kind != 'deleted'
               AND (doc_id = ?2 OR substr(doc_id, 1, ?4) = ?2 || '/')",
            params![lib, from, to, from.chars().count() as i64 + 1],
        ).map_err(err)?;
        Ok(())
    }

    /// A library was removed: so are the snapshots that belonged to its documents.
    pub fn remove_lib(&self, lib: &str) -> Result<usize, String> {
        let c = self.conn.lock().unwrap();
        let n = c.execute("DELETE FROM snapshots WHERE lib = ?1", params![lib]).map_err(err)?;
        Ok(n)
    }

    /// Re-associate all snapshots from `old_lib` to `new_lib`.
    /// Whether any snapshot record exists for `lib`.
    pub fn has_lib(&self, lib: &str) -> Result<bool, String> {
        let c = self.conn.lock().unwrap();
        let exists: i64 = c
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM snapshots WHERE lib = ?1)",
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
            "UPDATE snapshots SET lib = ?2 WHERE lib = ?1",
            params![old_lib, new_lib],
        )
        .map_err(err)?;
        Ok(())
    }

    pub fn get(&self, id: i64) -> Result<Option<SnapshotRecord>, String> {
        let c = self.conn.lock().unwrap();
        c.query_row(
            "SELECT id, lib, doc_id, kind, label, content_type, content, created_at FROM snapshots WHERE id = ?1",
            params![id],
            |r| {
                Ok(SnapshotRecord {
                    id: r.get(0)?,
                    lib: r.get(1)?,
                    doc_id: r.get(2)?,
                    kind: r.get(3)?,
                    label: r.get(4)?,
                    content_type: r.get(5)?,
                    content: r.get(6)?,
                    created_at: r.get(7)?,
                })
            },
        )
        .optional()
        .map_err(err)
    }

    pub fn delete(&self, id: i64) -> Result<bool, String> {
        let c = self.conn.lock().unwrap();
        let n = c.execute("DELETE FROM snapshots WHERE id = ?1", params![id]).map_err(err)?;
        Ok(n > 0)
    }

    pub fn cleanup_expired_ai(&self) -> Result<usize, String> {
        let c = self.conn.lock().unwrap();
        let policy = Self::read_policy_locked(&c)?;
        let cutoff = now() - (policy.ai_ttl_days as i64) * 86400;
        let n = c
            .execute("DELETE FROM snapshots WHERE kind = 'ai' AND created_at < ?1", params![cutoff])
            .map_err(err)?;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_lists_gets_and_deletes_snapshots() {
        let store = SnapshotStore::memory().unwrap();
        let m1 = store.create("notes", "1", "manual", "初稿", "md", "# A").unwrap();
        let m2 = store.create("notes", "1", "ai", "AI 改前", "md", "# B").unwrap();
        let list = store.list("notes", "1").unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, m2.id);
        assert_eq!(list[1].id, m1.id);
        assert_eq!(store.get(m1.id).unwrap().unwrap().content, "# A");
        assert!(store.delete(m1.id).unwrap());
        assert_eq!(store.list("notes", "1").unwrap().len(), 1);
    }

    #[test]
    fn follows_folder_moves_and_note_renames() {
        let store = SnapshotStore::memory().unwrap();
        let before = "专题_甲/文档.md";
        let manual = store.create("folder", before, "manual", "初稿", "md", "# 原文").unwrap();
        let ai = store.create("folder", before, "ai", "AI 改前", "md", "# 修改前").unwrap();
        let sibling = store.create("folder", "专题_甲集/文档.md", "manual", "", "md", "").unwrap();
        let elsewhere = store.create("elsewhere", before, "manual", "", "md", "").unwrap();
        let after = "资料/专题_甲/新文档.md";

        store.rekey("folder", "专题_甲", "资料/专题_甲").unwrap();
        store.rekey("folder", "资料/专题_甲/文档.md", after).unwrap();

        assert!(store.list("folder", before).unwrap().is_empty());
        assert_eq!(store.list("folder", after).unwrap().len(), 2);
        assert_eq!(store.get(manual.id).unwrap().unwrap().doc_id, after);
        assert_eq!(store.get(ai.id).unwrap().unwrap().doc_id, after);
        assert_eq!(store.get(sibling.id).unwrap().unwrap().doc_id, "专题_甲集/文档.md");
        assert_eq!(store.get(elsewhere.id).unwrap().unwrap().doc_id, before);
    }

    #[test]
    fn prunes_excess_ai_snapshots_without_touching_manual() {
        let store = SnapshotStore::memory().unwrap();
        store.set_policy(3, 7).unwrap();
        store.create("notes", "9", "manual", "手动保留", "mindmap", "{}").unwrap();
        for i in 1..=5 {
            store
                .create("notes", "9", "ai", &format!("AI-{}", i), "mindmap", &format!("{{\"v\":{}}}", i))
                .unwrap();
        }
        let list = store.list("notes", "9").unwrap();
        let ai_count = list.iter().filter(|s| s.kind == "ai").count();
        let manual_count = list.iter().filter(|s| s.kind == "manual").count();
        assert_eq!(ai_count, 3);
        assert_eq!(manual_count, 1);
    }

    #[test]
    fn cleans_up_expired_ai_snapshots_only() {
        let store = SnapshotStore::memory().unwrap();
        store.set_policy(10, 3).unwrap();
        let m_manual = store.create("f", "a.md", "manual", "手动", "md", "keep").unwrap();
        let m_ai = store.create("f", "a.md", "ai", "AI", "md", "old").unwrap();
        {
            let c = store.conn.lock().unwrap();
            let old_ts = now() - 5 * 86400;
            c.execute("UPDATE snapshots SET created_at = ?1 WHERE id IN (?2, ?3)", params![old_ts, m_manual.id, m_ai.id])
                .unwrap();
        }
        let removed = store.cleanup_expired_ai().unwrap();
        assert_eq!(removed, 1);
        let list = store.list("f", "a.md").unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, m_manual.id);
    }

    #[test]
    fn deleted_snapshots_are_the_trash_not_document_snapshots() {
        let store = SnapshotStore::memory().unwrap();
        let doc = store.create("notes", "1", "manual", "手动", "md", "a").unwrap();
        let gone = store.create_deleted("notes", "1", "笔记 1", "{\"root\":{}}").unwrap();
        assert_eq!(gone.kind, "deleted");
        // the document dialog does not show it, the trash does
        assert_eq!(store.list("notes", "1").unwrap().len(), 1);
        assert_eq!(store.list_deleted("notes").unwrap().len(), 1);
        assert_eq!(store.list_deleted("other").unwrap().len(), 0);
        // it never expires
        {
            let c = store.conn.lock().unwrap();
            c.execute("UPDATE snapshots SET created_at = ?1 WHERE id = ?2", params![now() - 400 * 86400, gone.id]).unwrap();
        }
        assert_eq!(store.cleanup_expired_ai().unwrap(), 0);
        assert_eq!(store.list_deleted("notes").unwrap().len(), 1);
        // thrown away for good, or with the whole library
        store.create_deleted("notes", "2", "笔记 2", "{\"root\":{}}").unwrap();
        assert_eq!(store.purge_deleted("notes").unwrap(), 2);
        assert_eq!(store.list_deleted("notes").unwrap().len(), 0);
        assert_eq!(store.list("notes", "1").unwrap().len(), 1);
        store.create_deleted("notes", "2", "笔记 2", "{\"root\":{}}").unwrap();
        assert_eq!(store.remove_lib("notes").unwrap(), 2);
        assert!(store.get(doc.id).unwrap().is_none());
    }

    #[test]
    fn referenced_attachments_collects_manual_and_ai_snapshot_images() {
        let store = SnapshotStore::memory().unwrap();
        let pic1 = "11111111111111111111111111111111.png";
        let pic2 = "22222222222222222222222222222222.jpg";
        let pic_other = "33333333333333333333333333333333.png";
        store.create("lib1", "1", "manual", "手动", "md", &format!("![](attach:{})", pic1)).unwrap();
        store.create("lib1", "2", "ai", "AI", "md", &format!("![](attach:{})", pic2)).unwrap();
        store.create("lib2", "1", "manual", "其他库", "md", &format!("![](attach:{})", pic_other)).unwrap();
        let refs = store.referenced_attachments("lib1").unwrap();
        assert!(refs.contains(pic1));
        assert!(refs.contains(pic2));
        assert!(!refs.contains(pic_other));
    }

    #[test]
    fn max_numeric_doc_id_scans_deleted_subtree_descendants() {
        let store = SnapshotStore::memory().unwrap();
        let tree = crate::notes::DeletedTree {
            format: crate::notes::DELETED_FORMAT.to_string(),
            path: vec![],
            parent: None,
            ancestors: vec![],
            meta: vec![],
            root: crate::notes::DeletedNode {
                id: 2,
                title: "父".into(),
                content: String::new(),
                content_type: "md".into(),
                position: 0,
                children: vec![crate::notes::DeletedNode {
                    id: 9,
                    title: "子".into(),
                    content: String::new(),
                    content_type: "md".into(),
                    position: 0,
                    children: vec![],
                }],
            },
        };
        store.create_deleted("lib1", "2", "父", &tree.encode().unwrap()).unwrap();
        assert_eq!(store.max_numeric_doc_id("lib1").unwrap(), Some(9));
    }
}
