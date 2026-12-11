//! Workspace, user settings, program info, fonts, find-in-page.

use super::*;

/// The saved workspace (JSON written by the front end), or null.
#[tauri::command]
pub async fn load_workspace(state: State<'_, AppState>) -> Result<serde_json::Value, String> {
    match std::fs::read_to_string(&state.workspace_file) {
        Ok(s) => Ok(serde_json::from_str(&s).unwrap_or(serde_json::Value::Null)),
        Err(_) => Ok(serde_json::Value::Null),
    }
}

/// Save the workspace; written to a temporary file first so that a crash
/// never leaves half a file behind.
#[tauri::command]
pub async fn save_workspace(workspace: serde_json::Value, state: State<'_, AppState>) -> Result<(), String> {
    let file = &state.workspace_file;
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let tmp = file.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec(&workspace).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, file).map_err(|e| e.to_string())
}

// ------------------------------------------------------------ user settings

/// Load user settings from `<config_dir>/settings.json`, or `null` if the file does not exist yet.
/// Read failures and corrupt JSON return an error so the frontend never overwrites disk settings
/// with a stale WebView cache.
#[tauri::command]
pub async fn load_settings(state: State<'_, AppState>) -> Result<serde_json::Value, String> {
    let file = state.config_dir.join("settings.json");
    match std::fs::read_to_string(&file) {
        Ok(s) => serde_json::from_str(&s)
            .map_err(|e| format!("解析 settings.json 失败：{}", e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(serde_json::Value::Null),
        Err(e) => Err(format!("读取 settings.json 失败：{}", e)),
    }
}

/// Atomically persist user settings to `<config_dir>/settings.json` and broadcast
/// `settings-changed` so all open windows stay in sync.
#[tauri::command]
pub async fn save_settings(
    settings: serde_json::Value,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    {
        let _guard = state.settings_lock.lock().unwrap();
        std::fs::create_dir_all(&state.config_dir).map_err(|e| e.to_string())?;
        let file = state.config_dir.join("settings.json");
        let tmp = state.config_dir.join("settings.json.tmp");
        let bytes = serde_json::to_vec_pretty(&settings).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &file).map_err(|e| e.to_string())?;
    }
    let _ = app.emit("settings-changed", &settings);
    Ok(())
}

// ------------------------------------------------------------ program info, fonts, find

#[derive(Serialize)]
pub struct AppInfo {
    name: String,
    /// YY.MM.DD
    version: String,
    data_dir: String,
    config_dir: String,
    /// the address the `sl` protocol is reached by (pictures of notes)
    asset_prefix: String,
}

/// Cargo's version is semver (`26.11.8`); the program shows it as a date.
pub(crate) fn display_version() -> String {
    let v = env!("CARGO_PKG_VERSION");
    let p: Vec<&str> = v.split('.').collect();
    if p.len() == 3 {
        format!("{}.{:0>2}.{:0>2}", p[0], p[1], p[2])
    } else {
        v.to_string()
    }
}

#[tauri::command]
pub async fn app_info(state: State<'_, AppState>) -> Result<AppInfo, String> {
    Ok(AppInfo {
        name: "Smart Library".into(),
        version: display_version(),
        data_dir: state.data_dir.display().to_string(),
        config_dir: state.config_dir.display().to_string(),
        asset_prefix: ASSET_PREFIX.to_string(),
    })
}

#[derive(Serialize, Clone)]
pub struct FontDto {
    family: String,
    label: String,
    cjk: bool,
}

/// The fonts installed on this computer (made once per run).
#[tauri::command]
pub async fn list_fonts() -> Result<Vec<FontDto>, String> {
    static FONTS: std::sync::OnceLock<Vec<FontDto>> = std::sync::OnceLock::new();
    if let Some(f) = FONTS.get() {
        return Ok(f.clone());
    }
    let list = tauri::async_runtime::spawn_blocking(|| {
        crate::fonts::installed()
            .into_iter()
            .map(|f| FontDto { family: f.family, label: f.label, cjk: f.cjk })
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|e| e.to_string())?;
    Ok(FONTS.get_or_init(|| list).clone())
}

/// Open the browser's own find bar (what Ctrl+F does) by pressing the keys:
/// the page cannot do it, and the bar takes the selected text as its input.
#[tauri::command]
pub async fn find_in_page(window: tauri::WebviewWindow) -> Result<(), String> {
    #[cfg(windows)]
    {
        if !window.is_focused().unwrap_or(false) {
            let _ = window.set_focus();
            if !window.is_focused().unwrap_or(false) {
                return Err("当前窗口未处于活动焦点".into());
            }
        }
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
            GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP,
            VK_CONTROL, VK_MENU, VK_SHIFT,
        };
        fn key(vk: u16, up: bool) -> INPUT {
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT { wVk: vk, wScan: 0, dwFlags: if up { KEYEVENTF_KEYUP } else { 0 }, time: 0, dwExtraInfo: 0 },
                },
            }
        }
        let mut inputs = Vec::with_capacity(6);
        unsafe {
            if GetAsyncKeyState(VK_SHIFT as i32) < 0 {
                inputs.push(key(VK_SHIFT, true));
            }
            if GetAsyncKeyState(VK_MENU as i32) < 0 {
                inputs.push(key(VK_MENU, true));
            }
        }
        let f = b'F' as u16;
        inputs.extend_from_slice(&[key(VK_CONTROL, false), key(f, false), key(f, true), key(VK_CONTROL, true)]);
        let sent = unsafe { SendInput(inputs.len() as u32, inputs.as_ptr(), std::mem::size_of::<INPUT>() as i32) };
        if sent as usize == inputs.len() {
            return Ok(());
        }
        Err("无法发送按键".into())
    }
    #[cfg(not(windows))]
    {
        let _ = window;
        Err("不支持".into())
    }
}

/// Restart into the build that was just installed. On Windows the NSIS
/// installer launches and the running process exits inside `install()`, but on
/// macOS and Linux the updater only replaces the bundle under the running app,
/// so the update dialog asks for this restart once `install()` returns.
#[tauri::command]
pub fn relaunch_after_update(app: AppHandle) {
    if !cfg!(windows) {
        app.restart();
    }
}
