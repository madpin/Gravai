//! Versioned configuration, setups, shortcuts, automations.
//!
//! Ported from ears-rust-api config.rs, adapted for Gravai:
//! - JSON instead of TOML (easier programmatic merge)
//! - Version field for schema migration
//! - Expanded with Gravai-specific sections

pub mod automations;
pub(crate) mod legacy;
pub mod live_accessibility;
pub mod setups;
pub mod shortcuts;
pub mod source_check;

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

// ---------------------------------------------------------------------------
// Directory helpers
// ---------------------------------------------------------------------------

pub fn data_dir() -> PathBuf {
    dirs::home_dir()
        .expect("Cannot determine home directory")
        .join(if cfg!(debug_assertions) {
            ".gravai-dev"
        } else {
            ".gravai"
        })
}

pub fn config_path() -> PathBuf {
    data_dir().join("config.json")
}

pub fn sessions_dir() -> PathBuf {
    data_dir().join("sessions")
}

pub fn models_dir() -> PathBuf {
    data_dir().join("models")
}

/// Cohere Transcribe 2 Nano, the smaller on-device ONNX model.
pub const COHERE_STT_NANO: &str = "cohere-transcribe-2-onnx-nano";
/// Cohere Transcribe 2, the full on-device ONNX model.
pub const COHERE_STT: &str = "cohere-transcribe-2-onnx";

/// Speech-model ids that use the Cohere Transcribe ONNX bundle.
pub const COHERE_STT_IDS: &[&str] = &[COHERE_STT_NANO, COHERE_STT];

/// Files that must sit together under `models/stt/{id}/` before the model can run.
/// External `.onnx.data` weights stay beside the graph that references them.
pub const COHERE_STT_FILES: &[&str] = &[
    "encoder/model.onnx",
    "encoder/model.onnx.data",
    "cache_init/model.onnx",
    "cache_init/model.onnx.data",
    "decoder/model.onnx",
    "decoder/model.onnx.data",
    "frontend.f32",
    "tokenizer.json",
    "manifest.json",
];

/// True when `model` is one of the Cohere Transcribe ONNX bundles.
pub fn is_cohere_stt(model: &str) -> bool {
    COHERE_STT_IDS.contains(&model)
}

/// Directory for one Cohere Transcribe bundle: `~/.gravai/models/stt/{id}/`.
pub fn cohere_stt_dir(model: &str) -> PathBuf {
    models_dir().join("stt").join(model)
}

/// True when every file in the bundle is present.
pub fn cohere_stt_ready(model: &str) -> bool {
    let dir = cohere_stt_dir(model);
    COHERE_STT_FILES.iter().all(|name| dir.join(name).is_file())
}

/// Short name for the speech model a recording will use.
pub fn speech_model_label(model: &str) -> String {
    match model {
        COHERE_STT_NANO => "Cohere Transcribe 2 Nano".to_string(),
        COHERE_STT => "Cohere Transcribe 2".to_string(),
        other => format!("Whisper {other}"),
    }
}

pub fn log_file_path() -> PathBuf {
    data_dir().join("gravai.log")
}

// ---------------------------------------------------------------------------
// Config structs
// ---------------------------------------------------------------------------

/// Current config schema version. Bump when making breaking changes.
pub const CONFIG_VERSION: u32 = 2;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MicrophoneConfig {
    pub enabled: bool,
    /// -1 = system default. Ignored when `device_name` is set.
    pub device_index: i32,
    /// Stable device name. Empty means the system default input.
    #[serde(default)]
    pub device_name: String,
}

impl Default for MicrophoneConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            device_index: -1,
            device_name: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SystemAudioConfig {
    pub enabled: bool,
    pub method: String,
    pub device_index: i32,
    pub app_bundle_id: String,
}

impl Default for SystemAudioConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            method: "screencapturekit".into(),
            device_index: -1,
            app_bundle_id: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RecordingConfig {
    /// Whether to save audio files to disk (can be disabled to only transcribe)
    pub enabled: bool,
    /// Recording sample rate in Hz
    pub sample_rate: u32,
    /// Bits per sample for recording (16 or 24; other values fall back to 16)
    pub bit_depth: u16,
    /// Number of channels (1 = mono, 2 = stereo)
    pub channels: u16,
    /// Default export format: "wav", "aiff", "caf", "m4a-aac", "m4a-alac"
    pub export_format: String,
    /// AAC bitrate in kbps (for m4a-aac export)
    pub aac_bitrate_kbps: u32,
    /// Custom output folder (None = default ~/.gravai/sessions/)
    pub output_folder: Option<String>,
    /// Compress raw WAV tracks to `playback.m4a` and delete them on stop
    pub auto_compress: bool,
}

impl Default for RecordingConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            sample_rate: 48_000,
            bit_depth: 16,
            channels: 2,
            export_format: "m4a-aac".into(),
            aac_bitrate_kbps: 192,
            output_folder: None,
            auto_compress: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    pub microphone: MicrophoneConfig,
    pub system_audio: SystemAudioConfig,
    pub recording: RecordingConfig,
    /// Seconds after a recording starts to wait for audible audio from each
    /// enabled source before warning the user. 0 disables the check.
    pub source_check_secs: u32,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            microphone: MicrophoneConfig::default(),
            system_audio: SystemAudioConfig::default(),
            recording: RecordingConfig::default(),
            source_check_secs: 8,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TranscriptionConfig {
    pub engine: String,
    pub model: String,
    pub language: String,
    pub hallucination_blocklist: Vec<String>,
    pub hallucination_repeat_blocklist: Vec<String>,
}

impl Default for TranscriptionConfig {
    fn default() -> Self {
        Self {
            engine: "whisper".into(),
            model: "medium".into(),
            language: "en".into(),
            hallucination_blocklist: vec![
                "thanks for watching".into(),
                "thank you for watching".into(),
                "please subscribe".into(),
                "like and subscribe".into(),
                "thanks for listening".into(),
                "thank you for listening".into(),
                "see you next time".into(),
                "subtitles by".into(),
                "subtitles".into(),
                "the end".into(),
                "silence".into(),
                "music".into(),
                "applause".into(),
                "laughter".into(),
            ],
            hallucination_repeat_blocklist: vec![
                "thank you".into(),
                "thanks".into(),
                "bye".into(),
                "goodbye".into(),
                "see you".into(),
                "okay".into(),
                "ok".into(),
                "yes".into(),
                "yeah".into(),
                "no".into(),
                "hmm".into(),
            ],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SileroVadConfig {
    pub threshold: f32,
    pub min_utterance_seconds: f32,
    pub max_utterance_seconds: f32,
}

impl Default for SileroVadConfig {
    fn default() -> Self {
        Self {
            threshold: 0.5,
            min_utterance_seconds: 0.3,
            // Short enough that one Whisper pass finishes before the next
            // speaker starts. A 30s chunk keeps the CPU busy for the rest of a call.
            max_utterance_seconds: 12.0,
        }
    }
}

impl SileroVadConfig {
    pub fn migrate(&mut self) {
        if (self.max_utterance_seconds - 30.0).abs() < 0.01 {
            self.max_utterance_seconds = 12.0;
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WebrtcVadConfig {
    pub aggressiveness: i32,
}

impl Default for WebrtcVadConfig {
    fn default() -> Self {
        Self { aggressiveness: 3 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VadConfig {
    pub engine: String,
    pub pause_seconds: f32,
    pub silero: SileroVadConfig,
    pub webrtc: WebrtcVadConfig,
}

impl Default for VadConfig {
    fn default() -> Self {
        Self {
            engine: "webrtc".into(),
            pause_seconds: 0.5,
            silero: SileroVadConfig::default(),
            webrtc: WebrtcVadConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EchoSuppressionConfig {
    pub enabled: bool,
    pub similarity_threshold: f64,
}

impl Default for EchoSuppressionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            similarity_threshold: 0.55,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LlmConfig {
    /// LLM backend: "local" (in-process GGUF via mistral.rs) or "api" (OpenAI-compatible HTTP).
    pub provider: String,
    /// GGUF model ID for local inference (e.g. "gemma-4-e2b"). Only used when provider == "local".
    pub local_model: String,
    /// Base URL for the API provider (e.g. "https://api.openai.com/v1"). Only used when provider == "api".
    pub base_url: String,
    /// Model name for the API provider (e.g. "gpt-4o-mini"). Only used when provider == "api".
    pub model: String,
    /// API key for the external provider. Only used when provider == "api".
    pub api_key: Option<String>,
    /// Maximum tokens to generate. Defaults to 2048.
    pub max_tokens: u32,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            provider: "local".into(),
            local_model: "qwen3-4b".into(),
            base_url: String::new(),
            model: String::new(),
            api_key: None,
            max_tokens: 2048,
        }
    }
}

impl LlmConfig {
    /// Migrate legacy provider values from older config files.
    pub fn migrate(&mut self) {
        match self.provider.as_str() {
            "ollama" | "" => {
                self.provider = "local".into();
                self.base_url.clear();
                // Best-effort model name mapping
                self.local_model = match self.model.as_str() {
                    m if m.contains("phi") => "phi3-mini-q4",
                    m if m.contains("mistral") => "mistral-7b-q4",
                    m if m.contains("qwen") => "qwen3-8b",
                    _ => "qwen3-4b",
                }
                .into();
            }
            "openai" | "anthropic" => {
                self.provider = "api".into();
                // base_url, model, api_key already set correctly
            }
            "local" | "api" => {}
            _ => {
                // Unknown provider — assume API
                self.provider = "api".into();
            }
        }
        // Gemma loads full Hugging Face weights and then quantizes. Existing
        // configs that still point at it are moved to the GGUF default.
        if self.local_model.contains("gemma") {
            self.local_model = "qwen3-4b".into();
        }
        // Leftover Ollama model name. Unused while provider is local, and it
        // still showed up as a Gemma model in saved config.
        if self.provider == "local" && self.model.to_lowercase().contains("gemma") {
            self.model.clear();
        }
    }
}

impl CorrectionConfig {
    /// Migrate legacy / over-aggressive correction settings.
    /// Older configs were saved with very small batch + debounce values which,
    /// combined with the slow first-run model load, made every recording feel
    /// like the LLM was hung. Bring those up to sane defaults; users who
    /// explicitly want low values can re-set them in Settings.
    pub fn migrate(&mut self) {
        if self.batch_size < 3 {
            self.batch_size = 4;
        }
        if self.debounce_seconds < 5 {
            self.debounce_seconds = 8;
        }
        // Configs saved before timeout_seconds existed default-deserialize to
        // 0, which would time out instantly. Bump those to the new default.
        if self.timeout_seconds == 0 {
            self.timeout_seconds = 60;
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DiarizationConfig {
    pub enabled: bool,
    pub max_speakers: u8,
    /// "energy" keeps each system sentence as one person. "pyannote" can split a
    /// sentence when two people talk. Both need the speaker embedding model to
    /// keep Remote 1 and Remote 2 stable across the recording.
    pub model: String,
}

impl Default for DiarizationConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_speakers: 10,
            model: "energy".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MeetingDetectionConfig {
    pub enabled: bool,
    /// Look up the current calendar event to name the session.
    /// This can take 10–60s on large calendars, so it is optional.
    pub calendar_naming: bool,
    pub lead_time_seconds: u32,
    pub idle_timeout_seconds: u32,
    pub allowed_apps: Vec<String>,
}

impl Default for MeetingDetectionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            calendar_naming: true,
            lead_time_seconds: 0,
            idle_timeout_seconds: 30,
            allowed_apps: Vec::new(),
        }
    }
}

/// Emotion labels on remote speech. Off skips loading and running the model.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SentimentConfig {
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct FeaturesConfig {
    pub echo_suppression: EchoSuppressionConfig,
    pub diarization: DiarizationConfig,
    pub meeting_detection: MeetingDetectionConfig,
    pub sentiment: SentimentConfig,
    /// Automatically run `summarize_session` right after a recording stops,
    /// as long as it captured at least one utterance. Off just leaves the
    /// summary to be generated on demand (Recording's Retry button, or Archive).
    pub auto_summary_on_stop: bool,
}

impl Default for FeaturesConfig {
    fn default() -> Self {
        Self {
            echo_suppression: EchoSuppressionConfig::default(),
            diarization: DiarizationConfig::default(),
            meeting_detection: MeetingDetectionConfig::default(),
            sentiment: SentimentConfig::default(),
            auto_summary_on_stop: true,
        }
    }
}

// ---------------------------------------------------------------------------
// Export config
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ExportConfig {
    /// Auto-export transcript on session end
    pub auto_export_transcript: bool,
    /// Auto-export audio on session end
    pub auto_export_audio: bool,
    /// Default folder for markdown/summary exports (None = ~/.gravai/exports/)
    pub transcript_folder: Option<String>,
    /// Default folder for audio exports (None = same as session folder)
    pub audio_folder: Option<String>,
    /// Default transcript format: "markdown", "pdf", "txt"
    pub transcript_format: String,
    /// Auto-save transcript in real-time (crash-safe)
    pub realtime_save: bool,
}

impl Default for ExportConfig {
    fn default() -> Self {
        Self {
            auto_export_transcript: false,
            auto_export_audio: false,
            transcript_folder: None,
            audio_folder: None,
            transcript_format: "markdown".into(),
            realtime_save: true,
        }
    }
}

impl ExportConfig {
    /// Folder transcripts are written to.
    pub fn transcript_dir(&self) -> PathBuf {
        let dir = self
            .transcript_folder
            .as_deref()
            .filter(|folder| !folder.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| data_dir().join("exports"));
        std::path::absolute(&dir).unwrap_or(dir)
    }

    /// Absolute path of a session's Markdown transcript.
    pub fn markdown_path(&self, session_id: &str) -> PathBuf {
        self.transcript_dir().join(format!("{session_id}.md"))
    }
}

// ---------------------------------------------------------------------------
// Embedding config
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EmbeddingConfig {
    /// Embedding model for semantic search.
    /// Options: "bag-of-words" (built-in, no download),
    ///          "all-minilm"   (all-MiniLM-L6-v2, ~22 MB, fast English),
    ///          "gemma-embed"  (nomic-embed-text-v1.5, ~274 MB, balanced multilingual),
    ///          "bge-m3"       (BGE-M3, ~572 MB, best multilingual quality)
    pub model: String,
    /// Build embeddings when a session is opened in Archive.
    /// Turn off to skip that work; semantic search only sees sessions
    /// indexed while this was on.
    pub auto_index: bool,
}

impl Default for EmbeddingConfig {
    fn default() -> Self {
        Self {
            model: "bag-of-words".into(),
            auto_index: true,
        }
    }
}

// ---------------------------------------------------------------------------
// Updates config
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdatesConfig {
    /// Check for updates automatically when the app launches.
    pub auto_check: bool,
}

impl Default for UpdatesConfig {
    fn default() -> Self {
        Self { auto_check: true }
    }
}

// ---------------------------------------------------------------------------
// Startup config
// ---------------------------------------------------------------------------

/// How the main window appears when Gravai opens at login.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartupWindow {
    /// Show the window, as when the user opens the app.
    #[default]
    Window,
    /// Put the window in the Dock.
    Minimized,
    /// Keep the window hidden; Gravai waits in the menu bar.
    MenuBar,
}

/// Whether Gravai opens at login lives in macOS Login Items, not here,
/// so turning it off in System Settings is respected.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct StartupConfig {
    pub window: StartupWindow,
}

// ---------------------------------------------------------------------------
// Correction config
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CorrectionConfig {
    /// Enable async LLM post-processing to correct ASR errors using the knowledge base.
    pub enabled: bool,
    /// Number of utterances to accumulate before triggering correction (batch trigger).
    pub batch_size: usize,
    /// Seconds to wait after the last utterance before triggering correction (debounce trigger).
    pub debounce_seconds: u64,
    /// Maximum seconds to wait for one LLM correction call before giving up.
    /// Prevents a hung local model from piling up correction tasks in the
    /// tokio runtime — which was the root cause of long-session freezes.
    pub timeout_seconds: u64,
    /// Override LLM model for corrections (None = use llm.model).
    pub model: Option<String>,
    /// Custom system prompt for correction (None = use built-in default).
    pub custom_prompt: Option<String>,
}

impl Default for CorrectionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            batch_size: 4,
            debounce_seconds: 8,
            timeout_seconds: 60,
            model: None,
            custom_prompt: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Top-level AppConfig
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub version: u32,
    pub audio: AudioConfig,
    pub transcription: TranscriptionConfig,
    pub vad: VadConfig,
    pub features: FeaturesConfig,
    pub llm: LlmConfig,
    pub embedding: EmbeddingConfig,
    pub export: ExportConfig,
    pub updates: UpdatesConfig,
    pub startup: StartupConfig,
    pub correction: CorrectionConfig,
    pub live_captions: live_accessibility::LiveCaptions,
    pub retention: live_accessibility::RetentionPolicy,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            audio: AudioConfig::default(),
            transcription: TranscriptionConfig::default(),
            vad: VadConfig::default(),
            features: FeaturesConfig::default(),
            llm: LlmConfig::default(),
            embedding: EmbeddingConfig::default(),
            export: ExportConfig::default(),
            updates: UpdatesConfig::default(),
            startup: StartupConfig::default(),
            correction: CorrectionConfig::default(),
            live_captions: Default::default(),
            retention: Default::default(),
        }
    }
}

impl AppConfig {
    /// Missing v2 fields deserialize disabled; never enroll old sessions in retention.
    pub fn migrate(&mut self) {
        self.version = CONFIG_VERSION;
        self.llm.migrate();
        self.correction.migrate();
        self.vad.silero.migrate();
        self.live_captions.normalize();
        self.retention.normalize();
    }
}

// ---------------------------------------------------------------------------
// Helpers (ported from ears config.rs)
// ---------------------------------------------------------------------------

/// Recursively merge `patch` into `base`, returning a new Value.
pub fn deep_merge(base: &serde_json::Value, patch: &serde_json::Value) -> serde_json::Value {
    match (base, patch) {
        (serde_json::Value::Object(b), serde_json::Value::Object(p)) => {
            let mut merged = b.clone();
            for (key, value) in p {
                let base_val = merged.get(key).cloned().unwrap_or(serde_json::Value::Null);
                merged.insert(key.clone(), deep_merge(&base_val, value));
            }
            serde_json::Value::Object(merged)
        }
        (_, patch) => patch.clone(),
    }
}

/// Load config from disk, falling back to defaults for missing keys.
pub fn load_config() -> AppConfig {
    let path = config_path();
    if path.exists() {
        match std::fs::read_to_string(&path) {
            Ok(content) => match serde_json::from_str::<AppConfig>(&content) {
                Ok(mut config) => {
                    config.migrate();
                    // Persist migration so the file on disk is updated
                    let _ = save_config(&config);
                    tracing::info!("Config loaded from {}", path.display());
                    return config;
                }
                Err(e) => {
                    tracing::warn!("Failed to parse config: {e}, using defaults");
                }
            },
            Err(e) => {
                tracing::warn!("Failed to read config: {e}, using defaults");
            }
        }
    } else {
        tracing::info!("No config file found, using defaults");
    }
    AppConfig::default()
}

/// Persist config to JSON.
pub fn save_config(config: &AppConfig) -> std::io::Result<()> {
    let dir = data_dir();
    std::fs::create_dir_all(&dir)?;
    let content = serde_json::to_string_pretty(config).map_err(std::io::Error::other)?;
    std::fs::write(config_path(), content)?;
    tracing::info!("Config saved to {}", config_path().display());
    Ok(())
}

/// Fold the active profile and preset into `config`, then forget them.
///
/// Recording start used to copy both onto the config for that one session
/// without saving it, so the file on disk could disagree with what ran.
/// Order matches the old start path: profile first, then preset.
/// Returns true when anything changed.
pub fn bake_active_bundles(
    config: &mut AppConfig,
    profiles: &mut legacy::profiles::ProfileStore,
    presets: &mut legacy::presets::PresetStore,
) -> bool {
    let profile_id = profiles.active_profile_id.take();
    let preset_id = presets.active_preset_id.take();
    if let Some(profile) = profile_id.as_ref().and_then(|id| profiles.profiles.get(id)) {
        profile.apply_to(config);
        tracing::info!("Applied profile '{}' to the saved config", profile.name);
    }
    if let Some(preset) = preset_id.as_ref().and_then(|id| presets.presets.get(id)) {
        preset.apply_to(config);
        tracing::info!("Applied preset '{}' to the saved config", preset.name);
    }
    profile_id.is_some() || preset_id.is_some()
}

/// Run [`bake_active_bundles`] against the files on disk. Call once at
/// launch, before anything copies the config.
pub fn migrate_active_bundles(config: &mut AppConfig) {
    let mut profiles = legacy::profiles::ProfileStore::load();
    let mut presets = legacy::presets::PresetStore::load();
    if !bake_active_bundles(config, &mut profiles, &mut presets) {
        return;
    }
    if let Err(e) = save_config(config) {
        tracing::warn!("Could not save config after applying profile/preset: {e}");
        return;
    }
    if let Err(e) = profiles.save() {
        tracing::warn!("Could not clear active profile: {e}");
    }
    if let Err(e) = presets.save() {
        tracing::warn!("Could not clear active preset: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_serializes() {
        let config = AppConfig::default();
        let json = serde_json::to_string_pretty(&config).unwrap();
        let parsed: AppConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.version, CONFIG_VERSION);
        assert_eq!(parsed.audio.recording.sample_rate, 48_000);
        assert_eq!(parsed.audio.recording.bit_depth, 16);
        assert!(parsed.audio.recording.auto_compress);
        assert!(parsed.features.meeting_detection.calendar_naming);
        assert!(!parsed.features.sentiment.enabled);
        assert!(parsed.embedding.auto_index);
        assert!(parsed.features.auto_summary_on_stop);
    }

    #[test]
    fn missing_optional_work_flags_use_defaults() {
        let mut json = serde_json::to_value(AppConfig::default()).unwrap();
        json["features"]["meeting_detection"]
            .as_object_mut()
            .unwrap()
            .remove("calendar_naming");
        json["features"]
            .as_object_mut()
            .unwrap()
            .remove("sentiment");
        json["features"]
            .as_object_mut()
            .unwrap()
            .remove("auto_summary_on_stop");
        json["embedding"]
            .as_object_mut()
            .unwrap()
            .remove("auto_index");
        let parsed: AppConfig = serde_json::from_value(json).unwrap();
        assert!(parsed.features.meeting_detection.calendar_naming);
        assert!(!parsed.features.sentiment.enabled);
        assert!(parsed.embedding.auto_index);
        assert!(parsed.features.auto_summary_on_stop);
    }

    #[test]
    fn old_thirty_second_utterance_cap_shrinks() {
        let mut config = AppConfig::default();
        config.vad.silero.max_utterance_seconds = 30.0;
        config.vad.silero.migrate();
        assert!((config.vad.silero.max_utterance_seconds - 12.0).abs() < 0.01);

        config.vad.silero.max_utterance_seconds = 20.0;
        config.vad.silero.migrate();
        assert!((config.vad.silero.max_utterance_seconds - 20.0).abs() < 0.01);
    }

    #[test]
    fn missing_auto_compress_uses_default() {
        let mut json = serde_json::to_value(AppConfig::default()).unwrap();
        json["audio"]["recording"]
            .as_object_mut()
            .unwrap()
            .remove("auto_compress");
        let parsed: AppConfig = serde_json::from_value(json).unwrap();
        assert!(parsed.audio.recording.auto_compress);
    }

    fn stores_with_active(
        profile: Option<&str>,
        preset: Option<&str>,
    ) -> (legacy::profiles::ProfileStore, legacy::presets::PresetStore) {
        let mut ps = legacy::profiles::ProfileStore::default();
        for p in legacy::profiles::builtin_profiles() {
            ps.profiles.insert(p.id.clone(), p);
        }
        ps.active_profile_id = profile.map(String::from);
        let mut pr = legacy::presets::PresetStore::default();
        for p in legacy::presets::builtin_presets() {
            pr.presets.insert(p.id.clone(), p);
        }
        pr.active_preset_id = preset.map(String::from);
        (ps, pr)
    }

    #[test]
    fn profile_apply_only_touches_set_fields() {
        let mut config = AppConfig::default();
        config.transcription.language = "pt".into();
        config.llm.local_model = "qwen3-8b".into();
        let profile = legacy::profiles::Profile {
            transcription_model: Some("large-v3".into()),
            diarization_enabled: Some(true),
            ..Default::default()
        };
        profile.apply_to(&mut config);
        assert_eq!(config.transcription.model, "large-v3");
        assert!(config.features.diarization.enabled);
        assert_eq!(config.transcription.language, "pt");
        assert_eq!(config.llm.local_model, "qwen3-8b");
    }

    #[test]
    fn bake_applies_profile_then_preset_and_clears_ids() {
        let mut config = AppConfig::default();
        config.audio.system_audio.enabled = true;
        let (mut ps, mut pr) = stores_with_active(Some("podcast"), Some("podcast"));
        assert!(bake_active_bundles(&mut config, &mut ps, &mut pr));
        assert_eq!(config.transcription.model, "large-v3");
        assert!(config.features.diarization.enabled);
        assert!(!config.audio.system_audio.enabled);
        assert_eq!(config.audio.recording.bit_depth, 24);
        assert!(ps.active_profile_id.is_none());
        assert!(pr.active_preset_id.is_none());
    }

    #[test]
    fn bake_is_a_no_op_without_active_ids() {
        let mut config = AppConfig::default();
        let before = serde_json::to_value(&config).unwrap();
        let (mut ps, mut pr) = stores_with_active(None, None);
        assert!(!bake_active_bundles(&mut config, &mut ps, &mut pr));
        assert_eq!(serde_json::to_value(&config).unwrap(), before);
    }

    #[test]
    fn bake_runs_once() {
        let mut config = AppConfig::default();
        let (mut ps, mut pr) = stores_with_active(Some("minimal"), Some("minimal"));
        assert!(bake_active_bundles(&mut config, &mut ps, &mut pr));
        let after_first = serde_json::to_value(&config).unwrap();
        assert!(!bake_active_bundles(&mut config, &mut ps, &mut pr));
        assert_eq!(serde_json::to_value(&config).unwrap(), after_first);
    }

    #[test]
    fn bake_forgets_a_deleted_active_id() {
        let mut config = AppConfig::default();
        let before = serde_json::to_value(&config).unwrap();
        let (mut ps, mut pr) = stores_with_active(Some("gone"), None);
        assert!(bake_active_bundles(&mut config, &mut ps, &mut pr));
        assert_eq!(serde_json::to_value(&config).unwrap(), before);
        assert!(ps.active_profile_id.is_none());
    }

    #[test]
    fn preset_without_gain_fields_parses() {
        let json = serde_json::json!({
            "id": "x", "name": "X", "description": "",
            "mic_enabled": true, "sys_enabled": false,
            "sample_rate": 48000, "bit_depth": 16, "channels": 1,
            "export_format": "wav", "output_folder": null
        });
        let preset: legacy::presets::CapturePreset = serde_json::from_value(json).unwrap();
        assert!((preset.mic_gain - 1.0).abs() < f32::EPSILON);
    }

    #[test]
    fn source_check_defaults_to_eight_seconds() {
        assert_eq!(AudioConfig::default().source_check_secs, 8);
        // Configs saved before the setting existed keep the default.
        let config: AppConfig =
            serde_json::from_value(serde_json::json!({ "audio": { "microphone": {} } })).unwrap();
        assert_eq!(config.audio.source_check_secs, 8);
        let off: AppConfig =
            serde_json::from_value(serde_json::json!({ "audio": { "source_check_secs": 0 } }))
                .unwrap();
        assert_eq!(off.audio.source_check_secs, 0);
    }

    #[test]
    fn markdown_path_uses_transcript_folder_or_default() {
        let mut export = ExportConfig::default();
        assert_eq!(
            export.markdown_path("s1"),
            data_dir().join("exports").join("s1.md")
        );
        export.transcript_folder = Some("/tmp/notes".into());
        assert_eq!(
            export.markdown_path("s1"),
            PathBuf::from("/tmp/notes/s1.md")
        );
        // A blank folder means the default; a relative one is made absolute.
        export.transcript_folder = Some("  ".into());
        assert_eq!(export.transcript_dir(), data_dir().join("exports"));
        export.transcript_folder = Some("notes".into());
        assert!(export.markdown_path("s1").is_absolute());
        assert!(export.markdown_path("s1").ends_with("notes/s1.md"));
    }

    #[test]
    fn deep_merge_works() {
        let base = serde_json::json!({"a": 1, "b": {"c": 2, "d": 3}});
        let patch = serde_json::json!({"b": {"c": 99}, "e": 5});
        let merged = deep_merge(&base, &patch);
        assert_eq!(merged["a"], 1);
        assert_eq!(merged["b"]["c"], 99);
        assert_eq!(merged["b"]["d"], 3);
        assert_eq!(merged["e"], 5);
    }
}
