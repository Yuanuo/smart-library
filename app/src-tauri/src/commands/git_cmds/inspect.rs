//! Git availability check and directory inspection commands.

use super::*;

#[derive(Serialize)]
pub struct GitCheckDto {
    pub(super) available: bool,
    pub(super) path: String,
    pub(super) version: String,
}

/// Check whether `git` is available (optionally validating and saving a user-supplied executable path).
#[tauri::command]
pub async fn git_check(custom_path: Option<String>, state: State<'_, AppState>) -> Result<GitCheckDto, String> {
    let config_dir = state.config_dir.clone();
    tauri::async_runtime::spawn_blocking(move || {
        if let Some(p) = custom_path.map(|s| s.trim().trim_matches('"').to_string()).filter(|s| !s.is_empty()) {
            let fname = Path::new(&p)
                .file_name()
                .map(|n| n.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            if fname != "git" && fname != "git.exe" {
                return Err(format!("只能指定 git 或 git.exe 可执行文件：{}", p));
            }
            let ver = probe_git_version(&p).ok_or_else(|| format!("指定的路径不是有效的 git 可执行文件：{}", p))?;
            save_git_config(&config_dir, &GitConfig { git_path: p.clone() })?;
            return Ok(GitCheckDto { available: true, path: p, version: ver });
        }
        match resolve_git(&config_dir) {
            Some((path, version)) => Ok(GitCheckDto { available: true, path, version }),
            None => Ok(GitCheckDto { available: false, path: String::new(), version: String::new() }),
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

#[derive(Serialize)]
pub struct GitDefaultDirDto {
    pub(super) title: String,
    pub(super) dest: String,
}

/// Suggest a default library title and an unused local clone directory for a Git URL.
#[tauri::command]
pub async fn git_default_dir(url: String, state: State<'_, AppState>) -> Result<GitDefaultDirDto, String> {
    let title = repo_name_from_url(&url);
    let dest = default_remote_dir(&state.data_dir, &title);
    Ok(GitDefaultDirDto { title, dest })
}

#[derive(Serialize)]
pub struct GitInspectDirDto {
    pub(super) path: String,
    pub(super) exists: bool,
    pub(super) is_empty: bool,
    pub(super) is_git_repo: bool,
    pub(super) remote_url: String,
    pub(super) branch: String,
    pub(super) title: String,
    pub(super) id: Option<String>,
    pub(super) conflict: Option<String>,
}

/// Inspect a user-chosen local directory for the Remote Git dialog:
/// distinguishes an empty/new directory (to clone into) from an existing local Git clone (to bind directly).
#[tauri::command]
pub async fn git_inspect_dir(path: String, state: State<'_, AppState>) -> Result<GitInspectDirDto, String> {
    let trimmed = path.trim().trim_matches('"').to_string();
    if trimmed.is_empty() {
        return Err("请指定本地存放目录".into());
    }
    let p = PathBuf::from(&trimmed);
    if !p.exists() {
        return Ok(GitInspectDirDto {
            path: folder::strip_win_prefix(&trimmed),
            exists: false,
            is_empty: true,
            is_git_repo: false,
            remote_url: String::new(),
            branch: String::new(),
            title: String::new(),
            id: None,
            conflict: None,
        });
    }
    if !p.is_dir() {
        return Err(format!("目标路径不是文件夹：{}", trimmed));
    }
    let canon = folder::canonical(&trimmed)?;
    let (conflict, libs_snapshot) = {
        let libs = state.libraries.read().unwrap().clone();
        let existing: Vec<&str> = libs.iter().filter(|l| l.kind == "folder").map(|l| l.source.as_str()).collect();
        (folder::conflict(&existing, &canon), libs)
    };
    let is_empty = std::fs::read_dir(&canon)
        .map_err(|e| format!("{}: {}", canon, e))?
        .next()
        .is_none();
    if is_empty {
        return Ok(GitInspectDirDto {
            path: canon,
            exists: true,
            is_empty: true,
            is_git_repo: false,
            remote_url: String::new(),
            branch: String::new(),
            title: String::new(),
            id: None,
            conflict,
        });
    }
    let config_dir = state.config_dir.clone();
    let canon_clone = canon.clone();
    let detected = tauri::async_runtime::spawn_blocking(move || {
        let (git_bin, _) = resolve_git(&config_dir)?;
        detect_local_git_repo(&git_bin, &canon_clone)
    })
    .await
    .map_err(|e| e.to_string())?;

    let (is_git_repo, remote_url, branch, title, id) = match detected {
        Some((remote_url, branch)) => {
            let meta = folder::read_library_meta(Path::new(&canon));
            let title = meta.title.unwrap_or_else(|| {
                if !remote_url.is_empty() {
                    repo_name_from_url(&remote_url)
                } else {
                    Path::new(&canon)
                        .file_name()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default()
                }
            });
            let id = meta
                .id
                .filter(|id| super::super::is_valid_library_id(id) && !super::super::id_taken(&libs_snapshot, id, None));
            (true, remote_url, branch, title, id)
        }
        None => (false, String::new(), String::new(), String::new(), None),
    };
    Ok(GitInspectDirDto {
        path: canon,
        exists: true,
        is_empty: false,
        is_git_repo,
        remote_url,
        branch,
        title,
        id,
        conflict,
    })
}
