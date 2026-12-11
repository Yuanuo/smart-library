//! Small git helpers: url normalisation, rev-parse, dirty and ahead/behind checks.

use super::*;

pub(super) fn default_remote_dir(data_dir: &Path, name: &str) -> String {
    let root = data_dir.join("remotes");
    let mut cand = root.join(name);
    let mut n = 2usize;
    while cand.exists() {
        cand = root.join(format!("{}-{}", name, n));
        n += 1;
    }
    cand.to_string_lossy().into_owned()
}

pub(super) fn git_stderr_or_stdout(out: &std::process::Output) -> String {
    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if !err.is_empty() {
        err
    } else {
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }
}

pub(super) fn git_path(p: &str) -> String {
    folder::strip_win_prefix(p)
}

pub(super) fn git_stdout(git: &str, dir: &str, args: &[&str]) -> Option<String> {
    let dir = git_path(dir);
    let out = new_cmd(git).arg("-C").arg(&dir).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

/// Inspect a local directory to see if it is the root of an existing Git repository.
/// Returns `Some((remote_url, branch))` when `canon_dir` is a Git work-tree root
/// (`remote_url` is empty if no remote is configured).
pub(super) fn detect_local_git_repo(git: &str, canon_dir: &str) -> Option<(String, String)> {
    let top = git_stdout(git, canon_dir, &["rev-parse", "--show-toplevel"])?;
    let top_canon = folder::canonical(&top).ok()?;
    if !super::super::same_path(&top_canon, canon_dir) {
        return None;
    }
    let branch = git_stdout(git, canon_dir, &["symbolic-ref", "--short", "HEAD"]).unwrap_or_default();
    let remote_name = if !branch.is_empty() {
        git_stdout(git, canon_dir, &["config", "--get", &format!("branch.{}.remote", branch)])
    } else {
        None
    };
    let remote_url = remote_name
        .as_deref()
        .and_then(|r| git_stdout(git, canon_dir, &["remote", "get-url", r]))
        .or_else(|| git_stdout(git, canon_dir, &["remote", "get-url", "origin"]))
        .or_else(|| {
            let remotes = git_stdout(git, canon_dir, &["remote"])?;
            let first = remotes.lines().next()?.trim();
            if first.is_empty() {
                None
            } else {
                git_stdout(git, canon_dir, &["remote", "get-url", first])
            }
        })
        .unwrap_or_default();
    Some((remote_url, branch))
}

pub(super) fn strip_git_suffix(s: &str) -> &str {
    let trimmed = s.trim_end_matches(['/', '\\']);
    if trimmed.len() >= 4 {
        let split = trimmed.len() - 4;
        if trimmed.is_char_boundary(split) && trimmed[split..].eq_ignore_ascii_case(".git") {
            return trimmed[..split].trim_end_matches(['/', '\\']);
        }
    }
    trimmed
}

pub(super) fn normalize_git_url(u: &str) -> String {
    let s = strip_git_suffix(u.trim());
    // Lowercase only scheme + host; preserve case in the repository path.
    if let Some(scheme_pos) = s.find("://") {
        let after = &s[scheme_pos + 3..];
        let scheme = s[..scheme_pos].to_ascii_lowercase();
        if let Some(slash) = after.find('/') {
            let host = after[..slash].to_ascii_lowercase();
            let path = &after[slash..];
            return format!("{}://{}{}", scheme, host, path);
        }
        return format!("{}://{}", scheme, after.to_ascii_lowercase());
    }
    // SCP-like SSH syntax: `git@Host.com:Org/Repo`
    if let Some(colon) = s.find(':') {
        let prefix = &s[..colon];
        if !prefix.contains('/') && !prefix.contains('\\') && prefix.contains('@') {
            return format!("{}:{}", prefix.to_ascii_lowercase(), &s[colon + 1..]);
        }
    }
    s.to_string()
}

pub(super) fn same_git_url(a: &str, b: &str) -> bool {
    normalize_git_url(a) == normalize_git_url(b)
}

pub(crate) fn validate_relinked_repo(state: &AppState, path: &str, remote: &str) -> Result<(), String> {
    let (git, _) = resolve_git(&state.config_dir).ok_or("找不到 Git，无法验证新的仓库位置")?;
    match detect_local_git_repo(&git, path) {
        Some((url, _)) if same_git_url(&url, remote) => Ok(()),
        _ => Err("请选择同一远程仓库的本地克隆根目录".into()),
    }
}

pub(super) fn is_shallow_repo(git: &str, dir: &str) -> bool {
    git_stdout(git, dir, &["rev-parse", "--is-shallow-repository"])
        .map(|s| s == "true")
        .unwrap_or(false)
}

pub(super) fn is_dirty(git: &str, dir: &str) -> Result<bool, String> {
    let dir = git_path(dir);
    let out = new_cmd(git)
        .args(["-C", &dir, "status", "--porcelain"])
        .output()
        .map_err(|e| format!("无法执行 git status：{}", e))?;
    if !out.status.success() {
        return Err(git_stderr_or_stdout(&out));
    }
    Ok(!String::from_utf8_lossy(&out.stdout).trim().is_empty())
}

pub(super) fn rev_parse(git: &str, dir: &str, rev: &str) -> Option<String> {
    let dir = git_path(dir);
    let out = new_cmd(git).args(["-C", &dir, "rev-parse", rev]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

pub(super) fn ahead_behind(git: &str, dir: &str) -> Option<(usize, usize)> {
    git_stdout(git, dir, &["rev-list", "--left-right", "--count", "HEAD...@{u}"])
        .and_then(|s| {
            let mut it = s.split_whitespace();
            let a = it.next()?.parse::<usize>().ok()?;
            let b = it.next()?.parse::<usize>().ok()?;
            Some((a, b))
        })
}
