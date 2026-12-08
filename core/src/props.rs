//! User-maintained node properties: the values of the search filters
//! (部类, 时域, 人物, 藏经, 典类) of a book, article, file, folder or note.
//!
//! Stored apart from the libraries (`props.db`), keyed by the node:
//! `(library, book id, path)` — a CBETA book is `(lib, "T0262", "")`, an
//! article or a file its path, a folder its relative path, a note its id.
//! Nothing is written into the source data.
//!
//! A property **replaces** what the data itself gives for that dimension (an
//! empty list: no value at all) and applies to everything below the node
//! (a folder's files, a note's sub-notes); the nearest node wins. A dimension
//! that is not set keeps the value from the data. The values go into the
//! index as facets when it is built (`Overlay::apply`), or are updated later
//! for the affected documents only (`search::update_docs`).

use crate::library::IndexDoc;
use rusqlite::{params, Connection};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Mutex;

/// The dimensions, in display order: (name, label).
pub const DIMS: [(&str, &str); 6] = [
    ("bulei", "部类"),
    ("period", "时域"),
    ("person", "人物"),
    ("canon", "文集"),
    ("kind", "典类"),
    ("tags", "标签"),
];

/// dimension -> values (an empty list: set to nothing)
pub type Dims = BTreeMap<String, Vec<String>>;

pub fn is_dim(name: &str) -> bool {
    DIMS.iter().any(|(d, _)| *d == name)
}

/// Dimensions with two levels (`部類/子類`): written with `/` (`：` and `>` are taken as `/`).
fn two_level(dim: &str) -> bool {
    dim == "bulei" || dim == "kind"
}

/// Clean up what the user typed: trimmed, no empty values, no duplicates,
/// only known dimensions.
pub fn clean(dims: &Dims) -> Dims {
    let mut out = Dims::new();
    for (dim, values) in dims {
        if dim == "index_content" || dim == "is_chapter" {
            if let Some(value) = values.first().filter(|v| *v == "on" || *v == "off") {
                out.insert(dim.clone(), vec![value.clone()]);
            }
            continue;
        }
        if !is_dim(dim) {
            continue;
        }
        let mut list: Vec<String> = Vec::new();
        for v in values {
            let v = if two_level(dim) {
                v.replace(['：', ':', '>', '›', '＞'], "/").split('/').map(str::trim).filter(|s| !s.is_empty()).collect::<Vec<_>>().join("/")
            } else {
                v.trim().to_string()
            };
            if !v.is_empty() && !list.contains(&v) {
                list.push(v);
            }
        }
        out.insert(dim.clone(), list);
    }
    out
}

/// The facet path of one value: `["bulei", "華嚴部類", "華嚴部"]`.
pub fn facet_path(dim: &str, value: &str) -> Option<Vec<String>> {
    let mut path = vec![dim.to_string()];
    if two_level(dim) {
        path.extend(value.split('/').map(str::trim).filter(|s| !s.is_empty()).take(2).map(String::from));
    } else if !value.trim().is_empty() {
        path.push(value.trim().to_string());
    }
    (path.len() > 1).then_some(path)
}

/// Facet paths (as the index documents have them) as dimension values:
/// `["bulei", "A", "B"]` -> bulei: `A/B`.
pub fn dims_of(facets: &[Vec<String>]) -> Dims {
    let mut out = Dims::new();
    for f in facets {
        if f.len() > 1 && is_dim(&f[0]) {
            let list = out.entry(f[0].clone()).or_default();
            let v = f[1..].join("/");
            // `A` is implied by `A/B`
            if !list.contains(&v) {
                list.push(v);
            }
        }
    }
    out
}

fn err(e: rusqlite::Error) -> String {
    format!("属性库出错：{}", e)
}

pub const SCHEMA_VERSION: u32 = 1;

pub struct Props {
    conn: Mutex<Connection>,
}

/// `LIKE` pattern of everything below the folder `path` (`path/%`).
pub fn like_below(path: &str) -> String {
    format!("{}/%", path.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"))
}

impl Props {
    pub fn open(path: &Path) -> Result<Props, String> {
        Self::init(Connection::open(path).map_err(err)?)
    }

    pub fn memory() -> Result<Props, String> {
        Self::init(Connection::open_in_memory().map_err(err)?)
    }

    fn init(conn: Connection) -> Result<Props, String> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS node_props (
                 lib TEXT NOT NULL,
                 book_id TEXT NOT NULL DEFAULT '',
                 path TEXT NOT NULL DEFAULT '',
                 dim TEXT NOT NULL,
                 pos INTEGER NOT NULL,
                 value TEXT NOT NULL,
                 PRIMARY KEY (lib, book_id, path, dim, pos)
             );
             CREATE TABLE IF NOT EXISTS node_alias (
                 lib TEXT NOT NULL,
                 book_id TEXT NOT NULL DEFAULT '',
                 path TEXT NOT NULL DEFAULT '',
                 pos INTEGER NOT NULL,
                 alias TEXT NOT NULL,
                 PRIMARY KEY (lib, book_id, path, pos)
             );",
        )
        .map_err(err)?;
        Ok(Props { conn: Mutex::new(conn) })
    }

    pub fn user_version(&self) -> Result<u32, String> {
        let c = self.conn.lock().unwrap();
        c.query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0)).map_err(err)
    }

    pub fn set_user_version(&self, v: u32) -> Result<(), String> {
        let c = self.conn.lock().unwrap();
        c.execute_batch(&format!("PRAGMA user_version = {v};")).map_err(err)
    }

    /// Properties stored by unified `(lib, node_id)` (`node_id == ""` for library root).
    pub fn get_by_id(&self, lib: &str, node_id: &str) -> Result<Dims, String> {
        self.get(lib, None, node_id)
    }

    /// Replace properties stored by unified `(lib, node_id)`.
    pub fn set_by_id(&self, lib: &str, node_id: &str, dims: &Dims) -> Result<(), String> {
        self.set(lib, None, node_id, dims)
    }

    /// Aliases stored by unified `(lib, node_id)`.
    pub fn aliases_by_id(&self, lib: &str, node_id: &str) -> Result<Vec<String>, String> {
        self.aliases(lib, None, node_id)
    }

    /// Replace aliases stored by unified `(lib, node_id)`.
    pub fn set_aliases_by_id(&self, lib: &str, node_id: &str, names: &[String]) -> Result<(), String> {
        self.set_aliases(lib, None, node_id, names)
    }

    fn merge_props_rows(
        tx: &rusqlite::Transaction<'_>,
        lib: &str,
        src_book_id: &str,
        src_path: &str,
        dst_id: &str,
    ) -> Result<usize, String> {
        let mut merged: Dims = BTreeMap::new();
        for (b, p) in [("", dst_id), (src_book_id, src_path)] {
            let mut st = tx
                .prepare("SELECT dim, value FROM node_props WHERE lib = ?1 AND book_id = ?2 AND path = ?3 ORDER BY dim, pos")
                .map_err(err)?;
            let rows = st
                .query_map(params![lib, b, p], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .map_err(err)?;
            for row in rows {
                let (dim, val) = row.map_err(err)?;
                let list = merged.entry(dim).or_default();
                if !list.contains(&val) {
                    list.push(val);
                }
            }
        }
        tx.execute(
            "DELETE FROM node_props WHERE lib = ?1 AND book_id = '' AND path = ?2",
            params![lib, dst_id],
        )
        .map_err(err)?;
        let mut ins = tx
            .prepare("INSERT INTO node_props (lib, book_id, path, dim, pos, value) VALUES (?1, '', ?2, ?3, ?4, ?5)")
            .map_err(err)?;
        let mut count = 0usize;
        for (dim, vals) in &merged {
            for (pos, val) in vals.iter().enumerate() {
                ins.execute(params![lib, dst_id, dim, pos as i64, val])
                    .map_err(err)?;
                count += 1;
            }
        }
        tx.execute(
            "DELETE FROM node_props WHERE lib = ?1 AND book_id = ?2 AND path = ?3",
            params![lib, src_book_id, src_path],
        )
        .map_err(err)?;
        Ok(count)
    }

    fn merge_alias_rows(
        tx: &rusqlite::Transaction<'_>,
        lib: &str,
        src_book_id: &str,
        src_path: &str,
        dst_id: &str,
    ) -> Result<usize, String> {
        let mut merged: Vec<String> = Vec::new();
        for (b, p) in [("", dst_id), (src_book_id, src_path)] {
            let mut st = tx
                .prepare("SELECT alias FROM node_alias WHERE lib = ?1 AND book_id = ?2 AND path = ?3 ORDER BY pos")
                .map_err(err)?;
            let rows = st
                .query_map(params![lib, b, p], |r| r.get::<_, String>(0))
                .map_err(err)?;
            for row in rows {
                let alias = row.map_err(err)?;
                if !merged.contains(&alias) {
                    merged.push(alias);
                }
            }
        }
        tx.execute(
            "DELETE FROM node_alias WHERE lib = ?1 AND book_id = '' AND path = ?2",
            params![lib, dst_id],
        )
        .map_err(err)?;
        let mut ins = tx
            .prepare("INSERT INTO node_alias (lib, book_id, path, pos, alias) VALUES (?1, '', ?2, ?3, ?4)")
            .map_err(err)?;
        let mut count = 0usize;
        for (pos, alias) in merged.iter().enumerate() {
            ins.execute(params![lib, dst_id, pos as i64, alias])
                .map_err(err)?;
            count += 1;
        }
        tx.execute(
            "DELETE FROM node_alias WHERE lib = ?1 AND book_id = ?2 AND path = ?3",
            params![lib, src_book_id, src_path],
        )
        .map_err(err)?;
        Ok(count)
    }

    /// Re-associate properties & aliases from `old_id` to `new_id` (used when
    /// a read-only folder gains an authoritative `.meta.json` ID), merging any
    /// existing values on `new_id` without dropping `old_id`'s entries.
    pub fn rekey_node_id(&self, lib: &str, old_id: &str, new_id: &str) -> Result<usize, String> {
        if old_id.is_empty() || new_id.is_empty() || old_id == new_id {
            return Ok(0);
        }
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction().map_err(err)?;
        let mut moved = 0usize;
        moved += Self::merge_props_rows(&tx, lib, "", old_id, new_id)?;
        moved += Self::merge_alias_rows(&tx, lib, "", old_id, new_id)?;
        tx.commit().map_err(err)?;
        Ok(moved)
    }

    /// Migrate legacy `(lib, book_id, path)` rows to `(lib, '', node_id)`.
    /// Unresolvable rows (e.g. offline bookcase `@nav/...`) are left intact so
    /// a subsequent call with `only_lib = Some(lib)` can complete them after relink.
    pub fn migrate_to_node_ids(
        &self,
        only_lib: Option<&str>,
        resolver: impl Fn(&str, Option<&str>, &str) -> Option<String>,
    ) -> Result<usize, String> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction().map_err(err)?;
        let mut updated = 0usize;

        // 1. node_props
        let prop_keys: Vec<(String, String, String)> = {
            let mut st = if only_lib.is_some() {
                tx.prepare("SELECT DISTINCT lib, book_id, path FROM node_props WHERE lib = ?1")
                    .map_err(err)?
            } else {
                tx.prepare("SELECT DISTINCT lib, book_id, path FROM node_props")
                    .map_err(err)?
            };
            let mapper = |r: &rusqlite::Row<'_>| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?));
            if let Some(lib) = only_lib {
                st.query_map(params![lib], mapper).map_err(err)?.collect::<Result<Vec<_>, _>>().map_err(err)?
            } else {
                st.query_map([], mapper).map_err(err)?.collect::<Result<Vec<_>, _>>().map_err(err)?
            }
        };
        for (lib, book_id, path) in prop_keys {
            if book_id.is_empty() && (path.is_empty() || crate::node_id::is_hashed_node_id(&path)) {
                continue; // library root or already-migrated hashed node_id
            }
            let b_opt = if book_id.is_empty() { None } else { Some(book_id.as_str()) };
            let Some(nid) = resolver(&lib, b_opt, &path).filter(|s| !s.is_empty()) else {
                continue;
            };
            if book_id.is_empty() && path == nid {
                continue;
            }
            Self::merge_props_rows(&tx, &lib, &book_id, &path, &nid)?;
            updated += 1;
        }

        // 2. node_alias
        let alias_keys: Vec<(String, String, String)> = {
            let mut st = if only_lib.is_some() {
                tx.prepare("SELECT DISTINCT lib, book_id, path FROM node_alias WHERE lib = ?1")
                    .map_err(err)?
            } else {
                tx.prepare("SELECT DISTINCT lib, book_id, path FROM node_alias")
                    .map_err(err)?
            };
            let mapper = |r: &rusqlite::Row<'_>| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?));
            if let Some(lib) = only_lib {
                st.query_map(params![lib], mapper).map_err(err)?.collect::<Result<Vec<_>, _>>().map_err(err)?
            } else {
                st.query_map([], mapper).map_err(err)?.collect::<Result<Vec<_>, _>>().map_err(err)?
            }
        };
        for (lib, book_id, path) in alias_keys {
            if book_id.is_empty() && (path.is_empty() || crate::node_id::is_hashed_node_id(&path)) {
                continue;
            }
            let b_opt = if book_id.is_empty() { None } else { Some(book_id.as_str()) };
            let Some(nid) = resolver(&lib, b_opt, &path).filter(|s| !s.is_empty()) else {
                continue;
            };
            if book_id.is_empty() && path == nid {
                continue;
            }
            Self::merge_alias_rows(&tx, &lib, &book_id, &path, &nid)?;
            updated += 1;
        }

        if only_lib.is_none() {
            tx.execute_batch(&format!("PRAGMA user_version = {};", SCHEMA_VERSION))
                .map_err(err)?;
        }
        tx.commit().map_err(err)?;
        Ok(updated)
    }

    /// Return distinct library IDs that still have potentially unmigrated rows in
    /// `node_props` or `node_alias` (e.g. from a library that was offline during
    /// initial startup migration).
    pub fn unmigrated_libs(&self) -> Vec<String> {
        self.unmigrated_libs_with_kind(|_| None)
    }

    /// Like `unmigrated_libs`, but uses each library's `kind` (`"notes"`, `"cbeta"`,
    /// `"folder"`, ...) so numeric `notes` IDs or canonical `cbeta` IDs are not
    /// mistaken for unmigrated paths while numeric folder names (e.g. `"2024"`)
    /// are still detected as unmigrated.
    pub fn unmigrated_libs_with_kind(&self, kind_of: impl Fn(&str) -> Option<String>) -> Vec<String> {
        let c = self.conn.lock().unwrap();
        let mut libs = std::collections::BTreeSet::new();
        for sql in [
            "SELECT DISTINCT lib, book_id, path FROM node_props",
            "SELECT DISTINCT lib, book_id, path FROM node_alias",
        ] {
            let Ok(mut st) = c.prepare(sql) else { continue };
            let Ok(rows) = st.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            }) else {
                continue;
            };
            for row in rows.flatten() {
                let (lib, book_id, path) = row;
                if !book_id.is_empty() {
                    libs.insert(lib);
                    continue;
                }
                if path.is_empty() || crate::node_id::is_hashed_node_id(&path) {
                    continue;
                }
                let kind = kind_of(&lib);
                if kind.as_deref() == Some("notes") && path.chars().all(|ch| ch.is_ascii_digit()) {
                    continue;
                }
                if kind.as_deref() == Some("cbeta")
                    && (path.starts_with("nav_")
                        || crate::node_id::cbeta_volume_path(&path).is_some()
                        || !path.contains('/'))
                {
                    continue;
                }
                libs.insert(lib);
            }
        }
        libs.into_iter().collect()
    }

    /// The properties set on one node (not those of its ancestors).
    pub fn get(&self, lib: &str, book_id: Option<&str>, path: &str) -> Result<Dims, String> {
        let c = self.conn.lock().unwrap();
        let mut st = c
            .prepare("SELECT dim, value FROM node_props WHERE lib = ?1 AND book_id = ?2 AND path = ?3 ORDER BY dim, pos")
            .map_err(err)?;
        let rows = st
            .query_map(params![lib, book_id.unwrap_or(""), path], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(err)?;
        let mut out = Dims::new();
        for r in rows {
            let (dim, value) = r.map_err(err)?;
            let list = out.entry(dim).or_default();
            if !value.is_empty() {
                list.push(value); // an empty value only marks "set to nothing"
            }
        }
        Ok(out)
    }

    /// Replace the properties of a node (no dimensions: forget the node).
    pub fn set(&self, lib: &str, book_id: Option<&str>, path: &str, dims: &Dims) -> Result<(), String> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction().map_err(err)?;
        Self::set_in_tx(&tx, lib, book_id.unwrap_or(""), path, dims)?;
        tx.commit().map_err(err)
    }

    fn set_in_tx(tx: &Connection, lib: &str, book: &str, path: &str, dims: &Dims) -> Result<(), String> {
        let dims = clean(dims);
        tx.execute("DELETE FROM node_props WHERE lib = ?1 AND book_id = ?2 AND path = ?3", params![lib, book, path]).map_err(err)?;
        for (dim, values) in &dims {
            if values.is_empty() {
                tx.execute("INSERT INTO node_props VALUES (?1, ?2, ?3, ?4, 0, '')", params![lib, book, path, dim]).map_err(err)?;
            }
            for (i, v) in values.iter().enumerate() {
                tx.execute("INSERT INTO node_props VALUES (?1, ?2, ?3, ?4, ?5, ?6)", params![lib, book, path, dim, i as i64, v]).map_err(err)?;
            }
        }
        Ok(())
    }

    /// The other names of a node (not inherited, not a facet: they are found by the title quick search).
    pub fn aliases(&self, lib: &str, book_id: Option<&str>, path: &str) -> Result<Vec<String>, String> {
        let c = self.conn.lock().unwrap();
        let mut st = c.prepare("SELECT alias FROM node_alias WHERE lib = ?1 AND book_id = ?2 AND path = ?3 ORDER BY pos").map_err(err)?;
        let rows = st.query_map(params![lib, book_id.unwrap_or(""), path], |r| r.get::<_, String>(0)).map_err(err)?;
        rows.collect::<Result<_, _>>().map_err(err)
    }

    /// Replace the other names of a node (trimmed, no empty ones, no duplicates).
    pub fn set_aliases(&self, lib: &str, book_id: Option<&str>, path: &str, names: &[String]) -> Result<(), String> {
        let mut list: Vec<&str> = Vec::new();
        for n in names.iter().map(|n| n.trim()).filter(|n| !n.is_empty()) {
            if !list.contains(&n) {
                list.push(n);
            }
        }
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction().map_err(err)?;
        let book = book_id.unwrap_or("");
        tx.execute("DELETE FROM node_alias WHERE lib = ?1 AND book_id = ?2 AND path = ?3", params![lib, book, path]).map_err(err)?;
        for (i, n) in list.iter().enumerate() {
            tx.execute("INSERT INTO node_alias VALUES (?1, ?2, ?3, ?4, ?5)", params![lib, book, path, i as i64, n]).map_err(err)?;
        }
        tx.commit().map_err(err)
    }

    /// Every node of a library that has other names: (book id, path) -> names.
    pub fn all_aliases(&self, lib: &str) -> Result<std::collections::HashMap<(String, String), Vec<String>>, String> {
        let c = self.conn.lock().unwrap();
        let mut st = c.prepare("SELECT book_id, path, alias FROM node_alias WHERE lib = ?1 ORDER BY book_id, path, pos").map_err(err)?;
        let rows = st.query_map(params![lib], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))).map_err(err)?;
        let mut map = std::collections::HashMap::new();
        for r in rows {
            let (b, p, a) = r.map_err(err)?;
            map.entry((b, p)).or_insert_with(Vec::new).push(a);
        }
        Ok(map)
    }

    /// Every node of a library that has properties: (book id, path, dims).
    pub fn all(&self, lib: &str) -> Result<Vec<(String, String, Dims)>, String> {
        let c = self.conn.lock().unwrap();
        let mut st = c
            .prepare("SELECT book_id, path, dim, value FROM node_props WHERE lib = ?1 ORDER BY book_id, path, dim, pos")
            .map_err(err)?;
        let rows = st
            .query_map(params![lib], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?)))
            .map_err(err)?;
        let mut map: BTreeMap<(String, String), Dims> = BTreeMap::new();
        for r in rows {
            let (b, p, dim, value) = r.map_err(err)?;
            let list = map.entry((b, p)).or_default().entry(dim).or_default();
            if !value.is_empty() {
                list.push(value);
            }
        }
        Ok(map.into_iter().map(|((b, p), d)| (b, p, d)).collect())
    }

    /// Forget the properties of notes that are gone (`path` = the note id).
    pub fn remove_nodes(&self, lib: &str, paths: &[String]) -> Result<(), String> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction().map_err(err)?;
        for p in paths {
            tx.execute("DELETE FROM node_props WHERE lib = ?1 AND book_id = '' AND path = ?2", params![lib, p]).map_err(err)?;
            tx.execute("DELETE FROM node_alias WHERE lib = ?1 AND book_id = '' AND path = ?2", params![lib, p]).map_err(err)?;
        }
        tx.commit().map_err(err)
    }

    /// A document or folder was renamed or moved (`from`, `to`: paths in the
    /// library): its properties, and those of everything below it, follow.
    pub fn rekey(&self, lib: &str, from: &str, to: &str) -> Result<(), String> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction().map_err(err)?;
        let prefix_len = from.chars().count() as i64 + 1;
        tx.execute(
            "UPDATE OR REPLACE node_props SET path = ?3 || substr(path, ?4)
             WHERE lib = ?1 AND book_id = '' AND (path = ?2 OR substr(path, 1, ?4) = ?2 || '/')",
            params![lib, from, to, prefix_len],
        )
        .map_err(err)?;
        tx.execute(
            "UPDATE OR REPLACE node_alias SET path = ?3 || substr(path, ?4)
             WHERE lib = ?1 AND book_id = '' AND (path = ?2 OR substr(path, 1, ?4) = ?2 || '/')",
            params![lib, from, to, prefix_len],
        )
        .map_err(err)?;
        tx.commit().map_err(err)
    }

    /// Replace everything a library has by `entries` (book id, path, dims).
    pub fn replace_lib(&self, lib: &str, entries: &[(String, String, Dims)]) -> Result<(), String> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction().map_err(err)?;
        tx.execute("DELETE FROM node_props WHERE lib = ?1", params![lib]).map_err(err)?;
        for (b, p, d) in entries {
            Self::set_in_tx(&tx, lib, b, p, d)?;
        }
        tx.commit().map_err(err)
    }

    pub fn remove_lib(&self, lib: &str) -> Result<(), String> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction().map_err(err)?;
        tx.execute("DELETE FROM node_props WHERE lib = ?1", params![lib]).map_err(err)?;
        tx.execute("DELETE FROM node_alias WHERE lib = ?1", params![lib]).map_err(err)?;
        tx.commit().map_err(err)
    }

    /// Whether any property or alias record exists for `lib`.
    pub fn has_lib(&self, lib: &str) -> Result<bool, String> {
        let c = self.conn.lock().unwrap();
        let exists: i64 = c
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM node_props WHERE lib = ?1)
                     OR EXISTS(SELECT 1 FROM node_alias WHERE lib = ?1)",
                params![lib],
                |r| r.get(0),
            )
            .map_err(err)?;
        Ok(exists != 0)
    }

    /// Re-associate all properties and aliases from `old_lib` to `new_lib`.
    /// Fails without overwriting if a conflicting record already exists under `new_lib`.
    pub fn rekey_lib(&self, old_lib: &str, new_lib: &str) -> Result<(), String> {
        if old_lib == new_lib {
            return Ok(());
        }
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction().map_err(err)?;
        tx.execute(
            "UPDATE node_props SET lib = ?2 WHERE lib = ?1",
            params![old_lib, new_lib],
        )
        .map_err(err)?;
        tx.execute(
            "UPDATE node_alias SET lib = ?2 WHERE lib = ?1",
            params![old_lib, new_lib],
        )
        .map_err(err)?;
        tx.commit().map_err(err)
    }

    /// The properties of a library, ready to be put into index documents.
    pub fn overlay(&self, lib: &str) -> Result<Overlay, String> {
        Ok(Overlay {
            map: self.all(lib)?.into_iter().map(|(b, p, d)| ((b, p), d)).collect(),
            aliases: self.all_aliases(lib)?,
            nav: HashMap::new(),
        })
    }
}

/// The properties of one library, looked up while its documents are indexed.
#[derive(Debug, Clone, Default)]
pub struct Overlay {
    map: HashMap<(String, String), Dims>,
    aliases: HashMap<(String, String), Vec<String>>,
    nav: HashMap<String, Vec<(String, String)>>,
}

impl Overlay {
    pub fn folder_properties(&self) -> BTreeMap<String, Dims> {
        self.map.iter().filter(|((book, _), _)| book.is_empty())
            .map(|((_, path), dims)| (path.clone(), dims.clone())).collect()
    }

    pub fn has_nav_properties(&self) -> bool {
        self.map.keys().any(|(book, path)| {
            book.is_empty() && (path.starts_with("@nav/") || path.starts_with("nav_"))
        })
    }

    pub fn set_nav_ancestors(&mut self, nav: HashMap<String, Vec<(String, String)>>) { self.nav = nav; }
    pub fn nav_ancestors(&self, id: &str) -> Vec<(String, String)> { self.nav.get(id).cloned().unwrap_or_default() }
    pub fn is_empty(&self) -> bool {
        self.map.is_empty() && self.aliases.is_empty()
    }

    /// Expand `("", node_id)` entries in `map` and `aliases` into their resolved
    /// `(book_id, path)` lookup keys so indexing, folder inheritance, snapshot
    /// property diffing, and alias search match documents uniformly.
    pub fn expand_node_ids(&mut self, resolver: impl Fn(&str) -> Option<(String, String)>) {
        let map_extra: Vec<((String, String), Dims)> = self
            .map
            .iter()
            .filter(|((b, p), _)| b.is_empty() && !p.is_empty())
            .filter_map(|((_, nid), dims)| {
                let target = resolver(nid)?;
                if target.0.is_empty() && target.1 == *nid {
                    return None;
                }
                Some((target, dims.clone()))
            })
            .collect();
        for (k, dims) in map_extra {
            let entry = self.map.entry(k).or_default();
            for (dim, vals) in dims {
                entry.entry(dim).or_insert(vals);
            }
        }

        let alias_extra: Vec<((String, String), Vec<String>)> = self
            .aliases
            .iter()
            .filter(|((b, p), _)| b.is_empty() && !p.is_empty())
            .filter_map(|((_, nid), names)| {
                let target = resolver(nid)?;
                if target.0.is_empty() && target.1 == *nid {
                    return None;
                }
                Some((target, names.clone()))
            })
            .collect();
        for (k, names) in alias_extra {
            let entry = self.aliases.entry(k).or_default();
            for n in names {
                if !entry.contains(&n) {
                    entry.push(n);
                }
            }
        }
    }

    pub(crate) fn folder_at(&self, path: &str) -> Option<&Dims> {
        self.map.get(&(String::new(), path.to_owned()))
    }

    /// What applies to a document: the properties of its nodes, from the top
    /// down (`keys`, itself last); a lower node replaces a higher one.
    pub fn merged(&self, keys: &[(String, String)]) -> Dims {
        let mut out = Dims::new();
        let root = (String::new(), String::new());
        for k in std::iter::once(&root).chain(keys.iter()) {
            if let Some(d) = self.map.get(k) {
                for (dim, v) in d {
                    out.insert(dim.clone(), v.clone());
                }
            }
        }
        out
    }

    /// Append any aliases from `self.aliases` matching the document's ancestor/self keys.
    pub fn apply_aliases(&self, doc: &mut IndexDoc) {
        if self.aliases.is_empty() {
            return;
        }
        let lookup = if doc.keys.iter().any(|(book, _)| !book.is_empty()) { &doc.book } else { &doc.path };
        let mut keys = self.nav.get(lookup).cloned().unwrap_or_default();
        keys.extend(doc.keys.iter().cloned());
        let root = (String::new(), String::new());
        for k in std::iter::once(&root).chain(keys.iter()) {
            if let Some(names) = self.aliases.get(k) {
                for name in names {
                    let trimmed = name.trim();
                    if !trimmed.is_empty() && !doc.aliases.iter().any(|x| x == trimmed) {
                        doc.aliases.push(trimmed.to_string());
                    }
                }
            }
        }
    }

    /// Put the properties into the document's facets and aliases into the document.
    pub fn apply(&self, doc: &mut IndexDoc) {
        self.apply_aliases(doc);
        if self.map.is_empty() {
            return;
        }
        let lookup = if doc.keys.iter().any(|(book, _)| !book.is_empty()) { &doc.book } else { &doc.path };
        let mut keys = self.nav.get(lookup).cloned().unwrap_or_default();
        keys.extend(doc.keys.iter().cloned());
        apply_index_dims(doc, self.merged(&keys));
    }
}

pub(crate) fn apply_index_dims(doc: &mut IndexDoc, dims: Dims) {
    for (dim, values) in dims {
        if dim == "index_content" {
            if values.first().is_some_and(|v| v == "off") { doc.text.clear(); }
            continue;
        }
        if dim == "is_chapter" {
            continue;
        }
        doc.facets.retain(|f| f.first().map(String::as_str) != Some(dim.as_str()));
        for v in values {
            if let Some(p) = facet_path(&dim, &v) {
                doc.facets.push(p);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dims(list: &[(&str, &[&str])]) -> Dims {
        list.iter().map(|(d, v)| (d.to_string(), v.iter().map(|s| s.to_string()).collect())).collect()
    }

    #[test]
    fn aliases_are_kept_per_node_and_follow_a_move() {
        let p = Props::memory().unwrap();
        p.set_aliases("f", None, "a/b.md", &[" 乙 ".into(), "".into(), "乙".into(), "丙".into()]).unwrap();
        assert_eq!(p.aliases("f", None, "a/b.md").unwrap(), vec!["乙", "丙"]);
        p.rekey("f", "a", "c").unwrap();
        assert_eq!(p.aliases("f", None, "c/b.md").unwrap(), vec!["乙", "丙"]);
        assert_eq!(p.all_aliases("f").unwrap().len(), 1);
        p.remove_nodes("f", &["c/b.md".to_string()]).unwrap();
        assert!(p.aliases("f", None, "c/b.md").unwrap().is_empty());
    }

    #[test]
    fn stores_replaces_and_forgets() {
        let p = Props::memory().unwrap();
        p.set("cbeta", Some("T0262"), "", &dims(&[("period", &["唐"]), ("person", &["鳩摩羅什", " 鳩摩羅什", "  "])])).unwrap();
        assert_eq!(p.get("cbeta", Some("T0262"), "").unwrap(), dims(&[("period", &["唐"]), ("person", &["鳩摩羅什"])]));
        // an empty list is kept: "set to nothing"
        p.set("cbeta", Some("T0262"), "", &dims(&[("period", &[])])).unwrap();
        assert_eq!(p.get("cbeta", Some("T0262"), "").unwrap(), dims(&[("period", &[])]));
        assert_eq!(p.all("cbeta").unwrap().len(), 1);
        p.set("cbeta", Some("T0262"), "", &Dims::new()).unwrap();
        assert!(p.all("cbeta").unwrap().is_empty());
        // two levels accept the full-width colon
        p.set("n", None, "3", &dims(&[("kind", &["论：经释"]), ("bulei", &["A > B"])])).unwrap();
        assert_eq!(p.get("n", None, "3").unwrap(), dims(&[("bulei", &["A/B"]), ("kind", &["论/经释"])]));
        p.remove_nodes("n", &["3".into()]).unwrap();
        assert!(p.get("n", None, "3").unwrap().is_empty());
    }

    #[test]
    fn overlay_replaces_a_dimension_and_inherits_down_the_tree() {
        let p = Props::memory().unwrap();
        p.set("f", None, "a", &dims(&[("period", &["宋"]), ("bulei", &["甲/乙"])])).unwrap();
        p.set("f", None, "a/b", &dims(&[("period", &[])])).unwrap();
        let o = p.overlay("f").unwrap();
        let mk = |rel: &str| {
            let mut keys = Vec::new();
            let mut cur = String::new();
            for part in rel.split('/') {
                if !cur.is_empty() {
                    cur.push('/');
                }
                cur.push_str(part);
                keys.push((String::new(), cur.clone()));
            }
            IndexDoc {
                path: rel.into(),
                book: "b".into(),
                juan: 0,
                title: "t".into(),
                text: "x".into(),
                facets: vec![vec!["period".into(), "唐".into()], vec!["kind".into(), "txt".into()]],
                keys,
                aliases: Vec::new(),
            }
        };
        let mut d = mk("a/x.txt");
        o.apply(&mut d);
        assert!(d.facets.contains(&vec!["period".to_string(), "宋".to_string()]));
        assert!(!d.facets.contains(&vec!["period".to_string(), "唐".to_string()]));
        assert!(d.facets.contains(&vec!["bulei".to_string(), "甲".to_string(), "乙".to_string()]));
        assert!(d.facets.contains(&vec!["kind".to_string(), "txt".to_string()])); // not set: kept
        // the nearest node wins: no period at all below a/b
        let mut d = mk("a/b/y.txt");
        o.apply(&mut d);
        assert!(!d.facets.iter().any(|f| f[0] == "period"));
        assert_eq!(dims_of(&d.facets).get("bulei").unwrap(), &vec!["甲/乙".to_string()]);
    }

    #[test]
    fn rekey_node_id_merges_conflicting_props_and_aliases_without_data_loss() {
        let props = Props::memory().unwrap();
        let mut old_dims = Dims::new();
        old_dims.insert("person".into(), vec!["玄奘".into(), "窥基".into()]);
        props.set_by_id("lib", "n_old", &old_dims).unwrap();
        props.set_aliases_by_id("lib", "n_old", &["旧别名".into()]).unwrap();

        let mut new_dims = Dims::new();
        new_dims.insert("person".into(), vec!["鸠摩罗什".into()]);
        props.set_by_id("lib", "n_new", &new_dims).unwrap();
        props.set_aliases_by_id("lib", "n_new", &["新别名".into()]).unwrap();

        props.rekey_node_id("lib", "n_old", "n_new").unwrap();

        let merged_dims = props.get_by_id("lib", "n_new").unwrap();
        assert_eq!(
            merged_dims.get("person"),
            Some(&vec!["鸠摩罗什".to_string(), "玄奘".to_string(), "窥基".to_string()])
        );
        assert_eq!(
            props.aliases_by_id("lib", "n_new").unwrap(),
            vec!["新别名".to_string(), "旧别名".to_string()]
        );
        assert!(props.get_by_id("lib", "n_old").unwrap().is_empty());
        assert!(props.aliases_by_id("lib", "n_old").unwrap().is_empty());
    }
}
