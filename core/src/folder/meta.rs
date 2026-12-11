//! Free helpers for `.meta.json` reading, writing, ids and dir metadata.

use super::*;

/// Natural string comparison: digit runs compare numerically so `第2课` < `第10课`.
pub(super) fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let mut ai = a.chars().peekable();
    let mut bi = b.chars().peekable();
    loop {
        match (ai.peek(), bi.peek()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(&ac), Some(&bc)) if ac.is_ascii_digit() && bc.is_ascii_digit() => {
                let mut an = String::new();
                while let Some(&c) = ai.peek() {
                    if c.is_ascii_digit() { an.push(c); ai.next(); } else { break; }
                }
                let mut bn = String::new();
                while let Some(&c) = bi.peek() {
                    if c.is_ascii_digit() { bn.push(c); bi.next(); } else { break; }
                }
                let av = an.trim_start_matches('0');
                let bv = bn.trim_start_matches('0');
                let ord = av.len().cmp(&bv.len()).then_with(|| av.cmp(bv)).then_with(|| an.len().cmp(&bn.len()));
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
            (Some(_), Some(_)) => {
                let ac = ai.next().unwrap().to_lowercase().next().unwrap_or('\0');
                let bc = bi.next().unwrap().to_lowercase().next().unwrap_or('\0');
                let ord = ac.cmp(&bc);
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

pub(super) fn read_dir_own_title(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join(DIR_META_FILE)).ok()?;
    let val: serde_json::Value = serde_json::from_str(&text).ok()?;
    val.as_object()?
        .get(".")
        .or_else(|| val.as_object()?.get("*"))?
        .as_object()?
        .get("title")?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

pub(super) fn read_dir_titles(path: &Path) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    let Ok(text) = std::fs::read_to_string(path) else { return map };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else { return map };
    if let Some(arr) = val.get("list").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(obj) = item.as_object() {
                if let (Some(name), Some(title)) = (
                    obj.get("name").and_then(|v| v.as_str()),
                    obj.get("title").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()),
                ) {
                    map.insert(name.to_string(), title.to_string());
                }
            }
        }
    }
    map
}

/// The `id` of a `.meta.json` object (a `list` entry or a folder's `"."`).
pub(super) fn json_id(obj: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    obj.get("id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// The ID a folder keeps in its own `.meta.json` (`"."`, or the old `"*"`).
pub(super) fn dir_obj_id(meta: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    meta.get(".")
        .or_else(|| meta.get("*"))
        .and_then(|v| v.as_object())
        .and_then(json_id)
}

pub(super) fn set_dir_obj_id(meta: &mut serde_json::Map<String, serde_json::Value>, id: String) {
    let mut obj = meta
        .get(".")
        .or_else(|| meta.get("*"))
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    obj.insert("id".into(), serde_json::Value::String(id));
    meta.remove("*");
    meta.insert(".".into(), serde_json::Value::Object(obj));
}

/// The ID to give `rel`: the derived one, or a random one when it is taken.
pub(super) fn fresh_node_id(rel: &str, used: &mut std::collections::HashSet<String>) -> (String, bool) {
    let derived = FolderLibrary::derived_node_id(rel);
    if !used.contains(&derived) {
        used.insert(derived.clone());
        return (derived, false);
    }
    let id = random_node_id(used);
    used.insert(id.clone());
    (id, true)
}

pub(super) fn random_node_id(used: &std::collections::HashSet<String>) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SALT: AtomicU64 = AtomicU64::new(0);
    loop {
        let salt = SALT.fetch_add(1, Ordering::Relaxed);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let mut h: u64 = 0xcbf29ce484222325;
        for b in now.to_le_bytes().iter().chain(salt.to_le_bytes().iter()) {
            h ^= *b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        let id = format!("n{h:016x}");
        if !used.contains(&id) {
            return id;
        }
    }
}

/// Every folder below the root (without the 5000 that the "move to" picker
/// stops at): a parent before its children, names in natural order.
pub(super) fn walk_dir_names(dir: &Path, rel: &str, depth: usize, out: &mut Vec<String>, failed: &mut Vec<String>) {
    if depth > MAX_DIR_DEPTH {
        return;
    }
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) => {
            failed.push(format!("{}: {e}", dir.display()));
            return;
        }
    };
    let mut names: Vec<String> = rd
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !n.starts_with('.') && !is_assets_dir(n))
        .collect();
    names.sort_by(|a, b| natural_cmp(a, b));
    for name in names {
        let child = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
        out.push(child.clone());
        walk_dir_names(&dir.join(&name), &child, depth + 1, out, failed);
    }
}

pub(super) fn find_list_item_idx(list: &[serde_json::Value], name: &str) -> Option<usize> {
    list.iter().position(|item| {
        item.as_object()
            .and_then(|o| o.get("name"))
            .and_then(|v| v.as_str())
            .or_else(|| item.as_str())
            == Some(name)
    })
}

pub(super) fn write_or_remove_meta_json(meta_path: &Path, root: serde_json::Map<String, serde_json::Value>) -> Result<(), String> {
    if root.is_empty() {
        if meta_path.exists() {
            let _ = std::fs::remove_file(meta_path);
        }
        return Ok(());
    }
    let text = serde_json::to_string_pretty(&serde_json::Value::Object(root))
        .map_err(|e| e.to_string())?
        + "\n";
    write_meta_text(meta_path, &text)
}

pub(super) fn peek_list_meta_entry_with_pos(
    meta_path: &Path,
    name: &str,
) -> Option<(serde_json::Value, usize)> {
    let text = std::fs::read_to_string(meta_path).ok()?;
    let root = serde_json::from_str::<serde_json::Value>(&text).ok()?.as_object()?.clone();
    let list = root.get("list")?.as_array()?;
    let idx = find_list_item_idx(list, name)?;
    Some((list[idx].clone(), idx))
}

pub(super) fn read_meta_object_strict(
    meta_path: &Path,
) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    if !meta_path.exists() {
        return Ok(serde_json::Map::new());
    }
    let text = std::fs::read_to_string(meta_path)
        .map_err(|e| format!("{}: {}", meta_path.display(), e))?;
    let val = serde_json::from_str::<serde_json::Value>(&text)
        .map_err(|e| format!("{} 格式无效，已取消写入以避免覆盖原有配置：{}", meta_path.display(), e))?;
    val.as_object()
        .cloned()
        .ok_or_else(|| format!("{} 格式无效（根节点必须是 JSON 对象），已取消写入", meta_path.display()))
}

pub(super) fn insert_list_meta_entry_at(
    meta_path: &Path,
    name: &str,
    entry: serde_json::Value,
    pos: Option<usize>,
) -> Result<(), String> {
    let _guard = meta_io_lock();
    insert_list_meta_entry_at_unlocked(meta_path, name, entry, pos)
}

/// Like [`insert_list_meta_entry_at`] for callers that already hold the lock
/// (trash restore merges many entries under one guard).
pub(super) fn insert_list_meta_entry_at_unlocked(
    meta_path: &Path,
    name: &str,
    entry: serde_json::Value,
    pos: Option<usize>,
) -> Result<(), String> {
    let mut root = read_meta_object_strict(meta_path)?;
    let mut list = root
        .get("list")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let normalized = match entry {
        serde_json::Value::Object(mut obj) => {
            obj.insert("name".into(), serde_json::Value::String(name.to_string()));
            serde_json::Value::Object(obj)
        }
        serde_json::Value::String(_) => serde_json::Value::String(name.to_string()),
        other => other,
    };
    if let Some(idx) = find_list_item_idx(&list, name) {
        list[idx] = normalized;
    } else if let Some(p) = pos {
        let idx = p.min(list.len());
        list.insert(idx, normalized);
    } else {
        list.push(normalized);
    }
    root.insert("list".into(), serde_json::Value::Array(list));
    write_or_remove_meta_json(meta_path, root)
}

pub(super) fn remove_list_meta_entry(
    meta_path: &Path,
    name: &str,
) -> Option<serde_json::Map<String, serde_json::Value>> {
    let _guard = meta_io_lock();
    let text = std::fs::read_to_string(meta_path).ok()?;
    let mut root = serde_json::from_str::<serde_json::Value>(&text).ok()?.as_object()?.clone();
    let mut list = root.get("list")?.as_array()?.clone();
    let idx = find_list_item_idx(&list, name)?;
    let removed = list.remove(idx);
    if list.is_empty() {
        root.remove("list");
    } else {
        root.insert("list".into(), serde_json::Value::Array(list));
    }
    let _ = write_or_remove_meta_json(meta_path, root);
    removed.as_object().cloned()
}

pub(super) fn rename_list_meta_entry(
    meta_path: &Path,
    old_name: &str,
    new_name: &str,
    clear_title: bool,
) -> Result<(), String> {
    if !meta_path.exists() {
        return Ok(());
    }
    let _guard = meta_io_lock();
    let mut root = read_meta_object_strict(meta_path)?;
    let Some(mut list) = root.get("list").and_then(|v| v.as_array()).cloned() else { return Ok(()) };
    let Some(idx) = find_list_item_idx(&list, old_name) else { return Ok(()) };
    match &list[idx] {
        serde_json::Value::Object(o) => {
            let mut obj = o.clone();
            obj.insert("name".into(), serde_json::Value::String(new_name.to_string()));
            if clear_title {
                obj.remove("title");
            }
            list[idx] = serde_json::Value::Object(obj);
        }
        serde_json::Value::String(_) => {
            list[idx] = serde_json::Value::String(new_name.to_string());
        }
        _ => return Ok(()),
    }
    root.insert("list".into(), serde_json::Value::Array(list));
    write_or_remove_meta_json(meta_path, root)
}

pub(super) fn upsert_list_meta_entry(
    meta_path: &Path,
    name: &str,
    mut entry: serde_json::Map<String, serde_json::Value>,
) -> Result<(), String> {
    let _guard = meta_io_lock();
    let mut root = read_meta_object_strict(meta_path)?;
    let mut list = root
        .get("list")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    entry.insert("name".into(), serde_json::Value::String(name.to_string()));
    if let Some(idx) = find_list_item_idx(&list, name) {
        list[idx] = serde_json::Value::Object(entry);
    } else {
        list.push(serde_json::Value::Object(entry));
    }
    root.insert("list".into(), serde_json::Value::Array(list));
    write_or_remove_meta_json(meta_path, root)
}

pub(super) fn read_dir_order(path: &Path) -> std::collections::HashMap<String, usize> {
    let mut map = std::collections::HashMap::new();
    let Ok(text) = std::fs::read_to_string(path) else { return map };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else { return map };
    if let Some(arr) = val.get("list").and_then(|v| v.as_array()) {
        for (i, item) in arr.iter().enumerate() {
            if let Some(name) = item.get("name").and_then(|v| v.as_str()) {
                map.entry(name.to_string()).or_insert(i);
            } else if let Some(name) = item.as_str() {
                map.entry(name.to_string()).or_insert(i);
            }
        }
    }
    map
}

pub(super) fn apply_dims_to_json_obj(
    obj: &mut serde_json::Map<String, serde_json::Value>,
    dims: &crate::props::Dims,
) {
    for (dim, _) in crate::props::DIMS {
        obj.remove(dim);
    }
    obj.remove("index_content");
    obj.remove("is_chapter");
    obj.remove("isChapter");
    for (dim, vals) in dims {
        if dim == "is_chapter" {
            if let Some(v) = vals.first() {
                if v == "on" || v == "off" {
                    obj.insert(dim.clone(), serde_json::Value::Bool(v == "on"));
                }
            }
            continue;
        }
        let value = match vals.as_slice() {
            [] => serde_json::Value::Array(Vec::new()),
            [one] => serde_json::Value::String(one.clone()),
            many => serde_json::Value::Array(
                many.iter()
                    .map(|s| serde_json::Value::String(s.clone()))
                    .collect(),
            ),
        };
        obj.insert(dim.clone(), value);
    }
}

pub(super) fn parse_dims_obj(fields: &serde_json::Map<String, serde_json::Value>) -> crate::props::Dims {
    let mut raw = crate::props::Dims::new();
    for (dim, v) in fields {
        if dim == "is_chapter" || dim == "isChapter" {
            let normalized = match v {
                serde_json::Value::Bool(true) => Some("on"),
                serde_json::Value::Bool(false) => Some("off"),
                serde_json::Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                    "on" | "true" => Some("on"),
                    "off" | "false" => Some("off"),
                    _ => None,
                },
                serde_json::Value::Array(arr) => arr.first().and_then(|x| match x {
                    serde_json::Value::Bool(true) => Some("on"),
                    serde_json::Value::Bool(false) => Some("off"),
                    serde_json::Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                        "on" | "true" => Some("on"),
                        "off" | "false" => Some("off"),
                        _ => None,
                    },
                    _ => None,
                }),
                _ => None,
            };
            if let Some(val) = normalized {
                raw.insert("is_chapter".into(), vec![val.to_string()]);
            }
            continue;
        }
        if !crate::props::is_dim(dim) && dim != "index_content" {
            continue;
        }
        let list: Vec<String> = match v {
            serde_json::Value::String(s) => vec![s.clone()],
            serde_json::Value::Array(arr) => {
                arr.iter().filter_map(|x| x.as_str().map(String::from)).collect()
            }
            _ => continue,
        };
        raw.insert(dim.clone(), list);
    }
    crate::props::clean(&raw)
}

pub(super) fn clean_string_list(values: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for v in values {
        let trimmed = v.trim();
        if !trimmed.is_empty() && !out.iter().any(|x| x == trimmed) {
            out.push(trimmed.to_string());
        }
    }
    out
}

pub(super) fn apply_string_list_to_json_obj(
    obj: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    values: &[String],
) {
    if values.is_empty() {
        obj.remove(key);
    } else {
        obj.insert(
            key.into(),
            serde_json::Value::Array(
                values
                    .iter()
                    .map(|s| serde_json::Value::String(s.clone()))
                    .collect(),
            ),
        );
    }
}

pub(super) fn parse_string_list_field(
    fields: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Vec<String> {
    let Some(v) = fields.get(key) else {
        return Vec::new();
    };
    let raw: Vec<String> = match v {
        serde_json::Value::String(s) => vec![s.clone()],
        serde_json::Value::Array(arr) => {
            arr.iter().filter_map(|x| x.as_str().map(String::from)).collect()
        }
        _ => return Vec::new(),
    };
    clean_string_list(&raw)
}

pub(super) fn read_dir_meta_list_field(
    path: &Path,
    key: &str,
) -> Option<std::collections::BTreeMap<String, Vec<String>>> {
    let text = std::fs::read_to_string(path).ok()?;
    let val: serde_json::Value = serde_json::from_str(&text).ok()?;
    let obj = val.as_object()?;
    let mut out = std::collections::BTreeMap::new();
    if let Some(dir_obj) = obj.get(".").or_else(|| obj.get("*")).and_then(|v| v.as_object()) {
        let vals = parse_string_list_field(dir_obj, key);
        if !vals.is_empty() {
            out.insert(".".to_string(), vals);
        }
    }
    if let Some(list) = obj.get("list").and_then(|v| v.as_array()) {
        for item in list {
            if let Some(fields) = item.as_object() {
                if let Some(name) = fields.get("name").and_then(|v| v.as_str()) {
                    let vals = parse_string_list_field(fields, key);
                    if !vals.is_empty() {
                        out.insert(name.to_string(), vals);
                    }
                }
            }
        }
    }
    Some(out)
}

pub(super) fn read_dir_meta(path: &Path) -> Option<DirMeta> {
    let text = std::fs::read_to_string(path).ok()?;
    let val: serde_json::Value = serde_json::from_str(&text).ok()?;
    let obj = val.as_object()?;
    let mut out = DirMeta::new();
    if let Some(dir_obj) = obj.get(".").or_else(|| obj.get("*")).and_then(|v| v.as_object()) {
        out.insert(".".to_string(), parse_dims_obj(dir_obj));
    }
    if let Some(list) = obj.get("list").and_then(|v| v.as_array()) {
        for item in list {
            if let Some(fields) = item.as_object() {
                if let Some(name) = fields.get("name").and_then(|v| v.as_str()) {
                    let dims = parse_dims_obj(fields);
                    if !dims.is_empty() {
                        out.insert(name.to_string(), dims);
                    }
                }
            }
        }
    }
    Some(out)
}

pub(super) fn apply_dir_meta_facets(facets: &mut Vec<Vec<String>>, dims: &crate::props::Dims) {
    for (dim, _) in crate::props::DIMS {
        if let Some(vals) = dims.get(dim) {
            if !vals.is_empty() {
                facets.retain(|f| f.first().map(String::as_str) != Some(dim));
                for v in vals {
                    if let Some(fp) = crate::props::facet_path(dim, v) {
                        facets.push(fp);
                    }
                }
                continue;
            }
        }
        // Fallback to "其他" when a library uses `.meta.json` and a dimension has no value
        // (`tags` is optional and never falls back to "其他")
        if dim != "tags" && !facets.iter().any(|f| f.first().map(String::as_str) == Some(dim)) {
            facets.push(vec![dim.to_string(), "其他".to_string()]);
        }
    }
}
