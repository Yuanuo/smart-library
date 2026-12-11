//! Internal (read-write) libraries (design-spec 6.4): notes kept in SQLite,
//! one database per library (`<data>/repos/<id>/notes.db`). The tree is made
//! by `parent_id` and `position`. Every note is the same kind of node: it
//! has a title, Markdown content (maybe empty) and maybe children
//! (Everything is a Note). SQLite is the truth; the search index is derived
//! and rebuilt on demand.

use crate::article::read_article;
use crate::library::IndexDoc;
use crate::markdown;
use crate::props::Dims;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::ThreadId;

mod deleted;
mod create;
mod update;
mod remove;
mod tree;
mod changes;
#[cfg(test)]
mod tests;

pub use deleted::{DeletedNode, DeletedMeta, DeletedTree};
#[allow(unused_imports)]
use deleted::*;

/// Wraps a SQLite `Connection` with per-thread transaction ownership so
/// concurrent writers on other threads wait until an outer
/// `begin()`..`commit()`/`rollback()` finishes, preventing another thread's
/// saved note from being rolled back by a failed import. Transactions are not
/// nested: `begin()` while this thread already owns one is an error.
struct TxConn {
    conn: Mutex<Connection>,
    owner: Mutex<(Option<ThreadId>, usize)>,
    ready: Condvar,
}

impl TxConn {
    fn new(conn: Connection) -> Self {
        Self {
            conn: Mutex::new(conn),
            owner: Mutex::new((None, 0)),
            ready: Condvar::new(),
        }
    }

    fn lock(&self) -> Result<MutexGuard<'_, Connection>, PoisonError<MutexGuard<'_, Connection>>> {
        let me = std::thread::current().id();
        let mut g = self.owner.lock().unwrap();
        while g.0.is_some() && g.0 != Some(me) {
            g = self.ready.wait(g).unwrap();
        }
        // Take the connection while still holding the owner lock. Releasing the
        // owner lock first would let `begin()` slip in between the check and the
        // write, putting this write inside another thread's transaction (and a
        // rollback of that transaction would silently drop it).
        let conn = self.conn.lock();
        drop(g);
        conn
    }

    fn begin(&self) -> Result<(), String> {
        let me = std::thread::current().id();
        {
            let mut g = self.owner.lock().unwrap();
            while g.0.is_some() && g.0 != Some(me) {
                g = self.ready.wait(g).unwrap();
            }
            if g.0 == Some(me) {
                return Err("不支持嵌套事务".to_string());
            }
            g.0 = Some(me);
            g.1 = 1;
        }
        let res = self.conn.lock().unwrap().execute_batch("BEGIN IMMEDIATE").map_err(err);
        if res.is_err() {
            self.release_owner();
        }
        res
    }

    fn commit(&self) -> Result<(), String> {
        let res = self.conn.lock().unwrap().execute_batch("COMMIT").map_err(err);
        if res.is_err() {
            // SQLite keeps the transaction open after some COMMIT failures
            // (e.g. SQLITE_BUSY). Roll it back so later writes do not join a
            // transaction that will never be committed.
            let _ = self.conn.lock().unwrap().execute_batch("ROLLBACK");
        }
        self.release_owner();
        res
    }

    fn rollback(&self) {
        let me = std::thread::current().id();
        {
            let g = self.owner.lock().unwrap();
            if g.0 != Some(me) {
                return;
            }
        }
        let _ = self.conn.lock().unwrap().execute_batch("ROLLBACK");
        self.release_owner();
    }

    fn release_owner(&self) {
        let me = std::thread::current().id();
        let mut g = self.owner.lock().unwrap();
        if g.0 == Some(me) {
            if g.1 > 1 {
                g.1 -= 1;
            } else {
                g.0 = None;
                g.1 = 0;
                self.ready.notify_all();
            }
        }
    }
}

pub struct NotesStore {
    conn: TxConn,
}

#[derive(Debug, Clone)]
pub struct NoteRef {
    pub id: i64,
    pub title: String,
    pub has_children: bool,
    /// a mind map (see `mindmap.rs`), else a Markdown note
    pub mind: bool,
    /// a whiteboard (see `whiteboard.rs`)
    pub board: bool,
}

#[derive(Debug, Clone)]
pub struct Note {
    pub id: i64,
    pub parent: Option<i64>,
    pub title: String,
    pub content: String,
    pub content_type: String,
    /// place among its siblings
    pub position: i64,
    pub created: i64,
    pub updated: i64,
}

/// The marker of the JSON kept in a `deleted` snapshot.
pub const DELETED_FORMAT: &str = "smart-library-deleted-notes";

/// What restoring a deleted tree gives back: the new root id, the `(old, new)`
/// id of every note it made, and the parent titles it had to create.
type Restored = (i64, Vec<(i64, i64)>, Vec<String>);

/// A note with the titles of the folders above it.
#[derive(Debug, Clone)]
pub struct NoteRow {
    pub id: i64,
    pub title: String,
    pub content: String,
    pub content_type: String,
    pub folders: Vec<String>,
    /// ids of the notes above it, top first
    pub ancestors: Vec<i64>,
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Change the count of each picture by `delta`; one that drops below one starts its 24 hours.
fn bump(c: &Connection, names: &[String], delta: i64) -> Result<(), String> {
    let t = now();
    for n in names {
        c.execute(
            "INSERT INTO attach_refs (name, refs, zero_since) VALUES (?1, MAX(?2, 0), CASE WHEN ?2 < 1 THEN ?3 END)
             ON CONFLICT(name) DO UPDATE SET refs = MAX(refs + ?2, 0),
                 zero_since = CASE WHEN refs + ?2 < 1 THEN COALESCE(zero_since, ?3) END",
            params![n, delta, t],
        )
        .map_err(err)?;
    }
    Ok(())
}

fn err(e: rusqlite::Error) -> String {
    format!("笔记库出错：{}", e)
}

/// Fingerprint of a note's title, content_type, and content used to verify
/// that no node in a subtree was concurrently edited between taking a trash
/// snapshot and executing the recursive delete.
pub fn subtree_node_fingerprint(title: &str, content_type: &str, content: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for part in [title.as_bytes(), b"\0", content_type.as_bytes(), b"\0", content.as_bytes()] {
        for b in part {
            hash ^= *b as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
    }
    format!("{}:{}:{:016x}", title.len(), content.len(), hash)
}

/// Collect `(id, fingerprint)` pairs for every node in a `DeletedNode` subtree.
pub fn subtree_fingerprints(root: &DeletedNode) -> Vec<(i64, String)> {
    fn walk(node: &DeletedNode, out: &mut Vec<(i64, String)>) {
        out.push((
            node.id,
            subtree_node_fingerprint(&node.title, &node.content_type, &node.content),
        ));
        for c in &node.children {
            walk(c, out);
        }
    }
    let mut out = Vec::new();
    walk(root, &mut out);
    out
}

/// Stable optimistic-concurrency stamp for an internal note (`updated:len:fnv1a64`).
/// Combining `updated`, byte length, and a 64-bit content hash detects concurrent
/// modifications (e.g. by AI tools or another window) even within the same second.
pub fn note_stamp(updated: i64, content: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in content.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{}:{}:{:016x}", updated, content.len(), hash)
}

impl NotesStore {
    pub fn open(path: &Path) -> Result<NotesStore, String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let conn = Connection::open(path).map_err(err)?;
        Self::init(conn)
    }

    pub fn memory() -> Result<NotesStore, String> {
        Self::init(Connection::open_in_memory().map_err(err)?)
    }

    fn init(conn: Connection) -> Result<NotesStore, String> {
        conn.execute_batch(
            "PRAGMA busy_timeout = 5000;
             PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             CREATE TABLE IF NOT EXISTS notes (
                 id INTEGER PRIMARY KEY,
                 parent_id INTEGER REFERENCES notes(id) ON DELETE CASCADE,
                 title TEXT NOT NULL,
                 content TEXT NOT NULL DEFAULT '',
                 content_type TEXT NOT NULL DEFAULT 'md',
                 position INTEGER NOT NULL DEFAULT 0,
                 created INTEGER NOT NULL,
                 updated INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS notes_parent ON notes(parent_id, position);
             CREATE TABLE IF NOT EXISTS diary_days (
                 day INTEGER PRIMARY KEY,
                 note_id INTEGER NOT NULL
             );
              CREATE TABLE IF NOT EXISTS note_index_changes (
                  revision INTEGER PRIMARY KEY AUTOINCREMENT,
                  note_id INTEGER NOT NULL
              );
              CREATE TRIGGER IF NOT EXISTS notes_index_insert AFTER INSERT ON notes BEGIN
                  INSERT INTO note_index_changes (note_id) VALUES (NEW.id);
              END;
              CREATE TRIGGER IF NOT EXISTS notes_index_update
              AFTER UPDATE OF parent_id, title, content, content_type ON notes
              WHEN OLD.parent_id IS NOT NEW.parent_id OR OLD.title IS NOT NEW.title
                   OR OLD.content IS NOT NEW.content OR OLD.content_type IS NOT NEW.content_type BEGIN
                  INSERT INTO note_index_changes (note_id) VALUES (NEW.id);
              END;
              CREATE TRIGGER IF NOT EXISTS notes_index_delete AFTER DELETE ON notes BEGIN
                  INSERT INTO note_index_changes (note_id) VALUES (OLD.id);
              END;
             -- pictures a deleted snapshot still needs: the sweep leaves them alone
             CREATE TABLE IF NOT EXISTS trash_refs (
                 snapshot_id INTEGER NOT NULL,
                 name TEXT NOT NULL,
                 PRIMARY KEY (snapshot_id, name)
             );
             -- monotonic ID counter so deleting the newest note never causes a new note
             -- to reuse the deleted ID and inherit its snapshots; exclude diary-reserved
             -- 8-digit IDs (10000000..=99999999) so regular notes never collide with diaries
             CREATE TABLE IF NOT EXISTS note_id_seq (
                 id INTEGER PRIMARY KEY CHECK (id = 1),
                 last_id INTEGER NOT NULL DEFAULT 0
             );
             INSERT OR IGNORE INTO note_id_seq (id, last_id)
             VALUES (1, MAX(
                 COALESCE((SELECT MAX(id) FROM notes WHERE id < 10000000 OR id > 99999999), 0),
                 COALESCE((SELECT MAX(note_id) FROM note_index_changes WHERE note_id < 10000000 OR note_id > 99999999), 0)
             ));
             UPDATE note_id_seq
             SET last_id = CASE
                 WHEN last_id BETWEEN 10000000 AND 99999999 THEN MAX(
                     COALESCE((SELECT MAX(id) FROM notes WHERE id < 10000000 OR id > 99999999), 0),
                     COALESCE((SELECT MAX(note_id) FROM note_index_changes WHERE note_id < 10000000 OR note_id > 99999999), 0)
                 )
                 ELSE MAX(
                     last_id,
                     COALESCE((SELECT MAX(id) FROM notes WHERE id < 10000000 OR id > 99999999), 0),
                     COALESCE((SELECT MAX(note_id) FROM note_index_changes WHERE note_id < 10000000 OR note_id > 99999999), 0)
                 )
             END
             WHERE id = 1;",
        )
        .map_err(err)?;
        // The picture table is new in this version: count what the notes refer to once.
        let fresh: bool = conn
            .query_row("SELECT NOT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'attach_refs')", [], |r| r.get(0))
            .map_err(err)?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS attach_refs (
                 name TEXT PRIMARY KEY,
                 refs INTEGER NOT NULL DEFAULT 0,
                 zero_since INTEGER
             );",
        )
        .map_err(err)?;
        let store = NotesStore { conn: TxConn::new(conn) };
        if fresh {
            store.recount()?;
        }
        Ok(store)
    }

    /// Count the pictures again from the notes (what each name is referred to by).
    pub fn recount(&self) -> Result<(), String> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.savepoint().map_err(err)?;
        let mut counts: HashMap<String, i64> = HashMap::new();
        {
            let mut st = tx.prepare("SELECT content FROM notes").map_err(err)?;
            let rows = st.query_map([], |r| r.get::<_, String>(0)).map_err(err)?;
            for content in rows {
                for n in crate::attach::refs(&content.map_err(err)?) {
                    *counts.entry(n).or_default() += 1;
                }
            }
        }
        let t = now();
        tx.execute("UPDATE attach_refs SET refs = 0", []).map_err(err)?;
        for (n, k) in &counts {
            tx.execute(
                "INSERT INTO attach_refs (name, refs, zero_since) VALUES (?1, ?2, NULL)
                 ON CONFLICT(name) DO UPDATE SET refs = ?2, zero_since = NULL",
                params![n, k],
            )
            .map_err(err)?;
        }
        tx.execute("UPDATE attach_refs SET zero_since = ?1 WHERE refs < 1 AND zero_since IS NULL", params![t]).map_err(err)?;
        tx.commit().map_err(err)
    }

    /// A picture was stored but no note refers to it yet: it starts its 24 hours.
    pub fn register_picture(&self, name: &str) -> Result<(), String> {
        let c = self.conn.lock().unwrap();
        c.execute("INSERT OR IGNORE INTO attach_refs (name, refs, zero_since) VALUES (?1, 0, ?2)", params![name, now()]).map_err(err)?;
        Ok(())
    }

    /// Names whose count has been below one for at least `older_than` seconds are forgotten and
    /// returned (the caller deletes the files). Pictures in `on_disk` that have no record start
    /// their time now.
    pub fn sweep_pictures(&self, older_than: i64, on_disk: &[String]) -> Result<Vec<String>, String> {
        let empty = std::collections::HashSet::new();
        self.sweep_pictures_excluding(older_than, on_disk, &empty)
    }

    /// Same as [`NotesStore::sweep_pictures`], but skips any attachment name in `protected`
    /// (for example, attachments still referenced by recoverable manual or AI snapshots).
    pub fn sweep_pictures_excluding(
        &self,
        older_than: i64,
        on_disk: &[String],
        protected: &std::collections::HashSet<String>,
    ) -> Result<Vec<String>, String> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.savepoint().map_err(err)?;
        let t = now();
        for n in on_disk {
            tx.execute("INSERT OR IGNORE INTO attach_refs (name, refs, zero_since) VALUES (?1, 0, ?2)", params![n, t]).map_err(err)?;
        }
        let candidates: Vec<String> = {
            let mut st = tx
                .prepare(
                    "SELECT name FROM attach_refs a
                     WHERE refs < 1 AND COALESCE(zero_since, 0) <= ?1
                       AND NOT EXISTS (SELECT 1 FROM trash_refs t WHERE t.name = a.name)",
                )
                .map_err(err)?;
            let rows = st.query_map(params![t - older_than], |r| r.get::<_, String>(0)).map_err(err)?;
            rows.collect::<Result<_, _>>().map_err(err)?
        };
        let gone: Vec<String> = candidates.into_iter().filter(|n| !protected.contains(n)).collect();
        for n in &gone {
            tx.execute("DELETE FROM attach_refs WHERE name = ?1", params![n]).map_err(err)?;
        }
        tx.commit().map_err(err)?;
        Ok(gone)
    }

    /// `(name, refs)` of every known picture (for tests and the settings page).
    pub fn picture_refs(&self) -> Result<Vec<(String, i64)>, String> {
        let c = self.conn.lock().unwrap();
        let mut st = c.prepare("SELECT name, refs FROM attach_refs ORDER BY name").map_err(err)?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).map_err(err)?;
        rows.collect::<Result<_, _>>().map_err(err)
    }

    /// Group many writes into one transaction (import); end with `commit` or `rollback`.
    /// Blocks concurrent writers on other threads until `commit` or `rollback` completes.
    pub fn begin(&self) -> Result<(), String> {
        self.conn.begin()
    }

    pub fn commit(&self) -> Result<(), String> {
        self.conn.commit()
    }

    pub fn rollback(&self) {
        self.conn.rollback()
    }

}

pub struct IndexChanges {
    pub revision: i64,
    pub changed: Option<std::collections::HashSet<i64>>,
    pub rows: Vec<NoteRow>,
}

pub fn index_version(revision: i64) -> String {
    format!("notes:{revision}")
}

/// The article view of a note (Markdown -> paragraphs).
pub fn article(content: &str, render: Option<&crate::render::RenderOptions>) -> crate::article::Article {
    read_article(&markdown::to_html(content), "", render)
}

/// Index documents for the notes with content; the title counts as content
/// too, so a note with only a title is still found by it.
pub fn docs(rows: &[NoteRow], library_title: &str) -> Vec<IndexDoc> {
    rows.iter()
        .map(|r| {
            let a = article(&r.content, None);
            let text = match r.content_type.as_str() {
                crate::mindmap::TYPE => crate::mindmap::text(&r.content),
                crate::whiteboard::TYPE => crate::whiteboard::text(&r.content),
                _ => a.text.text,
            };
            let mut facets = Vec::new();
            let mut bulei = vec!["bulei".to_string()];
            bulei.extend(r.folders.iter().take(2).cloned());
            if bulei.len() > 1 {
                facets.push(bulei);
            }
            let book = r.folders.last().cloned().unwrap_or_else(|| library_title.to_string());
            facets.push(vec!["book".to_string(), book.clone()]);
            let aliases = r
                .folders
                .last()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(|s| vec![s.to_string()])
                .unwrap_or_default();
            IndexDoc {
                path: r.id.to_string(),
                book,
                juan: 0,
                title: r.title.clone(),
                text,
                facets,
                keys: r.ancestors.iter().chain(std::iter::once(&r.id)).map(|i| (String::new(), i.to_string())).collect(),
                aliases,
            }
        })
        .collect()
}
