//! NotesStore: moving, titles, paths and ancestry.

use super::*;

impl NotesStore {
    /// Move a note below `new_parent` at `index` among its children.
    pub fn move_to(&self, id: i64, new_parent: Option<i64>, index: usize) -> Result<(), String> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.savepoint().map_err(err)?;
        if let Some(mut p) = new_parent {
            // not into itself or its own descendants
            loop {
                if p == id {
                    return Err("不能移动到自己里面".into());
                }
                match tx.query_row("SELECT parent_id FROM notes WHERE id = ?1", params![p], |r| r.get::<_, Option<i64>>(0)).optional().map_err(err)? {
                    Some(Some(up)) => p = up,
                    Some(None) => break,
                    None => return Err("目标笔记不存在".into()),
                }
            }
        }
        let mut ids: Vec<i64> = {
            let mut st = tx
                .prepare("SELECT id FROM notes WHERE parent_id IS ?1 AND id != ?2 ORDER BY position, id")
                .map_err(err)?;
            let rows = st.query_map(params![new_parent, id], |r| r.get(0)).map_err(err)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(err)?
        };
        ids.insert(index.min(ids.len()), id);
        tx.execute("UPDATE notes SET parent_id = ?1 WHERE id = ?2", params![new_parent, id]).map_err(err)?;
        for (pos, i) in ids.iter().enumerate() {
            tx.execute("UPDATE notes SET position = ?1 WHERE id = ?2", params![pos as i64, i]).map_err(err)?;
        }
        tx.commit().map_err(err)
    }

    /// A title for a new note below `parent`: `base 1`, `base 2`, … the first
    /// one that no sibling has.
    pub fn free_title(&self, parent: Option<i64>, base: &str) -> Result<String, String> {
        let mut n = 1;
        loop {
            let t = format!("{} {}", base, n);
            if self.find_child(parent, &t)?.is_none() {
                return Ok(t);
            }
            n += 1;
        }
    }

    /// The child of `parent` with this title (the first one).
    pub fn find_child(&self, parent: Option<i64>, title: &str) -> Result<Option<i64>, String> {
        let c = self.conn.lock().unwrap();
        c.query_row(
            "SELECT id FROM notes WHERE parent_id IS ?1 AND title = ?2 ORDER BY position, id LIMIT 1",
            params![parent, title],
            |r| r.get(0),
        )
        .optional()
        .map_err(err)
    }

    /// The note at a path of titles, making the missing ones on the way
    /// (`None`: the top of the library, for an empty path).
    pub fn ensure_path(&self, parts: &[String]) -> Result<Option<i64>, String> {
        Ok(self.ensure_path_report(parts)?.0)
    }

    /// `id` and every note below it.
    pub fn descendants(&self, id: i64) -> Result<Vec<i64>, String> {
        let c = self.conn.lock().unwrap();
        let mut st = c
            .prepare(
                "WITH RECURSIVE sub(id) AS (SELECT id FROM notes WHERE id = ?1
                 UNION ALL SELECT n.id FROM notes n JOIN sub ON n.parent_id = sub.id) SELECT id FROM sub",
            )
            .map_err(err)?;
        let rows = st.query_map(params![id], |r| r.get(0)).map_err(err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(err)
    }

    /// Ids from the top down to `id` (itself last).
    pub fn chain(&self, id: i64) -> Result<Vec<i64>, String> {
        let mut out = vec![id];
        let mut cur = self.get(id)?.and_then(|n| n.parent);
        while let Some(p) = cur {
            out.push(p);
            cur = self.get(p)?.and_then(|n| n.parent);
        }
        out.reverse();
        Ok(out)
    }

    /// Titles of the notes above `id`, top first.
    pub fn folders_of(&self, id: i64) -> Result<Vec<String>, String> {
        let mut out = Vec::new();
        let mut cur = self.get(id)?.and_then(|n| n.parent);
        while let Some(p) = cur {
            let n = self.get(p)?.ok_or("笔记树损坏")?;
            out.push(n.title);
            cur = n.parent;
        }
        out.reverse();
        Ok(out)
    }
}
