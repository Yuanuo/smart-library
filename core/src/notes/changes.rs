//! NotesStore: rows and incremental index changes.

use super::*;

impl NotesStore {
    /// Every note with its folder chain, in tree order.
    pub fn rows(&self) -> Result<Vec<NoteRow>, String> {
        Self::read_rows(&self.conn.lock().unwrap())
    }

    pub(super) fn read_rows(c: &Connection) -> Result<Vec<NoteRow>, String> {
        let mut st = c
            .prepare("SELECT id, parent_id, title, content, content_type FROM notes ORDER BY position, id")
            .map_err(err)?;
        let all: Vec<(i64, Option<i64>, String, String, String)> = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
            .map_err(err)?
            .collect::<Result<_, _>>()
            .map_err(err)?;
        let info: HashMap<i64, (Option<i64>, &str)> = all.iter().map(|(i, p, t, _, _)| (*i, (*p, t.as_str()))).collect();
        let mut children: HashMap<Option<i64>, Vec<usize>> = HashMap::new();
        for (n, (_, p, _, _, _)) in all.iter().enumerate() {
            children.entry(*p).or_default().push(n);
        }
        // depth-first, so that notes come out in tree order
        let mut out = Vec::with_capacity(all.len());
        let mut stack: Vec<usize> = children.get(&None).map(|v| v.iter().rev().copied().collect()).unwrap_or_default();
        while let Some(n) = stack.pop() {
            let (id, _, title, content, content_type) = &all[n];
            let mut folders = Vec::new();
            let mut ancestors = Vec::new();
            let mut cur = info[id].0;
            while let Some(p) = cur {
                let (up, t) = info[&p];
                folders.push(t.to_string());
                ancestors.push(p);
                cur = up;
            }
            folders.reverse();
            ancestors.reverse();
            out.push(NoteRow { id: *id, title: title.clone(), content: content.clone(), content_type: content_type.clone(), folders, ancestors });
            if let Some(k) = children.get(&Some(*id)) {
                stack.extend(k.iter().rev());
            }
        }
        Ok(out)
    }

    /// Read the index journal and its source rows under the same connection lock.
    /// A missing or older-than-retained revision requires replacing the index contents.
    pub fn index_changes(&self, since: Option<i64>) -> Result<Option<IndexChanges>, String> {
        let c = self.conn.lock().unwrap();
        let (first, revision): (i64, i64) = c.query_row(
            "SELECT COALESCE(MIN(revision), 0), COALESCE(MAX(revision), 0) FROM note_index_changes",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).map_err(err)?;
        if since == Some(revision) {
            return Ok(None);
        }
        let changed = match since {
            Some(since) if since >= first.saturating_sub(1) && since < revision => {
                let mut st = c.prepare("SELECT DISTINCT note_id FROM note_index_changes WHERE revision > ?1").map_err(err)?;
                let ids = st.query_map(params![since], |r| r.get(0)).map_err(err)?
                    .collect::<Result<_, _>>().map_err(err)?;
                Some(ids)
            }
            _ => None,
        };
        Ok(Some(IndexChanges { revision, changed, rows: Self::read_rows(&c)? }))
    }

    /// Retain the latest indexed revision as a boundary for subsequent updates.
    pub fn prune_index_changes(&self, revision: i64) -> Result<(), String> {
        self.conn.lock().unwrap().execute(
            "DELETE FROM note_index_changes WHERE revision < ?1", params![revision],
        ).map_err(err)?;
        Ok(())
    }

    /// Index version for status display and comparison.
    pub fn fingerprint(&self) -> String {
        let c = self.conn.lock().unwrap();
        c.query_row("SELECT COALESCE(MAX(revision), 0) FROM note_index_changes", [], |r| r.get(0))
            .map(index_version).unwrap_or_default()
    }
}
