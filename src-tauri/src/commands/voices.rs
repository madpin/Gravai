//! Saved voices — suggest a name for a remote, confirm it, and manage profiles.

use super::session::shared_db;
use gravai_intelligence::diarization::voices;

/// Saved names that the automatic speakers in this session sound like.
#[tauri::command]
pub async fn get_voice_suggestions(session_id: String) -> Result<serde_json::Value, String> {
    let db = shared_db()?;
    let suggestions =
        voices::session_voice_suggestions(&db, &session_id).map_err(|e| e.to_string())?;
    serde_json::to_value(&suggestions).map_err(|e| e.to_string())
}

/// The user agreed: name the speaker after the saved voice and let it learn.
#[tauri::command]
pub async fn confirm_voice_suggestion(
    session_id: String,
    speaker: String,
    profile_id: i64,
) -> Result<serde_json::Value, String> {
    let db = shared_db()?;
    let name = voices::confirm_voice_suggestion(&db, &session_id, &speaker, profile_id)
        .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({ "name": name }))
}

/// The user said no. The suggestion does not come back for this speaker.
#[tauri::command]
pub async fn dismiss_voice_suggestion(
    session_id: String,
    speaker: String,
    profile_id: i64,
) -> Result<(), String> {
    let db = shared_db()?;
    db.dismiss_voice_suggestion(&session_id, &speaker, profile_id)
        .map_err(|e| e.to_string())
}

/// Save how a named speaker sounds in this session, for later recordings.
#[tauri::command]
pub async fn remember_voice(
    session_id: String,
    speaker: String,
) -> Result<serde_json::Value, String> {
    let db = shared_db()?;
    let profile_id = voices::remember_voice(&db, &session_id, speaker.trim(), None)
        .map_err(|e| e.to_string())?
        .ok_or("This speaker has no voice to remember")?;
    Ok(serde_json::json!({ "profile_id": profile_id }))
}

#[tauri::command]
pub async fn list_voice_profiles() -> Result<serde_json::Value, String> {
    let db = shared_db()?;
    let profiles = db.list_voice_profiles().map_err(|e| e.to_string())?;
    serde_json::to_value(&profiles).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn rename_voice_profile(id: i64, name: String) -> Result<(), String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Name cannot be empty".into());
    }
    if voices::is_automatic_label(name) {
        return Err(format!("\"{name}\" is a name Gravai uses on its own"));
    }
    let db = shared_db()?;
    if db
        .voice_profile_id_by_name(name)
        .map_err(|e| e.to_string())?
        .is_some_and(|existing| existing != id)
    {
        return Err(format!("A saved voice is already called {name}"));
    }
    db.rename_voice_profile(id, name).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn delete_voice_profile(id: i64) -> Result<(), String> {
    let db = shared_db()?;
    db.delete_voice_profile(id).map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub async fn delete_all_voice_profiles() -> Result<serde_json::Value, String> {
    let db = shared_db()?;
    let deleted = db.delete_all_voice_profiles().map_err(|e| e.to_string())?;
    Ok(serde_json::json!({ "deleted": deleted }))
}
