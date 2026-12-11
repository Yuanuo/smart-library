//! Remote library status and pull.

use super::*;

#[derive(Serialize)]
pub struct GitRepoStatus {
    pub(super) lib: String,
    pub(super) dirty: bool,
    pub(super) has_update: bool,
    pub(super) ahead: usize,
    pub(super) behind: usize,
    pub(super) error: Option<String>,
}

pub(super) fn check_remote_status(git_bin: &str, lib: String, source: &str, do_fetch: bool) -> GitRepoStatus {
    let dirty = match is_dirty(git_bin, source) {
        Ok(d) => d,
        Err(e) => {
            return GitRepoStatus {
                lib,
                dirty: false,
                has_update: false,
                ahead: 0,
                behind: 0,
                error: Some(e),
            };
        }
    };
    let mut err = None;
    if do_fetch {
        let repo_dir = git_path(source);
        // Never pass `--depth 1` on subsequent fetches: truncating the shallow boundary
        // severs the ancestor link from local HEAD to the new upstream tip and makes
        // `git pull --ff-only` fail with "Not possible to fast-forward".
        let f = new_cmd(git_bin)
            .args(["-c", "protocol.ext.allow=never", "-C", &repo_dir, "fetch"])
            .output();
        match f {
            Ok(o) if o.status.success() => {}
            Ok(o) => {
                err = Some(git_stderr_or_stdout(&o));
            }
            Err(e) => {
                err = Some(e.to_string());
            }
        }
    }
    let (ahead, behind) = match ahead_behind(git_bin, source) {
        Some(pair) => pair,
        None => {
            if err.is_none() {
                err = Some(
                    "当前分支未设置上游跟踪分支，无法判断是否有远端更新（请先为当前分支配置 upstream，例如 git branch --set-upstream-to=origin/<分支>）"
                        .into(),
                );
            }
            (0, 0)
        }
    };
    let has_update = behind > 0;
    GitRepoStatus {
        lib,
        dirty,
        has_update,
        ahead,
        behind,
        error: err,
    }
}

/// Check local dirty state (and optionally fetch remote) for all remote git libraries.
#[tauri::command]
pub async fn git_status_all(fetch: Option<bool>, state: State<'_, AppState>) -> Result<Vec<GitRepoStatus>, String> {
    let remotes: Vec<(String, String)> = state
        .libraries
        .read()
        .unwrap()
        .iter()
        .filter(|l| l.kind == "folder" && !l.remote.is_empty() && Path::new(&l.source).is_dir())
        .map(|l| (l.id.clone(), l.source.clone()))
        .collect();
    if remotes.is_empty() {
        return Ok(Vec::new());
    }
    let config_dir = state.config_dir.clone();
    let do_fetch = fetch.unwrap_or(false);
    tauri::async_runtime::spawn_blocking(move || {
        let Some((git_bin, _)) = resolve_git(&config_dir) else {
            return Ok(Vec::new());
        };
        let mut out = Vec::with_capacity(remotes.len());
        for (lib, source) in remotes {
            out.push(check_remote_status(&git_bin, lib, &source, do_fetch));
        }
        Ok(out)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[derive(Serialize)]
pub struct GitPullResult {
    pub(super) updated: bool,
    pub(super) title: String,
    pub(super) message: String,
    pub(super) id_changed: bool,
    pub(super) new_id: Option<String>,
    pub(super) title_changed: bool,
}

pub(super) fn pull_remote_repo(git_bin: &str, source: &str) -> Result<bool, String> {
    if !Path::new(source).is_dir() {
        return Err(format!("本地文件夹不存在：{}", source));
    }
    if is_dirty(git_bin, source)? {
        return Err("本地文件夹存在未提交的修改，为避免冲突已中止更新。请打开本地文件夹手动处理后再更新。".into());
    }
    let before = rev_parse(git_bin, source, "HEAD");
    let repo_dir = git_path(source);
    let mut out = new_cmd(git_bin)
        .args(["-c", "protocol.ext.allow=never", "-C", &repo_dir, "pull", "--ff-only"])
        .output()
        .map_err(|e| format!("执行 git pull 失败：{}", e))?;
    if !out.status.success() && is_shallow_repo(git_bin, source) {
        // Recover shallow clones whose history was previously truncated by `fetch --depth 1`
        // (causing HEAD and upstream to look unrelated). Unshallowing restores the ancestor
        // chain while still enforcing `--ff-only` so true divergence is never overwritten.
        let unshallow = new_cmd(git_bin)
            .args(["-c", "protocol.ext.allow=never", "-C", &repo_dir, "fetch", "--unshallow"])
            .output();
        if let Ok(u) = unshallow {
            if u.status.success() {
                out = new_cmd(git_bin)
                    .args(["-c", "protocol.ext.allow=never", "-C", &repo_dir, "pull", "--ff-only"])
                    .output()
                    .map_err(|e| format!("执行 git pull 失败：{}", e))?;
            }
        }
    }
    if !out.status.success() {
        let detail = git_stderr_or_stdout(&out);
        return Err(if detail.is_empty() {
            "更新失败，请打开本地文件夹手动处理后再试。".into()
        } else {
            format!("更新失败：{}", detail)
        });
    }
    let after = rev_parse(git_bin, source, "HEAD");
    Ok(before != after)
}

/// Update a remote git library via `git pull --ff-only`.
/// Refuses to pull if the local working tree has uncommitted changes to avoid conflicts.
#[tauri::command]
pub async fn git_pull_library(id: String, state: State<'_, AppState>) -> Result<GitPullResult, String> {
    let lib = state.library(&id)?;
    let lib_id = lib.id.clone();
    if lib.kind != "folder" || lib.remote.is_empty() {
        return Err("这不是远程 Git 知识库".into());
    }
    if state.building.lock().unwrap().contains(&lib_id) {
        return Err("正在建立这个知识库的索引，请稍后再更新".into());
    }
    let config_dir = state.config_dir.clone();
    let source = lib.source.clone();

    let updated = tauri::async_runtime::spawn_blocking(move || {
        let (git_bin, _) = resolve_git(&config_dir).ok_or("未检测到可用的 git 命令，请在添加远程知识库中重新指定 git 位置")?;
        pull_remote_repo(&git_bin, &source)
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
            format!("已更新「{}」", display_title)
        } else {
            format!("「{}」已是最新版本", display_title)
        },
        id_changed: sync.id_changed,
        new_id: sync.id_changed.then_some(sync.new_id),
        title_changed: sync.title_changed,
    })
}
