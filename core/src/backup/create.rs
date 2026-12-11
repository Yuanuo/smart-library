//! Backup locks and archive creation.

use super::*;

/// Cross-process / cross-instance lock guard backed by `<data_dir>/.backup.lock`.
/// Hot backups acquire an exclusive lock; cross-DB note-delete and trash-restore
/// operations acquire a shared lock so no note can be dropped between `notes.db`
/// and `snapshots.db` even when multiple instances share the same data directory.
pub struct BackupLock(#[allow(dead_code)] File);

pub(super) const BACKUP_LOCK_FILE: &str = ".backup.lock";

pub(super) fn open_backup_lock_file(data_dir: &Path) -> Result<File, String> {
    fs::create_dir_all(data_dir).map_err(|e| format!("无法创建数据目录：{}", e))?;
    let lock_path = data_dir.join(BACKUP_LOCK_FILE);
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| format!("无法打开备份锁文件（{}）：{}", lock_path.display(), e))
}

pub fn lock_backup_exclusive(data_dir: &Path) -> Result<BackupLock, String> {
    let f = open_backup_lock_file(data_dir)?;
    f.lock()
        .map_err(|e| format!("获取备份独占锁失败：{}", e))?;
    Ok(BackupLock(f))
}

pub fn lock_backup_shared(data_dir: &Path) -> Result<BackupLock, String> {
    let f = open_backup_lock_file(data_dir)?;
    f.lock_shared()
        .map_err(|e| format!("获取备份共享锁失败：{}", e))?;
    Ok(BackupLock(f))
}

/// Create a consistent `.smartbak` archive from `config_dir` and `data_dir`.
pub fn create_backup(
    config_dir: &Path,
    data_dir: &Path,
    dest: &Path,
    app_version: &str,
    options: &BackupOptions,
) -> Result<BackupResult, String> {
    let _backup_lock = lock_backup_exclusive(data_dir)?;
    // Pre-flight consistency check BEFORE creating any archive so we never emit
    // a `.smartbak` that `apply_pending_restore` would later reject.
    let libs_path = config_dir.join("libraries.json");
    let validated_reg = if libs_path.is_file() {
        let raw = fs::read(&libs_path)
            .map_err(|e| format!("读取配置文件失败（{}）：{}", libs_path.display(), e))?;
        Some(validate_registry_bytes(&raw)?)
    } else {
        None
    };
    verify_notes_registry_consistency(validated_reg.as_ref(), &data_dir.join("repos"), "创建备份")?;

    if dest.is_dir() {
        return Err(format!("目标路径是已有文件夹，无法创建备份文件：{}", dest.display()));
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("无法创建目标目录：{}", e))?;
    }
    let tmp_dir = make_temp_dir("sl-backup-snap")?;
    let (tmp_zip_path, file) = {
        let mut created = None;
        let mut last_err = None;
        for _ in 0..32 {
            let cand = unique_backup_sibling(dest, "backup");
            match fs::OpenOptions::new().write(true).create_new(true).open(&cand) {
                Ok(f) => {
                    created = Some((cand, f));
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    last_err = Some(e);
                }
                Err(e) => {
                    return Err(format!("无法创建备份临时文件（{}）：{}", cand.display(), e));
                }
            }
        }
        created.ok_or_else(|| {
            format!(
                "无法创建独占备份临时文件（{}）：{}",
                dest.display(),
                last_err
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "重试次数已达上限".into())
            )
        })?
    };

    let result = (|| -> Result<BackupResult, String> {
        let mut zip = ZipWriter::new(file);
        let mut files: Vec<BackupFileEntry> = Vec::new();
        let mut total_bytes: u64 = 0;

        // 1. Config files
        for name in CONFIG_FILES {
            let p = config_dir.join(name);
            if !p.is_file() {
                continue;
            }
            let raw = fs::read(&p)
                .map_err(|e| format!("读取配置文件失败（{}）：{}", p.display(), e))?;
            if *name == "libraries.json" && sanitize_libraries_for_restore(&raw).is_none() {
                return Err(format!(
                    "知识库注册表（{}）格式无效或已损坏，无法创建一致的备份",
                    p.display()
                ));
            }
            let bytes = if !options.include_secrets && *name == "settings.json" {
                strip_settings_secrets(&raw)?
            } else if !options.include_secrets && *name == "mcp.json" {
                strip_mcp_secrets(&raw)?
            } else if *name == "libraries.json" {
                sanitize_libraries_for_backup(&raw)
            } else {
                raw
            };
            add_bytes_to_zip(
                &mut zip,
                &format!("config/{}", name),
                &bytes,
                CompressionMethod::Deflated,
                &mut files,
                &mut total_bytes,
            )?;
        }

        // 2. Internal notes libraries (`repos/<id>/notes.db` + `attachments/`)
        // IMPORTANT: Snapshot internal `notes.db` BEFORE `snapshots.db` (trash).
        // Deleting a note writes its trash copy into `snapshots.db` first and
        // then deletes the row from `notes.db`. Taking `notes.db` before
        // `snapshots.db` guarantees a note deleted during a hot backup is
        // captured in at least one of them (never lost from both).
        let repos_dir = data_dir.join("repos");
        if repos_dir.is_dir() {
            let mut repo_entries: Vec<_> = fs::read_dir(&repos_dir)
                .map_err(|e| format!("读取知识库目录失败：{}", e))?
                .filter_map(|e| e.ok())
                .collect();
            repo_entries.sort_by_key(|e| e.file_name());
            for entry in repo_entries {
                let repo_path = entry.path();
                if !repo_path.is_dir() {
                    continue;
                }
                let Some(repo_id) = entry.file_name().to_str().map(|s| s.to_string()) else {
                    continue;
                };
                let notes_db = repo_path.join("notes.db");
                if notes_db.is_file() {
                    let snap = tmp_dir.0.join(format!("repo-{}-notes.db", repo_id));
                    snapshot_sqlite(&notes_db, &snap)?;
                    add_file_to_zip(
                        &mut zip,
                        &format!("data/repos/{}/notes.db", repo_id),
                        &snap,
                        CompressionMethod::Deflated,
                        &mut files,
                        &mut total_bytes,
                    )?;
                    let _ = fs::remove_file(&snap);
                }
                let attach_dir = repo_path.join("attachments");
                if attach_dir.is_dir() {
                    let mut att_files = Vec::new();
                    collect_dir_files(&attach_dir, &attach_dir, &mut att_files, 0)?;
                    for (rel, full) in att_files {
                        add_file_to_zip(
                            &mut zip,
                            &format!("data/repos/{}/attachments/{}", repo_id, rel),
                            &full,
                            compression_for_ext(&full),
                            &mut files,
                            &mut total_bytes,
                        )?;
                    }
                }
                let vt_file = repo_path.join(crate::node_id::VIRTUAL_TREE_FILE);
                if vt_file.is_file() {
                    add_file_to_zip(
                        &mut zip,
                        &format!("data/repos/{}/{}", repo_id, crate::node_id::VIRTUAL_TREE_FILE),
                        &vt_file,
                        CompressionMethod::Deflated,
                        &mut files,
                        &mut total_bytes,
                    )?;
                }
            }
        }

        // 3. Top-level SQLite databases (hot snapshot via VACUUM INTO, after `notes.db`)
        for db_name in TOP_SQLITE_DBS {
            let src = data_dir.join(db_name);
            if !src.is_file() {
                continue;
            }
            let snap = tmp_dir.0.join(db_name);
            snapshot_sqlite(&src, &snap)?;
            add_file_to_zip(
                &mut zip,
                &format!("data/{}", db_name),
                &snap,
                CompressionMethod::Deflated,
                &mut files,
                &mut total_bytes,
            )?;
            let _ = fs::remove_file(&snap);
        }

        // 4. Workspace layout
        let ws = data_dir.join("workspace.json");
        if ws.is_file() {
            add_file_to_zip(
                &mut zip,
                "data/workspace.json",
                &ws,
                CompressionMethod::Deflated,
                &mut files,
                &mut total_bytes,
            )?;
        }

        // 5. Optional imported dictionaries (`data/dicts/`)
        if options.include_dicts {
            let dicts_dir = data_dir.join("dicts");
            if dicts_dir.is_dir() {
                let mut dict_files = Vec::new();
                collect_dir_files(&dicts_dir, &dicts_dir, &mut dict_files, 0)?;
                for (rel, full) in dict_files {
                    add_file_to_zip(
                        &mut zip,
                        &format!("data/dicts/{}", rel),
                        &full,
                        compression_for_ext(&full),
                        &mut files,
                        &mut total_bytes,
                    )?;
                }
            }
        }

        let manifest = BackupManifest {
            format: BACKUP_FORMAT.to_string(),
            version: BACKUP_VERSION,
            app_version: app_version.to_string(),
            created_at: now_unix(),
            source_os: std::env::consts::OS.to_string(),
            include_secrets: options.include_secrets,
            include_dicts: options.include_dicts,
            source_dicts_dir: options
                .include_dicts
                .then(|| data_dir.join("dicts").to_string_lossy().into_owned()),
            libraries: read_library_summaries(config_dir),
            files,
        };
        let manifest_bytes =
            serde_json::to_vec_pretty(&manifest).map_err(|e| format!("序列化清单失败：{}", e))?;
        if manifest_bytes.len() as u64 > MAX_MANIFEST_BYTES {
            return Err(format!(
                "备份清单超过大小上限（{} MB），无法生成可还原的备份包",
                MAX_MANIFEST_BYTES / (1024 * 1024)
            ));
        }
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        zip.start_file("manifest.json", opts)
            .map_err(|e| format!("写入清单失败：{}", e))?;
        zip.write_all(&manifest_bytes)
            .map_err(|e| format!("写入清单内容失败：{}", e))?;

        let mut finished = zip
            .finish()
            .map_err(|e| format!("完成备份归档失败：{}", e))?;
        finished
            .flush()
            .map_err(|e| format!("刷新备份文件失败：{}", e))?;
        drop(finished);

        if dest.is_dir() {
            return Err(format!("目标路径是已有文件夹，无法覆盖为备份文件：{}", dest.display()));
        }
        if fs::rename(&tmp_zip_path, dest).is_err() {
            let mut backup: Option<PathBuf> = None;
            if dest.is_file() {
                let bak = unique_backup_sibling(dest, "backup-bak");
                if fs::rename(dest, &bak).is_ok() {
                    backup = Some(bak);
                }
            }
            if let Err(e) = fs::rename(&tmp_zip_path, dest) {
                if let Some(bak) = backup {
                    let _ = fs::rename(&bak, dest);
                }
                return Err(format!("保存备份文件失败（{}）：{}", dest.display(), e));
            }
            if let Some(bak) = backup {
                let _ = fs::remove_file(&bak);
            }
        }
        let archive_bytes = fs::metadata(dest).map(|m| m.len()).unwrap_or(0);
        let file_count = manifest.files.len();
        Ok(BackupResult {
            path: dest.display().to_string(),
            archive_bytes,
            file_count,
            manifest,
        })
    })();

    if result.is_err() {
        let _ = fs::remove_file(&tmp_zip_path);
    }
    result
}
