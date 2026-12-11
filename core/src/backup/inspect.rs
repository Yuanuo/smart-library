//! Archive inspection, restore simulation and staging.

use super::*;

pub(super) fn validate_archive_rel_path(rel: &str) -> Result<PathBuf, String> {
    if rel.is_empty()
        || rel.starts_with('/')
        || rel.starts_with('\\')
        || rel.contains('\\')
        || rel.contains('\0')
    {
        return Err(format!("备份包包含非法路径：{}", rel));
    }
    let p = Path::new(rel);
    for comp in p.components() {
        match comp {
            Component::Normal(part) => {
                let s = part.to_string_lossy();
                if s.contains(':')
                    || s.ends_with('.')
                    || s.ends_with(' ')
                    || s.chars().any(|c| c.is_control())
                {
                    return Err(format!("备份包包含非法路径组件：{}", rel));
                }
            }
            _ => return Err(format!("备份包包含非法路径组件：{}", rel)),
        }
    }
    Ok(p.to_path_buf())
}

/// Inspect and validate a `.smartbak` archive without modifying any local files.
pub fn inspect_backup(archive_path: &Path) -> Result<BackupInspection, String> {
    let archive_bytes = fs::metadata(archive_path)
        .map_err(|e| format!("无法访问备份文件：{}", e))?
        .len();
    let f = File::open(archive_path).map_err(|e| format!("无法打开备份文件：{}", e))?;
    let mut zip =
        ZipArchive::new(f).map_err(|_| "这不是有效的 Smart Library 备份包（非 ZIP 格式）".to_string())?;

    let manifest: BackupManifest = {
        let mf = zip
            .by_name("manifest.json")
            .map_err(|_| "备份包缺少 manifest.json，不是有效的迁移备份包".to_string())?;
        let bytes = read_limited(mf, MAX_MANIFEST_BYTES, "备份清单")?;
        let s = String::from_utf8(bytes).map_err(|e| format!("备份清单不是 UTF-8：{}", e))?;
        serde_json::from_str(&s).map_err(|e| format!("解析备份清单失败：{}", e))?
    };

    if manifest.format != BACKUP_FORMAT {
        return Err(format!("不支持的备份格式：{}", manifest.format));
    }
    if manifest.version != BACKUP_VERSION {
        return Err(format!(
            "备份包版本（v{}）与当前程序（v{}）不兼容",
            manifest.version, BACKUP_VERSION
        ));
    }

    let mut names_in_zip = HashSet::new();
    for i in 0..zip.len() {
        let entry = zip
            .by_index(i)
            .map_err(|e| format!("读取备份包索引失败：{}", e))?;
        let name = entry.name().to_string();
        if name != "manifest.json" {
            validate_archive_rel_path(&name)?;
        }
        names_in_zip.insert(name);
    }

    let mut total_bytes: u64 = 0;
    for fe in &manifest.files {
        validate_archive_rel_path(&fe.path)?;
        if !names_in_zip.contains(&fe.path) {
            return Err(format!("备份包不完整，缺少文件：{}", fe.path));
        }
        total_bytes = total_bytes.saturating_add(fe.bytes);
    }

    let has_settings = manifest.files.iter().any(|f| f.path == "config/settings.json");
    let has_history = manifest.files.iter().any(|f| f.path == "data/history.db");
    let has_marks = manifest.files.iter().any(|f| f.path == "data/marks.db");
    let has_ai_chat = manifest.files.iter().any(|f| f.path == "data/ai_chat.db");
    let has_snapshots = manifest.files.iter().any(|f| f.path == "data/snapshots.db");
    let internal_notes_count = manifest
        .files
        .iter()
        .filter(|f| f.path.starts_with("data/repos/") && f.path.ends_with("/notes.db"))
        .count();
    let external_libs_count = manifest.libraries.iter().filter(|l| !l.internal).count();
    let cross_os = !manifest.source_os.is_empty() && manifest.source_os != std::env::consts::OS;

    Ok(BackupInspection {
        manifest,
        archive_bytes,
        total_bytes,
        has_settings,
        has_history,
        has_marks,
        has_ai_chat,
        has_snapshots,
        internal_notes_count,
        external_libs_count,
        cross_os,
        simulation: None,
    })
}

/// Perform a read-only dry-run simulation of restoring `archive_path` into
/// `(config_dir, data_dir)` without writing or modifying any files on disk.
/// Reuses the exact same registry validation, bidirectional notes consistency,
/// and external bound-source overlap checks enforced by `apply_pending_restore`.
pub fn simulate_restore(
    archive_path: &Path,
    config_dir: &Path,
    data_dir: &Path,
) -> Result<RestoreSimulation, String> {
    let inspection = inspect_backup(archive_path)?;
    let f = File::open(archive_path).map_err(|e| format!("无法打开备份文件：{}", e))?;
    let mut zip = ZipArchive::new(f).map_err(|e| format!("打开备份压缩包失败：{}", e))?;

    let mut sim = RestoreSimulation {
        can_restore: true,
        ..Default::default()
    };

    // 1. Validate `config/libraries.json` inside the archive (if present).
    let staged_reg = match zip.by_name("config/libraries.json") {
        Ok(entry) => {
            let raw = read_limited(entry, MAX_MANIFEST_BYTES, "备份中的 libraries.json")?;
            if sanitize_libraries_for_restore(&raw).is_none() {
                sim.blocking_errors.push(
                    "备份中的 libraries.json 格式无效，无法安全还原".to_string(),
                );
                None
            } else {
                match validate_registry_bytes(&raw) {
                    Ok(reg) => Some(reg),
                    Err(e) => {
                        sim.blocking_errors.push(e);
                        None
                    }
                }
            }
        }
        Err(_) => None,
    };

    // 2. Collect staged repo note DBs and repo target entries from the archive,
    //    and verify that every staged SQLite database (`notes.db` and top-level `*.db`)
    //    is a valid, readable SQLite database before approving the restore.
    let mut staged_note_ids: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut staged_repo_dirs: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut staged_repo_attachments: HashSet<String> = HashSet::new();
    let mut staged_repo_vts: HashSet<String> = HashSet::new();
    let mut has_staged_dicts = false;
    let mut sqlite_entries_to_verify: Vec<(String, Option<&'static str>)> = Vec::new();
    for i in 0..zip.len() {
        let Ok(entry) = zip.by_index(i) else { continue };
        let name = entry.name().replace('\\', "/");
        if let Some(rest) = name.strip_prefix("data/repos/") {
            if let Some((repo_id, sub)) = rest.split_once('/') {
                if !repo_id.is_empty() {
                    staged_repo_dirs.insert(repo_id.to_string());
                    if sub == "notes.db" {
                        staged_note_ids.insert(repo_id.to_string());
                        sqlite_entries_to_verify.push((name.clone(), Some("notes")));
                    } else if sub.starts_with("attachments/") && !sub.ends_with('/') {
                        staged_repo_attachments.insert(repo_id.to_string());
                    } else if sub == crate::node_id::VIRTUAL_TREE_FILE {
                        staged_repo_vts.insert(repo_id.to_string());
                    }
                }
            }
        } else if let Some(db_name) = name.strip_prefix("data/") {
            if TOP_SQLITE_DBS.contains(&db_name) {
                sqlite_entries_to_verify.push((name.clone(), None));
            } else if db_name.starts_with("dicts/") && !db_name.ends_with('/') {
                has_staged_dicts = true;
            }
        }
    }
    if !sqlite_entries_to_verify.is_empty() {
        let check_tmp = make_temp_dir("sl-restore-sim-db")?;
        for (idx, (entry_name, expected_tbl)) in sqlite_entries_to_verify.iter().enumerate() {
            if let Ok(mut zf) = zip.by_name(entry_name) {
                let probe = check_tmp.0.join(format!("check-{idx}.db"));
                let mut out = File::create(&probe)
                    .map_err(|e| format!("创建临时校验文件失败：{}", e))?;
                std::io::copy(&mut zf, &mut out)
                    .map_err(|e| format!("读取备份数据库失败（{}）：{}", entry_name, e))?;
                drop(out);
                if let Err(e) = verify_sqlite_file(&probe, *expected_tbl, entry_name) {
                    sim.blocking_errors.push(e);
                }
                let _ = fs::remove_file(&probe);
            }
        }
    }

    // Bidirectional consistency between staged libraries.json and staged notes.db files.
    match &staged_reg {
        None => {
            if !staged_note_ids.is_empty() && sim.blocking_errors.is_empty() {
                sim.blocking_errors.push(format!(
                    "备份包含内部笔记库（{}）但缺少有效的 libraries.json",
                    staged_note_ids.iter().cloned().collect::<Vec<_>>().join("、")
                ));
            }
        }
        Some(r) => {
            for nid in &staged_note_ids {
                if !r.note_ids.contains(nid) {
                    sim.blocking_errors.push(format!(
                        "备份中的内部笔记库「{}」未在 libraries.json 中注册为内部笔记库",
                        nid
                    ));
                }
            }
            let mut missing: Vec<&String> = r
                .note_ids
                .iter()
                .filter(|id| !staged_note_ids.contains(id.as_str()))
                .collect();
            missing.sort();
            if !missing.is_empty() {
                sim.blocking_errors.push(format!(
                    "备份的 libraries.json 声明了内部笔记库但缺少 notes.db（{}）",
                    missing.into_iter().cloned().collect::<Vec<_>>().join("、")
                ));
            }
        }
    }

    // 3. Collect pre-restore and post-restore bound external source paths.
    let mut bound_sources: Vec<String> = fs::read_to_string(config_dir.join("libraries.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| {
            v.get("libraries")
                .and_then(|a| a.as_array())
                .or_else(|| v.as_array())
                .cloned()
        })
        .unwrap_or_default()
        .into_iter()
        .filter_map(|item| {
            let src = item.get("source")?.as_str()?.trim();
            if src.is_empty() {
                return None;
            }
            let p = fs::canonicalize(src).unwrap_or_else(|_| PathBuf::from(src));
            Some(normalize_path_key(&p.to_string_lossy()))
        })
        .collect();
    if let Some(ref reg) = staged_reg {
        bound_sources.extend(reg.bound_sources.iter().cloned());
    }
    let path_overlaps_bound_source = |candidate: &Path| -> bool {
        let canon = fs::canonicalize(candidate).unwrap_or_else(|_| candidate.to_path_buf());
        let key = normalize_path_key(&canon.to_string_lossy());
        bound_sources.iter().any(|src_key| {
            src_key == &key
                || src_key.starts_with(&format!("{}/", key))
                || key.starts_with(&format!("{}/", src_key))
        })
    };

    // 4. Check write-target overlaps and summarize what will be overwritten or removed.
    for repo_id in &staged_repo_dirs {
        let dst_repo = data_dir.join("repos").join(repo_id);
        if staged_note_ids.contains(repo_id) {
            let dst_db = dst_repo.join("notes.db");
            if path_overlaps_bound_source(&dst_db) {
                sim.blocking_errors.push(format!(
                    "还原目标 {} 与已绑定的外部资料源路径重叠",
                    dst_db.display()
                ));
            } else if dst_db.is_file() {
                sim.will_overwrite_notes.push(repo_id.clone());
            }
        }
        if staged_repo_attachments.contains(repo_id) {
            let dst_att = dst_repo.join("attachments");
            if path_overlaps_bound_source(&dst_att) {
                sim.blocking_errors.push(format!(
                    "还原目标 {} 与已绑定的外部资料源路径重叠，还原会覆盖外部文档",
                    dst_att.display()
                ));
            }
        }
        if staged_repo_vts.contains(repo_id) {
            let dst_vt = dst_repo.join(crate::node_id::VIRTUAL_TREE_FILE);
            if path_overlaps_bound_source(&dst_vt) {
                sim.blocking_errors.push(format!(
                    "还原目标 {} 与已绑定的外部资料源路径重叠",
                    dst_vt.display()
                ));
            }
        }
    }

    // Check existing local config/DB files that will be overwritten.
    for fe in &inspection.manifest.files {
        if let Some(cfg_name) = fe.path.strip_prefix("config/") {
            if CONFIG_FILES.contains(&cfg_name) && config_dir.join(cfg_name).is_file() {
                sim.will_overwrite_files.push(cfg_name.to_string());
            }
        } else if let Some(db_name) = fe.path.strip_prefix("data/") {
            if (TOP_SQLITE_DBS.contains(&db_name) || db_name == "workspace.json")
                && data_dir.join(db_name).is_file()
            {
                sim.will_overwrite_files.push(db_name.to_string());
            }
        }
    }
    if inspection.manifest.include_dicts && has_staged_dicts {
        let dst_dicts = data_dir.join("dicts");
        if path_overlaps_bound_source(&dst_dicts) {
            sim.blocking_errors.push(format!(
                "还原词典目标 {} 与已绑定的外部资料源路径重叠，还原会覆盖外部文档",
                dst_dicts.display()
            ));
        } else if dst_dicts.is_dir() {
            sim.will_overwrite_files.push("dicts/".to_string());
        }
    }

    // Check local internal notes repos that exist now but are absent from the backup.
    // Only remove post-backup local repos when this backup actually restores a valid registry.
    let dst_repos_root = data_dir.join("repos");
    if staged_reg.is_some() && dst_repos_root.is_dir() {
        let mut entries: Vec<_> = fs::read_dir(&dst_repos_root)
            .map_err(|e| e.to_string())?
            .flatten()
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let dst_repo = entry.path();
            if !dst_repo.is_dir() {
                continue;
            }
            let Some(repo_id) = entry.file_name().to_str().map(|s| s.to_string()) else {
                continue;
            };
            if staged_repo_dirs.contains(&repo_id) || !dst_repo.join("notes.db").is_file() {
                continue;
            }
            if path_overlaps_bound_source(&dst_repo) {
                sim.preserved_external_repos.push(repo_id);
            } else {
                sim.will_remove_notes.push(repo_id);
            }
        }
    }

    if inspection.cross_os {
        sim.warnings.push("该备份来自其他操作系统，外部资料库路径可能需要重新定位。".into());
    }
    if !sim.will_remove_notes.is_empty() {
        sim.warnings.push(format!(
            "当前机器上有 {} 个备份中不存在的内部笔记库（{}），还原后将被移出（原数据会自动备份到 .restore_bak）。",
            sim.will_remove_notes.len(),
            sim.will_remove_notes.join("、")
        ));
    }

    sim.can_restore = sim.blocking_errors.is_empty();
    Ok(sim)
}

/// Extract and validate a `.smartbak` archive into `<data_dir>/.pending_restore/`.
/// The actual swap happens on next startup via `apply_pending_restore` before
/// any SQLite connection is opened.
pub fn stage_restore(archive_path: &Path, data_dir: &Path) -> Result<BackupManifest, String> {
    let inspection = inspect_backup(archive_path)?;
    let done_marker = data_dir.join(RESTORE_DONE_MARKER);
    if done_marker.is_file() {
        let _ = fs::remove_file(&done_marker);
    }
    let pending = data_dir.join(PENDING_DIR);
    if pending.exists() {
        fs::remove_dir_all(&pending)
            .map_err(|e| format!("清理旧的待还原暂存目录失败：{}", e))?;
    }
    fs::create_dir_all(&pending)
        .map_err(|e| format!("创建待还原暂存目录失败：{}", e))?;

    let res = (|| -> Result<BackupManifest, String> {
        let f = File::open(archive_path).map_err(|e| format!("无法打开备份文件：{}", e))?;
        let mut zip = ZipArchive::new(f).map_err(|e| format!("打开备份压缩包失败：{}", e))?;
        let mut total: u64 = 0;

        for fe in &inspection.manifest.files {
            if let Some(cfg_rel) = fe.path.strip_prefix("config/") {
                if !CONFIG_FILES.contains(&cfg_rel) {
                    continue;
                }
            } else if !fe.path.starts_with("data/") {
                continue;
            }
            let rel = validate_archive_rel_path(&fe.path)?;
            let out_path = pending.join(&rel);
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("创建暂存子目录失败：{}", e))?;
            }
            let entry = zip
                .by_name(&fe.path)
                .map_err(|e| format!("读取备份条目失败（{}）：{}", fe.path, e))?;
            if entry.size() > MAX_ENTRY_BYTES {
                return Err(format!("备份条目过大（{}）：{}", fe.path, entry.size()));
            }
            let remaining = MAX_RESTORE_BYTES.saturating_sub(total);
            let entry_cap = MAX_ENTRY_BYTES.min(remaining);
            let mut out = File::create(&out_path)
                .map_err(|e| format!("写入暂存文件失败（{}）：{}", out_path.display(), e))?;
            let mut limited = entry.take(entry_cap.saturating_add(1));
            let mut hasher = crate::sha256::Sha256::new();
            let mut buf = [0u8; 16 * 1024];
            let mut copied: u64 = 0;
            loop {
                let n = limited
                    .read(&mut buf)
                    .map_err(|e| format!("解压备份文件失败（{}）：{}", fe.path, e))?;
                if n == 0 {
                    break;
                }
                if fe.sha256.is_some() {
                    hasher.update(&buf[..n]);
                }
                out.write_all(&buf[..n])
                    .map_err(|e| format!("写入暂存文件失败（{}）：{}", out_path.display(), e))?;
                copied = copied.saturating_add(n as u64);
            }
            if copied > MAX_ENTRY_BYTES {
                return Err(format!("备份条目实际解压大小超过上限（{}）", fe.path));
            }
            if let Some(ref expected_hash) = fe.sha256 {
                let actual_hash = hasher.finalize_hex();
                if !actual_hash.eq_ignore_ascii_case(expected_hash) {
                    return Err(format!(
                        "备份包文件校验失败（{}）：内容已损坏或被篡改",
                        fe.path
                    ));
                }
            }
            total = total.saturating_add(copied);
            if total > MAX_RESTORE_BYTES {
                return Err("备份解压后超过大小上限".to_string());
            }
        }

        // Write `ready.json` last as the atomic commit marker for startup.
        let ready_tmp = pending.join("ready.json.tmp");
        let ready = pending.join(READY_FILE);
        let bytes = serde_json::to_vec_pretty(&inspection.manifest)
            .map_err(|e| format!("序列化还原标记失败：{}", e))?;
        fs::write(&ready_tmp, bytes).map_err(|e| format!("写入还原标记失败：{}", e))?;
        fs::rename(&ready_tmp, &ready).map_err(|e| format!("提交还原标记失败：{}", e))?;
        Ok(inspection.manifest)
    })();

    if res.is_err() {
        let _ = fs::remove_dir_all(&pending);
    }
    res
}
