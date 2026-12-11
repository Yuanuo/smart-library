//! Folder (.smartdir) package export.

use super::*;

pub struct DirExportReport {
    pub docs: usize,
    pub files: usize,
    pub missing_attachments: Vec<String>,
}

pub(super) fn is_ignored_dir_export_name(name: &str) -> bool {
    matches!(name, crate::folder::SIDECAR_DIR | ".git" | ".DS_Store" | "Thumbs.db" | "desktop.ini" | "__MACOSX")
}

pub(super) fn drop_nested_rels(rels: &[String]) -> Vec<String> {
    let clean: Vec<String> = rels
        .iter()
        .map(|r| r.trim_matches('/').to_string())
        .filter(|r| !r.is_empty())
        .collect();
    clean
        .iter()
        .filter(|k| !clean.iter().any(|o| o != *k && k.starts_with(&format!("{}/", o))))
        .cloned()
        .collect()
}

pub(super) fn common_parent_dir(rels: &[String]) -> String {
    let parents: Vec<Vec<&str>> = rels
        .iter()
        .map(|r| match r.rsplit_once('/') {
            Some((p, _)) => p.split('/').filter(|s| !s.is_empty()).collect(),
            None => Vec::new(),
        })
        .collect();
    let Some(first) = parents.first() else { return String::new() };
    let mut common = Vec::new();
    for (i, seg) in first.iter().enumerate() {
        if parents.iter().all(|p| p.get(i) == Some(seg)) {
            common.push(*seg);
        } else {
            break;
        }
    }
    common.join("/")
}

pub(super) fn strip_rel_prefix(rel: &str, prefix: &str) -> String {
    if prefix.is_empty() {
        return rel.to_string();
    }
    rel.strip_prefix(&format!("{}/", prefix)).unwrap_or(rel).to_string()
}

/// Filter a `.meta.json` so it keeps `"."` (or legacy `"*"`) and only `"list"` entries whose name
/// is in `keep_names`. Returns `None` if nothing remains.
pub(super) fn filter_dir_meta(raw: &str, keep_names: &std::collections::HashSet<String>) -> Option<String> {
    let val: Value = serde_json::from_str(raw).ok()?;
    let obj = val.as_object()?;
    let mut out = serde_json::Map::new();
    if let Some(dot) = obj.get(".") {
        out.insert(".".into(), dot.clone());
    } else if let Some(star) = obj.get("*") {
        out.insert("*".into(), star.clone());
    }
    if let Some(arr) = obj.get("list").and_then(|v| v.as_array()) {
        let kept: Vec<Value> = arr
            .iter()
            .filter(|item| {
                let name = item
                    .get("name")
                    .and_then(|v| v.as_str())
                    .or_else(|| item.as_str());
                name.is_some_and(|n| {
                    keep_names.contains(n)
                        || keep_names.iter().any(|k| k.rsplit_once('.').is_some_and(|(s, _)| s == n))
                })
            })
            .cloned()
            .collect();
        if !kept.is_empty() {
            out.insert("list".into(), Value::Array(kept));
        }
    }
    if out.is_empty() {
        return None;
    }
    serde_json::to_string_pretty(&Value::Object(out)).ok().map(|s| s + "\n")
}

/// Export a local folder library (whole or picked nodes) as a `.smartdir` ZIP package.
/// Preserves folder structure, `.meta.json`, original files, and only referenced attachments
/// (excluding `.smart-library/trash` and VCS/OS junk). Rewrites Markdown attachment links when
/// a partial export changes directory depth.
pub fn export_folder_dir(
    folder: &crate::folder::FolderLibrary,
    title: &str,
    rels: &[String],
    whole: bool,
    out: &Path,
    on_progress: &mut dyn FnMut(usize, usize, &str),
) -> Result<DirExportReport, String> {
    use std::collections::{BTreeMap, HashSet};

    // Create the exclusive PackageWriter first so we know its exact temp file path
    // and only exclude the final output path and this writer's own temp file.
    let mut w = PackageWriter::create(out)?;
    let out_key = crate::instance_lock::canonical_path_key(out);
    let out_tmp_key = crate::instance_lock::canonical_path_key(w.tmp_path());
    let is_export_output = |p: &Path| -> bool {
        let k = crate::instance_lock::canonical_path_key(p);
        k == out_key || k == out_tmp_key
    };

    // (abs_path, src_rel, dst_rel)
    let mut entries: Vec<(std::path::PathBuf, String, String)> = Vec::new();
    let mut seen_dst: HashSet<String> = HashSet::new();

    #[allow(clippy::too_many_arguments)]
    fn walk_dir(
        dir: &Path,
        src_prefix: &str,
        strip: &str,
        is_output: &dyn Fn(&Path) -> bool,
        entries: &mut Vec<(std::path::PathBuf, String, String)>,
        seen_dst: &mut HashSet<String>,
        empty_dirs: &mut Vec<String>,
        depth: usize,
    ) -> Result<(), String> {
        if depth > crate::folder::MAX_DIR_DEPTH {
            return Err(format!(
                "目录层级超过 {} 层，无法导出：{}",
                crate::folder::MAX_DIR_DEPTH,
                dir.display()
            ));
        }
        let mut items: Vec<_> = std::fs::read_dir(dir)
            .map_err(|e| format!("{}: {}", dir.display(), e))?
            .flatten()
            .collect();
        items.sort_by_key(|e| e.file_name());
        let mut has_any = false;
        for e in items {
            let name = e.file_name().to_string_lossy().into_owned();
            if is_ignored_dir_export_name(&name) {
                continue;
            }
            let Ok(ft) = e.file_type() else { continue };
            let p = e.path();
            if ft.is_file() && is_output(&p) {
                continue;
            }
            has_any = true;
            let src_rel = if src_prefix.is_empty() { name.clone() } else { format!("{}/{}", src_prefix, name) };
            if ft.is_dir() {
                walk_dir(&p, &src_rel, strip, is_output, entries, seen_dst, empty_dirs, depth + 1)?;
            } else if ft.is_file() {
                let dst_rel = strip_rel_prefix(&src_rel, strip);
                if seen_dst.insert(dst_rel.clone()) {
                    entries.push((p, src_rel, dst_rel));
                }
            }
        }
        if !has_any && !src_prefix.is_empty() {
            let dst_rel = strip_rel_prefix(src_prefix, strip);
            if !dst_rel.is_empty() {
                empty_dirs.push(dst_rel);
            }
        }
        Ok(())
    }

    let is_whole = whole || rels.is_empty();
    let mut partial_meta: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut empty_dirs: Vec<String> = Vec::new();

    if is_whole {
        walk_dir(&folder.root, "", "", &is_export_output, &mut entries, &mut seen_dst, &mut empty_dirs, 0)?;
    } else {
        let picked = drop_nested_rels(rels);
        if picked.is_empty() {
            return Err("没有选中要导出的文件或目录".into());
        }
        let single_dir = picked.len() == 1 && folder.abs(&picked[0]).map(|p| p.is_dir()).unwrap_or(false);
        let strip = if single_dir {
            picked[0].clone()
        } else {
            common_parent_dir(&picked)
        };
        for rel in &picked {
            let abs = folder.abs(rel)?;
            if abs.is_dir() {
                walk_dir(&abs, rel, &strip, &is_export_output, &mut entries, &mut seen_dst, &mut empty_dirs, 0)?;
            } else if abs.is_file() && !is_export_output(&abs) {
                let dst_rel = strip_rel_prefix(rel, &strip);
                if seen_dst.insert(dst_rel.clone()) {
                    entries.push((abs, rel.clone(), dst_rel));
                }
            }
        }
        // Preserve filtered `.meta.json` on ancestor directories that were partially included
        if !single_dir {
            let mut dir_children: BTreeMap<String, HashSet<String>> = BTreeMap::new();
            for (_, src_rel, _) in &entries {
                let mut cur = src_rel.as_str();
                while let Some((parent, child)) = cur.rsplit_once('/') {
                    if !strip.is_empty() && parent.len() < strip.len() {
                        break;
                    }
                    dir_children.entry(parent.to_string()).or_default().insert(child.to_string());
                    if parent == strip {
                        break;
                    }
                    cur = parent;
                }
                if strip.is_empty() && !cur.contains('/') {
                    dir_children.entry(String::new()).or_default().insert(cur.to_string());
                }
            }
            for (src_dir, kept) in dir_children {
                let dst_dir = if src_dir == strip {
                    String::new()
                } else {
                    strip_rel_prefix(&src_dir, &strip)
                };
                let dst_meta_rel = if dst_dir.is_empty() {
                    crate::folder::DIR_META_FILE.to_string()
                } else {
                    format!("{}/{}", dst_dir, crate::folder::DIR_META_FILE)
                };
                if seen_dst.contains(&dst_meta_rel) {
                    continue;
                }
                let src_meta = if src_dir.is_empty() {
                    folder.root.join(crate::folder::DIR_META_FILE)
                } else {
                    folder.root.join(&src_dir).join(crate::folder::DIR_META_FILE)
                };
                if let Ok(raw) = std::fs::read_to_string(&src_meta) {
                    if let Some(filtered) = filter_dir_meta(&raw, &kept) {
                        partial_meta.insert(dst_meta_rel, filtered.into_bytes());
                    }
                }
            }
        }
    }

    let total = entries.len();
    let mut used_attachments: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut docs = 0usize;

    for (idx, (abs, src_rel, dst_rel)) in entries.iter().enumerate() {
        let name = dst_rel.rsplit('/').next().unwrap_or(dst_rel);
        let zip_path = format!("data/{}", dst_rel);
        let disk_len = std::fs::metadata(abs)
            .map_err(|e| format!("{}: {}", src_rel, e))?
            .len();
        w.peek_write_limits(&zip_path, disk_len)?;
        match crate::folder::EditKind::of(name) {
            Some(crate::folder::EditKind::Markdown) => {
                let raw = std::fs::read(abs).map_err(|e| format!("{}: {}", src_rel, e))?;
                let text = folder.read_raw(src_rel)?;
                let editor = crate::folder::to_editor(&text);
                for att in crate::attach::refs(&editor) {
                    let refs = used_attachments.entry(att).or_default();
                    if !refs.iter().any(|r| r == src_rel) {
                        refs.push(src_rel.clone());
                    }
                }
                let depth_changed = src_rel.matches('/').count() != dst_rel.matches('/').count();
                let has_legacy_assets = text.contains(".assets/");
                if (depth_changed || has_legacy_assets) && !crate::attach::refs(&editor).is_empty() {
                    let rewritten = crate::folder::attach_to_links(&editor, dst_rel);
                    w.add_file(&zip_path, rewritten.as_bytes())?;
                } else {
                    w.add_file(&zip_path, &raw)?;
                }
                docs += 1;
            }
            Some(crate::folder::EditKind::MindMap | crate::folder::EditKind::Whiteboard) => {
                let raw = std::fs::read(abs).map_err(|e| format!("{}: {}", src_rel, e))?;
                let text = String::from_utf8_lossy(&raw);
                for att in crate::attach::refs(&text) {
                    let refs = used_attachments.entry(att).or_default();
                    if !refs.iter().any(|r| r == src_rel) {
                        refs.push(src_rel.clone());
                    }
                }
                w.add_file(&zip_path, &raw)?;
                docs += 1;
            }
            None => {
                let raw = std::fs::read(abs).map_err(|e| format!("{}: {}", src_rel, e))?;
                w.add_file(&zip_path, &raw)?;
                if name != crate::folder::DIR_META_FILE {
                    docs += 1;
                }
            }
        }
        on_progress(idx + 1, total, "");
    }

    for (dst_meta_rel, bytes) in partial_meta {
        w.add_file(&format!("data/{}", dst_meta_rel), &bytes)?;
    }
    for empty_dir in empty_dirs {
        w.add_dir(&format!("data/{}/", empty_dir))?;
    }

    let attach_root = folder.root.join(crate::folder::SIDECAR_DIR).join("attachments");
    let mut files = 0usize;
    let mut missing_attachments: Vec<String> = Vec::new();
    let total_att = used_attachments.len();
    for (att_idx, (att, ref_docs)) in used_attachments.iter().enumerate() {
        if att_idx == 0 || (att_idx + 1) % 20 == 0 || att_idx + 1 == total_att {
            on_progress(att_idx + 1, total_att, "正在打包附件…");
        }
        let disk = crate::attach::sharded(&attach_root, att)
            .filter(|p| p.is_file())
            .or_else(|| crate::attach::path_of(&attach_root, att).filter(|p| p.is_file()))
            .or_else(|| folder.find_picture(att));
        let docs_label = ref_docs.join("、");
        if let Some(p) = disk {
            match std::fs::metadata(&p) {
                Ok(meta) => {
                    let shard = crate::attach::shard_of(att).unwrap_or_default();
                    let zip_path = format!("data/{}/attachments/{}{}", crate::folder::SIDECAR_DIR, shard, att);
                    w.peek_write_limits(&zip_path, meta.len())?;
                    match std::fs::read(&p) {
                        Ok(bytes) => {
                            w.add_file(&zip_path, &bytes)?;
                            files += 1;
                        }
                        Err(e) => {
                            missing_attachments.push(format!("{att}（引用文档：{docs_label}）：读取失败（{e}）"));
                        }
                    }
                }
                Err(e) => {
                    missing_attachments.push(format!("{att}（引用文档：{docs_label}）：无法读取元数据（{e}）"));
                }
            }
        } else {
            missing_attachments.push(format!("{att}（引用文档：{docs_label}）：附件文件不存在"));
        }
    }

    on_progress(total, total, "正在写入压缩包，请稍候…");

    let created = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let manifest = json!({
        "format": DIR_FORMAT,
        "version": 1,
        "app_version": env!("CARGO_PKG_VERSION"),
        "created": created,
        "library": {
            "title": title,
            "kind": "folder",
            "source": "",
            "exts": folder.filter.exts,
            "max_mb": folder.filter.max_mb,
        },
        "scope": if is_whole { "library" } else { "nodes" },
    });
    w.finish(&manifest)?;
    Ok(DirExportReport { docs, files, missing_attachments })
}
