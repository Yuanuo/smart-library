use super::*;
use smart_library_core::backup::{
    create_backup, inspect_backup, simulate_restore, stage_restore, BackupInspection,
    BackupManifest, BackupOptions, BackupResult,
};

#[tauri::command]
pub async fn backup_create(
    dest: String,
    include_secrets: bool,
    include_dicts: bool,
    state: State<'_, AppState>,
) -> Result<BackupResult, String> {
    let config_dir = state.config_dir.clone();
    let data_dir = state.data_dir.clone();
    let backup_gate = state.backup_gate.clone();
    let dest_path = PathBuf::from(dest);
    let ext = dest_path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if ext != "smartbak" {
        return Err("备份文件必须使用 .smartbak 扩展名".into());
    }
    super::reject_internal_app_path(&dest_path, &state, "创建备份")?;
    let version = display_version();
    let opts = BackupOptions {
        include_secrets,
        include_dicts,
    };
    tauri::async_runtime::spawn_blocking(move || {
        // Hold exclusive backup gate so concurrent note deletes or trash
        // restores cannot interleave between `notes.db` and `snapshots.db`.
        let _guard = backup_gate.write().unwrap();
        create_backup(&config_dir, &data_dir, &dest_path, &version, &opts)
    })
    .await
    .map_err(|e| format!("备份任务执行失败：{}", e))?
}

#[tauri::command]
pub async fn backup_inspect(
    path: String,
    state: State<'_, AppState>,
) -> Result<BackupInspection, String> {
    let archive = PathBuf::from(path);
    let config_dir = state.config_dir.clone();
    let data_dir = state.data_dir.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut info = inspect_backup(&archive)?;
        info.simulation = Some(simulate_restore(&archive, &config_dir, &data_dir)?);
        Ok(info)
    })
    .await
    .map_err(|e| format!("读取备份包失败：{}", e))?
}

#[tauri::command]
pub async fn backup_stage_restore(
    path: String,
    state: State<'_, AppState>,
) -> Result<BackupManifest, String> {
    let archive = PathBuf::from(path);
    let config_dir = state.config_dir.clone();
    let data_dir = state.data_dir.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let sim = simulate_restore(&archive, &config_dir, &data_dir)?;
        if !sim.can_restore {
            return Err(format!(
                "还原前模拟检查未通过，已中止还原：\n{}",
                sim.blocking_errors.join("\n")
            ));
        }
        stage_restore(&archive, &data_dir)
    })
    .await
    .map_err(|e| format!("准备还原失败：{}", e))?
}

#[tauri::command]
pub fn relaunch_app(app: AppHandle) {
    if let Some(st) = app.try_state::<AppState>() {
        st.save_window_state();
    }
    if let Some(mcp) = app.try_state::<crate::mcp_server::McpRuntime>() {
        mcp.stop();
    }
    app.restart();
}
