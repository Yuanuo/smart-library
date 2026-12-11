//! Git zip package inspection and import.

use super::*;

#[derive(Serialize)]
pub struct GitZipInfoDto {
    pub(super) path: String,
    pub(super) title: Option<String>,
    pub(super) id: Option<String>,
    pub(super) remote: String,
    pub(super) branch: String,
    pub(super) files: usize,
    pub(super) bytes: u64,
    /// The package's own ID is valid and not used by another library.
    pub(super) id_available: bool,
    /// The package's own ID is already used by another library.
    pub(super) id_taken: bool,
    /// ID the add will generate when the package ID cannot be used.
    pub(super) auto_id: Option<String>,
    /// Suggested empty directory under `<data>/remotes`.
    pub(super) dest: String,
}

/// Read a portable Git repository ZIP without extracting it, so the dialog can
/// show its name, ID and remote and choose a destination.
#[tauri::command]
pub async fn inspect_git_zip(path: String, state: State<'_, AppState>) -> Result<GitZipInfoDto, String> {
    let path = std::fs::canonicalize(path.trim().trim_matches('"')).map_err(|e| e.to_string())?;
    if !path.is_file() {
        return Err("请选择一个 ZIP 文件".into());
    }
    let info = tauri::async_runtime::spawn_blocking({
        let path = path.clone();
        move || smart_library_core::git_package::inspect(&path)
    })
    .await
    .map_err(|e| e.to_string())??;
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "remote-repo".into());
    let name = info
        .title
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(stem);
    let dest = default_remote_dir(&state.data_dir, &repo_name_from_url(&name));
    let (id_available, id_taken, auto_id) = {
        let libs = state.libraries.read().unwrap();
        let id = info.id.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let taken = id.is_some_and(|x| super::super::id_taken(&libs, x, None));
        let valid = id.is_some_and(super::super::is_valid_library_id);
        let available = valid && !taken;
        let auto = if id.is_some() && !available {
            // Keep the package's own identity as the base: `suodjkb-2`, not
            // a generic `remote-2`.
            let base = id.filter(|x| super::super::is_valid_library_id(x)).unwrap_or("remote");
            Some(super::super::new_id(base, &libs))
        } else {
            None
        };
        (available, taken, auto)
    };
    Ok(GitZipInfoDto {
        path: folder::strip_win_prefix(&path.to_string_lossy()),
        title: info.title,
        id: info.id,
        remote: info.remote,
        branch: info.branch,
        files: info.files,
        bytes: info.bytes,
        id_available,
        id_taken,
        auto_id,
        dest,
    })
}

/// Extract a portable Git repository ZIP (with its `.git` directory) and bind
/// it as a read-only Git subscription. The repository is validated, including
/// a clean work tree and LF line endings, because updates use `pull --ff-only`.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn add_git_zip(
    path: String,
    dest: String,
    title: Option<String>,
    exts: String,
    max_mb: u64,
    library_id: Option<String>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<StatusDto, String> {
    state.bind_cancel.store(false, Ordering::SeqCst);
    let zip = std::fs::canonicalize(path.trim().trim_matches('"')).map_err(|e| e.to_string())?;
    if !zip.is_file() {
        return Err("请选择一个 ZIP 文件".into());
    }
    let exts = FolderFilter::parse_exts(&exts);
    if exts.is_empty() {
        return Err("请至少填写一种文件后缀".into());
    }
    let dest_trimmed = dest.trim().trim_matches('"').to_string();
    if dest_trimmed.is_empty() {
        return Err("请指定解压位置".into());
    }
    let dest_path = PathBuf::from(&dest_trimmed);
    if dest_path.exists() {
        if !dest_path.is_dir() {
            return Err(format!("目标路径不是文件夹：{}", dest_trimmed));
        }
        if std::fs::read_dir(&dest_path)
            .map_err(|e| format!("{}: {}", dest_trimmed, e))?
            .next()
            .is_some()
        {
            return Err("目标文件夹不为空，请选择空目录".into());
        }
    }
    let planned = planned_canonical(&dest_path)?;
    {
        let libs = state.libraries.read().unwrap();
        let existing: Vec<&str> = libs.iter().filter(|l| l.kind == "folder").map(|l| l.source.as_str()).collect();
        if let Some(c) = folder::conflict(&existing, &planned) {
            return Err(c);
        }
    }

    let info = tauri::async_runtime::spawn_blocking({
        let zip = zip.clone();
        move || smart_library_core::git_package::inspect(&zip)
    })
    .await
    .map_err(|e| e.to_string())??;

    // The dialog fills the ID from the package's `.meta.json`. If that same ID
    // is already used on this machine, fall back to a generated one instead of
    // failing; a manually typed different ID still has to be free.
    let package_id = info.id.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let mut effective_id = library_id.as_deref().map(str::trim).filter(|s| !s.is_empty());
    if let Some(id) = effective_id {
        let libs = state.libraries.read().unwrap();
        if !super::super::is_valid_library_id(id) {
            return Err("知识库 ID 须以小写字母或数字开头，只能包含小写字母、数字、连字符和下划线，最多 64 位".into());
        }
        if super::super::id_taken(&libs, id, None) {
            if package_id == Some(id) {
                effective_id = None;
            } else {
                return Err("知识库 ID 已被使用".into());
            }
        }
    }

    if state.bind_cancel.load(Ordering::SeqCst) {
        return Err("已取消".into());
    }
    let Some((git, _)) = resolve_git(&state.config_dir) else {
        return Err("未检测到 Git，无法验证压缩包里的仓库".into());
    };

    // Extract and validate inside an exclusive sibling staging directory so
    // cancellation or any validation failure never deletes files in `dest`.
    let staging = StagingDir::create_for(&dest_path)?;
    let staging_canon = folder::canonical(&staging.path().to_string_lossy())?;

    super::super::bind_progress(&app, "正在解压 Git 仓库包…", 0, 0);
    let cancel = state.bind_cancel.clone();
    tauri::async_runtime::spawn_blocking({
        let zip = zip.clone();
        let staging_dir = staging.path().to_path_buf();
        let app = app.clone();
        move || {
            let mut last = std::time::Instant::now();
            smart_library_core::git_package::extract(
                &zip,
                &staging_dir,
                |done, total| {
                    if done == total || last.elapsed() >= Duration::from_millis(120) {
                        super::super::bind_progress(&app, "正在解压 Git 仓库包…", done, total);
                        last = std::time::Instant::now();
                    }
                },
                || cancel.load(Ordering::SeqCst),
            )
        }
    })
    .await
    .map_err(|e| e.to_string())??;
    if state.bind_cancel.load(Ordering::SeqCst) {
        return Err("已取消".into());
    }

    // Verify before running worktree checks that Git resolves both `--git-dir`
    // and `--git-common-dir` to our sanitized `<staging>/.git` (no commondir redirect).
    let expected_git_dir = folder::canonical(&staging.path().join(".git").to_string_lossy())?;
    let Some(resolved_common) = git_stdout(
        &git,
        &staging_canon,
        &[
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=",
            "rev-parse",
            "--path-format=absolute",
            "--git-common-dir",
        ],
    )
    .and_then(|p| folder::canonical(&p).ok()) else {
        return Err("压缩包里的 .git 不是可用的仓库根目录".into());
    };
    if !super::super::same_path(&resolved_common, &expected_git_dir) {
        return Err("压缩包里的 .git 指向了外部共享目录，已拒绝导入".into());
    }

    if git_stdout(&git, &staging_canon, &["rev-parse", "--is-inside-work-tree"]).as_deref() != Some("true") {
        return Err("压缩包里的 .git 不是可用的仓库根目录".into());
    }
    let Some((remote, _branch)) = detect_local_git_repo(&git, &staging_canon) else {
        return Err("压缩包里的 .git 不是可用的仓库根目录".into());
    };
    if remote.trim().is_empty() {
        return Err("压缩包里的仓库没有配置远程地址（remote），无法订阅更新".into());
    }
    if !smart_library_core::git_package::remote_is_portable(&remote) {
        return Err(format!(
            "压缩包里的远程地址是本地路径（{remote}），换一台电脑后无法更新。请在打包前把 origin 设为远程仓库地址。"
        ));
    }
    match is_dirty(&git, &staging_canon) {
        Ok(false) => {}
        Ok(true) => {
            return Err("压缩包里的仓库有未提交的修改，无法作为可更新的订阅库。请在打包前提交并推送所有改动。".into());
        }
        Err(e) => {
            return Err(e);
        }
    }
    if let Some(eol) = git_stdout(&git, &staging_canon, &["ls-files", "--eol"]) {
        if eol.lines().any(|l| l.contains("w/crlf")) {
            return Err("压缩包里的文本是 Windows 换行（CRLF），换到 Mac 上会被当成已修改。请用 `git clone --config core.autocrlf=false` 重新打包。".into());
        }
    }
    if state.bind_cancel.load(Ordering::SeqCst) {
        return Err("已取消".into());
    }

    let committed = staging.commit_into(&dest_path)?;
    let canon = match folder::canonical(&dest_trimmed) {
        Ok(c) => c,
        Err(e) => {
            committed.rollback();
            return Err(e);
        }
    };

    match register_remote_library(
        &state,
        canon,
        title.as_deref(),
        exts,
        max_mb,
        effective_id,
        remote,
        false,
    ) {
        Ok(st) => Ok(st),
        Err(e) => {
            committed.rollback();
            Err(e)
        }
    }
}
