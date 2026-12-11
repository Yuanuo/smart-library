//! Git config file, proxy detection and git binary resolution.

use super::*;

#[derive(Serialize, Deserialize, Default)]
pub(super) struct GitConfig {
    #[serde(default)]
    pub(super) git_path: String,
}

pub(super) fn git_config_path(config_dir: &Path) -> PathBuf {
    config_dir.join("git.json")
}

pub(super) fn load_git_config(config_dir: &Path) -> GitConfig {
    std::fs::read_to_string(git_config_path(config_dir))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub(super) fn save_git_config(config_dir: &Path, cfg: &GitConfig) -> Result<(), String> {
    std::fs::create_dir_all(config_dir).map_err(|e| e.to_string())?;
    let text = serde_json::to_string_pretty(cfg).map_err(|e| e.to_string())?;
    std::fs::write(git_config_path(config_dir), text).map_err(|e| e.to_string())
}

/// Turn the Windows `ProxyServer` value into a proxy URL. It is either
/// `host:port` or `proto=host:port;...` (curl cannot read the WinINET setting
/// itself, which is why Git otherwise goes direct).
#[cfg(any(windows, test))]
pub(super) fn proxy_from_server(server: &str) -> Option<String> {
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
pub(super) fn parse_scutil_proxy(out: &str) -> Option<String> {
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
pub(super) fn platform_proxy() -> Option<String> {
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
pub(super) fn platform_proxy() -> Option<String> {
    // Raw command, not `new_cmd`: this runs while a git command is being built.
    let out = Command::new("scutil").arg("--proxy").output().ok()?;
    if !out.status.success() {
        return None;
    }
    parse_scutil_proxy(&String::from_utf8_lossy(&out.stdout))
}

#[cfg(all(not(windows), not(target_os = "macos")))]
pub(super) fn platform_proxy() -> Option<String> {
    // Linux desktop tools export these; the app also inherits them.
    ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty()))
}

pub(super) fn proxy_host_port(proxy: &str) -> Option<(String, u16)> {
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

pub(super) fn proxy_reachable(proxy: &str) -> bool {
    let Some((host, port)) = proxy_host_port(proxy) else { return false };
    let Ok(addrs) = (host.as_str(), port).to_socket_addrs() else { return false };
    addrs.into_iter().any(|addr| TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok())
}

/// The system proxy, if one is enabled and actually listening. An explicit
/// `HTTPS_PROXY`/`HTTP_PROXY` in the environment wins over detection.
pub(super) fn system_proxy() -> Option<String> {
    let explicit = ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"]
        .iter()
        .any(|k| std::env::var_os(k).is_some());
    if explicit {
        return None;
    }
    let proxy = platform_proxy()?;
    proxy_reachable(&proxy).then_some(proxy)
}

pub(super) fn validate_clone_args(url: &str, branch: Option<&str>) -> Result<(), String> {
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

pub(super) fn new_cmd(program: &str) -> Command {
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

pub(super) fn probe_git_version(program: &str) -> Option<String> {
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
pub(super) fn macos_has_clt() -> bool {
    new_cmd("xcode-select")
        .arg("-p")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Find a working git binary: saved custom path first, then OS-appropriate candidates.
pub(super) fn resolve_git(config_dir: &Path) -> Option<(String, String)> {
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

pub(crate) fn repo_name_from_url(url: &str) -> String {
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
