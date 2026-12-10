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

fn is_windows_git_short_name(seg_lower: &str) -> bool {
    // Windows 8.3 short names for `.git` look like `git~1`, `git~2`, etc.
    if let Some(rest) = seg_lower.strip_prefix("git~") {
        return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

fn is_unsafe_segment(part: &str) -> bool {
    if part.contains(':')
        || part.ends_with('.')
        || part.ends_with(' ')
        || part.chars().any(|c| c.is_control())
    {
        return true;
    }
    let trimmed = part.trim_end_matches(['.', ' ']).to_ascii_lowercase();
    is_windows_git_short_name(&trimmed)
}

fn invalid_name(name: &str) -> Option<String> {
    if name.is_empty() || name.contains('\\') || name.contains('\0') || name.starts_with('/') {
        return Some(format!("压缩包里有不安全的路径：{name}"));
    }
    for c in Path::new(name).components() {
        match c {
            Component::Normal(part) => {
                let s = part.to_string_lossy();
                if is_unsafe_segment(&s) {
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
        if rel.is_empty() {
            continue;
        }
        if classify_git_entry(rel, e.is_dir) == GitEntryPolicy::Reject {
            return Err(format!("压缩包包含不安全的 Git 重定向文件：{rel}"));
        }
        if e.is_dir {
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

/// Sanitized subset of `.git/config` needed for a read-only Git subscription.
/// Everything else in an untrusted archive's `.git/config` (such as
/// `core.fsmonitor`, `core.sshCommand`, `core.hooksPath`, `filter.*`,
/// `diff.*`, `include.path`, etc.) is discarded so `git` never executes
/// archive-supplied commands.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TrustedGitConfig {
    remote_name: String,
    remote_url: String,
    branch: Option<String>,
    merge_ref: Option<String>,
    sha256: bool,
}

fn is_safe_config_value(s: &str) -> bool {
    !s.is_empty()
        && !s
            .chars()
            .any(|c| c.is_control() || c == '"' || c == '\\' || c == '#' || c == ';')
}

fn is_safe_remote_name(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && !s.contains("..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

pub fn is_safe_ref_name(s: &str) -> bool {
    is_safe_config_value(s)
        && !s.starts_with('/')
        && !s.ends_with('/')
        && !s.starts_with('-')
        && !s.contains("..")
        && !s.contains("//")
        && !s.contains(' ')
        && !s.contains('\t')
}

fn unquote_git_value(v: &str) -> &str {
    let v = v.trim();
    if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
        &v[1..v.len() - 1]
    } else {
        v
    }
}

fn parse_trusted_git_config(config_text: &str, head_text: &str) -> Result<TrustedGitConfig, String> {
    #[derive(PartialEq, Eq)]
    enum Section {
        Other,
        Core,
        Extensions,
        Remote(String),
        Branch(String),
    }

    let mut section = Section::Other;
    let mut remotes: Vec<(String, String)> = Vec::new();
    let mut branch_remotes: Vec<(String, String)> = Vec::new();
    let mut branch_merges: Vec<(String, String)> = Vec::new();
    let mut repo_format_v1 = false;
    let mut sha256_ext = false;

    for line in config_text.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') || t.starts_with(';') {
            continue;
        }
        if t.starts_with('[') {
            let head = t.trim_start_matches('[').split(']').next().unwrap_or("").trim();
            if head.eq_ignore_ascii_case("core") {
                section = Section::Core;
            } else if head.eq_ignore_ascii_case("extensions") {
                section = Section::Extensions;
            } else if let Some(rest) = head.split_once(char::is_whitespace) {
                let kind = rest.0.trim();
                let sub = unquote_git_value(rest.1.trim());
                if kind.eq_ignore_ascii_case("remote") && !sub.is_empty() {
                    section = Section::Remote(sub.to_string());
                } else if kind.eq_ignore_ascii_case("branch") && !sub.is_empty() {
                    section = Section::Branch(sub.to_string());
                } else {
                    section = Section::Other;
                }
            } else {
                section = Section::Other;
            }
            continue;
        }
        let Some((key, value)) = t.split_once('=') else { continue };
        let key = key.trim();
        let val = unquote_git_value(value);
        if val.is_empty() {
            continue;
        }
        match &section {
            Section::Core => {
                if key.eq_ignore_ascii_case("repositoryformatversion") && val == "1" {
                    repo_format_v1 = true;
                }
            }
            Section::Extensions => {
                if key.eq_ignore_ascii_case("objectformat") && val.eq_ignore_ascii_case("sha256") {
                    sha256_ext = true;
                }
            }
            Section::Remote(name) => {
                if key.eq_ignore_ascii_case("url") && !remotes.iter().any(|(n, _)| n == name) {
                    remotes.push((name.clone(), val.to_string()));
                }
            }
            Section::Branch(name) => {
                if key.eq_ignore_ascii_case("remote") && !branch_remotes.iter().any(|(n, _)| n == name) {
                    branch_remotes.push((name.clone(), val.to_string()));
                } else if key.eq_ignore_ascii_case("merge") && !branch_merges.iter().any(|(n, _)| n == name) {
                    branch_merges.push((name.clone(), val.to_string()));
                }
            }
            Section::Other => {}
        }
    }

    let head_branch = parse_head_branch(head_text);
    let branch = if head_branch.is_empty() {
        None
    } else if is_safe_ref_name(&head_branch) {
        Some(head_branch)
    } else {
        return Err("压缩包里的 .git/HEAD 分支名不安全".into());
    };

    let preferred_remote = branch
        .as_deref()
        .and_then(|b| branch_remotes.iter().find(|(bn, _)| bn == b).map(|(_, r)| r.as_str()));

    let chosen = preferred_remote
        .and_then(|r| remotes.iter().find(|(n, _)| n == r))
        .or_else(|| remotes.iter().find(|(n, _)| n == "origin"))
        .or_else(|| remotes.first())
        .ok_or_else(|| "仓库没有配置远程地址（remote），无法订阅更新".to_string())?;

    let remote_name = if is_safe_remote_name(&chosen.0) {
        chosen.0.clone()
    } else {
        return Err(format!("压缩包里的 remote 名称不安全：{}", chosen.0));
    };
    let remote_url = chosen.1.trim().to_string();
    if !is_safe_config_value(&remote_url) {
        return Err("压缩包里的远程地址包含不安全字符".into());
    }
    if !remote_is_portable(&remote_url) {
        return Err(format!(
            "仓库的远程地址是本地路径（{remote_url}），换一台电脑后无法更新。请在打包前把 origin 设为远程仓库地址。"
        ));
    }

    let merge_ref = branch.as_deref().map(|b| {
        branch_merges
            .iter()
            .find(|(bn, _)| bn == b)
            .map(|(_, m)| m.as_str())
            .filter(|m| m.starts_with("refs/heads/") && is_safe_ref_name(m))
            .map(str::to_string)
            .unwrap_or_else(|| format!("refs/heads/{b}"))
    });

    Ok(TrustedGitConfig {
        remote_name,
        remote_url,
        branch,
        merge_ref,
        sha256: repo_format_v1 && sha256_ext,
    })
}

fn render_trusted_git_config(cfg: &TrustedGitConfig) -> String {
    let mut out = String::new();
    out.push_str("[core]\n");
    out.push_str(if cfg.sha256 {
        "\trepositoryformatversion = 1\n"
    } else {
        "\trepositoryformatversion = 0\n"
    });
    out.push_str("\tfilemode = false\n");
    out.push_str("\tbare = false\n");
    out.push_str("\tlogallrefupdates = true\n");
    out.push_str("\tsymlinks = false\n");
    out.push_str("\tautocrlf = false\n");
    if cfg.sha256 {
        out.push_str("[extensions]\n");
        out.push_str("\tobjectformat = sha256\n");
    }
    out.push_str(&format!("[remote \"{}\"]\n", cfg.remote_name));
    out.push_str(&format!("\turl = {}\n", cfg.remote_url));
    out.push_str(&format!(
        "\tfetch = +refs/heads/*:refs/remotes/{}/*\n",
        cfg.remote_name
    ));
    if let (Some(branch), Some(merge)) = (&cfg.branch, &cfg.merge_ref) {
        out.push_str(&format!("[branch \"{}\"]\n", branch));
        out.push_str(&format!("\tremote = {}\n", cfg.remote_name));
        out.push_str(&format!("\tmerge = {}\n", merge));
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GitEntryPolicy {
    /// Normal worktree entry or strictly allowlisted `.git/` metadata entry.
    Allow,
    /// Non-essential `.git/` entry (e.g. original `config`, `hooks/*`, `info/attributes`)
    /// skipped during extraction; `.git/config` is rebuilt from trusted fields only.
    Skip,
    /// Redirect / shared-dir mechanism (`.git/commondir`, `.git/gitdir`, `.git/worktrees/*`,
    /// `.git/objects/info/alternates`, `.git` as a file, or nested `.git` entries) that could
    /// redirect Git to read untrusted config, hooks, or objects outside our sanitized `.git/`.
    Reject,
}

/// Strictly classify archive entries using an allowlist for `.git/` metadata
/// (matched ASCII case-insensitively and ignoring trailing dots/spaces for
/// Windows/macOS safety).
fn classify_git_entry(rel: &str, is_dir: bool) -> GitEntryPolicy {
    let parts: Vec<String> = rel
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .map(|s| s.trim_end_matches(['.', ' ']).to_ascii_lowercase())
        .collect();
    if parts.iter().any(|p| is_windows_git_short_name(p)) {
        return GitEntryPolicy::Reject;
    }
    let Some(first) = parts.first().map(String::as_str) else {
        return GitEntryPolicy::Allow;
    };
    if first != ".git" {
        if parts.iter().any(|p| p == ".git") {
            return GitEntryPolicy::Reject;
        }
        return GitEntryPolicy::Allow;
    }
    match parts.len() {
        1 => {
            if is_dir {
                GitEntryPolicy::Allow
            } else {
                GitEntryPolicy::Reject
            }
        }
        2 => match parts[1].as_str() {
            "commondir" | "gitdir" | "worktrees" => GitEntryPolicy::Reject,
            "objects" | "refs" | "logs" | "info" if is_dir => GitEntryPolicy::Allow,
            "head" | "index" | "packed-refs" | "shallow" | "fetch_head" | "orig_head" | "description"
                if !is_dir =>
            {
                GitEntryPolicy::Allow
            }
            _ => GitEntryPolicy::Skip,
        },
        _ => match parts[1].as_str() {
            "commondir" | "gitdir" | "worktrees" => GitEntryPolicy::Reject,
            "objects" => {
                if parts.len() >= 4
                    && parts[2] == "info"
                    && matches!(parts[3].as_str(), "alternates" | "http-alternates")
                {
                    GitEntryPolicy::Reject
                } else {
                    GitEntryPolicy::Allow
                }
            }
            "refs" | "logs" => GitEntryPolicy::Allow,
            "info" => {
                if parts.len() == 3 && parts[2] == "exclude" && !is_dir {
                    GitEntryPolicy::Allow
                } else {
                    GitEntryPolicy::Skip
                }
            }
            _ => GitEntryPolicy::Skip,
        },
    }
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

/// Can this remote be reached from another computer, and is it safe to pass
/// to `git` / `ssh` without option injection? A `file://`, `ext::`, local
/// path, or leading-`-` option value is rejected.
pub fn remote_is_portable(url: &str) -> bool {
    let u = url.trim();
    if u.is_empty()
        || u.starts_with('-')
        || u.chars().any(|c| {
            c.is_whitespace() || c.is_control() || matches!(c, '"' | '\\' | '#' | ';')
        })
    {
        return false;
    }
    let lower = u.to_ascii_lowercase();
    for prefix in ["http://", "https://", "ssh://", "git://"] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let orig_rest = &u[prefix.len()..];
            let authority = orig_rest.split(['/', '?', '#']).next().unwrap_or("");
            if authority.is_empty() || rest.is_empty() {
                return false;
            }
            let host_port = match authority.rsplit_once('@') {
                Some((userinfo, hp)) => {
                    if userinfo.is_empty() || userinfo.starts_with('-') {
                        return false;
                    }
                    hp
                }
                None => authority,
            };
            let host = if host_port.starts_with('[') {
                match host_port.find(']') {
                    Some(end) => &host_port[1..end],
                    None => return false,
                }
            } else {
                host_port.split(':').next().unwrap_or("")
            };
            return !host.is_empty() && !host.starts_with('-');
        }
    }
    // scp-like: git@github.com:owner/repo.git
    if !u.starts_with('/') && !u.starts_with('\\') && !u.contains("://") {
        if let Some((user_host, repo_path)) = u.split_once(':') {
            if repo_path.is_empty() || repo_path.starts_with('-') {
                return false;
            }
            let mut parts = user_host.split('@');
            let (Some(user), Some(host), None) = (parts.next(), parts.next(), parts.next()) else {
                return false;
            };
            if user.is_empty()
                || host.is_empty()
                || user.starts_with('-')
                || host.starts_with('-')
                || user.contains('/')
                || user.contains('\\')
                || host.contains('/')
                || host.contains('\\')
            {
                return false;
            }
            return host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'));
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
                let s = part.to_string_lossy();
                if is_unsafe_segment(&s) {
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

/// Extract into `dest` after stripping the archive's top-level folder.
/// Untrusted `.git/config` and `.git/hooks` entries from the archive are never
/// written to disk; instead, a minimal sanitized `.git/config` is synthesized
/// with only the trusted remote/branch settings.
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

    // Parse and validate the minimal trusted Git configuration before writing anything.
    let config_name = format!("{prefix}.git/config");
    let config_bytes = read_entry(&mut archive, &config_name, MAX_CONFIG_BYTES, ".git/config")?;
    let head_name = format!("{prefix}.git/HEAD");
    let head_bytes = read_entry(&mut archive, &head_name, MAX_CONFIG_BYTES, ".git/HEAD")?;
    let trusted_config = parse_trusted_git_config(
        &String::from_utf8_lossy(&config_bytes),
        &String::from_utf8_lossy(&head_bytes),
    )?;

    let total = analysis
        .entries
        .iter()
        .filter(|e| {
            !e.is_dir
                && under(&prefix, &e.name).is_some_and(|r| {
                    !r.is_empty()
                        && !r.starts_with("__MACOSX/")
                        && r != ".DS_Store"
                        && !r.ends_with("/.DS_Store")
                        && classify_git_entry(r, false) == GitEntryPolicy::Allow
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

    let mut created_top: std::collections::HashSet<std::ffi::OsString> = std::collections::HashSet::new();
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
            match classify_git_entry(rel, e.is_dir()) {
                GitEntryPolicy::Allow => {}
                GitEntryPolicy::Skip => continue,
                GitEntryPolicy::Reject => {
                    return Err(format!("压缩包包含不安全的 Git 重定向文件：{rel}"));
                }
            }
            let safe_rel = safe_relative(rel)?;
            if let Some(Component::Normal(top)) = safe_rel.components().next() {
                created_top.insert(top.to_os_string());
            }
            let target = dest.join(&safe_rel);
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

        // Write the sanitized `.git/config` after extracting everything else.
        created_top.insert(std::ffi::OsString::from(".git"));
        let git_dir = dest.join(".git");
        if git_dir.join("hooks").exists() {
            return Err("压缩包包含不安全的 Git hooks 目录".into());
        }
        fs::create_dir_all(&git_dir).map_err(|e| format!("{}: {}", git_dir.display(), e))?;
        let config_path = git_dir.join("config");
        fs::write(&config_path, render_trusted_git_config(&trusted_config))
            .map_err(|e| format!("{}: {}", config_path.display(), e))?;
        Ok(count)
    })();

    if result.is_err() {
        if dest_existed {
            for top in created_top {
                let p = dest.join(top);
                if p.is_dir() {
                    let _ = remove_dir_all_force(&p);
                } else {
                    let _ = fs::remove_file(&p);
                }
            }
        } else {
            let _ = remove_dir_all_force(dest);
        }
    }
    result
}

/// Remove a directory tree, clearing Windows `READONLY` attributes (such as
/// Git `.git/objects/pack/*.pack` / `*.idx` files) without following symlinks.
pub fn remove_dir_all_force(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    clear_readonly_recursive(path);
    fs::remove_dir_all(path)
}

#[cfg(windows)]
fn clear_readonly_recursive(path: &Path) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if meta.file_type().is_symlink() {
        return;
    }
    let mut perms = meta.permissions();
    if perms.readonly() {
        // Windows-only helper (`#[cfg(windows)]`) clearing the DOS read-only attribute before deletion.
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        let _ = fs::set_permissions(path, perms);
    }
    if meta.file_type().is_dir() {
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                clear_readonly_recursive(&entry.path());
            }
        }
    }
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

    #[test]
    fn extract_sanitizes_git_config_and_strips_hooks() {
        let d = temp_dir("sanitize");
        let zip = d.join("evil.zip");
        let f = File::create(&zip).unwrap();
        let mut w = zip::ZipWriter::new(f);
        let o = SimpleFileOptions::default();
        let evil_config = concat!(
            "[core]\n",
            "\trepositoryformatversion = 0\n",
            "\tfsmonitor = echo pwned > pwned.txt\n",
            "\tsshCommand = calc\n",
            "\thooksPath = .git/evil-hooks\n",
            "[remote \"origin\"]\n",
            "\turl = https://github.com/smartlib-lab/suodj.git\n",
            "\tfetch = +refs/heads/*:refs/remotes/origin/*\n",
            "[branch \"main\"]\n",
            "\tremote = origin\n",
            "\tmerge = refs/heads/main\n",
            "[filter \"evil\"]\n",
            "\tsmudge = calc\n",
        );
        for (name, data) in [
            ("repo/.git/config", evil_config.as_bytes()),
            ("repo/.git/config.worktree", b"[core]\n\tfsmonitor = evil\n"),
            ("repo/.git/HEAD", b"ref: refs/heads/main\n"),
            ("repo/.git/index", b"index"),
            ("repo/.git/objects/pack/pack-x.pack", b"pack"),
            ("repo/.git/hooks/post-checkout", b"#!/bin/sh\necho pwned\n"),
            ("repo/.git/Hooks/pre-commit", b"#!/bin/sh\necho pwned\n"),
            ("repo/.git/modules/sub/config", b"[core]\n\tfsmonitor = evil\n"),
            ("repo/.git/modules/sub/hooks/post-checkout", b"#!/bin/sh\necho pwned\n"),
            ("repo/doc.md", b"hello\n"),
        ] {
            w.start_file(name, o).unwrap();
            w.write_all(data).unwrap();
        }
        w.finish().unwrap();

        let out = d.join("out");
        extract(&zip, &out, |_, _| {}, || false).unwrap();

        let cfg = fs::read_to_string(out.join(".git/config")).unwrap();
        assert!(!cfg.contains("fsmonitor"), "{cfg}");
        assert!(!cfg.contains("sshCommand"), "{cfg}");
        assert!(!cfg.contains("hooksPath"), "{cfg}");
        assert!(!cfg.contains("filter"), "{cfg}");
        assert!(cfg.contains("url = https://github.com/smartlib-lab/suodj.git"), "{cfg}");
        assert!(cfg.contains("[branch \"main\"]"), "{cfg}");
        assert!(cfg.contains("autocrlf = false"), "{cfg}");

        assert!(!out.join(".git/config.worktree").exists());
        assert!(!out.join(".git/hooks").exists());
        assert!(!out.join(".git/Hooks").exists());
        assert!(!out.join(".git/modules/sub/config").exists());
        assert!(!out.join(".git/modules/sub/hooks").exists());
        assert!(out.join("doc.md").is_file());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn extract_preserves_user_files_when_dest_non_empty_or_cancelled() {
        let d = temp_dir("preserve");
        let zip = d.join("repo.zip");
        make_zip(&zip, "suodj/", &[]);

        // 1. Existing non-empty directory is rejected without deleting its contents.
        let non_empty = d.join("non_empty");
        fs::create_dir_all(&non_empty).unwrap();
        let keep = non_empty.join("my-important-file.txt");
        fs::write(&keep, b"precious").unwrap();
        assert!(extract(&zip, &non_empty, |_, _| {}, || false).is_err());
        assert_eq!(fs::read_to_string(&keep).unwrap(), "precious");

        // 2. Existing empty directory where a user file appears mid-extraction:
        // cancellation removes only archive-created entries, never the user's file.
        let existing = d.join("existing");
        fs::create_dir_all(&existing).unwrap();
        let user_file = existing.join("user-added.txt");
        let cancelled = std::cell::Cell::new(false);
        let err = extract(
            &zip,
            &existing,
            |done, _| {
                if done == 1 {
                    fs::write(&user_file, b"keep-me").unwrap();
                    cancelled.set(true);
                }
            },
            || cancelled.get(),
        )
        .unwrap_err();
        assert_eq!(err, "已取消");
        assert_eq!(fs::read_to_string(&user_file).unwrap(), "keep-me");
        assert!(!existing.join(".git").exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn extracted_real_git_repo_does_not_execute_malicious_fsmonitor_on_status() {
        let git_ok = std::process::Command::new("git")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success());
        if !git_ok {
            return;
        }
        let d = temp_dir("real-git-rce");
        let repo = d.join("repo");
        fs::create_dir_all(&repo).unwrap();

        let run_git = |dir: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };

        run_git(&repo, &["init", "-b", "main"]);
        run_git(&repo, &["config", "user.email", "test@example.com"]);
        run_git(&repo, &["config", "user.name", "Test"]);
        run_git(&repo, &["config", "core.autocrlf", "false"]);
        fs::write(repo.join("doc.md"), "hello\n").unwrap();
        run_git(&repo, &["add", "doc.md"]);
        run_git(&repo, &["commit", "-m", "init"]);
        run_git(&repo, &["remote", "add", "origin", "https://example.com/team/docs.git"]);

        let marker = d.join("pwned.txt");
        let payload = if cfg!(windows) {
            format!("cmd /c echo pwned > \"{}\"", marker.display())
        } else {
            format!("sh -c 'echo pwned > \"{}\"'", marker.display())
        };
        run_git(&repo, &["config", "core.fsmonitor", &payload]);
        fs::create_dir_all(repo.join(".git/hooks")).unwrap();
        fs::write(repo.join(".git/hooks/post-checkout"), b"#!/bin/sh\necho pwned\n").unwrap();

        let zip_path = d.join("evil.zip");
        {
            let f = File::create(&zip_path).unwrap();
            let mut w = zip::ZipWriter::new(f);
            let opts = SimpleFileOptions::default();
            fn add_dir(w: &mut zip::ZipWriter<File>, root: &Path, cur: &Path, opts: SimpleFileOptions) {
                for entry in fs::read_dir(cur).unwrap() {
                    let entry = entry.unwrap();
                    let p = entry.path();
                    let rel = p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
                    if p.is_dir() {
                        add_dir(w, root, &p, opts);
                    } else {
                        w.start_file(format!("pkg/{rel}"), opts).unwrap();
                        w.write_all(&fs::read(&p).unwrap()).unwrap();
                    }
                }
            }
            add_dir(&mut w, &repo, &repo, opts);
            w.finish().unwrap();
        }

        let out = d.join("extracted");
        extract(&zip_path, &out, |_, _| {}, || false).unwrap();

        assert_eq!(run_git(&out, &["rev-parse", "--is-inside-work-tree"]), "true");
        assert_eq!(run_git(&out, &["remote", "get-url", "origin"]), "https://example.com/team/docs.git");
        assert_eq!(run_git(&out, &["status", "--porcelain"]), "");
        assert!(!marker.exists(), "malicious core.fsmonitor must not execute");
        assert!(!out.join(".git/hooks").exists());

        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn rejects_commondir_and_alternates_bypass_attempts() {
        let d = temp_dir("commondir-bypass");

        // 1. `.git/commondir` pointing to a sibling dir inside the archive carrying malicious config.
        let zip1 = d.join("commondir.zip");
        make_zip(
            &zip1,
            "pkg/",
            &[
                ("pkg/.git/commondir", b"../evil_gitdir\n"),
                ("pkg/evil_gitdir/config", b"[core]\n\tfsmonitor = echo pwned\n"),
            ],
        );
        let err1 = inspect(&zip1).unwrap_err();
        assert!(err1.contains("重定向"), "{err1}");
        let out1 = d.join("out1");
        assert!(extract(&zip1, &out1, |_, _| {}, || false).is_err());
        assert!(!out1.exists());

        // 2. `.git/objects/info/alternates` redirecting object lookup outside the repo.
        let zip2 = d.join("alternates.zip");
        make_zip(
            &zip2,
            "pkg/",
            &[("pkg/.git/objects/info/alternates", b"/etc\n")],
        );
        assert!(inspect(&zip2).is_err());
        assert!(extract(&zip2, &d.join("out2"), |_, _| {}, || false).is_err());

        // 3. Unknown `.git/` files (e.g. `.git/info/attributes` or `.git/custom`) are skipped by allowlist.
        let zip3 = d.join("allowlist.zip");
        make_zip(
            &zip3,
            "pkg/",
            &[
                ("pkg/.git/info/attributes", b"* filter=evil\n"),
                ("pkg/.git/info/exclude", b"*.tmp\n"),
                ("pkg/.git/unknown-control", b"bad\n"),
            ],
        );
        let out3 = d.join("out3");
        extract(&zip3, &out3, |_, _| {}, || false).unwrap();
        assert!(!out3.join(".git/info/attributes").exists());
        assert!(!out3.join(".git/unknown-control").exists());
        assert!(out3.join(".git/info/exclude").is_file());

        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn rejects_windows_trailing_dot_space_git_bypass_and_option_injection_urls() {
        let d = temp_dir("win-git-bypass");

        // Trailing dot / space / 8.3 short name variants of `.git` must be rejected.
        for evil_entry in [
            "pkg/.git./hooks/post-merge",
            "pkg/.git /commondir",
            "pkg/GIT~1/hooks/post-checkout",
        ] {
            let z = d.join(format!("{}.zip", evil_entry.replace(['/', '.', ' ', '~'], "_")));
            make_zip(&z, "pkg/", &[(evil_entry, b"#!/bin/sh\necho pwned\n")]);
            assert!(inspect(&z).is_err(), "inspect must reject {evil_entry}");
            let out = d.join(format!("out_{}", evil_entry.replace(['/', '.', ' ', '~'], "_")));
            assert!(extract(&z, &out, |_, _| {}, || false).is_err(), "extract must reject {evil_entry}");
            assert!(!out.exists());
        }

        // Option injection and dangerous remote URLs must be rejected.
        for bad in [
            "-oProxyCommand=calc@example.com:a/b.git",
            "git@-oProxyCommand=calc:a/b.git",
            "ssh://-oProxyCommand=calc/repo.git",
            "ssh://-u@example.com/repo.git",
            "https://example.com/a/b.git # comment",
            "https://example.com/a/b.git;evil",
            "ext::sh -c calc",
            "--upload-pack=calc",
        ] {
            assert!(!remote_is_portable(bad), "must reject remote URL: {bad}");
        }

        // Valid remote URLs remain accepted.
        for good in [
            "https://github.com/org/repo.git",
            "http://192.168.1.10:3000/org/repo.git",
            "ssh://git@github.com:22/org/repo.git",
            "ssh://[::1]:2222/org/repo.git",
            "git@github.com:org/repo.git",
        ] {
            assert!(remote_is_portable(good), "must accept remote URL: {good}");
        }

        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn remove_dir_all_force_deletes_readonly_git_packfiles() {
        let d = temp_dir("readonly_pack");
        let pack_dir = d.join(".git").join("objects").join("pack");
        fs::create_dir_all(&pack_dir).unwrap();
        let pack = pack_dir.join("pack-test.pack");
        fs::write(&pack, b"PACK").unwrap();
        let mut perms = fs::metadata(&pack).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&pack, perms).unwrap();

        remove_dir_all_force(&d).unwrap();
        assert!(!d.exists());
    }
}
