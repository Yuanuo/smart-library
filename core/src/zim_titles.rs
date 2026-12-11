//! Disk-backed SQLite title index for large ZIM archives (e.g. Wikipedia).
//!
//! Built once during binding (or on first demand) by streaming the ZIM entry
//! table without holding every entry or title in RAM. Serves:
//! - prefix & substring title quick search (`search`)
//! - exact script-folded book-reference lookup (`exact_matches`)
//! - `node_id -> path` reverse lookup (`path_for_node_id`)

use crate::analyzer::match_key;
use crate::node_id::derived_zim_id;
use crate::titles::Rank;
use crate::zim::Zim;
use rusqlite::{params, Connection, OpenFlags};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

const SCHEMA_VERSION: &str = "2";

pub struct ZimTitleStore {
    conn: Mutex<Connection>,
    count: usize,
}

fn fold(s: &str) -> String {
    match_key(s).into_iter().collect()
}

/// Exclusive upper bound for UTF-8 byte-order prefix range query `folded >= prefix AND folded < upper`.
fn next_prefix(prefix: &str) -> Option<String> {
    let mut chars: Vec<char> = prefix.chars().collect();
    while let Some(c) = chars.pop() {
        if let Some(next) = char::from_u32(c as u32 + 1) {
            chars.push(next);
            return Some(chars.into_iter().collect());
        }
    }
    None
}

impl ZimTitleStore {
    /// Stream HTML article entries from `zim_path` and atomically write a
    /// SQLite title index to `db_path`.
    pub fn build_from_zim(
        zim_path: &Path,
        db_path: &Path,
        stamp: &str,
        progress: impl FnMut(usize, usize) -> bool,
    ) -> Result<Self, String> {
        Self::build_from_zim_checked(zim_path, db_path, stamp, progress, || true)
    }

    /// Stream HTML article entries from `zim_path` and atomically write a
    /// SQLite title index to `db_path`, checking `should_commit` before
    /// creating the destination directory and before committing the final file.
    pub fn build_from_zim_checked(
        zim_path: &Path,
        db_path: &Path,
        stamp: &str,
        progress: impl FnMut(usize, usize) -> bool,
        mut should_commit: impl FnMut() -> bool,
    ) -> Result<Self, String> {
        if !should_commit() {
            return Err("已取消".to_string());
        }
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let stem = db_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("titles");
        let tmp = db_path.with_file_name(format!("{stem}.{}.{seq}.db.tmp", std::process::id()));
        let _ = std::fs::remove_file(&tmp);

        let build_res = (|| -> Result<usize, String> {
            let mut conn = Connection::open(&tmp).map_err(|e| e.to_string())?;
            conn.execute_batch(
                "PRAGMA journal_mode = OFF;
                 PRAGMA synchronous = OFF;
                 PRAGMA temp_store = MEMORY;
                 CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE titles (
                     id INTEGER PRIMARY KEY,
                     path TEXT NOT NULL,
                     title TEXT NOT NULL,
                     folded TEXT NOT NULL,
                     node_id TEXT NOT NULL,
                     py_full TEXT NOT NULL,
                     py_init TEXT NOT NULL
                 );",
            )
            .map_err(|e| e.to_string())?;

            let mut count: usize = 0;
            {
                let tx = conn.transaction().map_err(|e| e.to_string())?;
                {
                    let mut stmt = tx
                        .prepare_cached(
                            "INSERT INTO titles (path, title, folded, node_id, py_full, py_init) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                        )
                        .map_err(|e| e.to_string())?;
                    Zim::scan_entries_with(zim_path, progress, |_idx, entry| {
                        if !entry.is_html_article() {
                            return Ok(());
                        }
                        let path = format!("{}/{}", entry.namespace as char, entry.path);
                        let folded = fold(&entry.title);
                        let node_id = derived_zim_id(&entry.path);
                        let (py_full, py_init) = crate::pinyin::pinyin_key(&entry.title);
                        stmt.execute(params![path, entry.title, folded, node_id, py_full, py_init])
                            .map_err(|e| e.to_string())?;
                        count += 1;
                        Ok(())
                    })?;
                }
                tx.execute(
                    "INSERT INTO meta (key, value) VALUES ('schema_version', ?1), ('stamp', ?2), ('count', ?3)",
                    params![SCHEMA_VERSION, stamp, count.to_string()],
                )
                .map_err(|e| e.to_string())?;
                tx.commit().map_err(|e| e.to_string())?;
            }

            conn.execute_batch(
                "CREATE INDEX idx_titles_folded ON titles(folded);
                 CREATE INDEX idx_titles_node_id ON titles(node_id);",
            )
            .map_err(|e| e.to_string())?;
            Ok(count)
        })();

        match build_res {
            Ok(_count) => {
                if !should_commit() {
                    let _ = std::fs::remove_file(&tmp);
                    return Err("已取消".to_string());
                }
                // If another concurrent builder already produced a valid DB for this stamp,
                // keep it and discard our temporary file instead of clobbering an open handle.
                if let Some(existing) = Self::open_if_valid(db_path, stamp) {
                    let _ = std::fs::remove_file(&tmp);
                    return Ok(existing);
                }
                // On Windows `rename` fails if the destination already exists.
                let _ = std::fs::remove_file(db_path);
                if let Err(e) = std::fs::rename(&tmp, db_path) {
                    let _ = std::fs::remove_file(&tmp);
                    if let Some(existing) = Self::open_if_valid(db_path, stamp) {
                        return Ok(existing);
                    }
                    return Err(e.to_string());
                }
                Self::open_if_valid(db_path, stamp)
                    .ok_or_else(|| "无法重新打开刚生成的 ZIM 标题索引".to_string())
            }
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                Err(e)
            }
        }
    }

    /// Open an existing `titles.db` read-only if its schema version and `stamp` match.
    pub fn open_if_valid(db_path: &Path, expected_stamp: &str) -> Option<Self> {
        if !db_path.is_file() {
            return None;
        }
        let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
        let schema: String = conn
            .query_row("SELECT value FROM meta WHERE key = 'schema_version'", [], |r| r.get(0))
            .ok()?;
        if schema != SCHEMA_VERSION {
            return None;
        }
        let stamp: String = conn
            .query_row("SELECT value FROM meta WHERE key = 'stamp'", [], |r| r.get(0))
            .ok()?;
        if stamp != expected_stamp {
            return None;
        }
        let count: usize = conn
            .query_row("SELECT value FROM meta WHERE key = 'count'", [], |r| r.get(0))
            .ok()
            .and_then(|s: String| s.parse().ok())
            .unwrap_or(0);
        Some(Self {
            conn: Mutex::new(conn),
            count,
        })
    }

    pub fn count(&self) -> usize {
        self.count
    }

    /// Reverse lookup `node_id -> "{ns}/{path}"` via `idx_titles_node_id`.
    pub fn path_for_node_id(&self, node_id: &str) -> Option<String> {
        let conn = self.conn.lock().ok()?;
        conn.query_row(
            "SELECT path FROM titles WHERE node_id = ?1 LIMIT 1",
            params![node_id],
            |r| r.get(0),
        )
        .ok()
    }

    /// Exact script-folded title lookup for book-reference linking (`resolve_book_refs`).
    /// Returns `(path, title)` pairs.
    pub fn exact_matches(&self, raw_title: &str) -> Vec<(String, String)> {
        let k = fold(raw_title);
        if k.is_empty() {
            return Vec::new();
        }
        let Ok(conn) = self.conn.lock() else {
            return Vec::new();
        };
        let Ok(mut stmt) = conn.prepare_cached(
            "SELECT path, title FROM titles WHERE folded = ?1 LIMIT 20",
        ) else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map(params![k], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) else {
            return Vec::new();
        };
        rows.flatten().collect()
    }

    /// Quick title search against the SQLite store.
    /// Returns `(matched_count, ranked_hits)` where each hit is `(Rank, path, title)`.
    pub fn search(
        &self,
        words: &[String],
        aliases: &HashMap<(String, String), Vec<String>>,
        limit: usize,
    ) -> (usize, Vec<(Rank, String, String)>) {
        self.search_with_pinyin(words, aliases, limit, false)
    }

    /// Quick title search against the SQLite store, optionally matching ASCII
    /// keywords against stored full/initial pinyin keys.
    /// Returns `(matched_count, ranked_hits)` where each hit is `(Rank, path, title)`.
    pub fn search_with_pinyin(
        &self,
        words: &[String],
        aliases: &HashMap<(String, String), Vec<String>>,
        limit: usize,
        use_pinyin: bool,
    ) -> (usize, Vec<(Rank, String, String)>) {
        let Ok(conn) = self.conn.lock() else {
            return (0, Vec::new());
        };
        if words.is_empty() {
            let mut out = Vec::new();
            if let Ok(mut stmt) = conn.prepare_cached(
                "SELECT path, title FROM titles ORDER BY id LIMIT ?1",
            ) {
                if let Ok(rows) = stmt.query_map(params![limit as i64], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                }) {
                    for (path, title) in rows.flatten() {
                        let rank = Rank {
                            pinyin: 0,
                            tier: 0,
                            kind: 0,
                            inexact: 1,
                            len: title.chars().count() as u32,
                        };
                        out.push((rank, path, title));
                    }
                }
            }
            return (self.count, out);
        }

        let first = &words[0];
        let rest = &words[1..];
        let is_py_word = |w: &str| !w.is_empty() && w.bytes().all(|b| b.is_ascii_alphabetic());
        let any_py_word = use_pinyin && words.iter().any(|w| is_py_word(w));
        let mut seen_ids: HashSet<i64> = HashSet::new();
        let mut hits: Vec<(Rank, i64, String, String)> = Vec::new();

        // Build a parameterized SQL predicate applying ALL keywords before any LIMIT
        // so multi-word queries never miss matches regardless of keyword order, and
        // count the exact total match count across the entire table.
        let mut all_cond_parts: Vec<String> = Vec::with_capacity(words.len());
        let mut text_cond_parts: Vec<String> = Vec::with_capacity(words.len());
        for (idx, w) in words.iter().enumerate() {
            let k = idx + 1;
            text_cond_parts.push(format!("instr(folded, ?{k}) > 0"));
            if use_pinyin && is_py_word(w) {
                all_cond_parts.push(format!(
                    "(instr(folded, ?{k}) > 0 OR instr(py_full, ?{k}) > 0 OR instr(py_init, ?{k}) > 0)"
                ));
            } else {
                all_cond_parts.push(format!("instr(folded, ?{k}) > 0"));
            }
        }
        let all_cond = all_cond_parts.join(" AND ");
        let text_cond = text_cond_parts.join(" AND ");
        let word_params: Vec<&dyn rusqlite::ToSql> =
            words.iter().map(|w| w as &dyn rusqlite::ToSql).collect();

        let count_sql = format!("SELECT COUNT(*) FROM titles WHERE {all_cond}");
        let db_total: usize = conn
            .prepare(&count_sql)
            .ok()
            .and_then(|mut stmt| {
                stmt.query_row(word_params.as_slice(), |r| r.get::<_, i64>(0))
                    .ok()
            })
            .unwrap_or(0)
            .max(0) as usize;

        if db_total > 0 && limit > 0 {
            let upper = next_prefix(first);

            if any_py_word {
                // Single globally-ranked SQL query matching Rust's `Rank { pinyin, tier, inexact, len } + id`
                // so pagination (`limit = 1`, `limit = 2`, ...) is strictly monotonic and never reorders
                // earlier hits when loading more.
                let lim_i64 = limit as i64;
                let (tier_expr, limit_idx) = if upper.is_some() {
                    (
                        format!("CASE WHEN (folded >= ?1 AND folded < ?{}) THEN 0 ELSE 1 END", words.len() + 1),
                        words.len() + 2,
                    )
                } else {
                    ("1".to_string(), words.len() + 1)
                };
                let exact_expr = if rest.is_empty() {
                    "CASE WHEN folded = ?1 THEN 0 ELSE 1 END"
                } else {
                    "1"
                };
                let sql = format!(
                    "SELECT id, path, title, folded FROM titles WHERE {all_cond} \
                     ORDER BY CASE WHEN ({text_cond}) THEN 0 ELSE 1 END, {tier_expr}, {exact_expr}, length(folded), id \
                     LIMIT ?{limit_idx}"
                );
                let mut params_vec: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(words.len() + 2);
                for w in words {
                    params_vec.push(w);
                }
                if let Some(ref u) = upper {
                    params_vec.push(u);
                }
                params_vec.push(&lim_i64);
                if let Ok(mut stmt) = conn.prepare(&sql) {
                    if let Ok(rows) = stmt.query_map(params_vec.as_slice(), |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                        ))
                    }) {
                        for (id, path, title, folded) in rows.flatten() {
                            seen_ids.insert(id);
                            let used_py = !words.iter().all(|w| folded.contains(w.as_str()));
                            let tier = u8::from(!folded.starts_with(first.as_str()));
                            let inexact = u8::from(!(rest.is_empty() && folded == *first));
                            let rank = Rank {
                                pinyin: u8::from(used_py),
                                tier,
                                kind: 0,
                                inexact,
                                len: folded.chars().count() as u32,
                            };
                            hits.push((rank, id, path, title));
                        }
                    }
                }
            } else {
                // 1. Fast B-tree prefix scan on `folded` for the first keyword, with ALL
                // remaining keywords filtered inside SQL before LIMIT.
                if let Some(ref upper) = upper {
                    let mut cond = String::from("folded >= ?1 AND folded < ?2");
                    for i in 0..rest.len() {
                        cond.push_str(&format!(" AND instr(folded, ?{}) > 0", i + 3));
                    }
                    let limit_idx = rest.len() + 3;
                    let order_sql = if rest.is_empty() {
                        "CASE WHEN folded = ?1 THEN 0 ELSE 1 END, length(folded), id"
                    } else {
                        "length(folded), id"
                    };
                    let sql = format!(
                        "SELECT id, path, title, folded FROM titles WHERE {cond} ORDER BY {order_sql} LIMIT ?{limit_idx}"
                    );
                    let lim_i64 = limit as i64;
                    let mut params_vec: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(rest.len() + 3);
                    params_vec.push(first);
                    params_vec.push(upper);
                    for w in rest {
                        params_vec.push(w);
                    }
                    params_vec.push(&lim_i64);
                    if let Ok(mut stmt) = conn.prepare(&sql) {
                        if let Ok(rows) = stmt.query_map(params_vec.as_slice(), |r| {
                            Ok((
                                r.get::<_, i64>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, String>(2)?,
                                r.get::<_, String>(3)?,
                            ))
                        }) {
                            for (id, path, title, folded) in rows.flatten() {
                                seen_ids.insert(id);
                                let inexact = u8::from(!(rest.is_empty() && folded == *first));
                                let rank = Rank {
                                    pinyin: 0,
                                    tier: 0,
                                    kind: 0,
                                    inexact,
                                    len: folded.chars().count() as u32,
                                };
                                hits.push((rank, id, path, title));
                            }
                        }
                    }
                }

                // 2. If prefix matches are fewer than `limit`, fetch remaining non-prefix matches
                // with ALL keywords applied inside SQL before LIMIT.
                if hits.len() < limit {
                    let need = (limit - hits.len()) as i64;
                    let (cond, limit_idx) = if upper.is_some() {
                        (
                            format!("{all_cond} AND NOT (folded >= ?1 AND folded < ?{})", words.len() + 1),
                            words.len() + 2,
                        )
                    } else {
                        (all_cond.clone(), words.len() + 1)
                    };
                    let sql = format!(
                        "SELECT id, path, title, folded FROM titles WHERE {cond} ORDER BY length(folded), id LIMIT ?{limit_idx}"
                    );
                    let mut params_vec: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(words.len() + 2);
                    for w in words {
                        params_vec.push(w);
                    }
                    if let Some(ref u) = upper {
                        params_vec.push(u);
                    }
                    params_vec.push(&need);
                    if let Ok(mut stmt) = conn.prepare(&sql) {
                        if let Ok(rows) = stmt.query_map(params_vec.as_slice(), |r| {
                            Ok((
                                r.get::<_, i64>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, String>(2)?,
                                r.get::<_, String>(3)?,
                            ))
                        }) {
                            for (id, path, title, folded) in rows.flatten() {
                                if seen_ids.contains(&id) {
                                    continue;
                                }
                                seen_ids.insert(id);
                                let tier = u8::from(!folded.starts_with(first.as_str()));
                                let inexact = u8::from(!(rest.is_empty() && folded == *first));
                                let rank = Rank {
                                    pinyin: 0,
                                    tier,
                                    kind: 0,
                                    inexact,
                                    len: folded.chars().count() as u32,
                                };
                                hits.push((rank, id, path, title));
                            }
                        }
                    }
                }
            }
        }

        // 3. Also check user-defined aliases (tiny in-memory map).
        let mut alias_extra = 0usize;
        if !aliases.is_empty() {
            let seen_paths: HashSet<String> = hits.iter().map(|(_, _, p, _)| p.clone()).collect();
            let path_check_sql = format!(
                "SELECT 1 FROM titles WHERE path = ?{} AND {all_cond} LIMIT 1",
                words.len() + 1
            );
            for ((_, path), names) in aliases {
                if path.is_empty() || seen_paths.contains(path) {
                    continue;
                }
                for name in names {
                    let f = fold(name);
                    let py_pair = if any_py_word { Some(crate::pinyin::pinyin_key(name)) } else { None };
                    let mut used_py = false;
                    let matched = words.iter().all(|w| {
                        if f.contains(w.as_str()) {
                            return true;
                        }
                        if let Some((ref pf, ref pi)) = py_pair {
                            if is_py_word(w) && (pf.contains(w.as_str()) || pi.contains(w.as_str())) {
                                used_py = true;
                                return true;
                            }
                        }
                        false
                    });
                    if matched {
                        let already_in_db = conn
                            .prepare(&path_check_sql)
                            .ok()
                            .and_then(|mut stmt| {
                                let mut p: Vec<&dyn rusqlite::ToSql> =
                                    Vec::with_capacity(words.len() + 1);
                                for w in words {
                                    p.push(w);
                                }
                                p.push(path);
                                stmt.query_row(p.as_slice(), |r| r.get::<_, i64>(0)).ok()
                            })
                            .is_some();
                        if !already_in_db {
                            alias_extra += 1;
                            let tier = u8::from(!f.starts_with(first.as_str()));
                            let inexact = u8::from(!(rest.is_empty() && f == *first));
                            let rank = Rank {
                                pinyin: u8::from(used_py),
                                tier,
                                kind: 0,
                                inexact,
                                len: f.chars().count() as u32,
                            };
                            let title = conn
                                .query_row(
                                    "SELECT title FROM titles WHERE path = ?1 LIMIT 1",
                                    params![path],
                                    |r| r.get::<_, String>(0),
                                )
                                .unwrap_or_else(|_| name.clone());
                            hits.push((rank, i64::MAX, path.clone(), title));
                        }
                        break;
                    }
                }
            }
        }

        hits.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let total = db_total + alias_extra;
        hits.truncate(limit);
        let out = hits.into_iter().map(|(r, _, p, t)| (r, p, t)).collect();
        (total, out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_prefix_advances_last_char() {
        assert_eq!(next_prefix("abc"), Some("abd".into()));
        assert_eq!(next_prefix("佛"), Some(char::from_u32('佛' as u32 + 1).unwrap().to_string()));
        assert_eq!(next_prefix(""), None);
    }

    #[test]
    fn build_and_query_zim_title_store_against_real_zim() {
        let sample = Path::new(r"C:\Devx\smartlib-dd\wikiquote_zh_all_maxi_2021-11.zim");
        if !sample.is_file() {
            return;
        }
        let db = std::env::temp_dir().join(format!("sl-zim-titles-test-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db);

        let store = ZimTitleStore::build_from_zim(sample, &db, "test-stamp", |_, _| true).unwrap();
        assert!(store.count() > 1000);

        // Reopen with valid stamp succeeds; wrong stamp returns None.
        assert!(ZimTitleStore::open_if_valid(&db, "test-stamp").is_some());
        assert!(ZimTitleStore::open_if_valid(&db, "wrong-stamp").is_none());

        // Exact match & prefix search (traditional/simplified folded).
        let exact = store.exact_matches("中美贸易战");
        assert!(exact.is_empty() || !exact[0].0.is_empty());
        let (cnt, hits) = store.search(&[fold("中美")], &HashMap::new(), 10);
        assert!(cnt > 0 && !hits.is_empty());

        // Verify node_id reverse lookup matches lazy Zim binary search.
        let mut lazy = Zim::open_lazy(sample).unwrap();
        let first_path = &hits[0].1;
        let idx = lazy.entry_index(first_path).expect("lazy binary search must find article");
        let entry = lazy.get_entry(idx).unwrap();
        let nid = derived_zim_id(&entry.path);
        assert_eq!(store.path_for_node_id(&nid).as_deref(), Some(first_path.as_str()));

        drop(store);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn lazy_zim_opens_large_archive_instantly_and_reads_article() {
        let sample = Path::new(r"C:\Devx\smartlib-dd\wikihow_zh_maxi_2023-01.zim");
        if !sample.is_file() {
            return;
        }
        let info = Zim::probe(sample).unwrap();
        let t0 = std::time::Instant::now();
        let mut z = Zim::open_lazy(sample).unwrap();
        let open_ms = t0.elapsed().as_millis();
        eprintln!(
            "wikihow_zh_maxi_2023-01.zim: {} entries, {} clusters, open_lazy = {} ms",
            info.entries, info.clusters, open_ms
        );
        assert!(z.is_lazy());
        assert_eq!(z.entry_count(), info.entries);
        // Pick a middle entry, verify binary search round-trips to the exact same index.
        let mid = info.entries / 2;
        let e = z.get_entry(mid).unwrap();
        let full_path = format!("{}/{}", e.namespace as char, e.path);
        let t1 = std::time::Instant::now();
        let found = z.entry_index(&full_path);
        let lookup_us = t1.elapsed().as_micros();
        eprintln!("lazy binary search for {full_path}: idx={found:?} (expected {mid}) in {lookup_us} us");
        assert_eq!(found, Some(mid));
    }

    #[test]
    fn build_from_zim_checked_aborts_before_creating_parent_when_cancelled() {
        let tmp = std::env::temp_dir().join(format!(
            "sl-zim-titles-cancel-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let db = tmp.join("repo").join("titles.db");
        let res = ZimTitleStore::build_from_zim_checked(
            &tmp.join("nonexistent.zim"),
            &db,
            "stamp",
            |_, _| true,
            || false,
        );
        assert!(res.is_err());
        assert!(!tmp.join("repo").exists());
    }

    #[test]
    fn multi_word_search_and_full_total_never_drop_matches() {
        let tmp = std::env::temp_dir().join(format!(
            "sl-zim-titles-multiword-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let db = tmp.join("titles.db");
        {
            let mut conn = Connection::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE titles (
                     id INTEGER PRIMARY KEY,
                     path TEXT NOT NULL,
                     title TEXT NOT NULL,
                     folded TEXT NOT NULL,
                     node_id TEXT NOT NULL,
                     py_full TEXT NOT NULL,
                     py_init TEXT NOT NULL
                 );",
            )
            .unwrap();
            let tx = conn.transaction().unwrap();
            {
                let mut stmt = tx
                    .prepare("INSERT INTO titles (path, title, folded, node_id, py_full, py_init) VALUES (?1, ?2, ?3, ?4, ?5, ?6)")
                    .unwrap();
                for i in 0..3000usize {
                    let title = format!("如何完成测试条目{i:04}");
                    let path = format!("A/item_{i:04}");
                    let (pf, pi) = crate::pinyin::pinyin_key(&title);
                    stmt.execute(params![path, title, fold(&title), format!("n{i}"), pf, pi])
                        .unwrap();
                }
                let target = "如何齐步行军";
                let (pf, pi) = crate::pinyin::pinyin_key(target);
                stmt.execute(params!["A/march", target, fold(target), "nmarch", pf, pi])
                    .unwrap();
                for (path, title, nid) in [
                    ("A/py_prefix", "abc测试", "npy"),
                    ("A/text_nonprefix", "前abc ce", "ntext"),
                ] {
                    let (pf, pi) = crate::pinyin::pinyin_key(title);
                    stmt.execute(params![path, title, fold(title), nid, pf, pi])
                        .unwrap();
                }
            }
            tx.execute(
                "INSERT INTO meta (key, value) VALUES ('schema_version', ?1), ('stamp', 's1'), ('count', '3003')",
                params![SCHEMA_VERSION],
            )
            .unwrap();
            tx.commit().unwrap();
            conn.execute_batch(
                "CREATE INDEX idx_titles_folded ON titles(folded);
                 CREATE INDEX idx_titles_node_id ON titles(node_id);",
            )
            .unwrap();
        }

        let store = ZimTitleStore::open_if_valid(&db, "s1").unwrap();
        let aliases = HashMap::new();

        // Multi-word search must find the unique match in both keyword orders, even past 3,000 prefix rows.
        let (t1, h1) = store.search(&[fold("如何"), fold("齐步行军")], &aliases, 50);
        assert_eq!(t1, 1);
        assert_eq!(h1.len(), 1);
        assert_eq!(h1[0].1, "A/march");

        let (t2, h2) = store.search(&[fold("齐步行军"), fold("如何")], &aliases, 50);
        assert_eq!(t2, 1);
        assert_eq!(h2.len(), 1);
        assert_eq!(h2[0].1, "A/march");

        // Single-word search must report the full 3,001 match count, not a truncated cap.
        let (t3, h3) = store.search(&[fold("如何")], &aliases, 50);
        assert_eq!(t3, 3001);
        assert_eq!(h3.len(), 50);

        // Pinyin full-spelling and initials search when enabled.
        let (tp1, hp1) = store.search_with_pinyin(&["qibuxingjun".into()], &aliases, 50, true);
        assert_eq!(tp1, 1);
        assert_eq!(hp1[0].1, "A/march");
        let (tp2, hp2) = store.search_with_pinyin(&["qbxj".into()], &aliases, 50, true);
        assert_eq!(tp2, 1);
        assert_eq!(hp2[0].1, "A/march");
        let (tp_off, _) = store.search_with_pinyin(&["qbxj".into()], &aliases, 50, false);
        assert_eq!(tp_off, 0);

        // Monotonic ranking with pinyin enabled: direct text match `前abc ce` must rank #1
        // for BOTH limit=1 and limit=2 (ahead of prefix pinyin match `abc测试`).
        let (tm1, hm1) = store.search_with_pinyin(&["abc".into(), "ce".into()], &aliases, 1, true);
        let (tm2, hm2) = store.search_with_pinyin(&["abc".into(), "ce".into()], &aliases, 2, true);
        assert_eq!(tm1, 2);
        assert_eq!(tm2, 2);
        assert_eq!(hm1[0].1, "A/text_nonprefix");
        assert_eq!(hm2[0].1, "A/text_nonprefix");
        assert_eq!(hm2[1].1, "A/py_prefix");

        drop(store);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
