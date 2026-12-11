//! NotesStore: deleting, subtree snapshots and restore.

use super::*;

impl NotesStore {
    /// Delete a note with everything below it; the number of notes removed.
    pub fn delete(&self, id: i64) -> Result<usize, String> {
        self.delete_inner(id, None)
    }

    /// Delete a note and its subtree ONLY if the live set of `(id, fingerprint)`
    /// in the subtree matches `expected_nodes` exactly. Prevents swallowing a
    /// concurrently added child OR a concurrently saved edit to an existing child.
    pub fn delete_matching_subtree(&self, id: i64, expected_nodes: &[(i64, String)]) -> Result<usize, String> {
        self.delete_inner(id, Some(expected_nodes))
    }

    pub(super) fn delete_inner(&self, id: i64, expected_nodes: Option<&[(i64, String)]>) -> Result<usize, String> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.savepoint().map_err(err)?;
        let current_rows: Vec<(i64, String, String, String)> = {
            let mut st = tx
                .prepare(
                    "WITH RECURSIVE sub(id) AS (SELECT ?1 UNION ALL SELECT n.id FROM notes n JOIN sub ON n.parent_id = sub.id)
                     SELECT id, title, content_type, content FROM notes WHERE id IN (SELECT id FROM sub) ORDER BY id",
                )
                .map_err(err)?;
            let rows = st
                .query_map(params![id], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                })
                .map_err(err)?;
            rows.collect::<Result<_, _>>().map_err(err)?
        };
        if let Some(exp) = expected_nodes {
            let current_fps: Vec<(i64, String)> = current_rows
                .iter()
                .map(|(nid, title, ctype, content)| (*nid, subtree_node_fingerprint(title, ctype, content)))
                .collect();
            let mut sorted_exp = exp.to_vec();
            sorted_exp.sort_by_key(|(nid, _)| *nid);
            if current_fps != sorted_exp {
                return Err("删除期间该笔记的子树已发生变化（例如新增了子笔记或修改了子笔记正文），已中止删除以防丢失，请重试".into());
            }
        }
        let n = current_rows.len();
        for (_, _, _, content) in &current_rows {
            bump(&tx, &crate::attach::refs(content), -1)?;
        }
        tx.execute("DELETE FROM notes WHERE id = ?1", params![id]).map_err(err)?;
        tx.commit().map_err(err)?;
        Ok(n)
    }

    /// `id` and everything below it, as the tree kept in a deleted snapshot.
    pub fn subtree(&self, id: i64) -> Result<DeletedNode, String> {
        let note = self.get(id)?.ok_or("笔记不存在")?;
        let mut children = Vec::new();
        for c in self.children(Some(id))? {
            children.push(self.subtree(c.id)?);
        }
        Ok(DeletedNode {
            id: note.id,
            title: note.title,
            content: note.content,
            content_type: note.content_type,
            position: note.position,
            children,
        })
    }

    /// A title for a restored note: the old one, or `old 2`, `old 3` … when a
    /// sibling already has it.
    pub fn free_restore_title(&self, parent: Option<i64>, base: &str) -> Result<String, String> {
        let base = base.trim();
        let base = if base.is_empty() { "笔记" } else { base };
        if self.find_child(parent, base)?.is_none() {
            return Ok(base.to_string());
        }
        for n in 2..10000 {
            let t = format!("{} {}", base, n);
            if self.find_child(parent, &t)?.is_none() {
                return Ok(t);
            }
        }
        Err("没有可用的标题".into())
    }

    /// The note at a path of titles, making the missing levels (`None`: the top);
    /// also tells which titles were made, for the restore notice.
    pub fn ensure_path_report(&self, parts: &[String]) -> Result<(Option<i64>, Vec<String>), String> {
        let mut cur = None;
        let mut made = Vec::new();
        for p in parts {
            let p = p.trim();
            if p.is_empty() {
                continue;
            }
            cur = Some(match self.find_child(cur, p)? {
                Some(id) => id,
                None => {
                    made.push(p.to_string());
                    self.create(cur, p, "")?
                }
            });
        }
        Ok((cur, made))
    }

    /// Put a deleted tree back at the path of titles it was under: an existing
    /// level is reused, a missing one is made as an empty note. Only the
    /// selected note itself is numbered when its title is taken; its children
    /// are new below it. A note whose original id is free gets it again, so a
    /// diary day and the marks of that note find it; a taken id gets a new one.
    /// Returns the new root id, `(old id, new id)` for every note made, and the
    /// parent titles newly made.
    pub fn restore_deleted(&self, tree: &DeletedTree) -> Result<Restored, String> {
        // all notes or none: a half-made subtree would be hard to tell apart
        self.begin()?;
        match self.restore_deleted_inner(tree) {
            Ok(v) => {
                self.commit()?;
                Ok(v)
            }
            Err(e) => {
                self.rollback();
                Err(e)
            }
        }
    }

    pub(super) fn restore_deleted_inner(&self, tree: &DeletedTree) -> Result<Restored, String> {
        let (parent, created) = if tree.path.is_empty() {
            // an entry of the first version: only ids, so the nearest one still there
            (self.deleted_parent(tree)?, Vec::new())
        } else {
            self.ensure_path_report(&tree.path)?
        };
        let mut made = Vec::new();
        let root = self.restore_node(parent, &tree.root, true, &mut made)?;
        // back to its old place among its siblings (clamped when they changed)
        let _ = self.move_to(root, parent, tree.root.position.max(0) as usize);
        Ok((root, made, created))
    }

    /// Snapshots of the first version have no title path: go below the original
    /// parent when it is still there, else the nearest ancestor, else the top.
    pub fn deleted_parent(&self, tree: &DeletedTree) -> Result<Option<i64>, String> {
        if let Some(p) = tree.parent {
            if self.get(p)?.is_some() {
                return Ok(Some(p));
            }
        }
        for id in tree.ancestors.iter().rev() {
            if self.get(*id)?.is_some() {
                return Ok(Some(*id));
            }
        }
        Ok(None)
    }

    pub(super) fn restore_node(&self, parent: Option<i64>, node: &DeletedNode, is_root: bool, made: &mut Vec<(i64, i64)>) -> Result<i64, String> {
        let title = if is_root {
            self.free_restore_title(parent, &node.title)?
        } else {
            let t = node.title.trim();
            if t.is_empty() {
                "笔记".to_string()
            } else {
                t.to_string()
            }
        };
        let id = if self.get(node.id)?.is_none() {
            self.create_with_id(node.id, parent, &title, &node.content, &node.content_type)?
        } else {
            self.create_typed(parent, &title, &node.content, &node.content_type)?
        };
        made.push((node.id, id));
        for c in &node.children {
            self.restore_node(Some(id), c, false, made)?;
        }
        Ok(id)
    }

    /// Keep the pictures a deleted tree uses alive while it waits in the trash
    /// (the daily sweep leaves held names alone).
    pub fn hold_deleted_pictures(&self, snapshot_id: i64, tree: &DeletedTree) -> Result<(), String> {
        fn walk(n: &DeletedNode, out: &mut Vec<String>) {
            for r in crate::attach::refs(&n.content) {
                if !out.contains(&r) {
                    out.push(r);
                }
            }
            for c in &n.children {
                walk(c, out);
            }
        }
        let mut names = Vec::new();
        walk(&tree.root, &mut names);
        let c = self.conn.lock().unwrap();
        for n in &names {
            c.execute("INSERT OR IGNORE INTO trash_refs (snapshot_id, name) VALUES (?1, ?2)", params![snapshot_id, n]).map_err(err)?;
        }
        Ok(())
    }

    /// A deleted snapshot was restored or thrown away: stop keeping its pictures.
    pub fn release_deleted_pictures(&self, snapshot_id: i64) -> Result<(), String> {
        let c = self.conn.lock().unwrap();
        c.execute("DELETE FROM trash_refs WHERE snapshot_id = ?1", params![snapshot_id]).map_err(err)?;
        Ok(())
    }
}
