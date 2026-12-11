//! Zip writing helpers.

use super::*;

pub(super) fn check_backup_write_limits(
    archive_path: &str,
    entry_bytes: u64,
    current_total: u64,
    max_entry: u64,
    max_total: u64,
) -> Result<(), String> {
    if entry_bytes > max_entry {
        return Err(format!(
            "备份条目超过单文件大小上限（{}）：{} 字节（上限 {} GB）",
            archive_path,
            entry_bytes,
            max_entry / (1024 * 1024 * 1024)
        ));
    }
    if current_total.saturating_add(entry_bytes) > max_total {
        return Err(format!(
            "备份总大小超过上限（上限 {} GB），无法生成可恢复的备份包",
            max_total / (1024 * 1024 * 1024)
        ));
    }
    Ok(())
}

pub(super) fn add_bytes_to_zip(
    zip: &mut ZipWriter<File>,
    archive_path: &str,
    bytes: &[u8],
    method: CompressionMethod,
    files: &mut Vec<BackupFileEntry>,
    total_bytes: &mut u64,
) -> Result<(), String> {
    let len = bytes.len() as u64;
    check_backup_write_limits(archive_path, len, *total_bytes, MAX_ENTRY_BYTES, MAX_RESTORE_BYTES)?;
    let opts = SimpleFileOptions::default().compression_method(method);
    zip.start_file(archive_path, opts)
        .map_err(|e| format!("写入备份条目失败（{}）：{}", archive_path, e))?;
    zip.write_all(bytes)
        .map_err(|e| format!("写入备份内容失败（{}）：{}", archive_path, e))?;
    let sha256 = Some(crate::sha256::hex_of_bytes(bytes));
    *total_bytes = total_bytes.saturating_add(len);
    files.push(BackupFileEntry {
        path: archive_path.to_string(),
        bytes: len,
        sha256,
    });
    Ok(())
}

pub(super) fn add_file_to_zip(
    zip: &mut ZipWriter<File>,
    archive_path: &str,
    disk_path: &Path,
    method: CompressionMethod,
    files: &mut Vec<BackupFileEntry>,
    total_bytes: &mut u64,
) -> Result<(), String> {
    let mut f = File::open(disk_path)
        .map_err(|e| format!("读取文件失败（{}）：{}", disk_path.display(), e))?;
    if let Ok(meta) = f.metadata() {
        check_backup_write_limits(
            archive_path,
            meta.len(),
            *total_bytes,
            MAX_ENTRY_BYTES,
            MAX_RESTORE_BYTES,
        )?;
    }
    let opts = SimpleFileOptions::default().compression_method(method);
    zip.start_file(archive_path, opts)
        .map_err(|e| format!("写入备份条目失败（{}）：{}", archive_path, e))?;
    let mut hasher = crate::sha256::Sha256::new();
    let mut buf = [0u8; 16 * 1024];
    let mut written: u64 = 0;
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("读取文件内容失败（{}）：{}", archive_path, e))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        zip.write_all(&buf[..n])
            .map_err(|e| format!("复制文件内容失败（{}）：{}", archive_path, e))?;
        written = written.saturating_add(n as u64);
    }
    check_backup_write_limits(archive_path, written, *total_bytes, MAX_ENTRY_BYTES, MAX_RESTORE_BYTES)?;
    *total_bytes = total_bytes.saturating_add(written);
    files.push(BackupFileEntry {
        path: archive_path.to_string(),
        bytes: written,
        sha256: Some(hasher.finalize_hex()),
    });
    Ok(())
}

pub(super) fn collect_dir_files(
    root: &Path,
    cur: &Path,
    out: &mut Vec<(String, PathBuf)>,
    depth: usize,
) -> Result<(), String> {
    if depth > crate::folder::MAX_DIR_DEPTH {
        return Err(format!(
            "目录层级超过 {} 层：{}",
            crate::folder::MAX_DIR_DEPTH,
            cur.display()
        ));
    }
    let rd = fs::read_dir(cur)
        .map_err(|e| format!("读取目录失败（{}）：{}", cur.display(), e))?;
    let mut entries = Vec::new();
    for item in rd {
        entries.push(item.map_err(|e| format!("读取目录项失败（{}）：{}", cur.display(), e))?);
    }
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let p = entry.path();
        let ft = entry
            .file_type()
            .map_err(|e| format!("读取文件类型失败（{}）：{}", p.display(), e))?;
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            collect_dir_files(root, &p, out, depth + 1)?;
        } else if ft.is_file() {
            let rel = p
                .strip_prefix(root)
                .map_err(|e| e.to_string())?
                .to_string_lossy()
                .replace('\\', "/");
            out.push((rel, p));
        }
    }
    Ok(())
}

pub(super) fn compression_for_ext(path: &Path) -> CompressionMethod {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("png" | "jpg" | "jpeg" | "webp" | "gif" | "avif" | "zip" | "gz" | "zst" | "mp3" | "mp4" | "pdf") => {
            CompressionMethod::Stored
        }
        _ => CompressionMethod::Deflated,
    }
}
