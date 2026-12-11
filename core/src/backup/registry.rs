//! Registry validation and library summaries.

use super::*;

pub(super) struct ValidatedRegistry {
    pub(super) note_ids: HashSet<String>,
    pub(super) bound_sources: Vec<String>,
}

/// Strictly validate `libraries.json` using the exact same required-field contract
/// as desktop startup `load_registry`: top-level object with a `libraries` array,
/// where every entry has string fields `id` (non-empty), `kind` (non-empty),
/// `title` (non-empty), `source`, and `tree`.
pub(super) fn validate_registry_bytes(bytes: &[u8]) -> Result<ValidatedRegistry, String> {
    let val = serde_json::from_slice::<serde_json::Value>(bytes)
        .map_err(|e| format!("libraries.json 不是有效的 JSON：{}", e))?;
    let arr = val
        .as_object()
        .and_then(|o| o.get("libraries"))
        .and_then(|v| v.as_array())
        .ok_or_else(|| "libraries.json 必须是包含 libraries 数组的 JSON 对象".to_string())?;
    let mut note_ids = HashSet::new();
    let mut bound_sources = Vec::new();
    for (idx, item) in arr.iter().enumerate() {
        let obj = item
            .as_object()
            .ok_or_else(|| format!("libraries.json 第 {} 项不是对象", idx + 1))?;
        let id = obj
            .get("id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("libraries.json 第 {} 项缺少有效的 id 字段", idx + 1))?;
        let kind = obj
            .get("kind")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("libraries.json 中知识库「{}」缺少有效的 kind 字段", id))?;
        let _title = obj
            .get("title")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("libraries.json 中知识库「{}」缺少有效的 title 字段", id))?;
        let src = obj
            .get("source")
            .and_then(|v| v.as_str())
            .ok_or_else(|| format!("libraries.json 中知识库「{}」缺少字符串类型的 source 字段", id))?
            .trim();
        let _tree = obj
            .get("tree")
            .and_then(|v| v.as_str())
            .ok_or_else(|| format!("libraries.json 中知识库「{}」缺少字符串类型的 tree 字段", id))?;
        if !src.is_empty() {
            let p = fs::canonicalize(src).unwrap_or_else(|_| PathBuf::from(src));
            bound_sources.push(normalize_path_key(&p.to_string_lossy()));
        }
        if kind == "notes" {
            note_ids.insert(id.to_string());
        }
    }
    Ok(ValidatedRegistry {
        note_ids,
        bound_sources,
    })
}

/// Enforce bidirectional consistency between `libraries.json` and `repos/<id>/notes.db`:
/// every `notes.db` on disk must be registered as `kind == "notes"`, and every registered
/// internal notes library must have a corresponding `notes.db`.
pub(super) fn verify_notes_registry_consistency(
    reg: Option<&ValidatedRegistry>,
    repos_root: &Path,
    action: &str,
) -> Result<(), String> {
    let mut disk_note_ids: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    if repos_root.is_dir() {
        for entry in fs::read_dir(repos_root)
            .map_err(|e| format!("读取知识库目录失败：{}", e))?
            .flatten()
        {
            let p = entry.path();
            if p.is_dir() && p.join("notes.db").is_file() {
                if let Some(name) = entry.file_name().to_str() {
                    disk_note_ids.insert(name.to_string());
                }
            }
        }
    }
    match reg {
        None => {
            if !disk_note_ids.is_empty() {
                return Err(format!(
                    "存在内部笔记库（{}）但缺少有效的 libraries.json，已中止{}",
                    disk_note_ids.into_iter().collect::<Vec<_>>().join("、"),
                    action
                ));
            }
        }
        Some(r) => {
            for nid in &disk_note_ids {
                if !r.note_ids.contains(nid) {
                    return Err(format!(
                        "内部笔记库「{}」未在 libraries.json 中注册为内部笔记库，已中止{}",
                        nid, action
                    ));
                }
            }
            let mut missing: Vec<&String> = r
                .note_ids
                .iter()
                .filter(|id| !disk_note_ids.contains(id.as_str()))
                .collect();
            missing.sort();
            if !missing.is_empty() {
                return Err(format!(
                    "libraries.json 中声明的内部笔记库缺少 notes.db（{}），已中止{}",
                    missing.into_iter().cloned().collect::<Vec<_>>().join("、"),
                    action
                ));
            }
        }
    }
    Ok(())
}

/// Remove machine-local directory ownership flags (`cloned_by_app`) from a
/// `libraries.json` and serialise it again. Returns `None` when the file is not
/// a JSON library list: restoring such a file would make the registry fall back
/// to an empty list on the next start, so the caller keeps the current one.
pub(super) fn sanitize_libraries_for_restore(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut val = serde_json::from_slice::<serde_json::Value>(bytes).ok()?;
    let strip = |libs: &mut Vec<serde_json::Value>| {
        for item in libs {
            if let Some(obj) = item.as_object_mut() {
                obj.remove("cloned_by_app");
            }
        }
    };
    let libs = match val.get_mut("libraries").and_then(|v| v.as_array_mut()) {
        Some(libs) => libs,
        None => val.as_array_mut()?,
    };
    strip(libs);
    serde_json::to_vec_pretty(&val).ok()
}

/// Clear machine-local directory ownership flags (`cloned_by_app`) when exporting
/// `libraries.json` so restoring on another machine never grants recursive-delete
/// permission over an existing directory at the same path.
pub(super) fn sanitize_libraries_for_backup(bytes: &[u8]) -> Vec<u8> {
    sanitize_libraries_for_restore(bytes).unwrap_or_else(|| bytes.to_vec())
}

pub(super) fn read_library_summaries(config_dir: &Path) -> Vec<BackupLibrarySummary> {
    let Ok(text) = fs::read_to_string(config_dir.join("libraries.json")) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Vec::new();
    };
    let Some(arr) = val
        .get("libraries")
        .and_then(|v| v.as_array())
        .or_else(|| val.as_array())
    else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let id = item.get("id")?.as_str()?.to_string();
            let title = item
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or(&id)
                .to_string();
            let kind = item
                .get("kind")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string();
            let internal = kind == "notes";
            Some(BackupLibrarySummary {
                id,
                title,
                kind,
                internal,
            })
        })
        .collect()
}
