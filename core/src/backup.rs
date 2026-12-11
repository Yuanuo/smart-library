//! Full application backup & staged restore (`.smartbak`, standard ZIP).
//!
//! - Hot backup uses SQLite `VACUUM INTO` so live databases (`history.db`,
//!   `marks.db`, `props.db`, `ai_chat.db`, `snapshots.db`, and internal
//!   `repos/<id>/notes.db`) are snapshotted consistently without closing
//!   active connections or copying WAL/SHM sidecars.
//! - Rebuildable caches (`repos/*/index`, `titles.bin`, `zim.bin`), machine-local
//!   files (`window.json`, `git.json`), and WebView data are excluded.
//! - Restore stages extracted files into `<data_dir>/.pending_restore/` and
//!   writes `ready.json` last; `apply_pending_restore` swaps them into place on
//!   the next launch before any database is opened (avoiding Windows file locks)
//!   while saving overwritten files in `<data_dir>/.restore_bak/`.

use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

pub const BACKUP_FORMAT: &str = "smart-library-backup";
pub const BACKUP_VERSION: u32 = 1;

/// A backup archive is untrusted input: bound the manifest and the staged
/// extraction so a crafted archive cannot fill memory or disk.
const MAX_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;
const MAX_ENTRY_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_RESTORE_BYTES: u64 = 64 * 1024 * 1024 * 1024;

fn read_limited(mut reader: impl Read, limit: u64, what: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    reader
        .by_ref()
        .take(limit.saturating_add(1))
        .read_to_end(&mut out)
        .map_err(|e| format!("读取 {what} 失败：{e}"))?;
    if out.len() as u64 > limit {
        return Err(format!(
            "{what} 超过大小上限（{} MB）",
            limit / (1024 * 1024)
        ));
    }
    Ok(out)
}

const PENDING_DIR: &str = ".pending_restore";
const BACKUP_OLD_DIR: &str = ".restore_bak";
const READY_FILE: &str = "ready.json";
const RESTORE_DONE_MARKER: &str = ".restore_done";
const ROLLBACK_FAILED_FILE: &str = "rollback_failed.txt";
/// Marker written after a successful `.smartbak` restore so that on first open
/// of writable folder libraries, restored `marks.db` bookmarks are preserved
/// and written back to `.smart-library/meta.json` instead of being wiped by
/// the external folder's pre-restore sidecar.
pub const RESTORE_MARKS_MARKER: &str = ".restore_marks_override";

const CONFIG_FILES: &[&str] = &[
    "settings.json",
    "libraries.json",
    "dynasties.txt",
    "pinyin.txt",
    "dicts.json",
    "mcp.json",
];

const TOP_SQLITE_DBS: &[&str] = &[
    "history.db",
    "marks.db",
    "props.db",
    "ai_chat.db",
    "snapshots.db",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupOptions {
    pub include_secrets: bool,
    pub include_dicts: bool,
}

impl Default for BackupOptions {
    fn default() -> Self {
        Self {
            include_secrets: true,
            include_dicts: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupLibrarySummary {
    pub id: String,
    pub title: String,
    pub kind: String,
    pub internal: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupFileEntry {
    pub path: String,
    pub bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupManifest {
    pub format: String,
    pub version: u32,
    pub app_version: String,
    pub created_at: i64,
    pub source_os: String,
    pub include_secrets: bool,
    pub include_dicts: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_dicts_dir: Option<String>,
    pub libraries: Vec<BackupLibrarySummary>,
    pub files: Vec<BackupFileEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupResult {
    pub path: String,
    pub archive_bytes: u64,
    pub file_count: usize,
    pub manifest: BackupManifest,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RestoreSimulation {
    pub can_restore: bool,
    pub blocking_errors: Vec<String>,
    pub warnings: Vec<String>,
    pub will_overwrite_files: Vec<String>,
    pub will_overwrite_notes: Vec<String>,
    pub will_remove_notes: Vec<String>,
    pub preserved_external_repos: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupInspection {
    pub manifest: BackupManifest,
    pub archive_bytes: u64,
    pub total_bytes: u64,
    pub has_settings: bool,
    pub has_history: bool,
    pub has_marks: bool,
    pub has_ai_chat: bool,
    pub has_snapshots: bool,
    pub internal_notes_count: usize,
    pub external_libs_count: usize,
    pub cross_os: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub simulation: Option<RestoreSimulation>,
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn make_temp_dir(prefix: &str) -> Result<TempDirGuard, String> {
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("{}-{}-{}", prefix, pid, nanos));
    fs::create_dir_all(&dir).map_err(|e| format!("无法创建临时目录：{}", e))?;
    Ok(TempDirGuard(dir))
}

pub fn sqlite_user_version(src: &Path) -> Option<i64> {
    let conn = rusqlite::Connection::open_with_flags(
        src,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = conn.busy_timeout(std::time::Duration::from_secs(2));
    conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
        .ok()
}

/// Return true if `history.db` still uses the legacy `PRIMARY KEY (lib, path)`
/// table definition that `History::init` will rebuild on open.
pub fn history_needs_schema_rebuild(src: &Path) -> bool {
    let Ok(conn) = rusqlite::Connection::open_with_flags(
        src,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return false;
    };
    let _ = conn.busy_timeout(std::time::Duration::from_secs(2));
    let table_sql: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'history'",
            [],
            |r| r.get(0),
        )
        .unwrap_or_default();
    table_sql.contains("PRIMARY KEY (lib, path)")
}

pub fn snapshot_sqlite(src: &Path, dst: &Path) -> Result<(), String> {
    if dst.exists() {
        let _ = fs::remove_file(dst);
    }
    let conn = rusqlite::Connection::open_with_flags(
        src,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("打开数据库失败（{}）：{}", src.display(), e))?;
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
    let dst_str = dst
        .to_str()
        .ok_or_else(|| "临时快照路径包含非 UTF-8 字符".to_string())?;
    conn.execute("VACUUM INTO ?1", rusqlite::params![dst_str])
        .map_err(|e| format!("导出数据库快照失败（{}）：{}", src.display(), e))?;
    Ok(())
}

fn strip_settings_secrets(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let mut val = serde_json::from_slice::<serde_json::Value>(bytes).map_err(|e| {
        format!(
            "settings.json 格式无效，无法安全脱敏（已中止导出以防泄露 API Key）：{}",
            e
        )
    })?;
    if let Some(presets) = val.get_mut("aiPresets").and_then(|v| v.as_array_mut()) {
        for p in presets {
            if let Some(obj) = p.as_object_mut() {
                obj.insert("apiKey".to_string(), serde_json::Value::String(String::new()));
            }
        }
    }
    serde_json::to_vec_pretty(&val).map_err(|e| format!("序列化脱敏后的 settings.json 失败：{}", e))
}

fn strip_mcp_secrets(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let mut val = serde_json::from_slice::<serde_json::Value>(bytes).map_err(|e| {
        format!(
            "mcp.json 格式无效，无法安全脱敏（已中止导出以防泄露 Token）：{}",
            e
        )
    })?;
    if let Some(obj) = val.as_object_mut() {
        obj.insert("token".to_string(), serde_json::Value::String(String::new()));
        // Disable MCP in sanitized backups so restoring does not start an unauthenticated
        // listener with the previously configured write permissions.
        obj.insert("enabled".to_string(), serde_json::Value::Bool(false));
    }
    serde_json::to_vec_pretty(&val).map_err(|e| format!("序列化脱敏后的 mcp.json 失败：{}", e))
}

static BACKUP_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn unique_backup_sibling(path: &Path, tag: &str) -> PathBuf {
    let seq = BACKUP_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let pid = std::process::id();
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(".{tag}.{pid}.{seq}.tmp"));
    PathBuf::from(name)
}

/// Verify that a staged SQLite file is a valid, readable database (and optionally
/// contains `expected_table`, e.g. `"notes"` for `notes.db`).
fn verify_sqlite_file(path: &Path, expected_table: Option<&str>, label: &str) -> Result<(), String> {
    let conn = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("数据库文件已损坏或无法打开（{}）：{}", label, e))?;
    let _ = conn.busy_timeout(std::time::Duration::from_secs(2));
    let check: String = conn
        .query_row("PRAGMA quick_check(1)", [], |r| r.get(0))
        .map_err(|e| format!("数据库完整性检查失败（{}）：{}", label, e))?;
    if !check.eq_ignore_ascii_case("ok") {
        return Err(format!("数据库已损坏（{}）：{}", label, check));
    }
    if let Some(tbl) = expected_table {
        let has_tbl: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1",
                rusqlite::params![tbl],
                |r| r.get(0),
            )
            .ok();
        if has_tbl.is_none() {
            return Err(format!(
                "数据库缺少必要的数据表「{}」（{}），无法安全还原",
                tbl, label
            ));
        }
    }
    Ok(())
}

struct ValidatedRegistry {
    note_ids: HashSet<String>,
    bound_sources: Vec<String>,
}

/// Strictly validate `libraries.json` using the exact same required-field contract
/// as desktop startup `load_registry`: top-level object with a `libraries` array,
/// where every entry has string fields `id` (non-empty), `kind` (non-empty),
/// `title` (non-empty), `source`, and `tree`.
fn validate_registry_bytes(bytes: &[u8]) -> Result<ValidatedRegistry, String> {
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
fn verify_notes_registry_consistency(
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
fn sanitize_libraries_for_restore(bytes: &[u8]) -> Option<Vec<u8>> {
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
fn sanitize_libraries_for_backup(bytes: &[u8]) -> Vec<u8> {
    sanitize_libraries_for_restore(bytes).unwrap_or_else(|| bytes.to_vec())
}

fn read_library_summaries(config_dir: &Path) -> Vec<BackupLibrarySummary> {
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

fn check_backup_write_limits(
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

fn add_bytes_to_zip(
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

fn add_file_to_zip(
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

fn collect_dir_files(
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

fn compression_for_ext(path: &Path) -> CompressionMethod {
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

/// Cross-process / cross-instance lock guard backed by `<data_dir>/.backup.lock`.
/// Hot backups acquire an exclusive lock; cross-DB note-delete and trash-restore
/// operations acquire a shared lock so no note can be dropped between `notes.db`
/// and `snapshots.db` even when multiple instances share the same data directory.
pub struct BackupLock(#[allow(dead_code)] File);

const BACKUP_LOCK_FILE: &str = ".backup.lock";

fn open_backup_lock_file(data_dir: &Path) -> Result<File, String> {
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

fn validate_archive_rel_path(rel: &str) -> Result<PathBuf, String> {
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

fn backup_existing_file(src: &Path, bak_dst: &Path) -> Result<(), String> {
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
fn backup_existing_sqlite(src: &Path, bak_dst: &Path) -> Result<(), String> {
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
fn backup_existing_dir_atomic(src: &Path, bak_dst: &Path) -> Result<(), String> {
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

fn remove_sqlite_sidecars(db_path: &Path) {
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut s = db_path.as_os_str().to_os_string();
        s.push(suffix);
        let _ = fs::remove_file(PathBuf::from(s));
    }
}

fn restore_tmp_path(dst: &Path, tag: &str) -> PathBuf {
    let name = dst
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "restore".to_string());
    dst.with_file_name(format!(".{}.restore-{}.tmp", name, tag))
}

/// Replace a regular file in one step: write/copy to a sibling first, then
/// rename over the target, so a failed copy leaves the old file untouched.
fn write_file_atomic(dst: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = restore_tmp_path(dst, "write");
    let _ = fs::remove_file(&tmp);
    fs::write(&tmp, bytes).map_err(|e| format!("写入临时文件失败（{}）：{}", tmp.display(), e))?;
    fs::rename(&tmp, dst).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("替换文件失败（{}）：{}", dst.display(), e)
    })
}

fn copy_file_atomic(src: &Path, dst: &Path) -> Result<(), String> {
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
fn copy_sqlite_atomic(src: &Path, dst: &Path) -> Result<(), String> {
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
fn replace_dir_atomic(src: &Path, dst: &Path) -> Result<(), String> {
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

fn copy_dir_recursive(src: &Path, dst: &Path, depth: usize) -> Result<(), String> {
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

const ROLLBACK_FAILED_MARKER: &str = "[rollback_failed]";

pub fn is_rollback_failed_error(err: &str) -> bool {
    err.contains(ROLLBACK_FAILED_MARKER)
}

enum RollbackEntry {
    File { dst: PathBuf, bak: PathBuf, existed: bool },
    Sqlite { dst: PathBuf, bak: PathBuf, existed: bool },
    Dir { dst: PathBuf, bak: PathBuf, existed: bool },
}

fn rollback_restore_journal(journal: Vec<RollbackEntry>) -> Result<(), String> {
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

fn normalize_path_key(p: &str) -> String {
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
fn relocate_managed_dict_paths(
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::History;
    use crate::notes::NotesStore;

    #[test]
    fn backup_inspect_stage_and_apply_roundtrip() {
        let src_root = make_temp_dir("sl-bak-test-src").unwrap();
        let src_cfg = src_root.0.join("config");
        let src_data = src_root.0.join("data");
        fs::create_dir_all(&src_cfg).unwrap();
        fs::create_dir_all(src_data.join("repos/notes-1/attachments")).unwrap();
        fs::create_dir_all(src_data.join("repos/notes-1/index")).unwrap();

        fs::write(
            src_cfg.join("settings.json"),
            r#"{"theme":"dark","aiPresets":[{"id":"p1","apiKey":"secret-key-123"}]}"#,
        )
        .unwrap();
        fs::write(
            src_cfg.join("libraries.json"),
            r#"{"libraries":[{"id":"notes-1","title":"我的笔记","kind":"notes","source":"","tree":""}]}"#,
        )
        .unwrap();
        fs::write(src_cfg.join("mcp.json"), r#"{"enabled":true,"token":"tok-999"}"#).unwrap();
        fs::write(src_cfg.join("git.json"), r#"{"git_path":"/usr/bin/git"}"#).unwrap();
        fs::write(src_data.join("workspace.json"), r#"{"version":2}"#).unwrap();
        fs::write(src_data.join("repos/notes-1/attachments/pic.png"), b"PNGDATA").unwrap();
        fs::write(src_data.join("repos/notes-1/index/meta.json"), b"STALE").unwrap();

        // Keep SQLite connections open while backing up to prove hot snapshot works.
        let history = History::open(&src_data.join("history.db")).unwrap();
        history.touch("notes-1", "1", None, "测试文档").unwrap();
        history.set_progress("notes-1", "1", "p10", Some("orig")).unwrap();

        let notes = NotesStore::open(&src_data.join("repos/notes-1/notes.db")).unwrap();
        let note_id = notes.create(None, "第一篇笔记", "正文内容").unwrap();

        let archive = src_root.0.join("out.smartbak");
        let res = create_backup(
            &src_cfg,
            &src_data,
            &archive,
            "26.11.25",
            &BackupOptions {
                include_secrets: false,
                include_dicts: false,
            },
        )
        .unwrap();
        assert!(res.archive_bytes > 0);
        assert!(res.manifest.files.iter().all(|f| !f.path.contains("/index/")));
        assert!(res.manifest.files.iter().all(|f| f.path != "config/git.json"));

        let insp = inspect_backup(&archive).unwrap();
        assert!(insp.has_settings);
        assert!(insp.has_history);
        assert_eq!(insp.internal_notes_count, 1);

        // Stage and apply into a fresh target directory.
        let dst_root = make_temp_dir("sl-bak-test-dst").unwrap();
        let dst_cfg = dst_root.0.join("config");
        let dst_data = dst_root.0.join("data");
        fs::create_dir_all(&dst_cfg).unwrap();
        fs::create_dir_all(&dst_data).unwrap();
        fs::write(dst_cfg.join("settings.json"), r#"{"theme":"light"}"#).unwrap();

        stage_restore(&archive, &dst_data).unwrap();
        let applied = apply_pending_restore(&dst_cfg, &dst_data).unwrap();
        assert!(applied.is_some());
        assert!(!dst_data.join(PENDING_DIR).exists());

        // Secrets were stripped because include_secrets = false.
        let restored_settings: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(dst_cfg.join("settings.json")).unwrap()).unwrap();
        assert_eq!(restored_settings["theme"], "dark");
        assert_eq!(restored_settings["aiPresets"][0]["apiKey"], "");

        let restored_mcp: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(dst_cfg.join("mcp.json")).unwrap()).unwrap();
        assert_eq!(restored_mcp["token"], "");

        // History & reading progress survived intact.
        let h2 = History::open(&dst_data.join("history.db")).unwrap();
        let list = h2.list("", 10).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].lb.as_deref(), Some("p10"));

        // Internal notes & attachments survived intact.
        let n2 = NotesStore::open(&dst_data.join("repos/notes-1/notes.db")).unwrap();
        let doc = n2.get(note_id).unwrap().unwrap();
        assert_eq!(doc.content, "正文内容");
        assert_eq!(
            fs::read(dst_data.join("repos/notes-1/attachments/pic.png")).unwrap(),
            b"PNGDATA"
        );

        // Old settings were backed up to .restore_bak.
        assert!(dst_data.join(BACKUP_OLD_DIR).join("config/settings.json").is_file());
    }

    #[test]
    fn restoring_never_keeps_delete_ownership_or_enables_mcp() {
        let libs = br#"[{"id":"x","title":"x","cloned_by_app":true,"remote":"https://e/x"},{"id":"y","title":"y"}]"#;
        let out = sanitize_libraries_for_restore(libs).unwrap();
        let val: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert!(val[0].get("cloned_by_app").is_none());
        assert_eq!(val[1]["id"], "y");
        // Malformed files are rejected so the current registry is kept, not wiped.
        assert!(sanitize_libraries_for_restore(b"not json").is_none());
        assert!(sanitize_libraries_for_restore(br#"{"x":1}"#).is_none());

        let mcp = strip_mcp_secrets(
            br#"{"enabled":true,"allow_write":true,"token":"known","port":27123}"#,
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&mcp).unwrap();
        assert_eq!(v["enabled"], false);
        assert_eq!(v["token"], "");
        assert_eq!(v["allow_write"], true);
    }

    #[test]
    fn refuses_directories_deeper_than_the_limit() {
        let root = make_temp_dir("sl-bak-depth").unwrap();
        let mut p = root.0.clone();
        for _ in 0..(crate::folder::MAX_DIR_DEPTH + 2) {
            p = p.join("d");
        }
        fs::create_dir_all(&p).unwrap();
        let mut out = Vec::new();
        let err = collect_dir_files(&root.0, &root.0, &mut out, 0).unwrap_err();
        assert!(err.contains("层级"), "{err}");
    }

    #[test]
    fn backup_rejects_corrupt_secret_config_and_counts_object_registry_and_relocates_dicts() {
        let src_root = make_temp_dir("sl-bak-edge-src").unwrap();
        let src_cfg = src_root.0.join("config");
        let src_data = src_root.0.join("data");
        fs::create_dir_all(&src_cfg).unwrap();
        fs::create_dir_all(src_data.join("dicts")).unwrap();
        fs::write(src_data.join("dicts/test.dict"), b"DICT").unwrap();
        fs::write(
            src_cfg.join("libraries.json"),
            r#"{"libraries":[{"id":"ext-1","title":"外部库","kind":"folder","source":"/tmp/ext-1","tree":""},{"id":"notes-1","title":"笔记","kind":"notes","source":"","tree":""}]}"#,
        )
        .unwrap();
        fs::write(
            src_cfg.join("dicts.json"),
            serde_json::json!({
                "paths": [
                    src_data.join("dicts").to_string_lossy().to_string(),
                    "C:/custom-external-dicts"
                ]
            })
            .to_string(),
        )
        .unwrap();
        fs::create_dir_all(src_data.join("repos/notes-1")).unwrap();
        let _notes_1 = crate::notes::NotesStore::open(&src_data.join("repos/notes-1/notes.db")).unwrap();

        // 1. Corrupt settings.json must fail export when include_secrets is false.
        fs::write(src_cfg.join("settings.json"), r#"{"apiKey":"LEAK-ME""#).unwrap();
        let archive = src_root.0.join("out.smartbak");
        let err = create_backup(
            &src_cfg,
            &src_data,
            &archive,
            "26.11.28",
            &BackupOptions { include_secrets: false, include_dicts: true },
        )
        .expect_err("corrupt settings.json must abort sanitized backup");
        assert!(err.contains("settings.json"), "unexpected err: {}", err);

        // 2. Fix settings.json -> export succeeds, object-format libraries.json counts external library.
        fs::write(src_cfg.join("settings.json"), r#"{"theme":"dark"}"#).unwrap();
        create_backup(
            &src_cfg,
            &src_data,
            &archive,
            "26.11.28",
            &BackupOptions { include_secrets: false, include_dicts: true },
        )
        .unwrap();
        let info = inspect_backup(&archive).unwrap();
        assert_eq!(info.manifest.libraries.len(), 2);
        assert_eq!(info.manifest.libraries.iter().filter(|l| !l.internal).count(), 1);

        // 3. Stage restore to a new directory and simulate a failed first attempt followed by retry.
        let dst_root = make_temp_dir("sl-bak-edge-dst").unwrap();
        let dst_cfg = dst_root.0.join("config");
        let dst_data = dst_root.0.join("data");
        fs::create_dir_all(&dst_cfg).unwrap();
        fs::create_dir_all(&dst_data).unwrap();
        fs::write(dst_cfg.join("settings.json"), r#"{"theme":"light"}"#).unwrap();
        stage_restore(&archive, &dst_data).unwrap();

        // Make destination workspace.json a directory so first restore fails after restoring settings.json.
        fs::write(dst_data.join(PENDING_DIR).join("data/workspace.json"), b"{}").unwrap();
        fs::create_dir_all(dst_data.join("workspace.json")).unwrap();
        assert!(apply_pending_restore(&dst_cfg, &dst_data).is_err());
        // Failed restore must automatically roll back settings.json so no mixed-version state remains.
        let rolled_back = fs::read_to_string(dst_cfg.join("settings.json")).unwrap();
        assert!(rolled_back.contains("light"), "expected rollback to light, got: {}", rolled_back);
        let first_bak = fs::read_to_string(dst_data.join(BACKUP_OLD_DIR).join("config/settings.json")).unwrap();
        assert!(first_bak.contains("light"));

        // Second attempt fails again: original .restore_bak must STILL hold "light", not "dark",
        // and settings.json remains rolled back to "light".
        assert!(apply_pending_restore(&dst_cfg, &dst_data).is_err());
        let rolled_back2 = fs::read_to_string(dst_cfg.join("settings.json")).unwrap();
        assert!(rolled_back2.contains("light"), "expected rollback to light on retry, got: {}", rolled_back2);
        let second_bak = fs::read_to_string(dst_data.join(BACKUP_OLD_DIR).join("config/settings.json")).unwrap();
        assert!(second_bak.contains("light"));

        // Remove the blocker and remove source dicts dir so relocation triggers cleanly.
        fs::remove_dir_all(dst_data.join("workspace.json")).unwrap();
        fs::remove_dir_all(src_data.join("dicts")).unwrap();
        apply_pending_restore(&dst_cfg, &dst_data).unwrap();

        let dicts_cfg: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(dst_cfg.join("dicts.json")).unwrap()).unwrap();
        let paths: Vec<&str> = dicts_cfg["paths"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(paths.contains(&dst_data.join("dicts").to_string_lossy().as_ref()));
        assert!(paths.contains(&"C:/custom-external-dicts"));
    }

    #[test]
    fn backup_snapshots_notes_before_snapshots_db_and_enforces_size_limits() {
        let root = make_temp_dir("sl-bak-order").unwrap();
        let cfg = root.0.join("config");
        let data = root.0.join("data");
        fs::create_dir_all(&cfg).unwrap();
        fs::create_dir_all(data.join("repos/lib-1")).unwrap();
        fs::write(
            cfg.join("libraries.json"),
            b"{\"libraries\":[{\"id\":\"lib-1\",\"kind\":\"notes\",\"title\":\"Lib 1\",\"source\":\"\",\"tree\":\"\"}]}",
        )
        .unwrap();
        // Create valid SQLite databases for notes.db and snapshots.db
        let _notes = crate::notes::NotesStore::open(&data.join("repos/lib-1/notes.db")).unwrap();
        let _snaps = crate::snapshots::SnapshotStore::open(&data.join("snapshots.db")).unwrap();

        let archive = root.0.join("order.smartbak");
        create_backup(
            &cfg,
            &data,
            &archive,
            "26.12.01",
            &BackupOptions { include_secrets: true, include_dicts: false },
        )
        .unwrap();

        let info = inspect_backup(&archive).unwrap();
        let notes_pos = info
            .manifest
            .files
            .iter()
            .position(|f| f.path == "data/repos/lib-1/notes.db")
            .expect("notes.db must be in manifest");
        let snaps_pos = info
            .manifest
            .files
            .iter()
            .position(|f| f.path == "data/snapshots.db")
            .expect("snapshots.db must be in manifest");
        assert!(
            notes_pos < snaps_pos,
            "notes.db (idx {}) must be snapshotted before snapshots.db (idx {})",
            notes_pos,
            snaps_pos
        );

        // Verify write-side size limits mirror restore-side limits
        assert!(check_backup_write_limits("big.bin", MAX_ENTRY_BYTES + 1, 0, MAX_ENTRY_BYTES, MAX_RESTORE_BYTES).is_err());
        assert!(check_backup_write_limits("part.bin", 1024, MAX_RESTORE_BYTES - 512, MAX_ENTRY_BYTES, MAX_RESTORE_BYTES).is_err());
        assert!(check_backup_write_limits("ok.bin", 1024, 0, MAX_ENTRY_BYTES, MAX_RESTORE_BYTES).is_ok());

        // Verify rollback_failed.txt persistently blocks subsequent startups
        let pending = data.join(PENDING_DIR);
        fs::create_dir_all(&pending).unwrap();
        fs::write(pending.join(ROLLBACK_FAILED_FILE), b"disk full during rollback").unwrap();
        let err = apply_pending_restore(&cfg, &data).unwrap_err();
        assert!(is_rollback_failed_error(&err), "expected rollback_failed error, got: {}", err);
    }

    #[test]
    fn restore_removes_post_backup_extra_repos_and_fails_when_marks_marker_unwritable() {
        let root = make_temp_dir("sl-bak-extra-repo").unwrap();
        let src_cfg = root.0.join("src_cfg");
        let src_data = root.0.join("src_data");
        fs::create_dir_all(&src_cfg).unwrap();
        fs::create_dir_all(src_data.join("repos/lib-1")).unwrap();
        fs::write(
            src_cfg.join("libraries.json"),
            b"{\"libraries\":[{\"id\":\"lib-1\",\"kind\":\"notes\",\"title\":\"Lib 1\",\"source\":\"\",\"tree\":\"\"}]}",
        )
        .unwrap();
        let _notes = crate::notes::NotesStore::open(&src_data.join("repos/lib-1/notes.db")).unwrap();

        let archive = root.0.join("snap.smartbak");
        create_backup(
            &src_cfg,
            &src_data,
            &archive,
            "26.12.02",
            &BackupOptions { include_secrets: true, include_dicts: false },
        )
        .unwrap();

        // Destination has a post-backup private repo `lib-2`
        let dst_cfg = root.0.join("dst_cfg");
        let dst_data = root.0.join("dst_data");
        fs::create_dir_all(&dst_cfg).unwrap();
        fs::create_dir_all(dst_data.join("repos/lib-2")).unwrap();
        let priv_notes = crate::notes::NotesStore::open(&dst_data.join("repos/lib-2/notes.db")).unwrap();
        priv_notes.create(None, "私人笔记", "机密").unwrap();
        drop(priv_notes);

        // 1. Making RESTORE_MARKS_MARKER a directory must fail restore & roll back cleanly
        stage_restore(&archive, &dst_data).unwrap();
        fs::create_dir_all(dst_data.join(RESTORE_MARKS_MARKER)).unwrap();
        assert!(apply_pending_restore(&dst_cfg, &dst_data).is_err());
        assert!(dst_data.join("repos/lib-2/notes.db").is_file(), "rollback must preserve lib-2");

        // 2. Remove blocker -> restore succeeds and removes orphaned post-backup `repos/lib-2`
        fs::remove_dir_all(dst_data.join(RESTORE_MARKS_MARKER)).unwrap();
        apply_pending_restore(&dst_cfg, &dst_data).unwrap();
        assert!(dst_data.join("repos/lib-1/notes.db").is_file());
        assert!(!dst_data.join("repos/lib-2").exists(), "orphaned post-backup repo must be removed");
        assert!(dst_data.join(BACKUP_OLD_DIR).join("data/repos/lib-2/notes.db").is_file());
    }

    #[test]
    fn restore_done_marker_outside_pending_prevents_replay_and_preserves_post_backup_bound_folder() {
        let root = make_temp_dir("sl-bak-p1-01-03").unwrap();
        let src_cfg = root.0.join("src_cfg");
        let src_data = root.0.join("src_data");
        fs::create_dir_all(&src_cfg).unwrap();
        fs::create_dir_all(src_data.join("repos/lib-1")).unwrap();
        fs::write(
            src_cfg.join("libraries.json"),
            b"{\"libraries\":[{\"id\":\"lib-1\",\"kind\":\"notes\",\"title\":\"Lib 1\",\"source\":\"\",\"tree\":\"\"}]}",
        )
        .unwrap();
        let n = crate::notes::NotesStore::open(&src_data.join("repos/lib-1/notes.db")).unwrap();
        n.create(None, "备份笔记", "原始内容").unwrap();
        drop(n);

        let archive = root.0.join("snap.smartbak");
        create_backup(
            &src_cfg,
            &src_data,
            &archive,
            "26.12.02",
            &BackupOptions { include_secrets: true, include_dicts: false },
        )
        .unwrap();

        let dst_cfg = root.0.join("dst_cfg");
        let dst_data = root.0.join("dst_data");
        fs::create_dir_all(&dst_cfg).unwrap();
        // P1-03: external folder bound AFTER backup inside `data/repos/post-bound`
        let post_bound = dst_data.join("repos/post-bound");
        fs::create_dir_all(&post_bound).unwrap();
        fs::write(post_bound.join("article.md"), "# 原文").unwrap();
        let _decoy = crate::notes::NotesStore::open(&post_bound.join("notes.db")).unwrap();
        drop(_decoy);
        let pre_libs = serde_json::json!({
            "libraries": [{
                "id": "post-bound",
                "kind": "folder",
                "title": "后绑定原文",
                "source": post_bound.to_string_lossy().to_string()
            }]
        });
        fs::write(dst_cfg.join("libraries.json"), serde_json::to_vec(&pre_libs).unwrap()).unwrap();

        stage_restore(&archive, &dst_data).unwrap();
        apply_pending_restore(&dst_cfg, &dst_data).unwrap();
        assert!(
            post_bound.join("article.md").is_file(),
            "post-backup bound folder source under repos/ must not be deleted by restore"
        );

        // P1-01: Simulate leftover `.pending_restore/ready.json` with `.restore_done`
        // outside `.pending_restore/` (as when `ready.json` was locked on Windows).
        let pending = dst_data.join(PENDING_DIR);
        fs::create_dir_all(&pending).unwrap();
        fs::write(pending.join(READY_FILE), b"{\"version\":1}").unwrap();
        fs::write(dst_data.join(RESTORE_DONE_MARKER), b"1").unwrap();
        // Write a new note after restore and verify a second startup never replays!
        let restored_notes = crate::notes::NotesStore::open(&dst_data.join("repos/lib-1/notes.db")).unwrap();
        let new_id = restored_notes.create(None, "还原后新增", "必须保留").unwrap();
        drop(restored_notes);

        let replay = apply_pending_restore(&dst_cfg, &dst_data).unwrap();
        assert!(replay.is_none(), "completed restore must not replay on next startup");
        assert!(dst_data.join("repos/lib-1/notes.db").is_file());
        let check = crate::notes::NotesStore::open(&dst_data.join("repos/lib-1/notes.db")).unwrap();
        assert!(check.get(new_id).unwrap().is_some(), "post-restore note must remain intact");
    }

    #[test]
    fn create_backup_rejects_corrupt_libraries_json_and_restore_preserves_bound_index_source() {
        let dir = make_temp_dir("sl-backup-p1").unwrap();
        let src_cfg = dir.0.join("src-cfg");
        let src_data = dir.0.join("src-data");
        fs::create_dir_all(&src_cfg).unwrap();
        fs::create_dir_all(src_data.join("repos/demo")).unwrap();
        let notes = crate::notes::NotesStore::open(&src_data.join("repos/demo/notes.db")).unwrap();
        notes.create(None, "备份笔记", "正文").unwrap();
        drop(notes);

        // 1. Corrupt libraries.json must be rejected during backup creation.
        fs::write(src_cfg.join("libraries.json"), b"{ not valid json").unwrap();
        let bad_bak = dir.0.join("bad.smartbak");
        assert!(
            create_backup(&src_cfg, &src_data, &bad_bak, "26.12.6", &BackupOptions::default()).is_err(),
            "create_backup must reject corrupt libraries.json"
        );

        // 2. Valid backup containing internal notes repo `demo`.
        fs::write(
            src_cfg.join("libraries.json"),
            r#"{"libraries":[{"id":"demo","kind":"notes","title":"Demo","source":"","tree":""}]}"#,
        )
        .unwrap();
        let good_bak = dir.0.join("good.smartbak");
        create_backup(&src_cfg, &src_data, &good_bak, "26.12.6", &BackupOptions::default()).unwrap();

        // 3. Target machine has an external folder library whose source is `repos/demo/index`.
        let dst_cfg = dir.0.join("dst-cfg");
        let dst_data = dir.0.join("dst-data");
        let bound_index = dst_data.join("repos/demo/index");
        fs::create_dir_all(&dst_cfg).unwrap();
        fs::create_dir_all(&bound_index).unwrap();
        fs::write(bound_index.join("manuscript.md"), "# 珍贵手稿\n").unwrap();
        fs::write(
            dst_cfg.join("libraries.json"),
            serde_json::json!({
                "libraries": [{
                    "id": "ext-manuscript",
                    "kind": "folder",
                    "title": "手稿",
                    "source": bound_index.to_string_lossy(),
                    "tree": ""
                }]
            })
            .to_string(),
        )
        .unwrap();

        stage_restore(&good_bak, &dst_data).unwrap();
        apply_pending_restore(&dst_cfg, &dst_data).unwrap();
        assert!(
            bound_index.join("manuscript.md").is_file(),
            "restore must never delete external user docs located at repos/<id>/index"
        );
    }

    #[test]
    fn backup_and_restore_enforce_bidirectional_consistency_attachments_overlap_and_preserve_bak() {
        let dir = make_temp_dir("sl-backup-invariants").unwrap();
        let src_cfg = dir.0.join("src-cfg");
        let src_data = dir.0.join("src-data");
        fs::create_dir_all(&src_cfg).unwrap();
        fs::create_dir_all(src_data.join("repos/demo")).unwrap();
        let out_bak = dir.0.join("out.smartbak");

        // 1. Orphan notes.db with empty registry must be rejected by create_backup.
        fs::write(src_cfg.join("libraries.json"), b"{\"libraries\":[]}").unwrap();
        let n = crate::notes::NotesStore::open(&src_data.join("repos/demo/notes.db")).unwrap();
        n.create(None, "笔记", "正文").unwrap();
        drop(n);
        assert!(create_backup(&src_cfg, &src_data, &out_bak, "26.12.6", &BackupOptions::default()).is_err());

        // 2. Registry entry with only `id` (missing kind/title) must be rejected by create_backup.
        fs::write(src_cfg.join("libraries.json"), b"{\"libraries\":[{\"id\":\"demo\"}]}").unwrap();
        assert!(create_backup(&src_cfg, &src_data, &out_bak, "26.12.6", &BackupOptions::default()).is_err());

        // 3. Registry declaring a notes library whose notes.db is missing must be rejected by create_backup.
        fs::write(
            src_cfg.join("libraries.json"),
            r#"{"libraries":[
                {"id":"demo","kind":"notes","title":"Demo","source":"","tree":""},
                {"id":"missing-db","kind":"notes","title":"Missing","source":"","tree":""}
            ]}"#,
        )
        .unwrap();
        let missing_err = create_backup(&src_cfg, &src_data, &out_bak, "26.12.6", &BackupOptions::default())
            .expect_err("missing notes.db must fail backup");
        assert!(missing_err.contains("missing-db"), "got: {missing_err}");

        // 4. Valid backup with `demo` + an attachment file.
        fs::write(
            src_cfg.join("libraries.json"),
            r#"{"libraries":[{"id":"demo","kind":"notes","title":"Demo","source":"","tree":""}]}"#,
        )
        .unwrap();
        fs::create_dir_all(src_data.join("repos/demo/attachments")).unwrap();
        fs::write(src_data.join("repos/demo/attachments/pic.png"), b"png").unwrap();
        create_backup(&src_cfg, &src_data, &out_bak, "26.12.6", &BackupOptions::default()).unwrap();

        // 5. Target has `repos/demo/attachments` bound as an external folder library AND a previous `.restore_bak`.
        let dst_cfg = dir.0.join("dst-cfg");
        let dst_data = dir.0.join("dst-data");
        let bound_att = dst_data.join("repos/demo/attachments");
        let prev_bak_sentinel = dst_data.join(BACKUP_OLD_DIR).join("keep-me.txt");
        fs::create_dir_all(&dst_cfg).unwrap();
        fs::create_dir_all(&bound_att).unwrap();
        fs::create_dir_all(prev_bak_sentinel.parent().unwrap()).unwrap();
        fs::write(&prev_bak_sentinel, b"previous recovery copy").unwrap();
        fs::write(bound_att.join("manuscript.md"), "# 外部手稿\n").unwrap();
        fs::write(
            dst_cfg.join("libraries.json"),
            serde_json::json!({
                "libraries": [{
                    "id": "ext-att",
                    "kind": "folder",
                    "title": "外部手稿",
                    "source": bound_att.to_string_lossy(),
                    "tree": ""
                }]
            })
            .to_string(),
        )
        .unwrap();

        stage_restore(&out_bak, &dst_data).unwrap();
        let err = apply_pending_restore(&dst_cfg, &dst_data)
            .expect_err("restore overlapping bound attachments dir must be rejected");
        assert!(err.contains("外部资料源"), "got: {err}");
        assert!(bound_att.join("manuscript.md").is_file(), "external manuscript.md must stay intact");
        assert!(prev_bak_sentinel.is_file(), "rejected preflight must preserve previous .restore_bak");

        // 6. Dry-run `simulate_restore` catches the exact same overlap without touching disk.
        let sim_blocked = simulate_restore(&out_bak, &dst_cfg, &dst_data).unwrap();
        assert!(!sim_blocked.can_restore);
        assert!(sim_blocked.blocking_errors.iter().any(|e| e.contains("外部资料源")));
        assert!(prev_bak_sentinel.is_file());

        // 7. Dry-run against a clean target with an extra local note lib reports will_remove_notes.
        let dst2_cfg = dir.0.join("dst2-cfg");
        let dst2_data = dir.0.join("dst2-data");
        fs::create_dir_all(&dst2_cfg).unwrap();
        fs::create_dir_all(dst2_data.join("repos/local-only")).unwrap();
        let _local = crate::notes::NotesStore::open(&dst2_data.join("repos/local-only/notes.db")).unwrap();
        let sim_ok = simulate_restore(&out_bak, &dst2_cfg, &dst2_data).unwrap();
        assert!(sim_ok.can_restore);
        assert_eq!(sim_ok.will_remove_notes, vec!["local-only".to_string()]);
        assert!(!dst2_data.join(PENDING_DIR).exists(), "dry-run must not create .pending_restore");
    }

    #[test]
    fn backup_restore_guards_corrupt_sqlite_dicts_overlap_settings_only_and_user_tmp() {
        let dir = make_temp_dir("sl-backup-strict-p1").unwrap();

        // 1. Top-level array registry or entry missing `tree` must be rejected.
        let bad_cfg = dir.0.join("bad-cfg");
        let bad_data = dir.0.join("bad-data");
        fs::create_dir_all(&bad_cfg).unwrap();
        fs::create_dir_all(&bad_data).unwrap();
        let bad_out = dir.0.join("bad.smartbak");
        fs::write(bad_cfg.join("libraries.json"), b"[{\"id\":\"a\",\"kind\":\"folder\",\"title\":\"A\",\"source\":\"/x\",\"tree\":\"\"}]").unwrap();
        assert!(create_backup(&bad_cfg, &bad_data, &bad_out, "26.12.6", &BackupOptions::default()).is_err());
        fs::write(bad_cfg.join("libraries.json"), b"{\"libraries\":[{\"id\":\"a\",\"kind\":\"folder\",\"title\":\"A\",\"source\":\"/x\"}]}").unwrap();
        assert!(create_backup(&bad_cfg, &bad_data, &bad_out, "26.12.6", &BackupOptions::default()).is_err());

        // 2. Settings-only backup (no libraries.json) preserves target's local notes.db,
        //    AND creating backup preserves a pre-existing user `daily.smartbak.tmp`.
        let s_cfg = dir.0.join("s-cfg");
        let s_data = dir.0.join("s-data");
        fs::create_dir_all(&s_cfg).unwrap();
        fs::create_dir_all(&s_data).unwrap();
        fs::write(s_cfg.join("settings.json"), b"{\"theme\":\"dark\"}").unwrap();
        let daily = dir.0.join("daily.smartbak");
        let user_tmp = dir.0.join("daily.smartbak.tmp");
        fs::write(&user_tmp, b"user data").unwrap();
        create_backup(&s_cfg, &s_data, &daily, "26.12.6", &BackupOptions::default()).unwrap();
        assert!(user_tmp.is_file(), "create_backup must not delete user daily.smartbak.tmp");

        let t_cfg = dir.0.join("t-cfg");
        let t_data = dir.0.join("t-data");
        fs::create_dir_all(&t_cfg).unwrap();
        fs::create_dir_all(t_data.join("repos/demo")).unwrap();
        fs::write(
            t_cfg.join("libraries.json"),
            b"{\"libraries\":[{\"id\":\"demo\",\"kind\":\"notes\",\"title\":\"Demo\",\"source\":\"\",\"tree\":\"\"}]}",
        )
        .unwrap();
        let n = crate::notes::NotesStore::open(&t_data.join("repos/demo/notes.db")).unwrap();
        n.create(None, "保留", "内容").unwrap();
        drop(n);
        let sim_s = simulate_restore(&daily, &t_cfg, &t_data).unwrap();
        assert!(sim_s.can_restore);
        assert!(sim_s.will_remove_notes.is_empty(), "settings-only backup must not remove local notes");
        stage_restore(&daily, &t_data).unwrap();
        apply_pending_restore(&t_cfg, &t_data).unwrap();
        assert!(t_data.join("repos/demo/notes.db").is_file(), "local notes.db must remain intact");

        // 3. Corrupt notes.db inside archive must be rejected by both simulate_restore & apply_pending_restore.
        let c_bak = dir.0.join("corrupt-db.smartbak");
        {
            let f = File::create(&c_bak).unwrap();
            let mut z = ZipWriter::new(f);
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            let libs_bytes = b"{\"libraries\":[{\"id\":\"demo\",\"kind\":\"notes\",\"title\":\"Demo\",\"source\":\"\",\"tree\":\"\"}]}";
            let garbage = b"not a sqlite database at all!";
            z.start_file("config/libraries.json", opts).unwrap();
            z.write_all(libs_bytes).unwrap();
            z.start_file("data/repos/demo/notes.db", opts).unwrap();
            z.write_all(garbage).unwrap();
            let manifest = BackupManifest {
                format: BACKUP_FORMAT.into(),
                version: BACKUP_VERSION,
                app_version: "26.12.6".into(),
                created_at: 1,
                source_os: std::env::consts::OS.into(),
                include_secrets: false,
                include_dicts: false,
                source_dicts_dir: None,
                libraries: vec![],
                files: vec![
                    BackupFileEntry { path: "config/libraries.json".into(), bytes: libs_bytes.len() as u64, sha256: None },
                    BackupFileEntry { path: "data/repos/demo/notes.db".into(), bytes: garbage.len() as u64, sha256: None },
                ],
            };
            z.start_file("manifest.json", opts).unwrap();
            z.write_all(&serde_json::to_vec(&manifest).unwrap()).unwrap();
            z.finish().unwrap();
        }
        let sim_corrupt = simulate_restore(&c_bak, &t_cfg, &t_data).unwrap();
        assert!(!sim_corrupt.can_restore, "corrupt notes.db must fail simulate_restore");
        stage_restore(&c_bak, &t_data).unwrap();
        assert!(apply_pending_restore(&t_cfg, &t_data).is_err(), "corrupt notes.db must fail apply_pending_restore");
        assert!(crate::notes::NotesStore::open(&t_data.join("repos/demo/notes.db")).is_ok());

        // 4. Backup with dicts overlapping a bound folder under `data/dicts/reader` must be rejected.
        let d_cfg = dir.0.join("d-cfg");
        let d_data = dir.0.join("d-data");
        fs::create_dir_all(&d_cfg).unwrap();
        fs::create_dir_all(d_data.join("dicts")).unwrap();
        fs::write(d_data.join("dicts/a.words"), b"dict").unwrap();
        let d_bak = dir.0.join("with-dicts.smartbak");
        create_backup(&d_cfg, &d_data, &d_bak, "26.12.6", &BackupOptions { include_secrets: false, include_dicts: true }).unwrap();

        let td_cfg = dir.0.join("td-cfg");
        let td_data = dir.0.join("td-data");
        let bound_reader = td_data.join("dicts/reader");
        fs::create_dir_all(&td_cfg).unwrap();
        fs::create_dir_all(&bound_reader).unwrap();
        fs::write(bound_reader.join("my.md"), "# Keep me\n").unwrap();
        fs::write(
            td_cfg.join("libraries.json"),
            serde_json::json!({
                "libraries": [{
                    "id": "reader",
                    "kind": "folder",
                    "title": "Reader",
                    "source": bound_reader.to_string_lossy(),
                    "tree": ""
                }]
            })
            .to_string(),
        )
        .unwrap();
        let sim_dicts = simulate_restore(&d_bak, &td_cfg, &td_data).unwrap();
        assert!(!sim_dicts.can_restore, "dicts overlap must fail simulate_restore");
        stage_restore(&d_bak, &td_data).unwrap();
        assert!(apply_pending_restore(&td_cfg, &td_data).is_err());
        assert!(bound_reader.join("my.md").is_file(), "bound folder under data/dicts/reader must stay intact");
    }
}
