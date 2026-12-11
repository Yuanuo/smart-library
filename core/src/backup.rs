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

mod sqlite_util;
mod registry;
mod zip_io;
mod create;
mod inspect;
mod fsops;
mod apply;
#[cfg(test)]
mod tests;

pub use sqlite_util::{sqlite_user_version, history_needs_schema_rebuild, snapshot_sqlite};
pub use create::{BackupLock, lock_backup_exclusive, lock_backup_shared, create_backup};
pub use inspect::{inspect_backup, simulate_restore, stage_restore};
pub use fsops::{is_rollback_failed_error};
pub use apply::{apply_pending_restore, disarm_failed_restore};
#[allow(unused_imports)]
use sqlite_util::*;
#[allow(unused_imports)]
use registry::*;
#[allow(unused_imports)]
use zip_io::*;
#[allow(unused_imports)]
use create::*;
#[allow(unused_imports)]
use inspect::*;
#[allow(unused_imports)]
use fsops::*;
#[allow(unused_imports)]
use apply::*;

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
