//! Applying a staged restore.

use super::*;

/// Apply a staged restore if `<data_dir>/.pending_restore/ready.json` exists.
/// MUST be called at startup before `AppState::new` opens any SQLite databases.
pub fn apply_pending_restore(
    config_dir: &Path,
    data_dir: &Path,
) -> Result<Option<BackupManifest>, String> {
    let pending = data_dir.join(PENDING_DIR);
    let rb_failed = pending.join(ROLLBACK_FAILED_FILE);
    if rb_failed.is_file() {
        let prev = fs::read_to_string(&rb_failed).unwrap_or_default();
        return Err(format!(
            "上次还原失败且自动回滚未完成，已阻止启动以避免加载混合版本数据（请检查 .restore_bak 手动恢复后移除 .pending_restore/{}）：{} {}",
            ROLLBACK_FAILED_FILE,
            prev.trim(),
            ROLLBACK_FAILED_MARKER
        ));
    }
    let done_marker = data_dir.join(RESTORE_DONE_MARKER);
    if done_marker.is_file() {
        // Restore already finished on a prior launch (even if `ready.json` was
        // momentarily locked during cleanup); never replay it.
        if !pending.exists() || fs::remove_dir_all(&pending).is_ok() {
            let _ = fs::remove_file(&done_marker);
        }
        return Ok(None);
    }
    let ready = pending.join(READY_FILE);
    if !ready.is_file() {
        return Ok(None);
    }

    let manifest: BackupManifest = {
        let file = File::open(&ready).map_err(|e| format!("读取待还原清单失败：{}", e))?;
        let bytes = read_limited(file, MAX_MANIFEST_BYTES, "待还原清单")?;
        let s = String::from_utf8(bytes).map_err(|e| format!("待还原清单不是 UTF-8：{}", e))?;
        serde_json::from_str(&s).map_err(|e| format!("解析待还原清单失败：{}", e))?
    };

    let pending_cfg = pending.join("config");
    let pending_data = pending.join("data");
    let pending_repos = pending_data.join("repos");
    let pending_libs_path = pending_cfg.join("libraries.json");

    // 0. Read-only pre-flight validation BEFORE touching `.restore_bak` or any
    //    live config/database. A rejected restore must leave the previous
    //    `.restore_bak` recovery copy and all live files completely untouched.
    let collect_bound_sources_lenient = |path: &Path| -> Vec<String> {
        fs::read_to_string(path)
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
            .collect()
    };
    let staged_reg = if pending_libs_path.is_file() {
        let raw = fs::read(&pending_libs_path)
            .map_err(|e| format!("读取备份中的 libraries.json 失败：{}", e))?;
        if sanitize_libraries_for_restore(&raw).is_none() {
            return Err("备份中的 libraries.json 格式无效，已中止还原以避免注册表与数据库错配".into());
        }
        Some(validate_registry_bytes(&raw)?)
    } else {
        None
    };
    verify_notes_registry_consistency(staged_reg.as_ref(), &pending_repos, "还原")?;

    let mut bound_sources = collect_bound_sources_lenient(&config_dir.join("libraries.json"));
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
    // Reject the restore up front if any staged repo target (`notes.db`, `attachments/`,
    // `virtual-tree.json`) would overwrite a directory or file bound as an external user source.
    if pending_repos.is_dir() {
        for entry in fs::read_dir(&pending_repos).map_err(|e| e.to_string())?.flatten() {
            let src_repo = entry.path();
            if !src_repo.is_dir() {
                continue;
            }
            let dst_repo = data_dir.join("repos").join(entry.file_name());
            for (rel_item, is_dir) in [
                ("notes.db", false),
                ("attachments", true),
                (crate::node_id::VIRTUAL_TREE_FILE, false),
            ] {
                let src_item = src_repo.join(rel_item);
                let present = if is_dir { src_item.is_dir() } else { src_item.is_file() };
                if present {
                    let dst_item = dst_repo.join(rel_item);
                    if path_overlaps_bound_source(&dst_item) {
                        return Err(format!(
                            "还原目标 {} 与已绑定的外部资料源路径重叠，为防止覆盖用户文档已中止还原",
                            dst_item.display()
                        ));
                    }
                }
            }
        }
    }

    // Verify every staged SQLite database (`notes.db` and top-level `*.db`) is readable
    // and structurally valid BEFORE touching `.restore_bak` or any live files.
    for db_name in TOP_SQLITE_DBS {
        let src = pending_data.join(db_name);
        if src.is_file() {
            verify_sqlite_file(&src, None, &format!("data/{db_name}"))?;
        }
    }
    if pending_repos.is_dir() {
        for entry in fs::read_dir(&pending_repos).map_err(|e| e.to_string())?.flatten() {
            let src_repo = entry.path();
            if !src_repo.is_dir() {
                continue;
            }
            let src_db = src_repo.join("notes.db");
            if src_db.is_file() {
                let label = format!("data/repos/{}/notes.db", entry.file_name().to_string_lossy());
                verify_sqlite_file(&src_db, Some("notes"), &label)?;
            }
        }
    }
    // Check `data/dicts` replacement target against bound external sources.
    let pending_dicts_check = pending_data.join("dicts");
    if manifest.include_dicts && pending_dicts_check.is_dir() {
        let dst_dicts = data_dir.join("dicts");
        if path_overlaps_bound_source(&dst_dicts) {
            return Err(format!(
                "还原词典目标 {} 与已绑定的外部资料源路径重叠，为防止覆盖用户文档已中止还原",
                dst_dicts.display()
            ));
        }
    }

    let bak_root = data_dir.join(BACKUP_OLD_DIR);
    let in_progress = pending.join("in_progress");
    if !in_progress.exists() && bak_root.exists() {
        fs::remove_dir_all(&bak_root).map_err(|e| {
            format!(
                "无法清理上次还原留下的回滚目录（{}），请关闭占用程序后重试：{}",
                bak_root.display(),
                e
            )
        })?;
    }
    fs::create_dir_all(&bak_root).map_err(|e| format!("创建回滚备份目录失败：{}", e))?;
    fs::write(&in_progress, b"1").map_err(|e| format!("写入还原状态标记失败：{}", e))?;
    fs::create_dir_all(config_dir).map_err(|e| format!("创建配置目录失败：{}", e))?;
    fs::create_dir_all(data_dir).map_err(|e| format!("创建数据目录失败：{}", e))?;

    let mut journal: Vec<RollbackEntry> = Vec::new();
    let apply_res = (|| -> Result<(), String> {
        // 1. Restore config files (strictly whitelisted to `CONFIG_FILES`)
        if pending_cfg.is_dir() {
            let mut cfg_files = Vec::new();
            collect_dir_files(&pending_cfg, &pending_cfg, &mut cfg_files, 0)?;
            for (rel, src) in cfg_files {
                if !CONFIG_FILES.contains(&rel.as_str()) {
                    continue;
                }
                let dst = config_dir.join(&rel);
                let bak = bak_root.join("config").join(&rel);
                let existed = dst.is_file();
                backup_existing_file(&dst, &bak)?;
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                }
                let bytes = fs::read(&src)
                    .map_err(|e| format!("读取备份中的配置文件失败（{}）：{}", rel, e))?;
                // A backup is untrusted input: never restore ownership flags that
                // allow deleting an existing directory, and never re-enable an MCP
                // listener whose token the archive's author already knows.
                let bytes = match rel.as_str() {
                    "libraries.json" => sanitize_libraries_for_restore(&bytes).ok_or_else(|| {
                        "备份中的 libraries.json 格式无效，已中止还原".to_string()
                    })?,
                    "mcp.json" => match strip_mcp_secrets(&bytes) {
                        Ok(bytes) => bytes,
                        Err(e) => {
                            eprintln!("备份里的 mcp.json 无法解析，已保留当前设置：{e}");
                            continue;
                        }
                    },
                    _ => bytes,
                };
                write_file_atomic(&dst, &bytes)
                    .map_err(|e| format!("还原配置文件失败（{}）：{}", rel, e))?;
                journal.push(RollbackEntry::File { dst, bak, existed });
            }
        }

        // 2. Restore top-level data files (`*.db`, `workspace.json`)
        for db_name in TOP_SQLITE_DBS {
            let src = pending_data.join(db_name);
            if src.is_file() {
                let dst = data_dir.join(db_name);
                let bak = bak_root.join("data").join(db_name);
                let existed = dst.is_file();
                backup_existing_sqlite(&dst, &bak)?;
                copy_sqlite_atomic(&src, &dst)
                    .map_err(|e| format!("还原数据库失败（{}）：{}", db_name, e))?;
                journal.push(RollbackEntry::Sqlite { dst, bak, existed });
            }
        }
        let pending_ws = pending_data.join("workspace.json");
        if pending_ws.is_file() {
            let dst = data_dir.join("workspace.json");
            let bak = bak_root.join("data").join("workspace.json");
            let existed = dst.is_file();
            backup_existing_file(&dst, &bak)?;
            copy_file_atomic(&pending_ws, &dst).map_err(|e| format!("还原工作区失败：{}", e))?;
            journal.push(RollbackEntry::File { dst, bak, existed });
        }

        // 3. Restore internal note repos (`repos/<id>/notes.db` + `attachments/`)
        let mut restored_repos: HashSet<std::ffi::OsString> = HashSet::new();
        if pending_repos.is_dir() {
            for entry in fs::read_dir(&pending_repos).map_err(|e| e.to_string())?.flatten() {
                let src_repo = entry.path();
                if !src_repo.is_dir() {
                    continue;
                }
                let repo_name = entry.file_name();
                restored_repos.insert(repo_name.clone());
                let dst_repo = data_dir.join("repos").join(&repo_name);
                let bak_repo = bak_root.join("data").join("repos").join(&repo_name);
                fs::create_dir_all(&dst_repo).map_err(|e| e.to_string())?;

                let src_db = src_repo.join("notes.db");
                if src_db.is_file() {
                    let dst_db = dst_repo.join("notes.db");
                    let bak_db = bak_repo.join("notes.db");
                    let existed = dst_db.is_file();
                    backup_existing_sqlite(&dst_db, &bak_db)?;
                    copy_sqlite_atomic(&src_db, &dst_db)
                        .map_err(|e| format!("还原笔记库失败（{}）：{}", dst_db.display(), e))?;
                    journal.push(RollbackEntry::Sqlite { dst: dst_db, bak: bak_db, existed });
                    // Drop stale rebuildable index/title caches for this repo, unless
                    // the cache path overlaps any pre- or post-restore bound user source.
                    let idx_cache = dst_repo.join("index");
                    if idx_cache.exists() && !path_overlaps_bound_source(&idx_cache) {
                        let _ = fs::remove_dir_all(&idx_cache);
                    }
                    let titles_cache = dst_repo.join("titles.bin");
                    if titles_cache.exists() && !path_overlaps_bound_source(&titles_cache) {
                        let _ = fs::remove_file(&titles_cache);
                    }
                }

                let src_att = src_repo.join("attachments");
                if src_att.is_dir() {
                    let dst_att = dst_repo.join("attachments");
                    let bak_att = bak_repo.join("attachments");
                    let existed = dst_att.is_dir();
                    if existed {
                        backup_existing_dir_atomic(&dst_att, &bak_att)?;
                    }
                    replace_dir_atomic(&src_att, &dst_att)?;
                    journal.push(RollbackEntry::Dir { dst: dst_att, bak: bak_att, existed });
                }

                let src_vt = src_repo.join(crate::node_id::VIRTUAL_TREE_FILE);
                if src_vt.is_file() {
                    let dst_vt = dst_repo.join(crate::node_id::VIRTUAL_TREE_FILE);
                    let bak_vt = bak_repo.join(crate::node_id::VIRTUAL_TREE_FILE);
                    let existed = dst_vt.is_file();
                    backup_existing_file(&dst_vt, &bak_vt)?;
                    copy_file_atomic(&src_vt, &dst_vt)
                        .map_err(|e| format!("还原只读库节点映射失败（{}）：{}", dst_vt.display(), e))?;
                    journal.push(RollbackEntry::File { dst: dst_vt, bak: bak_vt, existed });
                }
            }
        }
        // Back up and remove any post-backup internal notes repo directories not
        // present in the restored archive — ONLY when this backup actually restored
        // a valid `libraries.json` (otherwise the target's existing registry still
        // references its local notes libraries).
        let dst_repos_root = data_dir.join("repos");
        if staged_reg.is_some() && dst_repos_root.is_dir() {
            for entry in fs::read_dir(&dst_repos_root).map_err(|e| e.to_string())?.flatten() {
                let dst_repo = entry.path();
                if !dst_repo.is_dir() {
                    continue;
                }
                let repo_name = entry.file_name();
                if restored_repos.contains(&repo_name) {
                    continue;
                }
                if !dst_repo.join("notes.db").is_file() {
                    continue;
                }
                if path_overlaps_bound_source(&dst_repo) {
                    continue;
                }
                let bak_repo = bak_root.join("data").join("repos").join(&repo_name);
                backup_existing_dir_atomic(&dst_repo, &bak_repo)?;
                journal.push(RollbackEntry::Dir { dst: dst_repo.clone(), bak: bak_repo, existed: true });
                fs::remove_dir_all(&dst_repo)
                    .map_err(|e| format!("清理多余知识库目录失败（{}）：{}", dst_repo.display(), e))?;
            }
        }

        // 4. Optional dictionaries
        let pending_dicts = pending_data.join("dicts");
        if manifest.include_dicts && pending_dicts.is_dir() {
            let dst_dicts = data_dir.join("dicts");
            let bak_dicts = bak_root.join("data").join("dicts");
            let existed = dst_dicts.is_dir();
            if existed {
                backup_existing_dir_atomic(&dst_dicts, &bak_dicts)?;
            }
            replace_dir_atomic(&pending_dicts, &dst_dicts)?;
            journal.push(RollbackEntry::Dir { dst: dst_dicts.clone(), bak: bak_dicts, existed });
            relocate_managed_dict_paths(config_dir, manifest.source_dicts_dir.as_deref(), &dst_dicts);
        }

        // 5. Record that `marks.db` was just restored from a full backup so writable
        // folder libraries push restored bookmarks back to `.smart-library/meta.json`
        // instead of letting stale sidecar files overwrite them on first load.
        // Fail and roll back if this marker cannot be written.
        let marker_dst = data_dir.join(RESTORE_MARKS_MARKER);
        let marker_bak = bak_root.join("data").join(RESTORE_MARKS_MARKER);
        let marker_existed = marker_dst.is_file();
        backup_existing_file(&marker_dst, &marker_bak)?;
        write_file_atomic(&marker_dst, b"*")
            .map_err(|e| format!("写入还原书签优先标记失败：{}", e))?;
        journal.push(RollbackEntry::File { dst: marker_dst, bak: marker_bak, existed: marker_existed });

        Ok(())
    })();

    if let Err(err) = apply_res {
        if let Err(rb_err) = rollback_restore_journal(journal) {
            let msg = format!("{} {} 回滚失败：{}", err, ROLLBACK_FAILED_MARKER, rb_err);
            let _ = fs::write(&rb_failed, msg.as_bytes());
            return Err(msg);
        }
        return Err(err);
    }

    // Persist the durable completion marker OUTSIDE `.pending_restore/` BEFORE
    // deleting any staged files so that even if `ready.json` is locked on Windows
    // and `remove_dir_all` partially deletes `.pending_restore/`, the next launch
    // still sees `<data_dir>/.restore_done` and never replays.
    let _ = write_file_atomic(&done_marker, b"1");
    match fs::remove_dir_all(&pending) {
        Ok(()) => {
            let _ = fs::remove_file(&done_marker);
        }
        Err(e) => {
            let _ = fs::rename(&ready, pending.join("ready.done.json"));
            eprintln!("清理还原暂存目录失败（已写入 .restore_done，不会再次还原）：{e}");
        }
    }
    Ok(Some(manifest))
}

/// Disarm a failed startup restore so subsequent launches do not replay the
/// pending archive and overwrite edits made after the failed launch, while
/// keeping `.restore_bak` intact and recording the failure reason.
pub fn disarm_failed_restore(data_dir: &Path, reason: &str) {
    let pending = data_dir.join(PENDING_DIR);
    let ready = pending.join(READY_FILE);
    if ready.is_file() {
        let failed = pending.join("failed.json");
        let _ = fs::rename(&ready, &failed);
    }
    let _ = fs::write(pending.join("error.txt"), reason.as_bytes());
}

pub(super) fn normalize_path_key(p: &str) -> String {
    let s = p.trim().replace('\\', "/");
    let s = s.trim_end_matches('/');
    #[cfg(windows)]
    {
        s.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        s.to_string()
    }
}

/// Update only the app-managed `dicts` directory entry recorded in the backup manifest
/// (`source_dicts_dir`), leaving all user-configured external dictionary paths intact.
pub(super) fn relocate_managed_dict_paths(
    config_dir: &Path,
    source_dicts_dir: Option<&str>,
    new_dicts_dir: &Path,
) {
    let Some(src_dir) = source_dicts_dir.filter(|s| !s.trim().is_empty()) else {
        return;
    };
    let cfg_path = config_dir.join("dicts.json");
    let Ok(text) = fs::read_to_string(&cfg_path) else {
        return;
    };
    let Ok(mut val) = serde_json::from_str::<serde_json::Value>(&text) else {
        return;
    };
    let Some(paths) = val.get_mut("paths").and_then(|v| v.as_array_mut()) else {
        return;
    };
    let src_key = normalize_path_key(src_dir);
    let new_dir_str = new_dicts_dir.to_string_lossy().into_owned();
    let new_key = normalize_path_key(&new_dir_str);
    if src_key == new_key {
        return;
    }
    let mut changed = false;
    let mut has_new_dir = paths
        .iter()
        .filter_map(|v| v.as_str())
        .any(|p| normalize_path_key(p) == new_key);
    let mut out: Vec<serde_json::Value> = Vec::with_capacity(paths.len() + 1);
    for item in paths.iter() {
        let Some(p) = item.as_str() else {
            out.push(item.clone());
            continue;
        };
        if normalize_path_key(p) == src_key {
            changed = true;
            if !has_new_dir {
                has_new_dir = true;
                out.push(serde_json::Value::String(new_dir_str.clone()));
            }
        } else {
            out.push(serde_json::Value::String(p.to_string()));
        }
    }
    if changed {
        *paths = out;
        if let Ok(updated) = serde_json::to_string_pretty(&val) {
            let _ = fs::write(&cfg_path, updated);
        }
    }
}
