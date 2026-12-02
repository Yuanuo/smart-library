//! Process-wide exclusive OS file locks keyed by canonical real path.
//!
//! Used to prevent two Smart Library instances from concurrently operating on
//! the same `<data_dir>` or mounting the same external folder in read-write
//! mode. Locks are placed in `std::env::temp_dir()` under a deterministic
//! 128-bit hash of the canonicalized real path (`smart-library-<kind>-<hash>.lock`)
//! so they never pollute user folders or backup archives, and the OS
//! automatically releases them if a process exits or crashes.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};

/// An active exclusive OS lock on a canonicalized path.
/// The lock is released automatically when this guard is dropped.
#[derive(Debug)]
pub struct PathLock {
    _file: File,
    lock_path: PathBuf,
    canonical_key: String,
}

impl PathLock {
    pub fn lock_path(&self) -> &Path {
        &self.lock_path
    }

    pub fn canonical_key(&self) -> &str {
        &self.canonical_key
    }
}

/// Resolve `path` to its canonical real path (following symlinks and Windows
/// directory junctions) and normalize separators/casing for stable hashing.
pub fn canonical_path_key(path: &Path) -> String {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let raw = resolved.to_string_lossy();
    let stripped = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{}", rest)
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        raw.into_owned()
    };
    let mut normalized = stripped.replace('\\', "/");
    while normalized.len() > 1 && normalized.ends_with('/') {
        normalized.pop();
    }
    #[cfg(windows)]
    {
        normalized = normalized.to_lowercase();
    }
    normalized
}

fn fnv1a_64(bytes: &[u8], seed: u64) -> u64 {
    let mut h = seed;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Deterministic 128-bit hex hash of a canonical path key.
pub fn hash_path_key(key: &str) -> String {
    let b = key.as_bytes();
    let h1 = fnv1a_64(b, 0xcbf2_9ce4_8422_2325);
    let h2 = fnv1a_64(b, 0x8422_2325_cbf2_9ce4 ^ (b.len() as u64));
    format!("{:016x}{:016x}", h1, h2)
}

/// Acquire a non-blocking exclusive OS lock for `(kind, path)` in the system temp
/// directory. Returns an error immediately if another instance holds the lock.
pub fn acquire_path_lock(kind: &str, path: &Path, label: &str) -> Result<PathLock, String> {
    let key = canonical_path_key(path);
    let hash = hash_path_key(&key);
    let lock_path = std::env::temp_dir().join(format!("smart-library-{kind}-{hash}.lock"));
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| format!("无法打开{}锁文件（{}）：{}", label, lock_path.display(), e))?;
    match file.try_lock() {
        Ok(()) => {
            let _ = file.set_len(0);
            let _ = writeln!(file, "pid={}\npath={}", std::process::id(), key);
            Ok(PathLock {
                _file: file,
                lock_path,
                canonical_key: key,
            })
        }
        Err(TryLockError::WouldBlock) => Err(format!(
            "已有另一个 Smart Library 实例正在使用{}（{}），请先关闭另一个实例后再试。",
            label,
            path.display()
        )),
        Err(TryLockError::Error(e)) => Err(format!(
            "无法锁定{}（{}）：{}",
            label,
            path.display(),
            e
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "smart-lib-lock-test-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn exclusive_lock_blocks_second_holder_and_releases_on_drop() {
        let dir = temp_dir("excl");
        let guard = acquire_path_lock("data", &dir, "数据目录").expect("first lock succeeds");
        // Equivalent non-canonical path (with `.` segment) resolves to the same lock.
        let alias = dir.join(".");
        let err = acquire_path_lock("data", &alias, "数据目录")
            .expect_err("second lock on same real path must fail");
        assert!(err.contains("已有另一个 Smart Library 实例"), "unexpected err: {err}");
        // Different lock kind uses a distinct lock file.
        let folder_guard = acquire_path_lock("folder", &dir, "可写文件夹知识库")
            .expect("different kind lock should succeed");
        drop(folder_guard);
        drop(guard);
        let guard2 = acquire_path_lock("data", &dir, "数据目录")
            .expect("lock succeeds after first guard is dropped");
        drop(guard2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
