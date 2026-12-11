//! Atomic filesystem operations and restore rollback journal.

use super::*;

pub(super) fn backup_existing_file(src: &Path, bak_dst: &Path) -> Result<(), String> {
    // Keep the original pre-restore copy intact across retries if a prior restore failed mid-way.
    if !src.is_file() || bak_dst.exists() {
        return Ok(());
    }
    if let Some(parent) = bak_dst.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = bak_dst.with_extension("bak.tmp");
    let _ = fs::remove_file(&tmp);
    fs::copy(src, &tmp).map_err(|e| format!("备份现有文件失败（{}）：{}", src.display(), e))?;
    fs::rename(&tmp, bak_dst).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("提交回滚备份失败（{}）：{}", bak_dst.display(), e)
    })?;
    Ok(())
}

/// Snapshot an existing SQLite database (including any uncheckpointed WAL data) into
/// `bak_dst` atomically before overwriting or removing WAL sidecars.
pub(super) fn backup_existing_sqlite(src: &Path, bak_dst: &Path) -> Result<(), String> {
    if !src.is_file() || bak_dst.exists() {
        return Ok(());
    }
    if let Some(parent) = bak_dst.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = bak_dst.with_extension("sqlite.tmp");
    let _ = fs::remove_file(&tmp);
    match snapshot_sqlite(src, &tmp) {
        Ok(()) => {
            fs::rename(&tmp, bak_dst).map_err(|e| {
                let _ = fs::remove_file(&tmp);
                format!("提交数据库回滚快照失败（{}）：{}", bak_dst.display(), e)
            })?;
            Ok(())
        }
        Err(_) => {
            let _ = fs::remove_file(&tmp);
            // Fall back to copying the raw file + WAL/SHM sidecars if the old DB cannot be opened.
            backup_existing_file(src, bak_dst)?;
            for suffix in ["-wal", "-shm", "-journal"] {
                let mut s = src.as_os_str().to_os_string();
                s.push(suffix);
                let side_src = PathBuf::from(s);
                if side_src.is_file() {
                    let mut b = bak_dst.as_os_str().to_os_string();
                    b.push(suffix);
                    let _ = backup_existing_file(&side_src, &PathBuf::from(b));
                }
            }
            Ok(())
        }
    }
}

/// Copy an existing directory into `bak_dst` via a temporary staging directory and rename
/// only after the full copy succeeds, so an interrupted copy is never treated as complete.
pub(super) fn backup_existing_dir_atomic(src: &Path, bak_dst: &Path) -> Result<(), String> {
    if !src.is_dir() || bak_dst.exists() {
        return Ok(());
    }
    if let Some(parent) = bak_dst.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = bak_dst.with_extension("dir.tmp");
    if tmp.exists() {
        let _ = fs::remove_dir_all(&tmp);
    }
    if let Err(e) = copy_dir_recursive(src, &tmp, 0) {
        let _ = fs::remove_dir_all(&tmp);
        return Err(e);
    }
    fs::rename(&tmp, bak_dst).map_err(|e| {
        let _ = fs::remove_dir_all(&tmp);
        format!("提交目录回滚备份失败（{}）：{}", bak_dst.display(), e)
    })
}

pub(super) fn remove_sqlite_sidecars(db_path: &Path) {
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut s = db_path.as_os_str().to_os_string();
        s.push(suffix);
        let _ = fs::remove_file(PathBuf::from(s));
    }
}

pub(super) fn restore_tmp_path(dst: &Path, tag: &str) -> PathBuf {
    let name = dst
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "restore".to_string());
    dst.with_file_name(format!(".{}.restore-{}.tmp", name, tag))
}

/// Replace a regular file in one step: write/copy to a sibling first, then
/// rename over the target, so a failed copy leaves the old file untouched.
pub(super) fn write_file_atomic(dst: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = restore_tmp_path(dst, "write");
    let _ = fs::remove_file(&tmp);
    fs::write(&tmp, bytes).map_err(|e| format!("写入临时文件失败（{}）：{}", tmp.display(), e))?;
    fs::rename(&tmp, dst).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("替换文件失败（{}）：{}", dst.display(), e)
    })
}

pub(super) fn copy_file_atomic(src: &Path, dst: &Path) -> Result<(), String> {
    let tmp = restore_tmp_path(dst, "file");
    let _ = fs::remove_file(&tmp);
    fs::copy(src, &tmp).map_err(|e| format!("复制文件失败（{}）：{}", src.display(), e))?;
    fs::rename(&tmp, dst).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("替换文件失败（{}）：{}", dst.display(), e)
    })
}

/// Copy a database next to its target, move any existing WAL/SHM/journal
/// sidecars aside first (verifying they are not locked), rename the new DB
/// into place, and remove the moved-aside sidecars.
/// If any step before commit fails, all sidecars are moved back so the
/// existing database and its committed WAL remain completely untouched.
pub(super) fn copy_sqlite_atomic(src: &Path, dst: &Path) -> Result<(), String> {
    let tmp = restore_tmp_path(dst, "db");
    let _ = fs::remove_file(&tmp);
    fs::copy(src, &tmp).map_err(|e| format!("复制数据库失败（{}）：{}", src.display(), e))?;

    let mut moved_sidecars: Vec<(PathBuf, PathBuf)> = Vec::new();
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut s = dst.as_os_str().to_os_string();
        s.push(suffix);
        let side = PathBuf::from(s);
        if side.is_file() {
            let mut aside_s = side.as_os_str().to_os_string();
            aside_s.push(".restore-old");
            let aside = PathBuf::from(aside_s);
            let _ = fs::remove_file(&aside);
            if let Err(e) = fs::rename(&side, &aside) {
                for (orig, saved) in moved_sidecars.into_iter().rev() {
                    let _ = fs::rename(&saved, &orig);
                }
                let _ = fs::remove_file(&tmp);
                return Err(format!("无法清理旧数据库附属文件（{}）：{}", side.display(), e));
            }
            moved_sidecars.push((side, aside));
        }
    }

    if let Err(e) = fs::rename(&tmp, dst) {
        for (orig, saved) in moved_sidecars.into_iter().rev() {
            let _ = fs::rename(&saved, &orig);
        }
        let _ = fs::remove_file(&tmp);
        return Err(format!("替换数据库失败（{}）：{}", dst.display(), e));
    }

    for (_, aside) in moved_sidecars {
        let _ = fs::remove_file(&aside);
    }
    Ok(())
}

/// Replace a directory by copying into a sibling, moving the old directory
/// aside, and renaming the new one into place. If the final rename fails the
/// old directory is moved back.
pub(super) fn replace_dir_atomic(src: &Path, dst: &Path) -> Result<(), String> {
    let tmp = restore_tmp_path(dst, "new");
    let old = restore_tmp_path(dst, "old");
    let _ = fs::remove_dir_all(&tmp);
    let _ = fs::remove_dir_all(&old);
    copy_dir_recursive(src, &tmp, 0)?;
    let moved_old = if dst.exists() {
        if let Err(e) = fs::rename(dst, &old) {
            let _ = fs::remove_dir_all(&tmp);
            return Err(format!("移走旧目录失败（{}）：{}", dst.display(), e));
        }
        true
    } else {
        false
    };
    if let Err(e) = fs::rename(&tmp, dst) {
        if moved_old {
            let _ = fs::rename(&old, dst);
        }
        let _ = fs::remove_dir_all(&tmp);
        return Err(format!("替换目录失败（{}）：{}", dst.display(), e));
    }
    if moved_old {
        let _ = fs::remove_dir_all(&old);
    }
    Ok(())
}

pub(super) fn copy_dir_recursive(src: &Path, dst: &Path, depth: usize) -> Result<(), String> {
    if depth > crate::folder::MAX_DIR_DEPTH {
        return Err(format!(
            "目录层级超过 {} 层：{}",
            crate::folder::MAX_DIR_DEPTH,
            src.display()
        ));
    }
    fs::create_dir_all(dst).map_err(|e| format!("创建目录失败（{}）：{}", dst.display(), e))?;
    for entry in fs::read_dir(src).map_err(|e| e.to_string())?.flatten() {
        let p = entry.path();
        let target = dst.join(entry.file_name());
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_dir() {
            copy_dir_recursive(&p, &target, depth + 1)?;
        } else if ft.is_file() {
            fs::copy(&p, &target)
                .map_err(|e| format!("复制文件失败（{}）：{}", p.display(), e))?;
        }
    }
    Ok(())
}

pub(super) const ROLLBACK_FAILED_MARKER: &str = "[rollback_failed]";

pub fn is_rollback_failed_error(err: &str) -> bool {
    err.contains(ROLLBACK_FAILED_MARKER)
}

pub(super) enum RollbackEntry {
    File { dst: PathBuf, bak: PathBuf, existed: bool },
    Sqlite { dst: PathBuf, bak: PathBuf, existed: bool },
    Dir { dst: PathBuf, bak: PathBuf, existed: bool },
}

pub(super) fn rollback_restore_journal(journal: Vec<RollbackEntry>) -> Result<(), String> {
    let mut errs = Vec::new();
    for entry in journal.into_iter().rev() {
        let res = match entry {
            RollbackEntry::File { dst, bak, existed } => {
                if existed {
                    if bak.is_file() {
                        copy_file_atomic(&bak, &dst)
                    } else {
                        Err(format!("缺少回滚备份文件：{}", bak.display()))
                    }
                } else if dst.is_file() {
                    fs::remove_file(&dst)
                        .map_err(|e| format!("清理新建文件失败（{}）：{}", dst.display(), e))
                } else {
                    Ok(())
                }
            }
            RollbackEntry::Sqlite { dst, bak, existed } => {
                if existed {
                    if bak.is_file() {
                        copy_sqlite_atomic(&bak, &dst)
                    } else {
                        Err(format!("缺少回滚数据库备份：{}", bak.display()))
                    }
                } else {
                    remove_sqlite_sidecars(&dst);
                    if dst.is_file() {
                        fs::remove_file(&dst)
                            .map_err(|e| format!("清理新建数据库失败（{}）：{}", dst.display(), e))
                    } else {
                        Ok(())
                    }
                }
            }
            RollbackEntry::Dir { dst, bak, existed } => {
                if existed {
                    if bak.is_dir() {
                        replace_dir_atomic(&bak, &dst)
                    } else {
                        Err(format!("缺少回滚目录备份：{}", bak.display()))
                    }
                } else if dst.is_dir() {
                    fs::remove_dir_all(&dst)
                        .map_err(|e| format!("清理新建目录失败（{}）：{}", dst.display(), e))
                } else {
                    Ok(())
                }
            }
        };
        if let Err(e) = res {
            errs.push(e);
        }
    }
    if errs.is_empty() {
        Ok(())
    } else {
        Err(errs.join("；"))
    }
}
