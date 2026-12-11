//! Clone progress, staging directories and add_git_library.

use super::*;

pub(super) fn parse_git_progress(line: &str) -> Option<(String, usize, usize)> {
    let s = line.trim().strip_prefix("remote:").map(str::trim).unwrap_or(line.trim());
    let (phase_raw, rest) = s.split_once(':')?;
    let phase = match phase_raw.trim() {
        "Enumerating objects" => "正在枚举对象",
        "Counting objects" => "正在统计对象",
        "Compressing objects" => "正在压缩对象",
        "Receiving objects" => "正在下载对象",
        "Resolving deltas" => "正在解析增量",
        "Updating files" | "Checking out files" => "正在检出文件",
        _ => return None,
    };
    let lp = rest.find('(')?;
    let rp = rest[lp + 1..].find(')')? + lp + 1;
    let (done_s, total_s) = rest[lp + 1..rp].split_once('/')?;
    let done = done_s.trim().parse::<usize>().ok()?;
    let total = total_s.trim().parse::<usize>().ok()?;
    if total == 0 {
        return None;
    }
    let extra = rest[rp + 1..]
        .trim_start_matches([',', ' '])
        .trim_end_matches(", done.")
        .trim_end_matches("done.")
        .trim();
    let label = if !extra.is_empty() && extra.contains('B') {
        format!("{}（{}/{} · {}）", phase, done, total, extra)
    } else {
        format!("{}（{}/{}）", phase, done, total)
    };
    Some((label, done, total))
}

/// Feed one chunk of `git clone --progress` stderr through the line splitter.
/// Git uses `\r` between progress updates, so lines cannot be read with
/// `BufRead::lines`.
pub(super) fn consume_git_output(app: &AppHandle, chunk: &[u8], line_buf: &mut Vec<u8>, err_lines: &mut Vec<String>) {
    for &b in chunk {
        if b == b'\r' || b == b'\n' {
            if !line_buf.is_empty() {
                let line = String::from_utf8_lossy(line_buf).trim().to_string();
                line_buf.clear();
                if let Some((label, done, total)) = parse_git_progress(&line) {
                    super::super::bind_progress(app, &label, done, total);
                } else if !line.is_empty() && !line.starts_with("Cloning into") {
                    err_lines.push(line);
                }
            }
        } else {
            line_buf.push(b);
        }
    }
}

/// Kill the clone and its helper processes (git-remote-https on Windows).
pub(super) fn kill_git_child(child: &mut std::process::Child) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let pid = child.id().to_string();
        let _ = Command::new("taskkill")
            .args(["/PID", &pid, "/T", "/F"])
            .creation_flags(0x08000000)
            .output();
    }
    // Also kill the direct child in case taskkill is unavailable.
    let _ = child.kill();
    let _ = child.wait();
}

/// Exclusive temporary directory created alongside `dest` so `git clone` and
/// ZIP extraction/validation run in isolation. Dropping it before `commit_into`
/// removes only this staging directory and never touches `dest`.
pub(super) struct StagingDir {
    pub(super) path: PathBuf,
    pub(super) committed: bool,
}

pub(super) enum CommittedDest {
    /// Target directory did not exist before commit.
    CreatedDir(PathBuf),
    /// Target directory existed as an empty directory and was atomically replaced.
    ReplacedEmptyDir(PathBuf),
    /// Target directory existed as an empty directory that could not be removed
    /// (e.g. held open on Windows), so only the listed top-level entries were moved in.
    MovedEntries {
        dir: PathBuf,
        entries: Vec<std::ffi::OsString>,
    },
}

impl CommittedDest {
    pub(super) fn rollback(&self) {
        match self {
            Self::CreatedDir(p) => {
                let _ = smart_library_core::git_package::remove_dir_all_force(p);
            }
            Self::ReplacedEmptyDir(p) => {
                let _ = smart_library_core::git_package::remove_dir_all_force(p);
                let _ = std::fs::create_dir(p);
            }
            Self::MovedEntries { dir, entries } => {
                for name in entries {
                    let p = dir.join(name);
                    if p.is_dir() {
                        let _ = smart_library_core::git_package::remove_dir_all_force(&p);
                    } else {
                        let _ = std::fs::remove_file(&p);
                    }
                }
            }
        }
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        if !self.committed {
            let _ = smart_library_core::git_package::remove_dir_all_force(&self.path);
        }
    }
}

impl StagingDir {
    pub(super) fn create_for(dest: &Path) -> Result<Self, String> {
        let parent = match dest.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => std::env::current_dir().map_err(|e| format!("无法获取当前目录：{e}"))?,
        };
        std::fs::create_dir_all(&parent)
            .map_err(|e| format!("无法创建父目录 {}：{}", parent.display(), e))?;
        let pid = std::process::id();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        for attempt in 0..100u32 {
            let name = format!(".smart-library-import-{pid}-{nanos}-{attempt}");
            let cand = parent.join(name);
            match std::fs::create_dir(&cand) {
                Ok(()) => return Ok(Self { path: cand, committed: false }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("无法创建临时目录 {}：{}", cand.display(), e)),
            }
        }
        Err("无法创建临时导入目录".into())
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn commit_into(mut self, dest: &Path) -> Result<CommittedDest, String> {
        if dest.exists() {
            if !dest.is_dir() {
                return Err(format!("目标路径不是文件夹：{}", dest.display()));
            }
            if std::fs::read_dir(dest)
                .map_err(|e| format!("{}: {}", dest.display(), e))?
                .next()
                .is_some()
            {
                return Err("目标文件夹在导入期间已变为非空，为保护已有文件已取消写入".into());
            }
            // Prefer atomic empty-dir replacement: `remove_dir` only succeeds if
            // the OS confirms `dest` is still empty.
            if std::fs::remove_dir(dest).is_ok() {
                match std::fs::rename(&self.path, dest) {
                    Ok(()) => {
                        self.committed = true;
                        return Ok(CommittedDest::ReplacedEmptyDir(dest.to_path_buf()));
                    }
                    Err(e) => {
                        let _ = std::fs::create_dir(dest);
                        return Err(format!("写入目标文件夹失败：{}", e));
                    }
                }
            }
            // Fallback when an empty `dest` cannot be unlinked (e.g. open in Explorer):
            // re-check emptiness and move only our top-level entries into `dest`.
            if std::fs::read_dir(dest)
                .map_err(|e| format!("{}: {}", dest.display(), e))?
                .next()
                .is_some()
            {
                return Err("目标文件夹在导入期间已变为非空，为保护已有文件已取消写入".into());
            }
            let mut moved = Vec::new();
            let rd = std::fs::read_dir(&self.path)
                .map_err(|e| format!("读取临时目录失败：{}", e))?;
            for entry in rd {
                let entry = entry.map_err(|e| format!("读取临时目录失败：{}", e))?;
                let name = entry.file_name();
                let target = dest.join(&name);
                if let Err(e) = std::fs::rename(entry.path(), &target) {
                    let partial = CommittedDest::MovedEntries {
                        dir: dest.to_path_buf(),
                        entries: moved,
                    };
                    partial.rollback();
                    return Err(format!("写入目标文件夹失败：{}", e));
                }
                moved.push(name);
            }
            let _ = std::fs::remove_dir(&self.path);
            self.committed = true;
            return Ok(CommittedDest::MovedEntries {
                dir: dest.to_path_buf(),
                entries: moved,
            });
        }

        if let Some(parent) = dest.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("无法创建父目录 {}：{}", parent.display(), e))?;
            }
        }
        std::fs::rename(&self.path, dest).map_err(|e| format!("写入目标文件夹失败：{}", e))?;
        self.committed = true;
        Ok(CommittedDest::CreatedDir(dest.to_path_buf()))
    }
}

/// Compute the canonical path `dest` will have once created, without creating `dest`.
pub(super) fn planned_canonical(dest: &Path) -> Result<String, String> {
    if dest.exists() {
        return folder::canonical(&dest.to_string_lossy());
    }
    let abs = if dest.is_absolute() {
        dest.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| e.to_string())?
            .join(dest)
    };
    let mut cur = abs.as_path();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while !cur.exists() {
        let Some(name) = cur.file_name() else { break };
        tail.push(name.to_os_string());
        let Some(parent) = cur.parent() else { break };
        cur = parent;
    }
    let mut base = if cur.exists() {
        std::fs::canonicalize(cur).map_err(|e| format!("{}: {}", dest.display(), e))?
    } else {
        cur.to_path_buf()
    };
    for part in tail.into_iter().rev() {
        base.push(part);
    }
    Ok(folder::strip_win_prefix(&base.to_string_lossy()))
}

/// Clone a remote Git repository (shallow `--depth 1`) — or bind an already-cloned local
/// Git repository directly — as a read-only folder library.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn add_git_library(
    url: String,
    dest: String,
    title: Option<String>,
    branch: Option<String>,
    exts: String,
    max_mb: u64,
    library_id: Option<String>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<StatusDto, String> {
    state.bind_cancel.store(false, Ordering::SeqCst);
    let url = url.trim().to_string();
    let exts = FolderFilter::parse_exts(&exts);
    if exts.is_empty() {
        return Err("请至少填写一种文件后缀".into());
    }
    let (git_bin, _) = resolve_git(&state.config_dir).ok_or("未检测到可用的 git 命令，请先指定本机 git 位置")?;

    let dest_trimmed = dest.trim().trim_matches('"').to_string();
    if dest_trimmed.is_empty() {
        return Err("请指定本地存放目录".into());
    }
    let dest_path = PathBuf::from(&dest_trimmed);
    let is_non_empty = if dest_path.exists() {
        if !dest_path.is_dir() {
            return Err(format!("目标路径不是文件夹：{}", dest_trimmed));
        }
        let mut iter = std::fs::read_dir(&dest_path).map_err(|e| format!("{}: {}", dest_trimmed, e))?;
        iter.next().is_some()
    } else {
        if url.is_empty() {
            return Err("请填写 Git 仓库地址".into());
        }
        false
    };

    let planned = planned_canonical(&dest_path)?;

    // Validate folder conflict and library_id before cloning or binding.
    {
        let libs = state.libraries.read().unwrap();
        let existing: Vec<&str> = libs.iter().filter(|l| l.kind == "folder").map(|l| l.source.as_str()).collect();
        if let Some(c) = folder::conflict(&existing, &planned) {
            return Err(c);
        }
        super::super::library_id(library_id.as_deref(), "remote", &libs)?;
    }

    let mut committed: Option<CommittedDest> = None;
    let effective_url = if is_non_empty {
        // Reuse an already-cloned local Git repository if it has a configured remote.
        let detected = tauri::async_runtime::spawn_blocking({
            let git_bin = git_bin.clone();
            let planned = planned.clone();
            move || detect_local_git_repo(&git_bin, &planned)
        })
        .await
        .map_err(|e| e.to_string())?;

        let Some((detected_url, _)) = detected else {
            return Err("目标文件夹不为空且不是 Git 仓库根目录，请选择空目录或已克隆的 Git 仓库".into());
        };
        if detected_url.is_empty() {
            return Err("该 Git 仓库未配置远程地址（remote），无法绑定为远程知识库，请改用「本地文件夹」添加".into());
        }
        if !url.is_empty() && !same_git_url(&url, &detected_url) {
            return Err(format!(
                "目标文件夹已是另一个 Git 仓库（远程地址：{}），与填写的仓库地址不一致。如需直接绑定此仓库，请清空或更正仓库地址。",
                detected_url
            ));
        }
        detected_url
    } else {
        if url.is_empty() {
            return Err("请填写 Git 仓库地址".into());
        }
        let branch = branch.map(|b| b.trim().to_string()).filter(|b| !b.is_empty());
        validate_clone_args(&url, branch.as_deref())?;
        let staging = StagingDir::create_for(&dest_path)?;
        let staging_str = staging.path().to_string_lossy().into_owned();
        let cancel = state.bind_cancel.clone();
        let clone_res = tauri::async_runtime::spawn_blocking({
            let url = url.clone();
            let staging_str = staging_str.clone();
            let git_bin = git_bin.clone();
            let app = app.clone();
            move || {
                let clone_dest = git_path(&staging_str);
                if cancel.load(Ordering::SeqCst) {
                    return Err("已取消".into());
                }
                super::super::bind_progress(&app, "正在连接远程仓库…", 0, 0);
                let mut cmd = new_cmd(&git_bin);
                // LF everywhere: the same repository is shared with macOS and
                // may be repackaged as a ZIP; Git for Windows would otherwise
                // check text out as CRLF.
                cmd.args([
                    "-c",
                    "protocol.ext.allow=never",
                    "clone",
                    "--depth",
                    "1",
                    "--progress",
                    "--config",
                    "core.autocrlf=false",
                ]);
                if let Some(b) = &branch {
                    cmd.args(["-b", b]);
                }
                cmd.arg("--")
                    .arg(&url)
                    .arg(&clone_dest)
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped());
                let mut child = cmd.spawn().map_err(|e| format!("执行 git clone 失败：{}", e))?;
                // Read stderr on a helper thread so a cancelled or stalled
                // clone can still notice the flag and be killed.
                let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
                if let Some(mut stderr) = child.stderr.take() {
                    std::thread::spawn(move || {
                        let mut buf = [0u8; 4096];
                        loop {
                            match stderr.read(&mut buf) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    if tx.send(buf[..n].to_vec()).is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                    });
                }
                let mut err_lines: Vec<String> = Vec::new();
                let mut line_buf: Vec<u8> = Vec::new();
                loop {
                    if cancel.load(Ordering::SeqCst) {
                        kill_git_child(&mut child);
                        return Err("已取消".into());
                    }
                    match rx.recv_timeout(Duration::from_millis(120)) {
                        Ok(chunk) => consume_git_output(&app, &chunk, &mut line_buf, &mut err_lines),
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
                consume_git_output(&app, b"\n", &mut line_buf, &mut err_lines);
                let status = child.wait().map_err(|e| format!("等待 git clone 失败：{}", e))?;
                if !status.success() {
                    let detail = err_lines.join("\n");
                    return Err(if detail.is_empty() {
                        "git clone 失败".into()
                    } else {
                        format!("git clone 失败：{}", detail)
                    });
                }
                if cancel.load(Ordering::SeqCst) {
                    return Err("已取消".into());
                }
                Ok::<_, String>(())
            }
        })
        .await
        .map_err(|e| e.to_string())?;

        clone_res?;
        committed = Some(staging.commit_into(&dest_path)?);
        url
    };

    let canon = match folder::canonical(&dest_trimmed) {
        Ok(c) => c,
        Err(e) => {
            if let Some(c) = &committed {
                c.rollback();
            }
            return Err(e);
        }
    };

    match register_remote_library(
        &state,
        canon,
        title.as_deref(),
        exts,
        max_mb,
        library_id.as_deref(),
        effective_url,
        !is_non_empty,
    ) {
        Ok(st) => Ok(st),
        Err(e) => {
            if let Some(c) = &committed {
                c.rollback();
            }
            Err(e)
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn register_remote_library(
    state: &AppState,
    canon: String,
    title: Option<&str>,
    exts: Vec<String>,
    max_mb: u64,
    library_id: Option<&str>,
    remote: String,
    cloned_by_app: bool,
) -> Result<StatusDto, String> {
    let meta = folder::read_library_meta(Path::new(&canon));
    let fallback_title = repo_name_from_url(&remote);
    let requested_title = title.map(str::trim).filter(|t| !t.is_empty());
    let lib_title = if let Some(t) = requested_title {
        if t == fallback_title {
            meta.title.clone().unwrap_or_else(|| t.to_string())
        } else {
            t.to_string()
        }
    } else {
        meta.title.clone().unwrap_or_else(|| fallback_title.clone())
    };
    let custom_title = requested_title.is_some_and(|t| t != fallback_title && meta.title.as_deref() != Some(t));
    let mut libs = state.libraries.write().unwrap();
    let existing: Vec<&str> = libs.iter().filter(|l| l.kind == "folder").map(|l| l.source.as_str()).collect();
    if let Some(c) = folder::conflict(&existing, &canon) {
        return Err(c);
    }
    let preferred_id = library_id
        .filter(|s| !s.trim().is_empty())
        .or_else(|| meta.id.as_deref().filter(|id| super::super::is_valid_library_id(id) && !super::super::id_taken(&libs, id, None)));
    // If the package's own ID is valid but taken, keep its stem and number it
    // (`suodjkb-2`) instead of falling back to a generic `remote-2`.
    let id_base = meta
        .id
        .as_deref()
        .map(str::trim)
        .filter(|s| super::super::is_valid_library_id(s))
        .unwrap_or("remote");
    let id = super::super::library_id(preferred_id, id_base, &libs)?;
    let mut candidate = libs.clone();
    candidate.push(Library {
        id,
        kind: "folder".into(),
        title: lib_title,
        source: canon,
        tree: String::new(),
        exts,
        max_mb,
        writable: false,
        remote,
        cloned_by_app,
        custom_title,
        ..Default::default()
    });
    // Persist the candidate list while still holding the registry write lock so
    // a failed write never publishes a stale binding into memory.
    state.write_registry(&candidate)?;
    *libs = candidate;
    drop(libs);
    Ok(status_of(state))
}
