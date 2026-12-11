//! Dynasty tables, path checks and text-file helpers.

use super::*;

/// Clean up what the program leaves behind: in every read-write local folder the trash
/// (`.smart-library/trash`) and the pictures no note refers to; in every internal library the
/// pictures no note refers to (those from the last minute are spared). Returns a sentence about what was removed.
#[derive(Serialize)]
pub struct DynastyDto {
    pub(crate) name: String,
    pub(crate) start: i32,
    pub(crate) end: i32,
    pub(crate) aliases: Vec<String>,
}

/// The table of periods in use (preset and the user's rows), for ordering and the editor.
#[tauri::command]
pub async fn dynasty_table(state: State<'_, AppState>) -> Result<Vec<DynastyDto>, String> {
    let user = std::fs::read_to_string(state.config_dir.join("dynasties.txt")).unwrap_or_default();
    Ok(smart_library_core::dynasty::merged(&user)
        .into_iter()
        .map(|d| DynastyDto { name: d.name, start: d.start, end: d.end, aliases: d.aliases })
        .collect())
}

/// `[the user's rows as text, the preset as text]`.
#[tauri::command]
pub async fn dynasty_text(state: State<'_, AppState>) -> Result<(String, String), String> {
    let user = std::fs::read_to_string(state.config_dir.join("dynasties.txt")).unwrap_or_default();
    Ok((user, smart_library_core::dynasty::preset_text().to_string()))
}

/// Keep the user's rows (an empty text removes them). Indexes built before show the old
/// names until they are built again.
#[tauri::command]
pub async fn set_dynasty_text(text: String, state: State<'_, AppState>) -> Result<usize, String> {
    std::fs::create_dir_all(&state.config_dir).map_err(|e| e.to_string())?;
    let path = state.config_dir.join("dynasties.txt");
    if text.trim().is_empty() {
        let _ = std::fs::remove_file(&path);
    } else {
        std::fs::write(&path, &text).map_err(|e| e.to_string())?;
    }
    smart_library_core::dynasty::set_user(&text);
    Ok(smart_library_core::dynasty::parse(&text).len())
}

/// Traditional -> simplified pairs, as one string `繁简繁简…` (for showing text in simplified characters).
#[tauri::command]
pub async fn t2s_pairs() -> String {
    smart_library_core::analyzer::simplified_pairs().into_iter().flat_map(|(a, b)| [a, b]).collect()
}

/// Extensions the renderer may read/write through the generic file helpers.
/// These commands only exist for files the user picked in a system dialog;
/// keeping them to text/export formats means a compromised renderer cannot
/// overwrite executables or read private key files.
pub(crate) const TEXT_READ_EXTS: &[&str] = &[
    "txt", "tsv", "csv", "md", "markdown", "json", "html", "htm", "xhtml", "xml",
];
pub(crate) const SAVE_BYTES_EXTS: &[&str] = &[
    "txt", "csv", "md", "markdown", "json", "html", "htm", "xhtml", "xml", "xmind",
    "zip", "smartbak", "smartdir", "smartlib",
];

pub(crate) fn check_file_ext(path: &str, allowed: &[&str], what: &str) -> Result<(), String> {
    let ext = Path::new(path)
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if !allowed.contains(&ext.as_str()) {
        return Err(format!(
            "{what}只支持 {} 文件",
            allowed.iter().map(|e| format!(".{e}")).collect::<Vec<_>>().join(" / ")
        ));
    }
    Ok(())
}

pub(crate) fn reject_internal_app_path(path: &Path, state: &AppState, what: &str) -> Result<(), String> {
    fn normalize_key(p: &Path) -> String {
        use std::path::Component;
        let abs = if p.is_absolute() {
            p.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(p))
                .unwrap_or_else(|_| p.to_path_buf())
        };
        // Resolve existing prefixes incrementally before applying `..` so symlinks
        // followed by `..` resolve through their real target rather than lexically.
        let mut cur = PathBuf::new();
        for c in abs.components() {
            match c {
                Component::Prefix(_) | Component::RootDir => {
                    cur.push(c.as_os_str());
                }
                Component::CurDir => {}
                Component::ParentDir => {
                    if let Ok(resolved) = std::fs::canonicalize(&cur) {
                        cur = resolved;
                    }
                    if !cur.pop() {
                        cur.push(c.as_os_str());
                    }
                }
                Component::Normal(seg) => {
                    cur.push(seg);
                    if let Ok(resolved) = std::fs::canonicalize(&cur) {
                        cur = resolved;
                    }
                }
            }
        }
        let mut s = cur.to_string_lossy().replace('\\', "/");
        if let Some(stripped) = s.strip_prefix("//?/") {
            s = stripped.to_string();
        }
        while s.len() > 1 && s.ends_with('/') {
            s.pop();
        }
        #[cfg(windows)]
        {
            s = s.to_ascii_lowercase();
        }
        s
    }
    let target = normalize_key(path);
    for forbidden in [&state.config_dir, &state.data_dir] {
        let base = normalize_key(forbidden);
        if target == base || target.starts_with(&format!("{base}/")) {
            return Err(format!("{what}不允许访问程序内部配置或数据目录"));
        }
    }
    Ok(())
}

/// The text of a file the user chose to import a table from.
#[tauri::command]
pub async fn read_text_file(path: String, state: State<'_, AppState>) -> Result<String, String> {
    check_file_ext(&path, TEXT_READ_EXTS, "读取文本")?;
    reject_internal_app_path(Path::new(&path), &state, "读取文本")?;
    let meta = std::fs::metadata(&path).map_err(|e| format!("{}: {}", path, e))?;
    if meta.len() > 32 * 1024 * 1024 {
        return Err(format!("{}: 文件超过 32 MB", path));
    }
    let bytes = std::fs::read(&path).map_err(|e| format!("{}: {}", path, e))?;
    Ok(String::from_utf8_lossy(&bytes).trim_start_matches('\u{feff}').to_string())
}
