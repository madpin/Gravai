//! Tauri command handlers — bridge between frontend and core crates.

mod audio;
mod bookmarks;
mod config_extras;
mod export;
mod intelligence;
mod knowledge;
mod models;
mod recovery;
mod search;
mod session;
mod storage;
mod tools;
mod voices;

pub use audio::*;
pub use bookmarks::*;
pub use config_extras::*;
pub use export::*;
pub use intelligence::*;
pub use knowledge::*;
pub use models::*;
pub use recovery::*;
pub use search::*;
pub use session::*;
pub use storage::*;
pub use tools::*;
pub use voices::*;

use gravai_core::AppState;
use std::sync::Arc;
use tauri::State;

/// Get current application status.
#[tauri::command]
pub async fn get_app_status(state: State<'_, Arc<AppState>>) -> Result<serde_json::Value, String> {
    let session = state.session.read().await;
    let session_info = match session.as_ref() {
        Some(s) => serde_json::json!({
            "id": s.id,
            "state": s.state().as_str(),
            "started_at": s.started_at.to_rfc3339(),
            "duration_seconds": s.duration_seconds(),
        }),
        None => serde_json::json!(null),
    };

    Ok(serde_json::json!({
        "session": session_info,
    }))
}

/// Get current configuration.
#[tauri::command]
pub async fn get_config(state: State<'_, Arc<AppState>>) -> Result<serde_json::Value, String> {
    let config = state.config.read().await;
    serde_json::to_value(&*config).map_err(|e| e.to_string())
}

/// Update configuration with a partial JSON patch (deep merge).
#[tauri::command]
pub async fn update_config(
    app: tauri::AppHandle,
    state: State<'_, Arc<AppState>>,
    patch: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let mut config = state.config.write().await;

    // Deep merge patch into current config
    let current = serde_json::to_value(&*config).map_err(|e| e.to_string())?;
    let merged = gravai_config::deep_merge(&current, &patch);
    *config = serde_json::from_value(merged).map_err(|e| e.to_string())?;
    config.migrate();

    // Persist to disk
    gravai_config::save_config(&config).map_err(|e| e.to_string())?;
    crate::captions::configure(&app, &config.live_captions)?;

    serde_json::to_value(&*config).map_err(|e| e.to_string())
}

/// Export full configuration as JSON string (for backup/sharing).
#[tauri::command]
pub async fn export_config(state: State<'_, Arc<AppState>>) -> Result<String, String> {
    let config = state.config.read().await;
    serde_json::to_string_pretty(&*config).map_err(|e| e.to_string())
}

/// Import configuration from a JSON string (full replace).
#[tauri::command]
pub async fn import_config(
    app: tauri::AppHandle,
    state: State<'_, Arc<AppState>>,
    json: String,
) -> Result<serde_json::Value, String> {
    let new_config: gravai_config::AppConfig =
        serde_json::from_str(&json).map_err(|e| format!("Invalid config JSON: {e}"))?;

    let mut config = state.config.write().await;
    *config = new_config;
    config.migrate();
    gravai_config::save_config(&config).map_err(|e| e.to_string())?;
    crate::captions::configure(&app, &config.live_captions)?;

    serde_json::to_value(&*config).map_err(|e| e.to_string())
}

/// Get recent log lines from the ring buffer.
#[tauri::command]
pub async fn get_recent_logs() -> Result<Vec<String>, String> {
    Ok(gravai_core::logging::recent_logs())
}

/// Get preflight health report.
#[tauri::command]
pub async fn get_health_report(
    state: State<'_, Arc<AppState>>,
) -> Result<serde_json::Value, String> {
    // The page asks for this as soon as it has drawn.
    crate::ui_ready::mark();
    let config = state.config.read().await.clone();
    let report =
        tokio::task::spawn_blocking(move || gravai_core::preflight::run_preflight_checks(&config))
            .await
            .map_err(|e| e.to_string())?;
    serde_json::to_value(&report).map_err(|e| e.to_string())
}

/// Open System Settings to the specified privacy pane.
/// `permission` is one of: "microphone", "screen_recording", "calendar".
#[tauri::command]
pub async fn open_privacy_settings(permission: String) -> Result<(), String> {
    let url = match permission.as_str() {
        "microphone" => {
            "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone"
        }
        "screen_recording" => {
            "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"
        }
        "calendar" => "x-apple.systempreferences:com.apple.preference.security?Privacy_Calendars",
        _ => "x-apple.systempreferences:com.apple.preference.security",
    };
    std::process::Command::new("open")
        .arg(url)
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Current macOS calendar authorization status.
///
/// Returns one of: `not_determined`, `restricted`, `denied`, `full_access`,
/// `write_only`, `unknown` (or `unsupported` off macOS).
#[tauri::command]
pub async fn get_calendar_authorization() -> Result<String, String> {
    Ok(gravai_meeting::calendar::authorization_status())
}

/// Re-request calendar access from macOS.
///
/// Shows the native permission prompt only when access has never been decided
/// (`not_determined`). If the user previously denied access, macOS won't prompt
/// again — the frontend should fall back to opening System Settings. Returns the
/// resulting authorization status.
#[tauri::command]
pub async fn request_calendar_access() -> Result<String, String> {
    tokio::task::spawn_blocking(gravai_meeting::calendar::request_access)
        .await
        .map_err(|e| e.to_string())?
}

/// Return the current app version from Cargo.toml (compiled in).
#[tauri::command]
pub async fn get_app_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

/// Whether Gravai opens at login (its launch agent is installed).
#[tauri::command]
pub async fn get_launch_at_login(app: tauri::AppHandle) -> Result<bool, String> {
    use tauri_plugin_autostart::ManagerExt;
    app.autolaunch().is_enabled().map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn set_launch_at_login(app: tauri::AppHandle, enabled: bool) -> Result<bool, String> {
    use tauri_plugin_autostart::ManagerExt;
    let autolaunch = app.autolaunch();
    if enabled {
        autolaunch.enable()
    } else {
        autolaunch.disable()
    }
    .map_err(|e| e.to_string())?;
    autolaunch.is_enabled().map_err(|e| e.to_string())
}

/// Check GitHub releases for a newer version via the Tauri updater plugin.
#[tauri::command]
pub async fn check_for_update(app: tauri::AppHandle) -> Result<serde_json::Value, String> {
    use tauri_plugin_updater::UpdaterExt;
    let updater = app.updater().map_err(|e| e.to_string())?;
    match updater.check().await {
        Ok(Some(update)) => Ok(serde_json::json!({
            "available": true,
            "version": update.version,
            "current_version": update.current_version,
            "body": update.body,
        })),
        Ok(None) => Ok(serde_json::json!({ "available": false })),
        Err(e) => Err(e.to_string()),
    }
}

/// Download and install the latest update, then restart the app.
#[tauri::command]
pub async fn install_update(
    app: tauri::AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    use tauri_plugin_updater::UpdaterExt;
    let updater = app.updater().map_err(|e| e.to_string())?;
    if let Some(update) = updater.check().await.map_err(|e| e.to_string())? {
        // Stop any active recording before restarting
        let _ = stop_session(state).await;
        update
            .download_and_install(|_, _| {}, || {})
            .await
            .map_err(|e| e.to_string())?;
        app.restart();
    }
    Ok(())
}
