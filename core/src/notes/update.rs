//! NotesStore: updating and appending.

use super::*;

impl NotesStore {
    pub fn update(&self, id: i64, title: Option<&str>, content: Option<&str>) -> Result<(), String> {
        self.update_checked(id, title, content, None).map(|_| ())
    }

    /// Overwrite a note's content and `content_type` in place (used by
    /// `ConflictPolicy::Overwrite` during package import), updating attachment
    /// reference counts atomically.
    pub fn update_typed(&self, id: i64, content: &str, content_type: &str) -> Result<(), String> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.savepoint().map_err(err)?;
        let current: Option<String> = tx
            .query_row("SELECT content FROM notes WHERE id = ?1", params![id], |r| r.get(0))
            .optional()
            .map_err(err)?;
        let Some(old_content) = current else {
            return Err("笔记不存在或已被删除，无法覆盖".into());
        };
        let (before, after) = (crate::attach::refs(&old_content), crate::attach::refs(content));
        bump(&tx, &after.iter().filter(|n| !before.contains(n)).cloned().collect::<Vec<_>>(), 1)?;
        bump(&tx, &before.iter().filter(|n| !after.contains(n)).cloned().collect::<Vec<_>>(), -1)?;
        let ts = now();
        tx.execute(
            "UPDATE notes SET content = ?1, content_type = ?2, updated = ?3 WHERE id = ?4",
            params![content, content_type, ts, id],
        )
        .map_err(err)?;
        tx.commit().map_err(err)?;
        Ok(())
    }

    /// Update a note's title and/or content, optionally enforcing an optimistic
    /// concurrency check against `expected_stamp` (from [`note_stamp`]).
    /// Returns the new stamp after the write succeeds.
    pub fn update_checked(
        &self,
        id: i64,
        title: Option<&str>,
        content: Option<&str>,
        expected_stamp: Option<&str>,
    ) -> Result<String, String> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.savepoint().map_err(err)?;
        let current: Option<(String, i64)> = tx
            .query_row("SELECT content, updated FROM notes WHERE id = ?1", params![id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()
            .map_err(err)?;
        let Some((old_content, old_updated)) = current else {
            return Err("笔记不存在或已被删除，无法保存".into());
        };
        if let Some(exp) = expected_stamp {
            if note_stamp(old_updated, &old_content) != exp {
                return Err("这篇笔记已在其他地方被修改，已阻止自动保存覆盖。请先复制或导出草稿，再刷新查看最新版本。".into());
            }
        }
        let mut final_updated = old_updated;
        if let Some(t) = title {
            if t.trim().is_empty() {
                return Err("标题不能为空".into());
            }
            let ts = now();
            let n = tx
                .execute("UPDATE notes SET title = ?1, updated = ?2 WHERE id = ?3", params![t.trim(), ts, id])
                .map_err(err)?;
            if n == 0 {
                return Err("笔记不存在或已被删除，无法保存".into());
            }
            final_updated = ts;
        }
        let final_content = if let Some(t) = content {
            let (before, after) = (crate::attach::refs(&old_content), crate::attach::refs(t));
            bump(&tx, &after.iter().filter(|n| !before.contains(n)).cloned().collect::<Vec<_>>(), 1)?;
            bump(&tx, &before.iter().filter(|n| !after.contains(n)).cloned().collect::<Vec<_>>(), -1)?;
            let ts = now();
            let n = tx
                .execute("UPDATE notes SET content = ?1, updated = ?2 WHERE id = ?3", params![t, ts, id])
                .map_err(err)?;
            if n == 0 {
                return Err("笔记不存在或已被删除，无法保存".into());
            }
            final_updated = ts;
            t
        } else {
            old_content.as_str()
        };
        let next_stamp = note_stamp(final_updated, final_content);
        tx.commit().map_err(err)?;
        Ok(next_stamp)
    }

    /// Add text at the end of a note, after a blank line.
    /// Executed atomically inside a single transaction so concurrent appends
    /// never overwrite each other.
    pub fn append(&self, id: i64, text: &str) -> Result<(), String> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.savepoint().map_err(err)?;
        let row: Option<(String, String)> = tx
            .query_row("SELECT content, content_type FROM notes WHERE id = ?1", params![id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()
            .map_err(err)?;
        let Some((existing, content_type)) = row else {
            return Err("笔记不存在".into());
        };
        if content_type == crate::mindmap::TYPE {
            return Err("脑图不能追加文字，请用「加入脑图」".into());
        }
        if content_type == crate::whiteboard::TYPE {
            return Err("白板不能追加文字".into());
        }
        let old = existing.trim_end();
        let content = if old.is_empty() {
            format!("{}\n", text.trim())
        } else {
            format!("{}\n\n{}\n", old, text.trim())
        };
        let (before, after) = (crate::attach::refs(&existing), crate::attach::refs(&content));
        bump(&tx, &after.iter().filter(|n| !before.contains(n)).cloned().collect::<Vec<_>>(), 1)?;
        bump(&tx, &before.iter().filter(|n| !after.contains(n)).cloned().collect::<Vec<_>>(), -1)?;
        tx.execute(
            "UPDATE notes SET content = ?1, updated = ?2 WHERE id = ?3",
            params![&content, now(), id],
        )
        .map_err(err)?;
        tx.commit().map_err(err)
    }
}
