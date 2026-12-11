//! Folder package simulation and extraction.

use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictPolicy {
    /// Keep both files by renaming the newly imported file (e.g. `note (2).md`).
    KeepBoth,
    /// Keep existing file and skip the conflicting imported file.
    KeepExisting,
    /// Overwrite existing file with the newly imported file.
    Overwrite,
}

impl ConflictPolicy {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "keep_both" => Some(Self::KeepBoth),
            "keep_existing" => Some(Self::KeepExisting),
            "overwrite" => Some(Self::Overwrite),
            _ => None,
        }
    }
}

impl Package {
    /// Verify SHA-256 checksums recorded in `manifest["hashes"]`, if present.
    /// Legacy packages without a `hashes` map remain accepted for backwards compatibility.
    pub fn verify_hashes(&mut self) -> Result<(), String> {
        let Some(map) = self.manifest.get("hashes").and_then(|v| v.as_object()).cloned() else {
            return Ok(());
        };
        for (name, expected_val) in map {
            let Some(expected) = expected_val.as_str() else {
                return Err(format!("数据包校验清单格式无效（{}）", name));
            };
            let entry = self
                .archive
                .by_name(&name)
                .map_err(|_| format!("数据包不完整，缺少校验条目：{}", name))?;
            let (actual, _) = crate::sha256::hex_of_reader(entry)
                .map_err(|e| format!("读取数据包条目失败（{}）：{}", name, e))?;
            if !actual.eq_ignore_ascii_case(expected) {
                return Err(format!(
                    "数据包文件校验失败（{}）：内容已损坏或被篡改",
                    name
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct PackageImportSimulation {
    pub can_import: bool,
    pub docs: usize,
    pub attachments: usize,
    pub total_bytes: u64,
    pub package_id: Option<String>,
    pub dest_non_empty: bool,
    pub blocking_errors: Vec<String>,
    pub warnings: Vec<String>,
    pub conflict_files: Vec<String>,
}

/// Perform a read-only dry-run simulation of importing `pkg` (either `.smartdir`
/// or `.smartlib`) without creating directories or writing any files on disk.
pub fn simulate_package_import(
    pkg: &mut Package,
    dest_dir: Option<&Path>,
) -> Result<PackageImportSimulation, String> {
    let mut sim = PackageImportSimulation {
        can_import: true,
        ..Default::default()
    };
    if let Err(e) = pkg.verify_hashes() {
        sim.blocking_errors.push(e);
    }

    if pkg.is_dir_package() {
        let names = pkg.names();
        let mut total_bytes: u64 = 0;
        for name in &names {
            let Some(rel) = name.strip_prefix("data/") else {
                continue;
            };
            let clean_rel = rel.trim_end_matches('/');
            if clean_rel.is_empty() {
                continue;
            }
            if clean_rel.starts_with('/')
                || clean_rel.contains('\\')
                || clean_rel
                    .split('/')
                    .any(|s| s == ".." || s.contains(':') || is_forbidden_dir_segment(s))
            {
                sim.blocking_errors
                    .push(format!("数据包里有不安全的路径：{}", rel));
                continue;
            }
            if rel.ends_with('/') {
                continue;
            }
            if let Ok(entry) = pkg.archive.by_name(name) {
                let sz = entry.size();
                if sz > MAX_ENTRY_BYTES {
                    sim.blocking_errors.push(format!(
                        "条目 {} 超过单文件大小上限（{} MB）",
                        rel,
                        MAX_ENTRY_BYTES / (1024 * 1024)
                    ));
                }
                total_bytes = total_bytes.saturating_add(sz);
            }
            let is_meta_file = clean_rel == crate::folder::DIR_META_FILE
                || clean_rel.ends_with(&format!("/{}", crate::folder::DIR_META_FILE));
            if clean_rel.starts_with(&format!("{}/attachments/", crate::folder::SIDECAR_DIR)) {
                sim.attachments += 1;
            } else if !is_meta_file {
                sim.docs += 1;
            }
            // `.meta.json` is metadata that is always merged, never a user-data file conflict.
            if !is_meta_file {
                if let Some(dest) = dest_dir {
                    let target = clean_rel
                        .split('/')
                        .filter(|s| !s.is_empty())
                        .fold(dest.to_path_buf(), |p, s| p.join(s));
                    if target.exists() && sim.conflict_files.len() < 20 {
                        sim.conflict_files.push(clean_rel.to_string());
                    }
                }
            }
        }
        if total_bytes > MAX_PACKAGE_BYTES {
            sim.blocking_errors.push(format!(
                "数据包解压后超过大小上限（{} GB）",
                MAX_PACKAGE_BYTES / (1024 * 1024 * 1024)
            ));
        }
        sim.total_bytes = total_bytes;
        if let Ok(raw) = pkg.read_text(&format!("data/{}", crate::folder::DIR_META_FILE)) {
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                if let Some(id) = val
                    .get(".")
                    .and_then(|v| v.get("id"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    sim.package_id = Some(id.to_string());
                }
            }
        }
        if let Some(dest) = dest_dir {
            if dest.exists() {
                if !dest.is_dir() {
                    sim.blocking_errors
                        .push(format!("目标路径不是文件夹：{}", dest.display()));
                } else if let Ok(mut rd) = std::fs::read_dir(dest) {
                    if rd.next().is_some() {
                        sim.dest_non_empty = true;
                    }
                }
            }
        }
    } else {
        let names: std::collections::HashSet<String> = pkg.names().into_iter().collect();
        let mut total_bytes: u64 = 0;
        for name in &names {
            if let Some(file) = name.strip_prefix("attachments/") {
                if crate::attach::is_name(file) {
                    sim.attachments += 1;
                    if let Ok(entry) = pkg.archive.by_name(name) {
                        total_bytes = total_bytes.saturating_add(entry.size());
                    }
                }
            }
        }
        fn walk_nodes(
            nodes: &[Value],
            names: &std::collections::HashSet<String>,
            pkg: &mut Package,
            sim: &mut PackageImportSimulation,
            total_bytes: &mut u64,
        ) {
            for node in nodes {
                sim.docs += 1;
                let has_structured = node["mindmap"].is_string() || node["whiteboard"].is_string();
                let is_legacy = matches!(node["legacy"].as_str(), Some("html") | Some("kmind"));
                for field in ["mindmap", "whiteboard", "file"] {
                    if field == "file" && has_structured {
                        continue;
                    }
                    if let Some(path) = node.get(field).and_then(|v| v.as_str()) {
                        if !names.contains(path) {
                            let title = node["title"].as_str().unwrap_or("（无标题）");
                            sim.blocking_errors
                                .push(format!("节点「{}」引用的文件不存在：{}", title, path));
                        } else if field == "file" && is_legacy {
                            if let Ok(entry) = pkg.archive.by_name(path) {
                                let sz = entry.size();
                                if sz > MAX_ENTRY_BYTES {
                                    sim.blocking_errors.push(format!(
                                        "条目 {} 超过单文件大小上限（{} MB）",
                                        path,
                                        MAX_ENTRY_BYTES / (1024 * 1024)
                                    ));
                                }
                                *total_bytes = total_bytes.saturating_add(sz);
                            }
                        } else {
                            // Verify UTF-8 readability & decompression size just like real import.
                            match pkg.read_text(path) {
                                Ok(text) => {
                                    *total_bytes = total_bytes.saturating_add(text.len() as u64);
                                }
                                Err(e) => {
                                    let title = node["title"].as_str().unwrap_or("（无标题）");
                                    sim.blocking_errors
                                        .push(format!("节点「{}」的正文无法读取（{}）：{}", title, path, e));
                                }
                            }
                        }
                    }
                }
                if let Some(children) = node.get("children").and_then(|v| v.as_array()) {
                    walk_nodes(children, names, pkg, sim, total_bytes);
                }
            }
        }
        let nodes = pkg.manifest["nodes"].as_array().cloned().unwrap_or_default();
        walk_nodes(&nodes, &names, pkg, &mut sim, &mut total_bytes);
        if total_bytes > MAX_PACKAGE_BYTES {
            sim.blocking_errors.push(format!(
                "数据包解压后超过大小上限（{} GB）",
                MAX_PACKAGE_BYTES / (1024 * 1024 * 1024)
            ));
        }
        sim.total_bytes = total_bytes;
        if let Some(id) = pkg.manifest["library"]["id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            sim.package_id = Some(id.to_string());
        }
    }

    sim.can_import = sim.blocking_errors.is_empty();
    Ok(sim)
}

/// Allocate a non-conflicting sibling path when `ConflictPolicy::KeepBoth` is chosen,
/// preserving compound suffixes such as `.map.json` and `.board.json`.
pub(super) fn unique_keep_both_path(target: &Path) -> std::path::PathBuf {
    let parent = target.parent().unwrap_or_else(|| Path::new(""));
    let file_name = target
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let lower = file_name.to_ascii_lowercase();
    let (stem, ext) = if lower.ends_with(".map.json") {
        (&file_name[..file_name.len() - 9], &file_name[file_name.len() - 9..])
    } else if lower.ends_with(".board.json") {
        (&file_name[..file_name.len() - 11], &file_name[file_name.len() - 11..])
    } else if let Some(dot) = file_name.rfind('.') {
        if dot > 0 {
            (&file_name[..dot], &file_name[dot..])
        } else {
            (file_name.as_str(), "")
        }
    } else {
        (file_name.as_str(), "")
    };
    for n in 2usize.. {
        let cand = parent.join(format!("{stem} ({n}){ext}"));
        if !cand.exists() {
            return cand;
        }
    }
    unreachable!()
}

/// Extract a `.smartdir` package into `dest`. `dest` must exist and be completely empty.
pub fn extract_dir_package(pkg: &mut Package, dest: &Path) -> Result<usize, String> {
    if !pkg.is_dir_package() {
        return Err("这不是文件夹数据包（.smartdir）".into());
    }
    if !dest.is_dir() {
        return Err(format!("目标文件夹不存在：{}", dest.display()));
    }
    let mut iter = std::fs::read_dir(dest).map_err(|e| format!("{}: {}", dest.display(), e))?;
    if iter.next().is_some() {
        return Err("目标文件夹不为空，请选择一个空目录".into());
    }
    let res = extract_dir_package_with_policy(pkg, dest, ConflictPolicy::Overwrite);
    if res.is_err() {
        // `dest` was verified empty before extraction; clean up partial output so retry can reuse it.
        if let Ok(rd) = std::fs::read_dir(dest) {
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    let _ = crate::git_package::remove_dir_all_force(&p);
                } else {
                    let _ = std::fs::remove_file(&p);
                }
            }
        }
    }
    res
}

/// Merge an incoming `.meta.json` object into an existing `.meta.json` object,
/// remapping renamed entries (under `ConflictPolicy::KeepBoth`) to their final
/// filenames and skipping entries excluded by `ConflictPolicy::KeepExisting`.
pub(super) fn merge_dir_meta_json(
    existing_raw: Option<&str>,
    incoming_raw: &str,
    renamed: &std::collections::HashMap<String, String>,
    skipped: &std::collections::HashSet<String>,
    policy: ConflictPolicy,
) -> Result<Vec<u8>, String> {
    let mut base: serde_json::Map<String, Value> = existing_raw
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let incoming: serde_json::Map<String, Value> = serde_json::from_str::<Value>(incoming_raw)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .ok_or_else(|| "数据包中的 .meta.json 格式无效".to_string())?;

    for (k, v) in incoming {
        if k == "." {
            if let Some(inc_dot) = v.as_object() {
                let mut merged_dot = base
                    .get(".")
                    .and_then(|x| x.as_object())
                    .cloned()
                    .unwrap_or_default();
                for (dk, dv) in inc_dot {
                    if dk == "order" {
                        if let Some(inc_order) = dv.as_array() {
                            let mut order_list: Vec<String> = merged_dot
                                .get("order")
                                .and_then(|o| o.as_array())
                                .map(|a| {
                                    a.iter()
                                        .filter_map(|x| x.as_str().map(String::from))
                                        .collect()
                                })
                                .unwrap_or_default();
                            for item in inc_order.iter().filter_map(|x| x.as_str()) {
                                if skipped.contains(item) {
                                    continue;
                                }
                                let mapped = renamed
                                    .get(item)
                                    .map(String::as_str)
                                    .unwrap_or(item);
                                if !order_list.iter().any(|x| x == mapped) {
                                    order_list.push(mapped.to_string());
                                }
                            }
                            merged_dot.insert("order".into(), json!(order_list));
                        }
                    } else if policy == ConflictPolicy::Overwrite || !merged_dot.contains_key(dk) {
                        merged_dot.insert(dk.clone(), dv.clone());
                    }
                }
                base.insert(".".into(), Value::Object(merged_dot));
            }
            continue;
        }
        if k == "list" {
            if let Some(inc_list) = v.as_array() {
                let mut base_list = base
                    .get("list")
                    .and_then(|x| x.as_array())
                    .cloned()
                    .unwrap_or_default();
                let item_name = |item: &Value| -> Option<String> {
                    item.as_object()
                        .and_then(|o| o.get("name"))
                        .and_then(|v| v.as_str())
                        .or_else(|| item.as_str())
                        .map(String::from)
                };
                for item in inc_list {
                    let Some(orig_name) = item_name(item) else {
                        continue;
                    };
                    if skipped.contains(&orig_name) {
                        continue;
                    }
                    let (target_name, entry) = if let Some(new_name) = renamed.get(&orig_name) {
                        let mut cloned = item.clone();
                        if let Some(obj) = cloned.as_object_mut() {
                            obj.insert("name".into(), Value::String(new_name.clone()));
                            // A renamed copy must not inherit the original document's ID
                            // so both documents remain distinct nodes.
                            obj.remove("id");
                            obj.remove("node_id");
                        } else if cloned.is_string() {
                            cloned = Value::String(new_name.clone());
                        }
                        (new_name.clone(), cloned)
                    } else {
                        (orig_name, item.clone())
                    };
                    if let Some(idx) = base_list
                        .iter()
                        .position(|existing| item_name(existing).as_deref() == Some(target_name.as_str()))
                    {
                        if policy == ConflictPolicy::Overwrite
                            || (base_list[idx].is_string() && entry.is_object())
                        {
                            base_list[idx] = entry;
                        }
                    } else {
                        base_list.push(entry);
                    }
                }
                base.insert("list".into(), Value::Array(base_list));
            }
            continue;
        }
        if skipped.contains(&k) {
            continue;
        }
        if let Some(new_name) = renamed.get(&k) {
            let mut cloned = v;
            // A renamed copy must not inherit the original document's ID
            // so both documents remain distinct nodes.
            if let Some(obj) = cloned.as_object_mut() {
                obj.remove("id");
                obj.remove("node_id");
            }
            base.insert(new_name.clone(), cloned);
        } else if policy == ConflictPolicy::Overwrite || !base.contains_key(&k) {
            base.insert(k, v);
        }
    }
    serde_json::to_vec_pretty(&Value::Object(base)).map_err(zerr)
}

pub(super) enum ExtractUndo {
    CreatedDir(std::path::PathBuf),
    CreatedFile(std::path::PathBuf),
    OverwrittenFile {
        path: std::path::PathBuf,
        orig_bytes: Vec<u8>,
    },
}

pub(super) fn rollback_extract(undo: Vec<ExtractUndo>) {
    for step in undo.into_iter().rev() {
        match step {
            ExtractUndo::OverwrittenFile { path, orig_bytes } => {
                let _ = std::fs::write(&path, &orig_bytes);
            }
            ExtractUndo::CreatedFile(path) => {
                let _ = std::fs::remove_file(&path);
            }
            ExtractUndo::CreatedDir(dir) => {
                let _ = std::fs::remove_dir(&dir);
            }
        }
    }
}

pub(super) fn create_dirs_tracked(dir: &Path, undo: &mut Vec<ExtractUndo>) -> Result<(), String> {
    if dir.exists() {
        return Ok(());
    }
    let mut to_create = Vec::new();
    let mut cur = dir;
    while !cur.exists() {
        to_create.push(cur.to_path_buf());
        match cur.parent() {
            Some(p) if !p.as_os_str().is_empty() => cur = p,
            _ => break,
        }
    }
    for d in to_create.into_iter().rev() {
        std::fs::create_dir(&d).map_err(|e| format!("{}: {}", d.display(), e))?;
        undo.push(ExtractUndo::CreatedDir(d));
    }
    Ok(())
}

pub(super) fn write_file_tracked(
    target: &Path,
    bytes: &[u8],
    undo: &mut Vec<ExtractUndo>,
) -> Result<(), String> {
    if target.exists() {
        let orig_bytes = std::fs::read(target)
            .map_err(|e| format!("{}: {}", target.display(), e))?;
        std::fs::write(target, bytes).map_err(|e| format!("{}: {}", target.display(), e))?;
        undo.push(ExtractUndo::OverwrittenFile {
            path: target.to_path_buf(),
            orig_bytes,
        });
    } else {
        std::fs::write(target, bytes).map_err(|e| format!("{}: {}", target.display(), e))?;
        undo.push(ExtractUndo::CreatedFile(target.to_path_buf()));
    }
    Ok(())
}

/// Extract a `.smartdir` package into `dest` (which may already contain files),
/// resolving any filename conflicts according to the user-chosen [`ConflictPolicy`].
/// `.meta.json` files are always merged (never renamed to `.meta (2).json`), with
/// renamed files' metadata re-keyed to their final filenames. On any write failure,
/// all earlier writes and overwrites in this batch are rolled back so `dest` stays intact.
pub fn extract_dir_package_with_policy(
    pkg: &mut Package,
    dest: &Path,
    policy: ConflictPolicy,
) -> Result<usize, String> {
    if !pkg.is_dir_package() {
        return Err("这不是文件夹数据包（.smartdir）".into());
    }
    if !dest.is_dir() {
        return Err(format!("目标文件夹不存在：{}", dest.display()));
    }
    pkg.verify_hashes()?;
    let names = pkg.names();
    let mut undo: Vec<ExtractUndo> = Vec::new();
    let res = (|| -> Result<usize, String> {
        let mut count = 0usize;
        let mut total: u64 = 0;
        let mut pending_metas: Vec<(String, String, std::path::PathBuf)> = Vec::new();
        let mut renamed_in_dir: std::collections::HashMap<String, std::collections::HashMap<String, String>> =
            std::collections::HashMap::new();
        let mut skipped_in_dir: std::collections::HashMap<String, std::collections::HashSet<String>> =
            std::collections::HashMap::new();

        for name in names {
            let Some(rel) = name.strip_prefix("data/") else { continue };
            if rel.is_empty() {
                continue;
            }
            let is_dir_entry = rel.ends_with('/');
            let clean_rel = rel.trim_end_matches('/');
            if clean_rel.is_empty() {
                continue;
            }
            if clean_rel.starts_with('/')
                || clean_rel.contains('\\')
                || clean_rel
                    .split('/')
                    .any(|s| s == ".." || s.contains(':') || is_forbidden_dir_segment(s))
            {
                return Err(format!("数据包里有不安全的路径：{}", rel));
            }
            let target = clean_rel
                .split('/')
                .filter(|s| !s.is_empty())
                .fold(dest.to_path_buf(), |p, s| p.join(s));
            if is_dir_entry {
                create_dirs_tracked(&target, &mut undo)?;
                continue;
            }
            let (dir_rel, file_name) = match clean_rel.rsplit_once('/') {
                Some((d, f)) => (d.to_string(), f.to_string()),
                None => (String::new(), clean_rel.to_string()),
            };
            // Defer `.meta.json` to Phase 2 so it is always merged using the final
            // renamed/skipped filenames instead of ever creating `.meta (2).json`.
            if file_name == crate::folder::DIR_META_FILE {
                pending_metas.push((dir_rel, name, target));
                continue;
            }
            if let Some(parent) = target.parent() {
                create_dirs_tracked(parent, &mut undo)?;
            }
            let final_target = if target.exists() {
                match policy {
                    ConflictPolicy::KeepExisting => {
                        skipped_in_dir.entry(dir_rel).or_default().insert(file_name);
                        continue;
                    }
                    ConflictPolicy::KeepBoth => {
                        let renamed_path = unique_keep_both_path(&target);
                        if let Some(new_name) = renamed_path
                            .file_name()
                            .map(|s| s.to_string_lossy().into_owned())
                        {
                            renamed_in_dir
                                .entry(dir_rel)
                                .or_default()
                                .insert(file_name, new_name);
                        }
                        renamed_path
                    }
                    ConflictPolicy::Overwrite => target,
                }
            } else {
                target
            };
            let bytes = pkg.read_bytes(&name)?;
            total = total.saturating_add(bytes.len() as u64);
            if total > MAX_PACKAGE_BYTES {
                return Err(format!(
                    "数据包解压后超过大小上限（{} GB）",
                    MAX_PACKAGE_BYTES / (1024 * 1024 * 1024)
                ));
            }
            write_file_tracked(&final_target, &bytes, &mut undo)?;
            if !clean_rel.starts_with(&format!("{}/", crate::folder::SIDECAR_DIR)) {
                count += 1;
            }
        }

        // Phase 2: Merge `.meta.json` metadata into each target directory.
        let empty_renamed = std::collections::HashMap::new();
        let empty_skipped = std::collections::HashSet::new();
        for (dir_rel, zip_entry, target) in pending_metas {
            if let Some(parent) = target.parent() {
                create_dirs_tracked(parent, &mut undo)?;
            }
            let raw_bytes = pkg.read_bytes(&zip_entry)?;
            total = total.saturating_add(raw_bytes.len() as u64);
            if total > MAX_PACKAGE_BYTES {
                return Err(format!(
                    "数据包解压后超过大小上限（{} GB）",
                    MAX_PACKAGE_BYTES / (1024 * 1024 * 1024)
                ));
            }
            let incoming_str = String::from_utf8_lossy(&raw_bytes);
            let existing_str = if target.is_file() {
                Some(
                    std::fs::read_to_string(&target)
                        .map_err(|e| format!("{}: {}", target.display(), e))?,
                )
            } else {
                None
            };
            let renamed = renamed_in_dir.get(&dir_rel).unwrap_or(&empty_renamed);
            let skipped = skipped_in_dir.get(&dir_rel).unwrap_or(&empty_skipped);
            let merged = merge_dir_meta_json(
                existing_str.as_deref(),
                &incoming_str,
                renamed,
                skipped,
                policy,
            )?;
            write_file_tracked(&target, &merged, &mut undo)?;
        }
        Ok(count)
    })();
    if res.is_err() {
        rollback_extract(undo);
    }
    res
}
