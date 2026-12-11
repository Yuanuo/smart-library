//! Temp dirs, sqlite snapshots and secret stripping.

use super::*;

pub(super) struct TempDirGuard(pub(super) PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(super) fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub(super) fn make_temp_dir(prefix: &str) -> Result<TempDirGuard, String> {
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

pub(super) fn strip_settings_secrets(bytes: &[u8]) -> Result<Vec<u8>, String> {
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

pub(super) fn strip_mcp_secrets(bytes: &[u8]) -> Result<Vec<u8>, String> {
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

pub(super) static BACKUP_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub(super) fn unique_backup_sibling(path: &Path, tag: &str) -> PathBuf {
    let seq = BACKUP_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let pid = std::process::id();
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(".{tag}.{pid}.{seq}.tmp"));
    PathBuf::from(name)
}

/// Verify that a staged SQLite file is a valid, readable database (and optionally
/// contains `expected_table`, e.g. `"notes"` for `notes.db`).
pub(super) fn verify_sqlite_file(path: &Path, expected_table: Option<&str>, label: &str) -> Result<(), String> {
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
