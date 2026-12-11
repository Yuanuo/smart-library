//! Local writable library git status, pull, commit and push.

use super::*;

#[derive(Serialize)]
pub struct LocalGitChange {
    pub(super) code: String,
    pub(super) path: String,
}

#[derive(Serialize)]
pub struct LocalGitStatus {
    pub(super) branch: String,
    pub(super) upstream: Option<String>,
    pub(super) remote_url: Option<String>,
    pub(super) ahead: usize,
    pub(super) behind: usize,
    pub(super) changes: Vec<LocalGitChange>,
    pub(super) has_conflicts: bool,
    pub(super) fetch_error: Option<String>,
}

pub(super) fn parse_porcelain_changes(stdout: &str) -> (Vec<LocalGitChange>, bool) {
    let mut changes = Vec::new();
    let mut has_conflicts = false;
    for line in stdout.lines() {
        if line.len() < 4 {
            continue;
        }
        let code_raw = &line[..2];
        let path = line[3..].trim().to_string();
        if path.is_empty() {
            continue;
        }
        let conflict = matches!(code_raw, "UU" | "AA" | "DD" | "AU" | "UA" | "DU" | "UD");
        if conflict {
            has_conflicts = true;
        }
        let code = if conflict {
            "UU".to_string()
        } else if code_raw == "??" {
            "??".to_string()
        } else {
            let trimmed = code_raw.trim();
            if trimmed.is_empty() {
                "M".to_string()
            } else {
                trimmed.to_string()
            }
        };
        changes.push(LocalGitChange { code, path });
    }
    (changes, has_conflicts)
}

/// What a shared repository keeps to this computer: the marks and properties
/// mirrored into `.smart-library/meta.json`, the trash, and half-written
/// temporary files. The per-directory `.meta.json` is deliberately **not**
/// here: it carries node IDs and is the data that travels with the folder.
pub(super) const PRIVATE_IGNORES: &[&str] = &[
    ".smart-library/meta.json",
    ".smart-library/trash*",
    ".smart-library/.*.tmp",
    "..meta.json.*.tmp",
];

/// Add [`PRIVATE_IGNORES`] to a local git repository's `.gitignore`, and take
/// the paths that are already tracked out of the index (the files stay on
/// disk). Called when a folder library becomes read-write; best effort.
pub(crate) fn ensure_private_gitignore(state: &AppState, dir: &str) {
    let root = Path::new(dir);
    if !root.join(".git").exists() {
        return;
    }
    let path = root.join(".gitignore");
    let old = std::fs::read_to_string(&path).unwrap_or_default();
    let listed = |p: &str| {
        old.lines().any(|l| {
            let l = l.trim().trim_end_matches('/');
            l == p.trim_end_matches('/') || l.strip_prefix('/') == Some(p.trim_end_matches('/'))
        })
    };
    let missing: Vec<&str> = PRIVATE_IGNORES.iter().copied().filter(|p| !listed(p)).collect();
    if !missing.is_empty() {
        let mut text = old;
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        if !text.contains("# Smart Library") {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str("# Smart Library：本机的个人数据与回收站，不随仓库共享\n");
        }
        for p in missing {
            text.push_str(p);
            text.push('\n');
        }
        let _ = std::fs::write(&path, text);
    }
    // `.gitignore` has no effect on a file that is already tracked: those are
    // taken out of the index once, so the next commit stops sharing them.
    let Some((git, _)) = resolve_git(state.config_dir()) else { return };
    let tracked = new_cmd(&git)
        .arg("-C")
        .arg(dir)
        .args(["ls-files", "-z", "--", ".smart-library/meta.json", ".smart-library/trash", ".smart-library/trash.json"])
        .output();
    let Ok(tracked) = tracked else { return };
    if !tracked.status.success() {
        return;
    }
    let names: Vec<&str> = std::str::from_utf8(&tracked.stdout)
        .unwrap_or("")
        .split('\0')
        .filter(|s| !s.is_empty())
        .collect();
    if names.is_empty() {
        return;
    }
    let mut cmd = new_cmd(&git);
    cmd.arg("-C").arg(dir).args(["rm", "--cached", "-r", "--quiet", "--"]);
    for name in names {
        cmd.arg(name);
    }
    let _ = cmd.output();
}

pub(super) fn require_local_git_lib(state: &AppState, id: &str, need_writable: bool) -> Result<Library, String> {
    let lib = state.library(id)?;
    if lib.kind != "folder" || !lib.remote.is_empty() {
        return Err("仅支持本地文件夹类型的知识库".into());
    }
    if need_writable && !lib.writable {
        return Err("请先将该知识库解锁为读写模式".into());
    }
    if !Path::new(&lib.source).join(".git").exists() {
        return Err("该文件夹不是 Git 仓库".into());
    }
    Ok(lib)
}

/// Inspect Git status of a local folder library (branch, ahead/behind, changed files).
#[tauri::command]
pub async fn git_local_status(id: String, fetch: Option<bool>, state: State<'_, AppState>) -> Result<LocalGitStatus, String> {
    let lib = require_local_git_lib(&state, &id, false)?;
    let config_dir = state.config_dir.clone();
    let source = lib.source.clone();
    let do_fetch = fetch.unwrap_or(false);

    tauri::async_runtime::spawn_blocking(move || {
        let (git_bin, _) = resolve_git(&config_dir).ok_or("未检测到可用的 git 命令")?;
        let repo_dir = git_path(&source);
        let mut fetch_error = None;
        if do_fetch {
            match new_cmd(&git_bin).args(["-C", &repo_dir, "fetch"]).output() {
                Ok(o) if o.status.success() => {}
                Ok(o) => {
                    let detail = git_stderr_or_stdout(&o);
                    fetch_error = Some(if detail.is_empty() {
                        "检查远程更新失败".into()
                    } else {
                        detail
                    });
                }
                Err(e) => {
                    fetch_error = Some(e.to_string());
                }
            }
        }
        let branch = git_stdout(&git_bin, &source, &["branch", "--show-current"])
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "HEAD".into());
        let upstream = git_stdout(&git_bin, &source, &["rev-parse", "--abbrev-ref", "@{u}"])
            .filter(|s| !s.is_empty());
        let remote_url = git_stdout(&git_bin, &source, &["remote", "get-url", "origin"])
            .filter(|s| !s.is_empty());
        let (ahead, behind) = if upstream.is_some() {
            ahead_behind(&git_bin, &source).unwrap_or((0, 0))
        } else {
            (0, 0)
        };
        let out = new_cmd(&git_bin)
            .args(["-C", &repo_dir, "-c", "core.quotepath=false", "status", "--porcelain=v1", "-uall"])
            .output()
            .map_err(|e| format!("执行 git status 失败：{}", e))?;
        if !out.status.success() {
            let detail = git_stderr_or_stdout(&out);
            return Err(format!("读取 Git 状态失败：{}", detail));
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let (changes, has_conflicts) = parse_porcelain_changes(&stdout);
        Ok(LocalGitStatus {
            branch,
            upstream,
            remote_url,
            ahead,
            behind,
            changes,
            has_conflicts,
            fetch_error,
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

pub(super) fn git_dir_path(git: &str, source: &str) -> Option<PathBuf> {
    let raw = git_stdout(git, source, &["rev-parse", "--git-dir"])?;
    let p = PathBuf::from(&raw);
    if p.is_absolute() {
        Some(p)
    } else {
        Some(Path::new(&git_path(source)).join(p))
    }
}

pub(super) fn in_progress_git_op(git: &str, source: &str) -> Option<&'static str> {
    let gdir = git_dir_path(git, source)?;
    if gdir.join("rebase-merge").exists() || gdir.join("rebase-apply").exists() {
        return Some("rebase");
    }
    if gdir.join("MERGE_HEAD").exists() {
        return Some("merge");
    }
    if gdir.join("CHERRY_PICK_HEAD").exists() {
        return Some("cherry-pick");
    }
    if gdir.join("REVERT_HEAD").exists() {
        return Some("revert");
    }
    None
}

pub(super) fn pull_local_repo(git_bin: &str, source: &str) -> Result<bool, String> {
    if let Some(op) = in_progress_git_op(git_bin, source) {
        return Err(format!(
            "仓库当前正处于未完成的 Git {} 状态，已中止拉取以保护你的进度。请打开文件夹用 Git 工具完成或取消后再试。",
            op
        ));
    }
    if is_dirty(git_bin, source)? {
        return Err("当前有未提交的修改，请先提交后再拉取远程更新。".into());
    }
    let before = rev_parse(git_bin, source, "HEAD");
    let repo_dir = git_path(source);
    let out = new_cmd(git_bin)
        .args(["-c", "protocol.ext.allow=never", "-C", &repo_dir, "pull", "--rebase"])
        .output()
        .map_err(|e| format!("执行 git pull 失败：{}", e))?;
    if !out.status.success() {
        let detail = git_stderr_or_stdout(&out);
        // Only abort a rebase that was started by this pull attempt.
        if in_progress_git_op(git_bin, source) == Some("rebase") {
            let _ = new_cmd(git_bin).args(["-C", &repo_dir, "rebase", "--abort"]).output();
        }
        if detail.to_ascii_lowercase().contains("conflict") {
            return Err("拉取时与远程存在冲突，已自动撤销本次合并以保护本地文件。请打开文件夹用 Git 工具处理冲突。".into());
        }
        return Err(if detail.is_empty() {
            "拉取远程更新失败，请打开文件夹检查 Git 状态。".into()
        } else {
            format!("拉取远程更新失败：{}", detail)
        });
    }
    let after = rev_parse(git_bin, source, "HEAD");
    Ok(before != after)
}

/// Pull latest changes for a writable local Git folder library via `git pull --rebase`.
/// Aborts the rebase cleanly if conflicts occur so the working tree is never left half-merged.
#[tauri::command]
pub async fn git_local_pull(id: String, state: State<'_, AppState>) -> Result<GitPullResult, String> {
    let lib = require_local_git_lib(&state, &id, true)?;
    let lib_id = lib.id.clone();
    if state.building.lock().unwrap().contains(&lib_id) {
        return Err("正在建立这个知识库的索引，请稍后再拉取".into());
    }
    let config_dir = state.config_dir.clone();
    let source = lib.source.clone();

    let updated = tauri::async_runtime::spawn_blocking(move || {
        let (git_bin, _) = resolve_git(&config_dir).ok_or("未检测到可用的 git 命令")?;
        pull_local_repo(&git_bin, &source)
    })
    .await
    .map_err(|e| e.to_string())??;

    if updated {
        state.folders.write().unwrap().remove(&lib_id);
        state.titles.write().unwrap().remove(&lib_id);
    }
    let sync = state.sync_folder_library_identity(&lib_id)?;
    let display_title = sync.new_title;
    Ok(GitPullResult {
        updated,
        title: display_title.clone(),
        message: if updated {
            format!("已拉取「{}」的最新更新", display_title)
        } else {
            format!("「{}」已是最新版本", display_title)
        },
        id_changed: sync.id_changed,
        new_id: sync.id_changed.then_some(sync.new_id),
        title_changed: sync.title_changed,
    })
}

#[derive(Serialize)]
pub struct LocalGitCommitResult {
    pub(super) committed: bool,
    pub(super) pushed: bool,
    pub(super) message: String,
}

/// Stage all changes, commit (if there are changes), and optionally push for a writable local Git folder library.
#[tauri::command]
pub async fn git_local_commit_push(
    id: String,
    message: String,
    push: bool,
    state: State<'_, AppState>,
) -> Result<LocalGitCommitResult, String> {
    let lib = require_local_git_lib(&state, &id, true)?;
    let config_dir = state.config_dir.clone();
    let source = lib.source.clone();
    let msg = message.trim().to_string();

    tauri::async_runtime::spawn_blocking(move || {
        let (git_bin, _) = resolve_git(&config_dir).ok_or("未检测到可用的 git 命令")?;
        let repo_dir = git_path(&source);

        let status_out = new_cmd(&git_bin)
            .args(["-C", &repo_dir, "-c", "core.quotepath=false", "status", "--porcelain=v1", "-uall"])
            .output()
            .map_err(|e| format!("执行 git status 失败：{}", e))?;
        if !status_out.status.success() {
            let detail = git_stderr_or_stdout(&status_out);
            return Err(format!("读取 Git 状态失败：{}", detail));
        }
        let stdout = String::from_utf8_lossy(&status_out.stdout);
        let (changes, has_conflicts) = parse_porcelain_changes(&stdout);
        if has_conflicts {
            return Err("仓库当前存在未解决的合并冲突，请先打开文件夹处理冲突后再提交。".into());
        }

        let mut committed = false;
        if !changes.is_empty() {
            if msg.is_empty() {
                return Err("请填写提交说明".into());
            }
            let add_out = new_cmd(&git_bin)
                .args(["-C", &repo_dir, "add", "-A"])
                .output()
                .map_err(|e| format!("执行 git add 失败：{}", e))?;
            if !add_out.status.success() {
                return Err(format!("暂存修改失败：{}", git_stderr_or_stdout(&add_out)));
            }
            let commit_out = new_cmd(&git_bin)
                .args(["-C", &repo_dir, "commit", "-m", &msg])
                .output()
                .map_err(|e| format!("执行 git commit 失败：{}", e))?;
            if !commit_out.status.success() {
                return Err(format!("提交失败：{}", git_stderr_or_stdout(&commit_out)));
            }
            committed = true;
        }

        if push {
            let push_out = new_cmd(&git_bin)
                .args(["-c", "protocol.ext.allow=never", "-C", &repo_dir, "push"])
                .output()
                .map_err(|e| format!("执行 git push 失败：{}", e))?;
            if !push_out.status.success() {
                let detail = git_stderr_or_stdout(&push_out);
                let prefix = if committed { "已提交到本地，但推送失败：" } else { "推送失败：" };
                return Err(format!("{}{}", prefix, if detail.is_empty() { "请检查远程仓库权限或网络" } else { &detail }));
            }
            return Ok(LocalGitCommitResult {
                committed,
                pushed: true,
                message: if committed { "已提交并推送到远程仓库".into() } else { "已推送到远程仓库".into() },
            });
        }

        Ok(LocalGitCommitResult {
            committed,
            pushed: false,
            message: if committed { "已提交到本地仓库".into() } else { "没有需要提交的修改".into() },
        })
    })
    .await
    .map_err(|e| e.to_string())?
}
