//! NotesStore: reading, creating and diary days.

use super::*;

impl NotesStore {
    /// One level of the tree (`None`: the top of the library).
    pub fn children(&self, parent: Option<i64>) -> Result<Vec<NoteRef>, String> {
        let c = self.conn.lock().unwrap();
        let mut st = c
            .prepare(
                "SELECT id, title, EXISTS(SELECT 1 FROM notes k WHERE k.parent_id = n.id), content_type
                 FROM notes n WHERE parent_id IS ?1 ORDER BY position, id",
            )
            .map_err(err)?;
        let rows = st
            .query_map(params![parent], |r| {
                let kind: String = r.get(3)?;
                Ok(NoteRef {
                    id: r.get(0)?,
                    title: r.get(1)?,
                    has_children: r.get(2)?,
                    mind: kind == crate::mindmap::TYPE,
                    board: kind == crate::whiteboard::TYPE,
                })
            })
            .map_err(err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(err)?;
        Ok(rows)
    }

    pub fn get(&self, id: i64) -> Result<Option<Note>, String> {
        let c = self.conn.lock().unwrap();
        c.query_row(
            "SELECT id, parent_id, title, content, content_type, position, created, updated FROM notes WHERE id = ?1",
            params![id],
            |r| {
                Ok(Note {
                    id: r.get(0)?,
                    parent: r.get(1)?,
                    title: r.get(2)?,
                    content: r.get(3)?,
                    content_type: r.get(4)?,
                    position: r.get(5)?,
                    created: r.get(6)?,
                    updated: r.get(7)?,
                })
            },
        )
        .optional()
        .map_err(err)
    }

    /// Ensure future auto-allocated note IDs are strictly greater than `min_last_id`
    /// (ignoring diary-reserved 8-digit IDs). Used when upgrading legacy databases so
    /// notes deleted before `note_id_seq` existed do not have their IDs (and snapshots)
    /// reused by newly created notes.
    pub fn raise_id_floor(&self, min_last_id: i64) -> Result<(), String> {
        if min_last_id <= 0 || crate::diary::is_reserved_id(min_last_id) {
            return Ok(());
        }
        let c = self.conn.lock().unwrap();
        c.execute(
            "INSERT INTO note_id_seq (id, last_id) VALUES (1, ?1)
             ON CONFLICT(id) DO UPDATE SET last_id = MAX(last_id, excluded.last_id)",
            params![min_last_id],
        )
        .map_err(err)?;
        Ok(())
    }

    /// Add a note as the last child of `parent`.
    pub fn create(&self, parent: Option<i64>, title: &str, content: &str) -> Result<i64, String> {
        self.create_typed(parent, title, content, "md")
    }

    /// [`NotesStore::create`] with a content type (`md` or `mindmap`).
    pub fn create_typed(&self, parent: Option<i64>, title: &str, content: &str, content_type: &str) -> Result<i64, String> {
        self.create_inner(None, parent, title, content, content_type)
    }

    /// Create a note with an explicit numeric `id` (used for fixed diary node IDs).
    pub fn create_with_id(&self, id: i64, parent: Option<i64>, title: &str, content: &str, content_type: &str) -> Result<i64, String> {
        self.create_inner(Some(id), parent, title, content, content_type)
    }

    /// Remember existing dated entries before the user can rename one from the tree.
    pub fn prepare_diary_days(&self) -> Result<(), String> {
        self.conn.lock().unwrap().execute_batch(
            "INSERT OR IGNORE INTO diary_days(day, note_id)
             SELECT id, id FROM notes
             WHERE id BETWEEN 10000000 AND 99999999 AND id % 100 BETWEEN 1 AND 31
               AND parent_id = id - id % 100
               AND title = printf('%04d-%02d-%02d 日记', id / 10000, id / 100 % 100, id % 100);"
        ).map_err(err)
    }

    /// Keep a day's identity across title edits, including days whose normal ID
    /// was already occupied by a legacy note. Keep the mapping across trash/undo.
    pub fn diary_day(&self, date_id: i64, month: i64, date: &str, title: &str) -> Result<i64, String> {
        self.begin()?;
        let result = (|| {
            let c = self.conn.lock().unwrap();
            let mapped = c.query_row(
                "SELECT n.id FROM diary_days d JOIN notes n ON n.id = d.note_id WHERE d.day = ?1 AND n.parent_id = ?2",
                params![date_id, month], |r| r.get::<_, i64>(0),
            ).optional().map_err(err)?;
            drop(c);
            if let Some(id) = mapped {
                return Ok(id);
            }
            let id = match self.get(date_id)? {
                None => self.create_with_id(date_id, Some(month), title, "", "md")?,
                // Use the existing recognition rules once for older databases.
                Some(n) if n.parent == Some(month) && (n.title == title || n.title.contains(date) || n.title.contains("日记")) => date_id,
                Some(_) => match self.children(Some(month))?.into_iter().find(|n| n.title == title) {
                    Some(day) => day.id,
                    None => self.create(Some(month), title, "")?,
                },
            };
            self.conn.lock().unwrap().execute(
                "INSERT INTO diary_days(day, note_id) VALUES(?1, ?2) ON CONFLICT(day) DO UPDATE SET note_id = excluded.note_id",
                params![date_id, id],
            ).map_err(err)?;
            Ok(id)
        })();
        match result {
            Ok(id) => { self.commit()?; Ok(id) }
            Err(e) => { self.rollback(); Err(e) }
        }
    }

    pub(super) fn create_inner(&self, fixed_id: Option<i64>, parent: Option<i64>, title: &str, content: &str, content_type: &str) -> Result<i64, String> {
        let title = title.trim();
        if title.is_empty() {
            return Err("标题不能为空".into());
        }
        let mut c = self.conn.lock().unwrap();
        let tx = c.savepoint().map_err(err)?;
        if let Some(p) = parent {
            let ok: bool = tx
                .query_row("SELECT EXISTS(SELECT 1 FROM notes WHERE id = ?1)", params![p], |r| r.get(0))
                .map_err(err)?;
            if !ok {
                return Err("上级笔记不存在".into());
            }
        }
        let pos: i64 = tx
            .query_row("SELECT COALESCE(MAX(position) + 1, 0) FROM notes WHERE parent_id IS ?1", params![parent], |r| r.get(0))
            .map_err(err)?;
        let t = now();
        let id = if let Some(fid) = fixed_id {
            tx.execute(
                "INSERT INTO notes (id, parent_id, title, content, content_type, position, created, updated) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
                params![fid, parent, title, content, content_type, pos, t],
            )
            .map_err(err)?;
            if !crate::diary::is_reserved_id(fid) {
                tx.execute("UPDATE note_id_seq SET last_id = MAX(last_id, ?1) WHERE id = 1", params![fid])
                    .map_err(err)?;
            }
            fid
        } else {
            let seq_last: i64 = tx
                .query_row("SELECT COALESCE((SELECT last_id FROM note_id_seq WHERE id = 1), 0)", [], |r| r.get(0))
                .map_err(err)?;
            let max_live: i64 = tx
                .query_row(
                    "SELECT COALESCE(MAX(id), 0) FROM notes WHERE id < 10000000 OR id > 99999999",
                    [],
                    |r| r.get(0),
                )
                .map_err(err)?;
            let mut next_id = seq_last.max(max_live) + 1;
            loop {
                if crate::diary::is_reserved_id(next_id) {
                    next_id = 100_000_000;
                }
                let taken: bool = tx
                    .query_row("SELECT EXISTS(SELECT 1 FROM notes WHERE id = ?1)", params![next_id], |r| r.get(0))
                    .map_err(err)?;
                if !taken {
                    break;
                }
                next_id += 1;
            }
            tx.execute(
                "INSERT INTO notes (id, parent_id, title, content, content_type, position, created, updated) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
                params![next_id, parent, title, content, content_type, pos, t],
            )
            .map_err(err)?;
            tx.execute(
                "INSERT INTO note_id_seq (id, last_id) VALUES (1, ?1) ON CONFLICT(id) DO UPDATE SET last_id = MAX(last_id, excluded.last_id)",
                params![next_id],
            )
            .map_err(err)?;
            next_id
        };
        bump(&tx, &crate::attach::refs(content), 1)?;
        tx.commit().map_err(err)?;
        Ok(id)
    }
}
