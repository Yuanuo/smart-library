//! Portable Git repository packages: a ZIP made from a clone (including its
//! hidden `.git` directory) so another computer can add it as a read-only
//! Git subscription without cloning the whole repository first.
//!
//! The archive is untrusted input: names are checked before use, extraction
//! is streamed to disk with size limits, and cancellation is polled while a
//! large pack file is written.

use serde::Serialize;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use zip::ZipArchive;

const MAX_CONFIG_BYTES: u64 = 2 * 1024 * 1024;
const MAX_META_BYTES: u64 = 16 * 1024 * 1024;
const MAX_ENTRY_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 16 * 1024 * 1024 * 1024;
const MAX_ENTRIES: usize = 500_000;
const COPY_BUF: usize = 256 * 1024;

#[derive(Debug, Clone, Default, Serialize)]
pub struct GitPackageInfo {
    /// Path prefix inside the archive ("" or "suodj/"). Extraction strips it.
    pub root: String,
    /// `id` and `title` from the repository-root `.meta.json`, when present.
    pub id: Option<String>,
    pub title: Option<String>,
    /// `remote.origin.url` (or the first configured remote).
    pub remote: String,
    /// Branch named by `.git/HEAD` (empty for a detached HEAD).
    pub branch: String,
    /// Files in the working tree (not counting `.git/`).
    pub files: usize,
    /// Uncompressed size of everything under the repository root.
    pub bytes: u64,
}

#[derive(Debug)]
struct EntryMeta {
    name: String,
    size: u64,
    is_dir: bool,
}

#[derive(Debug)]
struct Analysis {
    prefix: String,
    entries: Vec<EntryMeta>,
    files: usize,
    bytes: u64,
}

fn open(path: &Path) -> Result<ZipArchive<File>, String> {
    let f = File::open(path).map_err(|e| format!("{}: {}", path.display(), e))?;
    ZipArchive::new(f).map_err(|_| "这不是有效的 ZIP 文件".to_string())
}

fn invalid_name(name: &str) -> Option<String> {
    if name.is_empty() || name.contains('\\') || name.contains('\0') || name.starts_with('/') {
        return Some(format!("压缩包里有不安全的路径：{name}"));
    }
    for c in Path::new(name).components() {
        match c {
            Component::Normal(part) => {
                if part.to_string_lossy().contains(':') {
                    return Some(format!("压缩包里有不安全的路径：{name}"));
                }
            }
            Component::CurDir => {}
            _ => return Some(format!("压缩包里有不安全的路径：{name}")),
        }
    }
    None
}

fn repo_prefix_for(name: &str) -> Option<String> {
    let prefix = name.strip_suffix(".git/config")?;
    (prefix.is_empty() || prefix.ends_with('/')).then(|| prefix.to_string())
}

/// The one repository root in the archive. A repository nested inside a
/// submodule is ignored; two unrelated roots are rejected as ambiguous.
fn find_prefix(names: &[String]) -> Result<String, String> {
    let mut chosen: Option<String> = None;
    for name in names {
        let Some(prefix) = repo_prefix_for(name) else { continue };
        match chosen.as_deref() {
            None => chosen = Some(prefix),
            Some(cur) if prefix.starts_with(cur) => {}
            Some(cur) if cur.starts_with(&prefix) => chosen = Some(prefix),
            Some(_) => return Err("压缩包里不止一个 Git 仓库".into()),
        }
    }
    chosen.ok_or_else(|| "压缩包里没有 .git，不能作为可订阅更新的 Git 仓库包。请用包含隐藏 .git 目录的方式打包。".to_string())
}

fn under<'a>(prefix: &str, name: &'a str) -> Option<&'a str> {
    if prefix.is_empty() {
        Some(name)
    } else {
        name.strip_prefix(prefix)
    }
}

fn analyze(archive: &mut ZipArchive<File>) -> Result<Analysis, String> {
    if archive.len() > MAX_ENTRIES {
        return Err("压缩包里的文件太多".into());
    }
    let mut entries = Vec::with_capacity(archive.len());
    for i in 0..archive.len() {
        let e = archive.by_index(i).map_err(|e| format!("读取压缩包失败：{e}"))?;
        let name = e.name().to_string();
        if let Some(msg) = invalid_name(&name) {
            return Err(msg);
        }
        entries.push(EntryMeta { name, size: e.size(), is_dir: e.is_dir() });
    }
    let names: Vec<String> = entries.iter().map(|e| e.name.clone()).collect();
    let prefix = find_prefix(&names)?;

    let git_head = format!("{prefix}.git/HEAD");
    let git_index = format!("{prefix}.git/index");
    let git_objects = format!("{prefix}.git/objects/");
    if !names.iter().any(|n| n == &git_head) {
        return Err("压缩包里的 .git 不完整（缺少 HEAD）".into());
    }
    if !names.iter().any(|n| n == &git_index) {
        return Err("压缩包里的 .git 不完整（缺少 index，可能是裸仓库或未检出的克隆）".into());
    }
    if !names.iter().any(|n| n.starts_with(&git_objects)) {
        return Err("压缩包里的 .git 不完整（缺少 objects）".into());
    }

    let mut files = 0usize;
    let mut worktree = 0usize;
    let mut bytes = 0u64;
    for e in &entries {
        let Some(rel) = under(&prefix, &e.name) else { continue };
        if rel.is_empty() || e.is_dir {
            continue;
        }
        bytes = bytes.saturating_add(e.size);
        if !rel.starts_with(".git/") && !rel.starts_with("__MACOSX/") && rel != ".DS_Store" && !rel.ends_with("/.DS_Store") {
            files += 1;
            if rel != ".meta.json" {
                worktree += 1;
            }
        }
    }
    if files == 0 {
        return Err("压缩包里的仓库没有可读的文件".into());
    }
    if worktree == 0 {
        return Err("压缩包里的仓库只有 .meta.json，没有正文文件".into());
    }
    Ok(Analysis { prefix, entries, files, bytes })
}

fn read_entry(archive: &mut ZipArchive<File>, name: &str, limit: u64, what: &str) -> Result<Vec<u8>, String> {
    let mut e = archive.by_name(name).map_err(|_| format!("压缩包里缺少 {what}"))?;
    let mut out = Vec::new();
    e.by_ref()
        .take(limit.saturating_add(1))
        .read_to_end(&mut out)
        .map_err(|e| format!("读取 {what} 失败：{e}"))?;
    if out.len() as u64 > limit {
        return Err(format!("{what} 超过大小上限"));
    }
    Ok(out)
}

/// `remote.origin.url`, or the first `[remote "..."]` URL when origin is absent.
pub fn parse_git_config_remote(text: &str) -> Option<String> {
    let mut section_origin = false;
    let mut section_remote = false;
    let mut origin: Option<String> = None;
    let mut first: Option<String> = None;
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') || t.starts_with(';') {
            continue;
        }
        if t.starts_with('[') {
            let head = t.trim_start_matches('[').split(']').next().unwrap_or("").trim();
            section_origin = head.eq_ignore_ascii_case("remote \"origin\"");
            section_remote = head.to_ascii_lowercase().starts_with("remote ");
            continue;
        }
        if !(section_origin || section_remote) {
            continue;
        }
        let Some((key, value)) = t.split_once('=') else { continue };
        if key.trim() != "url" {
            continue;
        }
        let mut v = value.trim();
        if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
            v = &v[1..v.len() - 1];
        }
        if v.is_empty() {
            continue;
        }
        let v = v.to_string();
        if section_origin && origin.is_none() {
            origin = Some(v.clone());
        }
        if first.is_none() {
            first = Some(v);
        }
    }
    origin.or(first)
}

fn parse_head_branch(text: &str) -> String {
    text.trim()
        .strip_prefix("ref: refs/heads/")
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// Can this remote be reached from another computer? A `file://` or local
/// path only works on the machine that packaged the archive.
pub fn remote_is_portable(url: &str) -> bool {
    let u = url.trim();
    let lower = u.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("ssh://") || lower.starts_with("git://") {
        return true;
    }
    // scp-like: git@github.com:owner/repo.git
    if !u.starts_with('/') && !u.starts_with('\\') && !u.contains("://") {
        if let Some(colon) = u.find(':') {
            let host = &u[..colon];
            return host.contains('@') && !host.contains('/') && !host.contains('\\');
        }
    }
    false
}

/// Read metadata and the remote URL without extracting the archive.
pub fn inspect(path: &Path) -> Result<GitPackageInfo, String> {
    let mut archive = open(path)?;
    let analysis = analyze(&mut archive)?;
    let prefix = analysis.prefix.clone();

    let config_name = format!("{prefix}.git/config");
    let config = read_entry(&mut archive, &config_name, MAX_CONFIG_BYTES, ".git/config")?;
    let config = String::from_utf8_lossy(&config);
    let remote = parse_git_config_remote(&config)
        .filter(|s| !s.trim().is_empty())
        .ok_or("仓库没有配置远程地址（remote），无法订阅更新")?;
    if !remote_is_portable(&remote) {
        return Err(format!(
            "仓库的远程地址是本地路径（{remote}），换一台电脑后无法更新。请在打包前把 origin 设为远程仓库地址。"
        ));
    }

    let head_name = format!("{prefix}.git/HEAD");
    let head = read_entry(&mut archive, &head_name, MAX_CONFIG_BYTES, ".git/HEAD")?;
    let branch = parse_head_branch(&String::from_utf8_lossy(&head));

    // A folder library's root `.meta.json` keeps its own entry under `"."`
    // (or `"*"`), exactly like `folder::read_library_meta`; a flat top-level
    // `id`/`title` is not the library identity and must not be shown here.
    let meta_name = format!("{prefix}.meta.json");
    let (id, title) = match archive.by_name(&meta_name) {
        Ok(mut e) => {
            let mut bytes = Vec::new();
            let read_ok = e
                .by_ref()
                .take(MAX_META_BYTES.saturating_add(1))
                .read_to_end(&mut bytes)
                .is_ok();
            if !read_ok || bytes.len() as u64 > MAX_META_BYTES {
                (None, None)
            } else {
                let root = serde_json::from_slice::<serde_json::Value>(&bytes)
                    .ok()
                    .and_then(|v| v.get(".").or_else(|| v.get("*")).and_then(|x| x.as_object()).cloned());
                let s = |key: &str| {
                    root.as_ref()
                        .and_then(|o| o.get(key))
                        .and_then(|x| x.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                };
                (s("id"), s("title"))
            }
        }
        Err(_) => (None, None),
    };

    Ok(GitPackageInfo {
        root: prefix,
        id,
        title,
        remote,
        branch,
        files: analysis.files,
        bytes: analysis.bytes,
    })
}

fn safe_relative(rel: &str) -> Result<PathBuf, String> {
    if rel.is_empty() || rel.contains('\\') || rel.contains('\0') || rel.starts_with('/') {
        return Err(format!("压缩包里有不安全的路径：{rel}"));
    }
    let mut out = PathBuf::new();
    for c in Path::new(rel).components() {
        match c {
            Component::Normal(part) => {
                if part.to_string_lossy().contains(':') {
                    return Err(format!("压缩包里有不安全的路径：{rel}"));
                }
                out.push(part);
            }
            Component::CurDir => {}
            _ => return Err(format!("压缩包里有不安全的路径：{rel}")),
        }
    }
    if out.as_os_str().is_empty() {
        return Err(format!("压缩包里有不安全的路径：{rel}"));
    }
    Ok(out)
}

fn remove_contents(dir: &Path) {
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                let _ = fs::remove_dir_all(&p);
            } else {
                let _ = fs::remove_file(&p);
            }
        }
    }
}

/// Extract into `dest` after stripping the archive's top-level folder.
/// `progress(done, total)` is called once per entry (for the bind dialog);
/// `cancelled` is polled between entries and while copying a large file.
pub fn extract(
    path: &Path,
    dest: &Path,
    mut progress: impl FnMut(usize, usize),
    cancelled: impl Fn() -> bool,
) -> Result<usize, String> {
    let mut archive = open(path)?;
    let analysis = analyze(&mut archive)?;
    let prefix = analysis.prefix.clone();
    let total = analysis
        .entries
        .iter()
        .filter(|e| {
            !e.is_dir
                && under(&prefix, &e.name).is_some_and(|r| {
                    !r.is_empty() && !r.starts_with("__MACOSX/") && r != ".DS_Store" && !r.ends_with("/.DS_Store")
                })
        })
        .count();

    let dest_existed = dest.exists();
    if dest_existed {
        if !dest.is_dir() {
            return Err(format!("目标路径不是文件夹：{}", dest.display()));
        }
        if fs::read_dir(dest).map_err(|e| format!("{}: {}", dest.display(), e))?.next().is_some() {
            return Err("目标文件夹不为空，请选择一个空目录".into());
        }
    } else {
        fs::create_dir_all(dest).map_err(|e| format!("{}: {}", dest.display(), e))?;
    }

    let result = (|| -> Result<usize, String> {
        let mut done = 0usize;
        let mut written = 0u64;
        let mut count = 0usize;
        for i in 0..archive.len() {
            if cancelled() {
                return Err("已取消".into());
            }
            let mut e = archive.by_index(i).map_err(|e| format!("读取压缩包失败：{e}"))?;
            let name = e.name().to_string();
            if let Some(msg) = invalid_name(&name) {
                return Err(msg);
            }
            let rel_skip = under(&prefix, &name).unwrap_or("");
            if name.starts_with("__MACOSX/")
                || rel_skip.starts_with("__MACOSX/")
                || name == ".DS_Store"
                || rel_skip == ".DS_Store"
                || name.ends_with("/.DS_Store")
                || rel_skip.ends_with("/.DS_Store")
            {
                continue;
            }
            let Some(rel) = under(&prefix, &name) else {
                return Err(format!("压缩包里有仓库目录之外的文件：{name}"));
            };
            if rel.is_empty() {
                continue;
            }
            let target = dest.join(safe_relative(rel)?);
            if e.is_dir() {
                fs::create_dir_all(&target).map_err(|e| format!("{}: {}", target.display(), e))?;
                continue;
            }
            if e.size() > MAX_ENTRY_BYTES {
                return Err(format!("压缩包里的单个文件过大：{rel}"));
            }
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|e| format!("{}: {}", parent.display(), e))?;
            }
            let mut out = File::create(&target).map_err(|e| format!("{}: {}", target.display(), e))?;
            let mut buf = vec![0u8; COPY_BUF];
            loop {
                if cancelled() {
                    return Err("已取消".into());
                }
                let n = e.read(&mut buf).map_err(|e| format!("读取 {rel} 失败：{e}"))?;
                if n == 0 {
                    break;
                }
                written = written.saturating_add(n as u64);
                if written > MAX_TOTAL_BYTES {
                    return Err(format!(
                        "压缩包解压后超过大小上限（{} GB）",
                        MAX_TOTAL_BYTES / (1024 * 1024 * 1024)
                    ));
                }
                out.write_all(&buf[..n]).map_err(|e| format!("{}: {}", target.display(), e))?;
            }
            #[cfg(unix)]
            if let Some(mode) = e.unix_mode() {
                use std::os::unix::fs::PermissionsExt;
                let kind = mode & 0o170000;
                if kind == 0o120000 {
                    return Err(format!("压缩包里有符号链接，暂不支持：{rel}"));
                }
                let _ = fs::set_permissions(&target, fs::Permissions::from_mode(mode & 0o777));
            }
            if !rel.starts_with(".git/") {
                count += 1;
            }
            done += 1;
            progress(done, total);
        }
        Ok(count)
    })();

    if result.is_err() {
        if dest_existed {
            remove_contents(dest);
        } else {
            let _ = fs::remove_dir_all(dest);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("sl-gitpkg-{}-{}-{}", tag, std::process::id(), nanos));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_zip(path: &Path, prefix: &str, extra: &[(&str, &[u8])]) {
        let f = File::create(path).unwrap();
        let mut w = zip::ZipWriter::new(f);
        let o = SimpleFileOptions::default();
        let entries: Vec<(String, Vec<u8>)> = vec![
            (format!("{prefix}.git/config"), b"[core]\n\trepositoryformatversion = 0\n[remote \"origin\"]\n\turl = https://github.com/smartlib-lab/suodj.git\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n".to_vec()),
            (format!("{prefix}.git/HEAD"), b"ref: refs/heads/master\n".to_vec()),
            (format!("{prefix}.git/index"), b"index".to_vec()),
            (format!("{prefix}.git/objects/pack/pack-x.pack"), b"pack".to_vec()),
            (
                format!("{prefix}.meta.json"),
                r#"{".":{"id":"suodj","title":"SS全集库"}}"#.as_bytes().to_vec(),
            ),
            (format!("{prefix}说明.md"), "第一行\n第二行\n".as_bytes().to_vec()),
        ];
        for (name, data) in entries {
            w.start_file(name, o).unwrap();
            w.write_all(&data).unwrap();
        }
        for (name, data) in extra {
            w.start_file((*name).to_string(), o).unwrap();
            w.write_all(data).unwrap();
        }
        w.finish().unwrap();
    }

    #[test]
    fn inspect_reads_metadata_remote_and_branch() {
        let d = temp_dir("inspect");
        let zip = d.join("repo.zip");
        make_zip(&zip, "suodj/", &[]);
        let info = inspect(&zip).unwrap();
        assert_eq!(info.root, "suodj/");
        assert_eq!(info.id.as_deref(), Some("suodj"));
        assert_eq!(info.title.as_deref(), Some("SS全集库"));
        assert_eq!(info.remote, "https://github.com/smartlib-lab/suodj.git");
        assert_eq!(info.branch, "master");
        assert_eq!(info.files, 2);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn extract_strips_top_level_and_keeps_dot_git() {
        let d = temp_dir("extract");
        let zip = d.join("repo.zip");
        make_zip(&zip, "suodj/", &[]);
        let out = d.join("out");
        let mut seen = 0usize;
        let count = extract(&zip, &out, |done, total| {
            assert!(done <= total);
            seen = seen.max(done);
        }, || false)
        .unwrap();
        assert_eq!(count, 2);
        assert!(out.join(".git/config").is_file());
        assert!(out.join(".git/objects/pack/pack-x.pack").is_file());
        assert!(out.join("说明.md").is_file());
        assert!(out.join(".meta.json").is_file());
        assert_eq!(
            fs::read_to_string(out.join(".meta.json")).unwrap(),
            r#"{".":{"id":"suodj","title":"SS全集库"}}"#
        );
        assert!(seen > 0);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn extract_rejects_traversal_and_cleans_partial_output() {
        let d = temp_dir("unsafe");
        let zip = d.join("repo.zip");
        make_zip(&zip, "", &[("../evil.txt", b"x")]);
        let out = d.join("out");
        assert!(extract(&zip, &out, |_, _| {}, || false).is_err());
        assert!(!out.exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn extract_cancel_cleans_up() {
        let d = temp_dir("cancel");
        let zip = d.join("repo.zip");
        make_zip(&zip, "suodj/", &[]);
        let out = d.join("out");
        let err = extract(&zip, &out, |_, _| {}, || true).unwrap_err();
        assert_eq!(err, "已取消");
        assert!(!out.exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn rejects_archive_without_dot_git() {
        let d = temp_dir("nogit");
        let zip = d.join("plain.zip");
        let f = File::create(&zip).unwrap();
        let mut w = zip::ZipWriter::new(f);
        w.start_file("a.md", SimpleFileOptions::default()).unwrap();
        w.write_all(b"hello\n").unwrap();
        w.finish().unwrap();
        let err = inspect(&zip).unwrap_err();
        assert!(err.contains(".git"), "{err}");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn config_parser_prefers_origin() {
        let text = "[remote \"upstream\"]\n url = https://example.com/up.git\n[remote \"origin\"]\n url = https://github.com/smartlib-lab/suodj.git\n";
        assert_eq!(parse_git_config_remote(text).as_deref(), Some("https://github.com/smartlib-lab/suodj.git"));
    }

    #[test]
    fn local_remote_is_not_portable() {
        assert!(!remote_is_portable(r"C:\Devx\repo"));
        assert!(!remote_is_portable("file:///C:/Devx/repo"));
        assert!(remote_is_portable("https://github.com/a/b.git"));
        assert!(remote_is_portable("git@github.com:a/b.git"));
        assert!(remote_is_portable("ssh://git@example.com/a/b.git"));
    }
}
