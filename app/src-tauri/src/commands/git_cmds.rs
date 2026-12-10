use super::*;
use std::io::Read;
use std::net::{TcpStream, ToSocketAddrs};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;

#[derive(Serialize, Deserialize, Default)]
struct GitConfig {
    #[serde(default)]
    git_path: String,
}

fn git_config_path(config_dir: &Path) -> PathBuf {
    config_dir.join("git.json")
}

fn load_git_config(config_dir: &Path) -> GitConfig {
    std::fs::read_to_string(git_config_path(config_dir))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_git_config(config_dir: &Path, cfg: &GitConfig) -> Result<(), String> {
    std::fs::create_dir_all(config_dir).map_err(|e| e.to_string())?;
    let text = serde_json::to_string_pretty(cfg).map_err(|e| e.to_string())?;
    std::fs::write(git_config_path(config_dir), text).map_err(|e| e.to_string())
}

/// Turn the Windows `ProxyServer` value into a proxy URL. It is either
/// `host:port` or `proto=host:port;...` (curl cannot read the WinINET setting
/// itself, which is why Git otherwise goes direct).
#[cfg(any(windows, test))]
fn proxy_from_server(server: &str) -> Option<String> {
    let server = server.trim();
    if server.is_empty() {
        return None;
    }
    let with_scheme = |addr: &str, scheme: &str| -> String {
        let addr = addr.trim();
        if addr.contains("://") { addr.to_string() } else { format!("{scheme}://{addr}") }
    };
    if server.contains('=') {
        let (mut http, mut https, mut socks) = (None, None, None);
        for part in server.split(';') {
            let Some((proto, addr)) = part.split_once('=') else { continue };
            let addr = addr.trim();
            if addr.is_empty() {
                continue;
            }
            match proto.trim().to_ascii_lowercase().as_str() {
                "https" => https = Some(addr.to_string()),
                "http" => http = Some(addr.to_string()),
                "socks" | "socks5" | "socks5h" => socks = Some(addr.to_string()),
                _ => {}
            }
        }
        if let Some(a) = https {
            return Some(with_scheme(&a, "http"));
        }
        if let Some(a) = http {
            return Some(with_scheme(&a, "http"));
        }
        if let Some(a) = socks {
            return Some(with_scheme(&a, "socks5h"));
        }
        None
    } else {
        Some(with_scheme(server, "http"))
    }
}

/// Parse `scutil --proxy` on macOS. HTTPS wins over HTTP, then SOCKS.
#[cfg(any(target_os = "macos", test))]
fn parse_scutil_proxy(out: &str) -> Option<String> {
    let mut vals: HashMap<String, String> = HashMap::new();
    for line in out.lines() {
        let Some((k, v)) = line.split_once(':') else { continue };
        vals.insert(k.trim().to_string(), v.trim().to_string());
    }
    let get = |prefix: &str| -> Option<(String, u16)> {
        if vals.get(&format!("{prefix}Enable")).map(String::as_str) != Some("1") {
            return None;
        }
        let host = vals.get(&format!("{prefix}Proxy"))?.trim();
        let port: u16 = vals.get(&format!("{prefix}Port"))?.parse().ok()?;
        (!host.is_empty()).then(|| (host.to_string(), port))
    };
    let host = |h: &str| if h.contains(':') { format!("[{h}]") } else { h.to_string() };
    if let Some((h, p)) = get("HTTPS") {
        return Some(format!("http://{}:{p}", host(&h)));
    }
    if let Some((h, p)) = get("HTTP") {
        return Some(format!("http://{}:{p}", host(&h)));
    }
    if let Some((h, p)) = get("SOCKS") {
        return Some(format!("socks5h://{}:{p}", host(&h)));
    }
    None
}

#[cfg(windows)]
fn platform_proxy() -> Option<String> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let key = hkcu
        .open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings")
        .ok()?;
    let enabled: u32 = key.get_value("ProxyEnable").unwrap_or(0);
    if enabled == 0 {
        return None;
    }
    let server: String = key.get_value("ProxyServer").ok()?;
    proxy_from_server(&server)
}

#[cfg(target_os = "macos")]
fn platform_proxy() -> Option<String> {
    // Raw command, not `new_cmd`: this runs while a git command is being built.
    let out = Command::new("scutil").arg("--proxy").output().ok()?;
    if !out.status.success() {
        return None;
    }
    parse_scutil_proxy(&String::from_utf8_lossy(&out.stdout))
}

#[cfg(all(not(windows), not(target_os = "macos")))]
fn platform_proxy() -> Option<String> {
    // Linux desktop tools export these; the app also inherits them.
    ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty()))
}

fn proxy_host_port(proxy: &str) -> Option<(String, u16)> {
    let rest = proxy.split_once("://").map(|(_, r)| r).unwrap_or(proxy);
    let authority = rest.split('/').next().unwrap_or(rest);
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    if let Some(stripped) = authority.strip_prefix('[') {
        let (host, port) = stripped.split_once("]:")?;
        return Some((host.to_string(), port.parse().ok()?));
    }
    let (host, port) = authority.rsplit_once(':')?;
    let host = host.trim();
    if host.is_empty() {
        return None;
    }
    let port: u16 = port.parse().ok()?;
    Some((host.to_string(), port))
}

fn proxy_reachable(proxy: &str) -> bool {
    let Some((host, port)) = proxy_host_port(proxy) else { return false };
    let Ok(addrs) = (host.as_str(), port).to_socket_addrs() else { return false };
    addrs.into_iter().any(|addr| TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok())
}

/// The system proxy, if one is enabled and actually listening. An explicit
/// `HTTPS_PROXY`/`HTTP_PROXY` in the environment wins over detection.
fn system_proxy() -> Option<String> {
    let explicit = ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"]
        .iter()
        .any(|k| std::env::var_os(k).is_some());
    if explicit {
        return None;
    }
    let proxy = platform_proxy()?;
    proxy_reachable(&proxy).then_some(proxy)
}

fn validate_clone_args(url: &str, branch: Option<&str>) -> Result<(), String> {
    if !smart_library_core::git_package::remote_is_portable(url) {
        return Err("不支持的 Git 仓库地址，请使用 https://、http://、ssh://、git:// 或 user@host:repo 格式".into());
    }
    if let Some(b) = branch {
        if !smart_library_core::git_package::is_safe_ref_name(b) {
            return Err(format!("分支名称包含不安全字符：{}", b));
        }
    }
    Ok(())
}

fn new_cmd(program: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    if let Some(proxy) = system_proxy() {
        // Git's curl backend reads these; the WinINET setting is invisible to it.
        cmd.env("HTTPS_PROXY", &proxy)
            .env("HTTP_PROXY", &proxy)
            .env("https_proxy", &proxy)
            .env("http_proxy", &proxy);
        if proxy.starts_with("socks") {
            cmd.env("ALL_PROXY", &proxy);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    cmd
}

fn probe_git_version(program: &str) -> Option<String> {
    let out = new_cmd(program).arg("--version").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.to_ascii_lowercase().contains("git version") {
        Some(s)
    } else {
        None
    }
}

#[cfg(target_os = "macos")]
fn macos_has_clt() -> bool {
    new_cmd("xcode-select")
        .arg("-p")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Find a working git binary: saved custom path first, then OS-appropriate candidates.
fn resolve_git(config_dir: &Path) -> Option<(String, String)> {
    let saved = load_git_config(config_dir).git_path;
    let saved = saved.trim();
    if !saved.is_empty() {
        if let Some(ver) = probe_git_version(saved) {
            return Some((saved.to_string(), ver));
        }
    }

    let mut candidates: Vec<&str> = Vec::new();
    #[cfg(target_os = "macos")]
    {
        candidates.push("/opt/homebrew/bin/git");
        candidates.push("/usr/local/bin/git");
        // Avoid invoking /usr/bin/git when Command Line Tools are absent (triggers system install dialog).
        if macos_has_clt() {
            candidates.push("/usr/bin/git");
            candidates.push("git");
        }
    }
    #[cfg(target_os = "windows")]
    {
        candidates.push("git");
        candidates.push(r"C:\Program Files\Git\cmd\git.exe");
        candidates.push(r"C:\Program Files (x86)\Git\cmd\git.exe");
        // Per-user installs (no administrator); also helps after installing Git
        // while the app is running, before its PATH is refreshed.
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            let p = Path::new(&local).join("Programs").join("Git").join("cmd").join("git.exe");
            let p = p.to_string_lossy().into_owned();
            if let Some(ver) = probe_git_version(&p) {
                return Some((p, ver));
            }
        }
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        candidates.push("git");
        candidates.push("/usr/bin/git");
        candidates.push("/usr/local/bin/git");
    }

    for c in candidates {
        if let Some(ver) = probe_git_version(c) {
            return Some((c.to_string(), ver));
        }
    }
    None
}

pub(super) fn repo_name_from_url(url: &str) -> String {
    let trimmed = url.trim().trim_end_matches('/').trim_end_matches('\\');
    let last = trimmed
        .rsplit(['/', '\\', ':'])
        .next()
        .unwrap_or("")
        .strip_suffix(".git")
        .unwrap_or_else(|| trimmed.rsplit(['/', '\\', ':']).next().unwrap_or(""));
    let clean: String = last
        .trim()
        .chars()
        .map(|c| {
            if matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = clean.trim().trim_end_matches(['.', ' ']);
    if trimmed.is_empty() || folder::check_name(trimmed).is_err() {
        "remote-repo".to_string()
    } else {
        trimmed.to_string()
    }
}

fn default_remote_dir(data_dir: &Path, name: &str) -> String {
    let root = data_dir.join("remotes");
    let mut cand = root.join(name);
    let mut n = 2usize;
    while cand.exists() {
        cand = root.join(format!("{}-{}", name, n));
        n += 1;
    }
    cand.to_string_lossy().into_owned()
}

fn git_stderr_or_stdout(out: &std::process::Output) -> String {
    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if !err.is_empty() {
        err
    } else {
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }
}

fn git_path(p: &str) -> String {
    folder::strip_win_prefix(p)
}

fn git_stdout(git: &str, dir: &str, args: &[&str]) -> Option<String> {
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
fn detect_local_git_repo(git: &str, canon_dir: &str) -> Option<(String, String)> {
    let top = git_stdout(git, canon_dir, &["rev-parse", "--show-toplevel"])?;
    let top_canon = folder::canonical(&top).ok()?;
    if !super::same_path(&top_canon, canon_dir) {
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

fn strip_git_suffix(s: &str) -> &str {
    let trimmed = s.trim_end_matches(['/', '\\']);
    if trimmed.len() >= 4 {
        let split = trimmed.len() - 4;
        if trimmed.is_char_boundary(split) && trimmed[split..].eq_ignore_ascii_case(".git") {
            return trimmed[..split].trim_end_matches(['/', '\\']);
        }
    }
    trimmed
}

fn normalize_git_url(u: &str) -> String {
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

fn same_git_url(a: &str, b: &str) -> bool {
    normalize_git_url(a) == normalize_git_url(b)
}

pub(super) fn validate_relinked_repo(state: &AppState, path: &str, remote: &str) -> Result<(), String> {
    let (git, _) = resolve_git(&state.config_dir).ok_or("找不到 Git，无法验证新的仓库位置")?;
    match detect_local_git_repo(&git, path) {
        Some((url, _)) if same_git_url(&url, remote) => Ok(()),
        _ => Err("请选择同一远程仓库的本地克隆根目录".into()),
    }
}

fn is_shallow_repo(git: &str, dir: &str) -> bool {
    git_stdout(git, dir, &["rev-parse", "--is-shallow-repository"])
        .map(|s| s == "true")
        .unwrap_or(false)
}

fn is_dirty(git: &str, dir: &str) -> Result<bool, String> {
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

fn rev_parse(git: &str, dir: &str, rev: &str) -> Option<String> {
    let dir = git_path(dir);
    let out = new_cmd(git).args(["-C", &dir, "rev-parse", rev]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

fn ahead_behind(git: &str, dir: &str) -> Option<(usize, usize)> {
    git_stdout(git, dir, &["rev-list", "--left-right", "--count", "HEAD...@{u}"])
        .and_then(|s| {
            let mut it = s.split_whitespace();
            let a = it.next()?.parse::<usize>().ok()?;
            let b = it.next()?.parse::<usize>().ok()?;
            Some((a, b))
        })
}

#[derive(Serialize)]
pub struct GitCheckDto {
    available: bool,
    path: String,
    version: String,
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
    title: String,
    dest: String,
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
    path: String,
    exists: bool,
    is_empty: bool,
    is_git_repo: bool,
    remote_url: String,
    branch: String,
    title: String,
    id: Option<String>,
    conflict: Option<String>,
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
                .filter(|id| super::is_valid_library_id(id) && !super::id_taken(&libs_snapshot, id, None));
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

fn parse_git_progress(line: &str) -> Option<(String, usize, usize)> {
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
fn consume_git_output(app: &AppHandle, chunk: &[u8], line_buf: &mut Vec<u8>, err_lines: &mut Vec<String>) {
    for &b in chunk {
        if b == b'\r' || b == b'\n' {
            if !line_buf.is_empty() {
                let line = String::from_utf8_lossy(line_buf).trim().to_string();
                line_buf.clear();
                if let Some((label, done, total)) = parse_git_progress(&line) {
                    super::bind_progress(app, &label, done, total);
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
fn kill_git_child(child: &mut std::process::Child) {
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
struct StagingDir {
    path: PathBuf,
    committed: bool,
}

enum CommittedDest {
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
    fn rollback(&self) {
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
    fn create_for(dest: &Path) -> Result<Self, String> {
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

    fn path(&self) -> &Path {
        &self.path
    }

    fn commit_into(mut self, dest: &Path) -> Result<CommittedDest, String> {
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
fn planned_canonical(dest: &Path) -> Result<String, String> {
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
        super::library_id(library_id.as_deref(), "remote", &libs)?;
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
                super::bind_progress(&app, "正在连接远程仓库…", 0, 0);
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
pub(super) fn register_remote_library(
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
        .or_else(|| meta.id.as_deref().filter(|id| super::is_valid_library_id(id) && !super::id_taken(&libs, id, None)));
    // If the package's own ID is valid but taken, keep its stem and number it
    // (`suodjkb-2`) instead of falling back to a generic `remote-2`.
    let id_base = meta
        .id
        .as_deref()
        .map(str::trim)
        .filter(|s| super::is_valid_library_id(s))
        .unwrap_or("remote");
    let id = super::library_id(preferred_id, id_base, &libs)?;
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

#[derive(Serialize)]
pub struct GitZipInfoDto {
    path: String,
    title: Option<String>,
    id: Option<String>,
    remote: String,
    branch: String,
    files: usize,
    bytes: u64,
    /// The package's own ID is valid and not used by another library.
    id_available: bool,
    /// The package's own ID is already used by another library.
    id_taken: bool,
    /// ID the add will generate when the package ID cannot be used.
    auto_id: Option<String>,
    /// Suggested empty directory under `<data>/remotes`.
    dest: String,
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
        let taken = id.is_some_and(|x| super::id_taken(&libs, x, None));
        let valid = id.is_some_and(super::is_valid_library_id);
        let available = valid && !taken;
        let auto = if id.is_some() && !available {
            // Keep the package's own identity as the base: `suodjkb-2`, not
            // a generic `remote-2`.
            let base = id.filter(|x| super::is_valid_library_id(x)).unwrap_or("remote");
            Some(super::new_id(base, &libs))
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
        if !super::is_valid_library_id(id) {
            return Err("知识库 ID 须以小写字母或数字开头，只能包含小写字母、数字、连字符和下划线，最多 64 位".into());
        }
        if super::id_taken(&libs, id, None) {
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

    super::bind_progress(&app, "正在解压 Git 仓库包…", 0, 0);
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
                        super::bind_progress(&app, "正在解压 Git 仓库包…", done, total);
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
    if !super::same_path(&resolved_common, &expected_git_dir) {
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

#[derive(Serialize)]
pub struct GitRepoStatus {
    lib: String,
    dirty: bool,
    has_update: bool,
    ahead: usize,
    behind: usize,
    error: Option<String>,
}

fn check_remote_status(git_bin: &str, lib: String, source: &str, do_fetch: bool) -> GitRepoStatus {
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
    updated: bool,
    title: String,
    message: String,
    id_changed: bool,
    new_id: Option<String>,
    title_changed: bool,
}

fn pull_remote_repo(git_bin: &str, source: &str) -> Result<bool, String> {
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

#[derive(Serialize)]
pub struct LocalGitChange {
    code: String,
    path: String,
}

#[derive(Serialize)]
pub struct LocalGitStatus {
    branch: String,
    upstream: Option<String>,
    remote_url: Option<String>,
    ahead: usize,
    behind: usize,
    changes: Vec<LocalGitChange>,
    has_conflicts: bool,
    fetch_error: Option<String>,
}

fn parse_porcelain_changes(stdout: &str) -> (Vec<LocalGitChange>, bool) {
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
const PRIVATE_IGNORES: &[&str] = &[
    ".smart-library/meta.json",
    ".smart-library/trash*",
    ".smart-library/.*.tmp",
    "..meta.json.*.tmp",
];

/// Add [`PRIVATE_IGNORES`] to a local git repository's `.gitignore`, and take
/// the paths that are already tracked out of the index (the files stay on
/// disk). Called when a folder library becomes read-write; best effort.
pub(super) fn ensure_private_gitignore(state: &AppState, dir: &str) {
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

fn require_local_git_lib(state: &AppState, id: &str, need_writable: bool) -> Result<Library, String> {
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

fn git_dir_path(git: &str, source: &str) -> Option<PathBuf> {
    let raw = git_stdout(git, source, &["rev-parse", "--git-dir"])?;
    let p = PathBuf::from(&raw);
    if p.is_absolute() {
        Some(p)
    } else {
        Some(Path::new(&git_path(source)).join(p))
    }
}

fn in_progress_git_op(git: &str, source: &str) -> Option<&'static str> {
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

fn pull_local_repo(git_bin: &str, source: &str) -> Result<bool, String> {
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
    committed: bool,
    pushed: bool,
    message: String,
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static TEST_SEQ: AtomicUsize = AtomicUsize::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "sl-git-test-{}-{}-{}",
            std::process::id(),
            n,
            label
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn run_git(git: &str, dir: &Path, args: &[&str]) {
        let out = new_cmd(git)
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            git_stderr_or_stdout(&out)
        );
    }

    fn init_upstream(git: &str, dir: &Path) {
        run_git(git, dir, &["init", "-b", "main"]);
        run_git(git, dir, &["config", "user.email", "test@example.com"]);
        run_git(git, dir, &["config", "user.name", "Test"]);
        std::fs::write(dir.join("note.md"), "v1\n").unwrap();
        run_git(git, dir, &["add", "-A"]);
        run_git(git, dir, &["commit", "-m", "v1"]);
    }

    fn file_url(dir: &Path) -> String {
        let s = dir.to_string_lossy().replace('\\', "/");
        if s.starts_with('/') {
            format!("file://{}", s)
        } else {
            format!("file:///{}", s)
        }
    }

    fn find_git() -> Option<String> {
        resolve_git(Path::new(".")).map(|(p, _)| p)
    }

    #[test]
    fn private_files_are_ignored_and_untracked_but_stay_on_disk() {
        let Some(git) = find_git() else { return };
        let dir = temp_dir("private-ignore");
        run_git(&git, &dir, &["init", "-b", "main"]);
        std::fs::write(dir.join("note.md"), "v1").unwrap();
        std::fs::create_dir_all(dir.join(".smart-library/trash")).unwrap();
        std::fs::write(dir.join(".smart-library/meta.json"), "{\"marks\": []}").unwrap();
        std::fs::write(dir.join(".smart-library/trash/old.md"), "x").unwrap();
        run_git(&git, &dir, &["add", "-A"]);

        let cfg = temp_dir("private-ignore-cfg");
        let state = AppState::new(cfg.clone(), cfg.join("data"));
        ensure_private_gitignore(&state, &dir.to_string_lossy());

        let ignore = std::fs::read_to_string(dir.join(".gitignore")).unwrap();
        assert!(ignore.contains(".smart-library/meta.json"), "{ignore}");
        assert!(ignore.contains(".smart-library/trash*"), "{ignore}");
        assert!(dir.join(".smart-library/meta.json").exists(), "the file itself must stay");
        let listed = new_cmd(&git).arg("-C").arg(&dir).args(["ls-files"]).output().unwrap();
        let listed = String::from_utf8_lossy(&listed.stdout);
        assert!(!listed.contains(".smart-library/meta.json"), "{listed}");
        assert!(!listed.contains("trash"), "{listed}");
        assert!(listed.contains("note.md"), "{listed}");

        // running it again adds nothing
        let before = std::fs::read_to_string(dir.join(".gitignore")).unwrap();
        ensure_private_gitignore(&state, &dir.to_string_lossy());
        assert_eq!(std::fs::read_to_string(dir.join(".gitignore")).unwrap(), before);
        drop(state);
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_dir_all(&cfg).unwrap();
    }

    #[test]
    fn shallow_clone_fetch_and_ff_pull_succeeds() {
        let Some(git) = find_git() else { return };
        let base = temp_dir("shallow-ff");
        let upstream = base.join("upstream");
        let clone_dir = base.join("clone");
        std::fs::create_dir_all(&upstream).unwrap();
        init_upstream(&git, &upstream);

        let url = file_url(&upstream);
        let out = new_cmd(&git)
            .args(["clone", "--depth", "1", &url, &clone_dir.to_string_lossy()])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", git_stderr_or_stdout(&out));
        let clone_str = clone_dir.to_string_lossy().to_string();
        assert!(is_shallow_repo(&git, &clone_str));

        // Upstream publishes v2 without rewriting history.
        std::fs::write(upstream.join("note.md"), "v2\n").unwrap();
        run_git(&git, &upstream, &["add", "-A"]);
        run_git(&git, &upstream, &["commit", "-m", "v2"]);

        let status = check_remote_status(&git, "r1".into(), &clone_str, true);
        assert!(status.error.is_none(), "{:?}", status.error);
        assert_eq!(status.ahead, 0);
        assert_eq!(status.behind, 1);
        assert!(status.has_update);

        let updated = pull_remote_repo(&git, &clone_str).expect("pull should fast-forward");
        assert!(updated);
        assert_eq!(std::fs::read_to_string(clone_dir.join("note.md")).unwrap().trim(), "v2");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn shallow_clone_corrupted_by_depth_1_fetch_recovers_on_pull() {
        let Some(git) = find_git() else { return };
        let base = temp_dir("shallow-recover");
        let upstream = base.join("upstream");
        let clone_dir = base.join("clone");
        std::fs::create_dir_all(&upstream).unwrap();
        init_upstream(&git, &upstream);

        let url = file_url(&upstream);
        let out = new_cmd(&git)
            .args(["clone", "--depth", "1", &url, &clone_dir.to_string_lossy()])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", git_stderr_or_stdout(&out));
        let clone_str = clone_dir.to_string_lossy().to_string();

        // Upstream publishes v2, then simulate the old bug (`fetch --depth 1`).
        std::fs::write(upstream.join("note.md"), "v2\n").unwrap();
        run_git(&git, &upstream, &["add", "-A"]);
        run_git(&git, &upstream, &["commit", "-m", "v2"]);
        run_git(&git, &clone_dir, &["fetch", "--depth", "1"]);

        // Now HEAD and upstream appear diverged (1 ahead, 1 behind).
        let (a, b) = ahead_behind(&git, &clone_str).unwrap();
        assert_eq!((a, b), (1, 1));

        // Our pull_remote_repo should unshallow and fast-forward cleanly.
        let updated = pull_remote_repo(&git, &clone_str).expect("pull should recover old shallow clone");
        assert!(updated);
        assert_eq!(std::fs::read_to_string(clone_dir.join("note.md")).unwrap().trim(), "v2");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn remote_status_distinguishes_ahead_and_refuses_diverged_pull() {
        let Some(git) = find_git() else { return };
        let base = temp_dir("ahead-diverge");
        let upstream = base.join("upstream");
        let clone_dir = base.join("clone");
        std::fs::create_dir_all(&upstream).unwrap();
        init_upstream(&git, &upstream);

        let url = file_url(&upstream);
        let out = new_cmd(&git)
            .args(["clone", "--depth", "1", &url, &clone_dir.to_string_lossy()])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", git_stderr_or_stdout(&out));
        let clone_str = clone_dir.to_string_lossy().to_string();

        // Make a local commit (ahead 1, behind 0): should NOT report has_update.
        run_git(&git, &clone_dir, &["config", "user.email", "test@example.com"]);
        run_git(&git, &clone_dir, &["config", "user.name", "Test"]);
        std::fs::write(clone_dir.join("local.md"), "local\n").unwrap();
        run_git(&git, &clone_dir, &["add", "-A"]);
        run_git(&git, &clone_dir, &["commit", "-m", "local"]);

        let status = check_remote_status(&git, "r1".into(), &clone_str, true);
        assert!(status.error.is_none());
        assert_eq!(status.ahead, 1);
        assert_eq!(status.behind, 0);
        assert!(!status.has_update);

        // Upstream also advances (true divergence): pull_remote_repo must refuse.
        std::fs::write(upstream.join("note.md"), "v2\n").unwrap();
        run_git(&git, &upstream, &["add", "-A"]);
        run_git(&git, &upstream, &["commit", "-m", "v2"]);
        let err = pull_remote_repo(&git, &clone_str).expect_err("true divergence must fail ff-only");
        assert!(err.contains("更新失败"), "unexpected error: {}", err);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn local_pull_does_not_abort_existing_in_progress_rebase() {
        let Some(git) = find_git() else { return };
        let base = temp_dir("existing-rebase");
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        init_upstream(&git, &repo);
        let repo_str = repo.to_string_lossy().to_string();

        // Simulate an in-progress interactive rebase paused cleanly at `edit`.
        std::fs::create_dir_all(repo.join(".git/rebase-merge")).unwrap();
        assert_eq!(in_progress_git_op(&git, &repo_str), Some("rebase"));

        let err = pull_local_repo(&git, &repo_str).expect_err("must refuse pull during existing rebase");
        assert!(err.contains("rebase"), "unexpected err: {}", err);
        // Existing rebase state must remain untouched.
        assert!(repo.join(".git/rebase-merge").is_dir());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn normalize_git_url_handles_non_ascii_without_git_suffix() {
        assert_eq!(normalize_git_url("https://example.org/文库"), "https://example.org/文库");
        assert_eq!(normalize_git_url("https://example.org/文库.GIT/"), "https://example.org/文库");
    }

    #[test]
    fn windows_proxy_server_forms() {
        assert_eq!(proxy_from_server("127.0.0.1:7890").as_deref(), Some("http://127.0.0.1:7890"));
        assert_eq!(
            proxy_from_server("http=127.0.0.1:7890;https=127.0.0.1:7891").as_deref(),
            Some("http://127.0.0.1:7891")
        );
        assert_eq!(
            proxy_from_server("socks=127.0.0.1:7890").as_deref(),
            Some("socks5h://127.0.0.1:7890")
        );
        assert_eq!(proxy_from_server("  "), None);
    }

    #[test]
    fn scutil_proxy_prefers_https_then_http_then_socks() {
        let https = "<dictionary> {\n  HTTPEnable : 0\n  HTTPSEnable : 1\n  HTTPSProxy : 127.0.0.1\n  HTTPSPort : 7890\n}\n";
        assert_eq!(parse_scutil_proxy(https).as_deref(), Some("http://127.0.0.1:7890"));
        let socks = "<dictionary> {\n  SOCKSEnable : 1\n  SOCKSProxy : ::1\n  SOCKSPort : 7891\n}\n";
        assert_eq!(parse_scutil_proxy(socks).as_deref(), Some("socks5h://[::1]:7891"));
        let off = "<dictionary> {\n  HTTPSEnable : 0\n  HTTPSProxy : 127.0.0.1\n  HTTPSPort : 7890\n}\n";
        assert_eq!(parse_scutil_proxy(off), None);
    }

    #[test]
    fn proxy_host_port_parses_schemes_and_ipv6() {
        assert_eq!(proxy_host_port("http://127.0.0.1:7890"), Some(("127.0.0.1".into(), 7890)));
        assert_eq!(proxy_host_port("socks5h://[::1]:7891"), Some(("::1".into(), 7891)));
        assert_eq!(proxy_host_port("127.0.0.1:7890"), Some(("127.0.0.1".into(), 7890)));
        assert_eq!(proxy_host_port("bad"), None);
    }

    #[test]
    fn auto_id_keeps_the_package_stem() {
        let libs = vec![Library { id: "suodjkb".into(), ..Default::default() }];
        assert_eq!(super::new_id("suodjkb", &libs), "suodjkb-2");
    }

    #[test]
    fn validate_clone_args_blocks_option_injection() {
        assert!(validate_clone_args("--upload-pack=calc", None).is_err());
        assert!(validate_clone_args("ext::sh -c calc", None).is_err());
        assert!(validate_clone_args("-oProxyCommand=calc@host:repo", None).is_err());
        assert!(validate_clone_args("https://github.com/a/b.git", Some("--evil")).is_err());
        assert!(validate_clone_args("https://github.com/a/b.git", Some("main")).is_ok());
        assert!(validate_clone_args("git@github.com:a/b.git", Some("release/v1")).is_ok());
    }

    #[test]
    fn new_cmd_carries_a_detected_system_proxy() {
        let Some(proxy) = system_proxy() else { return };
        let cmd = new_cmd("git");
        let want = std::ffi::OsStr::new(&proxy);
        assert!(
            cmd.get_envs().any(|(k, v)| k == std::ffi::OsStr::new("HTTPS_PROXY") && v == Some(want)),
            "new_cmd did not pass the detected proxy"
        );
    }

    #[test]
    fn staging_dir_protects_user_files_on_failure_and_mid_import_non_empty() {
        let base = temp_dir("staging-protect");

        // 1. Dropped staging dir removes only staging, leaving existing empty dest untouched.
        let dest1 = base.join("dest1");
        std::fs::create_dir_all(&dest1).unwrap();
        let staging_path = {
            let s = StagingDir::create_for(&dest1).unwrap();
            std::fs::write(s.path().join("cloned.md"), b"data").unwrap();
            s.path().to_path_buf()
        };
        assert!(!staging_path.exists());
        assert!(dest1.is_dir());

        // 2. If user adds a file to the empty dest during import, commit refuses
        //    and preserves the user's file while cleaning up staging.
        let dest2 = base.join("dest2");
        std::fs::create_dir_all(&dest2).unwrap();
        let s2 = StagingDir::create_for(&dest2).unwrap();
        let s2_path = s2.path().to_path_buf();
        std::fs::write(s2.path().join("cloned.md"), b"data").unwrap();
        let user_file = dest2.join("user-note.txt");
        std::fs::write(&user_file, b"keep-me").unwrap();
        let err = s2.commit_into(&dest2).err().expect("commit must fail when dest became non-empty");
        assert!(err.contains("非空"), "{err}");
        assert!(!s2_path.exists());
        assert_eq!(std::fs::read_to_string(&user_file).unwrap(), "keep-me");
        assert!(!dest2.join("cloned.md").exists());

        // 3. Successful commit into existing empty dir + rollback restores empty dir.
        let dest3 = base.join("dest3");
        std::fs::create_dir_all(&dest3).unwrap();
        let s3 = StagingDir::create_for(&dest3).unwrap();
        std::fs::write(s3.path().join("cloned.md"), b"data").unwrap();
        let committed = s3.commit_into(&dest3).unwrap();
        assert!(dest3.join("cloned.md").is_file());
        committed.rollback();
        assert!(dest3.is_dir());
        assert!(std::fs::read_dir(&dest3).unwrap().next().is_none());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn check_repo_status_reports_error_when_upstream_missing() {
        let Some(git) = find_git() else { return };
        let base = std::env::temp_dir().join(format!(
            "smart-library-git-no-upstream-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let upstream = base.join("upstream");
        let clone_dir = base.join("clone");
        std::fs::create_dir_all(&upstream).unwrap();
        run_git(&git, &upstream, &["init", "-b", "main"]);
        run_git(&git, &upstream, &["config", "user.email", "test@example.com"]);
        run_git(&git, &upstream, &["config", "user.name", "Test"]);
        std::fs::write(upstream.join("a.md"), "v1\n").unwrap();
        run_git(&git, &upstream, &["add", "-A"]);
        run_git(&git, &upstream, &["commit", "-m", "v1"]);

        let out = new_cmd(&git)
            .args(["clone", &upstream.to_string_lossy(), &clone_dir.to_string_lossy()])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", git_stderr_or_stdout(&out));
        // Unset upstream tracking branch and add a new commit on remote.
        run_git(&git, &clone_dir, &["branch", "--unset-upstream"]);
        std::fs::write(upstream.join("a.md"), "v2\n").unwrap();
        run_git(&git, &upstream, &["add", "-A"]);
        run_git(&git, &upstream, &["commit", "-m", "v2"]);

        let st = check_remote_status(
            &git,
            "lib1".into(),
            &clone_dir.to_string_lossy(),
            true,
        );
        assert!(
            st.error.as_deref().is_some_and(|e| e.contains("上游跟踪分支")),
            "missing upstream must report an error instead of false up-to-date, got {:?}",
            st.error
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
