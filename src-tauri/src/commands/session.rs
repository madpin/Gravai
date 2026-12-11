//! Session lifecycle commands: start, pause, resume, stop.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use gravai_audio::capture::{AudioCaptureManager, AudioChunk, VolumeCallback};
use gravai_audio::echo::EchoSuppressor;
use gravai_audio::pipeline;
use gravai_audio::recorder::MultiTrackRecorder;
use gravai_config::setups::Snapshot;
use gravai_core::{AppState, GravaiEvent, Session, SessionState};
use tauri::State;
use tokio::sync::mpsc;

// Shared stop flag for the capture thread — set to true on session stop
// to release microphone and ScreenCaptureKit resources.
static CAPTURE_STOP: std::sync::OnceLock<std::sync::Mutex<Option<Arc<AtomicBool>>>> =
    std::sync::OnceLock::new();

struct MicSwitch {
    device_name: String,
    reply: std::sync::mpsc::Sender<Result<String, String>>,
}

static CAPTURE_CMD: std::sync::OnceLock<
    std::sync::Mutex<Option<std::sync::mpsc::Sender<MicSwitch>>>,
> = std::sync::OnceLock::new();

fn capture_cmd_slot() -> &'static std::sync::Mutex<Option<std::sync::mpsc::Sender<MicSwitch>>> {
    CAPTURE_CMD.get_or_init(|| std::sync::Mutex::new(None))
}

/// Ask the live capture thread to open a different microphone.
/// Empty `device_name` follows the system default.
pub(crate) fn request_mic_switch(device_name: String) -> Result<String, String> {
    let tx = capture_cmd_slot()
        .lock()
        .unwrap()
        .as_ref()
        .cloned()
        .ok_or("No active recording")?;
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    tx.send(MicSwitch {
        device_name,
        reply: reply_tx,
    })
    .map_err(|_| "Capture thread stopped".to_string())?;
    reply_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .map_err(|_| "Microphone switch timed out".to_string())?
}

fn get_capture_stop() -> &'static std::sync::Mutex<Option<Arc<AtomicBool>>> {
    CAPTURE_STOP.get_or_init(|| std::sync::Mutex::new(None))
}

fn capture_released_slot() -> &'static std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>> {
    static SLOT: std::sync::OnceLock<std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>> =
        std::sync::OnceLock::new();
    SLOT.get_or_init(|| std::sync::Mutex::new(None))
}

/// Signals after the capture thread has dropped the microphone and system-audio streams.
struct CaptureRelease(std::sync::mpsc::Sender<()>);

impl Drop for CaptureRelease {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

async fn wait_for_capture_release() {
    let joined = tokio::task::spawn_blocking(|| {
        let rx = capture_released_slot().lock().unwrap().take();
        let Some(rx) = rx else {
            return;
        };
        if rx.recv_timeout(std::time::Duration::from_secs(5)).is_err() {
            tracing::warn!("Timed out waiting for the microphone to be released");
        }
    })
    .await;
    if joined.is_err() {
        tracing::warn!("Microphone release wait did not finish");
    }
}

// Process-wide shared database handle. Opening SQLite is expensive
// (file lock, PRAGMA setup, migration check), and previously every
// utterance insert / sentiment update / correction update opened a
// fresh connection inside the audio pipeline's async task. We now
// open once and share an Arc across all hot paths.
static DB: std::sync::OnceLock<Arc<gravai_storage::Database>> = std::sync::OnceLock::new();

/// True when an enabled automation will stop the recording after this app's meeting ends.
fn meeting_end_auto_stop_enabled(app_name: &str) -> bool {
    use gravai_config::automations::{AutomationAction, AutomationStore};
    let store = AutomationStore::load();
    store
        .find_for_meeting_ended(app_name)
        .iter()
        .any(|automation| {
            automation
                .actions
                .iter()
                .any(|action| matches!(action, AutomationAction::StopRecording))
        })
}

pub(crate) fn shared_db() -> Result<Arc<gravai_storage::Database>, String> {
    if let Some(db) = DB.get() {
        return Ok(db.clone());
    }
    let path = gravai_config::data_dir().join("gravai.db");
    let opened = gravai_storage::Database::open(&path).map_err(|e| e.to_string())?;
    let arc = Arc::new(opened);
    // If another thread initialized first, prefer the existing one.
    Ok(DB.get_or_init(|| arc).clone())
}

/// Atomic guard that ensures only one `start_session` runs at a time.
/// Uses compare-exchange so concurrent callers fail immediately rather than
/// queuing up and starting duplicate sessions.
static SESSION_STARTING: AtomicBool = AtomicBool::new(false);

pub(super) struct SessionStartGuard;
impl SessionStartGuard {
    /// Try to acquire the guard. Returns `None` if already taken.
    pub(super) fn try_acquire() -> Option<Self> {
        SESSION_STARTING
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| SessionStartGuard)
    }
}
impl Drop for SessionStartGuard {
    fn drop(&mut self) {
        SESSION_STARTING.store(false, Ordering::SeqCst);
    }
}
use tracing::{error, info, warn};

/// Start a new recording session.
#[tauri::command]
pub async fn start_session(state: State<'_, Arc<AppState>>) -> Result<serde_json::Value, String> {
    start_session_inner(state, None).await
}

/// Continue a saved recording without replacing its transcript or audio.
#[tauri::command]
pub async fn continue_session(
    state: State<'_, Arc<AppState>>,
    session_id: String,
) -> Result<serde_json::Value, String> {
    start_session_inner(state, Some(session_id)).await
}

async fn start_session_inner(
    state: State<'_, Arc<AppState>>,
    previous_id: Option<String>,
) -> Result<serde_json::Value, String> {
    // Acquire the start guard — only one start_session may run at a time.
    // This prevents duplicate sessions from concurrent calls (tray + automation,
    // double-click, etc.). The guard auto-resets via Drop on any return path.
    let _start_guard = SessionStartGuard::try_acquire().ok_or("A session is already starting")?;

    // Also reject if a session is actively recording/paused
    {
        let current = state.session.read().await;
        if let Some(ref s) = *current {
            if s.is_active() {
                return Err("A session is already active".into());
            }
        }
    }

    let previous = match previous_id {
        Some(id) => {
            let record = shared_db()?
                .get_session(&id)
                .map_err(|e| e.to_string())?
                .ok_or("Session not found")?;
            if record.state != "stopped" {
                return Err("Only stopped recordings can be continued".into());
            }
            Some(record)
        }
        None => None,
    };
    // The live config is what this recording uses. A continued recording
    // keeps the settings it started with; devices still come from now.
    let mut config = state.config.read().await.clone();
    if let Some(ref record) = previous {
        let stored = shared_db()?
            .get_session_snapshot(&record.id)
            .map_err(|e| e.to_string())?;
        match stored.map(|json| serde_json::from_str::<Snapshot>(&json)) {
            Some(Ok(snapshot)) => {
                snapshot.apply_to(&mut config);
                info!(
                    "Continuing with the session's original settings ({})",
                    snapshot.summary()
                );
            }
            Some(Err(e)) => warn!("Ignoring unreadable session snapshot: {e}"),
            None => {}
        }
    }

    // Helper to publish startup progress so the frontend activity log stays updated
    let progress_bus = state.event_bus.clone();
    let emit_progress = move |msg: &str| {
        info!("{msg}");
        progress_bus.publish(GravaiEvent::SessionStartProgress {
            message: msg.to_string(),
        });
    };

    emit_progress("Creating session...");
    let session_id = previous
        .as_ref()
        .map(|s| s.id.clone())
        .unwrap_or_else(gravai_core::session::generate_session_id);
    let mut session = Session::new(session_id.clone(), config.clone());
    if let Some(ref record) = previous {
        session.started_at = chrono::DateTime::parse_from_rfc3339(&record.started_at)
            .map_err(|e| format!("Invalid session start: {e}"))?
            .with_timezone(&chrono::Utc);
        session.previous_duration_seconds = record.duration_seconds.unwrap_or(0.0).max(0.0);
        // Separate captures preserve old WAVs and compressed audio, even if devices change.
        session.recording_dir = gravai_audio::encoder::continuation_directory(
            &session.session_dir,
            (session.previous_duration_seconds * 1000.0) as u64,
        )?;
    }
    let session = Arc::new(session);
    session.set_state(SessionState::Recording);

    let startup_result = start_capture(
        &state,
        session.clone(),
        config,
        previous.as_ref(),
        session_id.clone(),
        emit_progress,
    )
    .await;
    if startup_result.is_err() {
        session.set_state(SessionState::Stopped);
        if let Some(flag) = get_capture_stop().lock().unwrap().take() {
            flag.store(true, Ordering::SeqCst);
        }
        wait_for_capture_release().await;
        session.abort_tasks().await;
        if previous.is_some() {
            let _ = std::fs::remove_dir_all(&session.recording_dir);
        }
        if previous.is_none() {
            if let Ok(db) = shared_db() {
                let _ = db.update_session_state(
                    &session_id,
                    "stopped",
                    Some(&chrono::Utc::now().to_rfc3339()),
                    Some(session.duration_seconds()),
                );
            }
        }
    }
    startup_result
}

// Shared capture setup for new recordings and continuations. Lifecycle cleanup
// stays with the caller so errors release devices and leave saved sessions usable.
async fn start_capture(
    state: &AppState,
    session: Arc<Session>,
    config: gravai_config::AppConfig,
    previous: Option<&gravai_storage::SessionRecord>,
    session_id: String,
    emit_progress: impl Fn(&str) + Send + Sync,
) -> Result<serde_json::Value, String> {
    // Check for running meeting apps (fast — just process list scan)
    let meeting_app = {
        let meetings = gravai_meeting::detector::detect_meeting_apps();
        meetings.first().map(|m| m.app_name.clone())
    };

    // Store session in DB early — pipelines may insert utterances before this block was reached
    {
        if previous.is_none() {
            let db = shared_db()?;
            let record = gravai_storage::SessionRecord {
                id: session_id.clone(),
                started_at: session.started_at.to_rfc3339(),
                ended_at: None,
                duration_seconds: None,
                title: None,
                meeting_app: meeting_app.clone(),
                state: "recording".into(),
            };
            if let Err(e) = db.create_session(&record) {
                error!("Failed to create session record: {e}");
            }
            match serde_json::to_string(&Snapshot::capture(&config)) {
                Ok(json) => {
                    if let Err(e) = db.set_session_snapshot(&session_id, &json) {
                        warn!("Could not store session settings: {e}");
                    }
                }
                Err(e) => warn!("Could not serialize session settings: {e}"),
            }
        }
        // Register the session so background tasks can resolve the current capture
        let mut session_lock = state.session.write().await;
        *session_lock = Some(session.clone());
    }

    // Auto-name session from calendar in background (can take 10-15s with large calendars).
    // Updates the DB and emits an event when done — does not block recording start.
    if previous.is_none() && config.features.meeting_detection.calendar_naming {
        let cal_sid = session_id.clone();
        let cal_lead = config.features.meeting_detection.lead_time_seconds;
        let cal_meeting_app = meeting_app.clone();
        let cal_bus = state.event_bus.clone();
        tokio::task::spawn_blocking(move || {
            let start = std::time::Instant::now();
            info!("Calendar lookup starting (background)...");
            let title = gravai_meeting::calendar::find_meeting_title(cal_lead).or_else(|| {
                if cal_meeting_app.as_deref() == Some("Zoom") {
                    gravai_meeting::detector::get_zoom_window_title()
                } else {
                    None
                }
            });
            let elapsed = start.elapsed();
            match &title {
                Some(t) => {
                    info!("Calendar found: \"{t}\" ({:.1}s)", elapsed.as_secs_f64());
                    if let Ok(db) = shared_db() {
                        let _ = db.rename_session(&cal_sid, t);
                    }
                    cal_bus.publish(GravaiEvent::SessionStartProgress {
                        message: format!("Meeting detected: {t}"),
                    });
                    // Re-emit session state so the frontend picks up the new title
                    cal_bus.publish(GravaiEvent::SessionStateChanged {
                        state: "recording".into(),
                        session_id: Some(cal_sid),
                    });
                }
                None => {
                    let msg = if elapsed.as_secs() >= 55 {
                        format!(
                            "Calendar lookup timed out ({:.0}s) — session unnamed",
                            elapsed.as_secs_f64()
                        )
                    } else {
                        format!("No calendar event found ({:.1}s)", elapsed.as_secs_f64())
                    };
                    info!("{msg}");
                    cal_bus.publish(GravaiEvent::SessionStartProgress { message: msg });
                }
            }
        });
    } else {
        info!("Calendar auto-naming is off");
    }
    let session_title = previous.as_ref().and_then(|s| s.title.clone());

    // Determine output directory (custom folder or default)
    let output_dir = session.recording_dir.clone();

    // Set up multi-track recorder (if recording is enabled)
    let recording_enabled = config.audio.recording.enabled;
    let recorder = if recording_enabled {
        let mut rec = MultiTrackRecorder::new(&output_dir, config.audio.recording.bit_depth)
            .map_err(|e| format!("Recorder: {e}"))?;

        if config.audio.microphone.enabled {
            rec.add_track("mic")
                .map_err(|e| format!("Add mic track: {e}"))?;
        }
        if config.audio.system_audio.enabled {
            rec.add_track("system")
                .map_err(|e| format!("Add system track: {e}"))?;
        }
        // No master track — each source writes its own file with correct format.
        // Mixing sources with different sample rates into one file causes corruption.
        // Users can combine tracks in a DAW if needed.
        Some(Arc::new(std::sync::Mutex::new(rec)))
    } else {
        info!("Recording to disk is disabled — transcription only mode");
        None
    };

    emit_progress("Starting audio capture...");
    // Audio capture runs on a dedicated OS thread (cpal::Stream is not Send).
    let (mic_hq_tx, mic_hq_rx) = std::sync::mpsc::channel::<Option<mpsc::Receiver<AudioChunk>>>();
    let (sys_hq_tx, sys_hq_rx) = std::sync::mpsc::channel::<Option<mpsc::Receiver<AudioChunk>>>();
    let (mic_lq_tx_ch, mic_lq_rx_ch) =
        std::sync::mpsc::channel::<Option<mpsc::Receiver<Vec<f32>>>>();
    let (sys_lq_tx_ch, sys_lq_rx_ch) =
        std::sync::mpsc::channel::<Option<mpsc::Receiver<Vec<f32>>>>();
    let (result_tx, result_rx) = std::sync::mpsc::channel::<Result<(), String>>();

    let timeline = Arc::new(gravai_audio::capture::CaptureTimeline::new(
        session.capture_epoch(),
    ));
    let capture_timeline = timeline.clone();
    let capture_config = config.clone();
    let bus = state.event_bus.clone();
    // Set by the capture thread when the selected app was not running.
    let missing_app: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let missing_app_for_thread = missing_app.clone();

    // Shared flag to signal the capture thread to stop and release resources
    let capture_stop = Arc::new(AtomicBool::new(false));
    let capture_stop_clone = capture_stop.clone();
    let (mic_cmd_tx, mic_cmd_rx) = std::sync::mpsc::channel::<MicSwitch>();
    *capture_cmd_slot().lock().unwrap() = Some(mic_cmd_tx);
    let (released_tx, released_rx) = std::sync::mpsc::channel();
    *capture_released_slot().lock().unwrap() = Some(released_rx);

    let _capture_thread = std::thread::spawn(move || {
        // Declared first so it signals only after `capture` has dropped.
        let _release = CaptureRelease(released_tx);
        let mut capture = AudioCaptureManager::new(capture_config);
        capture.set_timeline(capture_timeline);
        let loop_bus = bus.clone();

        // Throttle VolumeLevel publishes to 4 Hz per source. The underlying
        // capture callback fires at 10 Hz per source; emitting all of those
        // floods the Tauri IPC bridge (~48K events over a 40-minute session)
        // and forces the frontend VU meter to re-layout 20x/sec. The silence
        // detector in lib.rs uses these as a liveness signal (10 s global,
        // 60 s when both mic and system are silent), so 4 Hz is plenty.
        let last_publish: Arc<Mutex<std::collections::HashMap<String, std::time::Instant>>> =
            Arc::new(Mutex::new(std::collections::HashMap::new()));
        let volume_cb: VolumeCallback = Arc::new(move |source: &str, db: f64| {
            const PUBLISH_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);
            let now = std::time::Instant::now();
            let mut map = last_publish.lock().unwrap();
            if let Some(prev) = map.get(source) {
                if now.duration_since(*prev) < PUBLISH_INTERVAL {
                    return;
                }
            }
            map.insert(source.to_string(), now);
            drop(map);
            bus.publish(GravaiEvent::VolumeLevel {
                source: source.to_string(),
                db,
            });
        });
        capture.set_volume_callback(volume_cb);

        if let Err(e) = capture.start() {
            *capture_cmd_slot().lock().unwrap() = None;
            let _ = result_tx.send(Err(e.to_string()));
            return;
        }

        *missing_app_for_thread.lock().unwrap() = capture.sys_target_missing.clone();
        let _ = mic_hq_tx.send(capture.mic_hq_rx.take());
        let _ = sys_hq_tx.send(capture.sys_hq_rx.take());
        let _ = mic_lq_tx_ch.send(capture.mic_lq_rx.take());
        let _ = sys_lq_tx_ch.send(capture.sys_lq_rx.take());
        let _ = result_tx.send(Ok(()));

        // Wait for stop, a mic change, or the open device disappearing.
        let mut last_device_check = std::time::Instant::now();
        while !capture_stop_clone.load(Ordering::Relaxed) {
            while let Ok(request) = mic_cmd_rx.try_recv() {
                let result = capture.switch_mic(request.device_name);
                if result.is_ok() {
                    if let Ok(ref name) = result {
                        loop_bus.publish(GravaiEvent::SessionStartProgress {
                            message: format!("Microphone listening: {name}"),
                        });
                    }
                }
                let _ = request.reply.send(result);
            }

            if last_device_check.elapsed() >= std::time::Duration::from_secs(2) {
                last_device_check = std::time::Instant::now();
                if capture.follows_default() {
                    if let Some(default_name) = AudioCaptureManager::default_input_name() {
                        if capture.active_mic_name() != Some(default_name.as_str()) {
                            match capture.restart_mic() {
                                Ok(name) => {
                                    info!("Default microphone changed: {name}");
                                    loop_bus.publish(GravaiEvent::SessionStartProgress {
                                        message: format!("Microphone listening: {name}"),
                                    });
                                }
                                Err(err) => warn!("Could not follow the default microphone: {err}"),
                            }
                        }
                    }
                } else if let Some(active) = capture.active_mic_name().map(str::to_string) {
                    let still_there = AudioCaptureManager::list_devices()
                        .iter()
                        .any(|device| device.name == active);
                    if !still_there {
                        capture.mark_mic_missing();
                    }
                }
            }

            if capture.take_mic_fault() {
                let lost = capture
                    .active_mic_name()
                    .unwrap_or("Microphone")
                    .to_string();
                info!("Microphone '{lost}' is gone — opening the default input");
                capture.use_default_mic();
                match capture.restart_mic() {
                    Ok(name) => {
                        capture.pin_mic_name(name.clone());
                        info!("Microphone listening: {name}");
                        loop_bus.publish(GravaiEvent::SessionStartProgress {
                            message: format!(
                                "Microphone disconnected. Listening on {name} instead."
                            ),
                        });
                    }
                    Err(err) => {
                        warn!("Could not open a replacement microphone: {err}");
                        loop_bus.publish(GravaiEvent::Error {
                            message: format!(
                                "Microphone disconnected. Pick another mic to keep listening. {err}"
                            ),
                        });
                    }
                }
            }

            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        *capture_cmd_slot().lock().unwrap() = None;
        capture.stop();
        info!("Audio capture thread exiting — mic and SCK released");
        // capture drops here, releasing all OS audio resources
    });

    // Store the stop flag so stop_session can signal it
    *get_capture_stop().lock().unwrap() = Some(capture_stop);

    let start_result = result_rx
        .recv()
        .map_err(|_| "Capture thread died".to_string())?;
    start_result?;

    let mic_hq = mic_hq_rx.recv().ok().flatten();
    let sys_hq = sys_hq_rx.recv().ok().flatten();
    let mic_lq = mic_lq_rx_ch.recv().ok().flatten();
    let sys_lq = sys_lq_rx_ch.recv().ok().flatten();

    // Spawn recording tasks for HQ streams (only if recording enabled)
    if let (Some(rx), Some(ref rec)) = (mic_hq, &recorder) {
        let rec = rec.clone();
        let handle = tokio::spawn(async move {
            record_track(rx, rec, "mic").await;
        });
        session.add_task(handle).await;
    }

    if let (Some(rx), Some(ref rec)) = (sys_hq, &recorder) {
        let rec = rec.clone();
        let handle = tokio::spawn(async move {
            record_track(rx, rec, "system").await;
        });
        session.add_task(handle).await;
    }

    let diar_enabled = config.features.diarization.enabled;
    let sentiment_enabled = config.features.sentiment.enabled;
    let mut loading = vec!["transcription"];
    if diar_enabled {
        loading.push("diarization");
    }
    if sentiment_enabled {
        loading.push("emotion");
    }
    emit_progress(&format!("Loading AI models ({})...", loading.join(", ")));
    // Load only the models this session will use. Emotion detection and
    // diarization stay unloaded when their switches are off — both add a
    // noticeable wait at the start of a recording.
    let trans_config = config.transcription.clone();
    let diar_config = config.features.diarization.clone();

    if diar_enabled {
        let embedding_path = gravai_config::models_dir()
            .join("diarization")
            .join("embedding.onnx");
        if !embedding_path.exists() {
            state.event_bus.publish(GravaiEvent::Error {
                message: "Speaker labels are on, but the voice model is not downloaded. \
                          Other people will be labeled Remote. Download Speaker voices \
                          from Speech settings."
                    .into(),
            });
            warn!(
                "Speaker embedding model missing at {}",
                embedding_path.display()
            );
        }
        if diar_config.model == "pyannote" {
            let model_path = gravai_config::models_dir()
                .join("diarization")
                .join("segmentation.onnx");
            if !model_path.exists() {
                state.event_bus.publish(GravaiEvent::Error {
                    message: "Pyannote is selected, but its segmentation model is not \
                              downloaded. A sentence with two people stays one line. \
                              Download Pyannote from Speech settings."
                        .into(),
                });
                warn!("Pyannote segmentation missing at {}", model_path.display());
            }
        }
    }

    let trans_future =
        tokio::task::spawn_blocking(move || gravai_transcription::create_provider(&trans_config));

    let diar_future = tokio::task::spawn_blocking(move || {
        if !diar_enabled {
            return (None, None);
        }
        let diarizer = Some(Arc::from(gravai_intelligence::diarization::create_diarizer(
            &diar_config,
        ))
            as Arc<dyn gravai_intelligence::DiarizationProvider>);
        let embedder = gravai_intelligence::try_load_embedder();
        (diarizer, embedder)
    });

    let sentiment_future = tokio::task::spawn_blocking(move || {
        if !sentiment_enabled {
            return None;
        }
        gravai_intelligence::OnnxSentimentEngine::try_load()
            .map(|e| Arc::new(e) as Arc<dyn gravai_intelligence::SentimentEngine>)
    });

    // Await all three in parallel
    let (trans_result, diar_result, sentiment_result) =
        tokio::join!(trans_future, diar_future, sentiment_future);

    emit_progress("AI models loaded, configuring pipelines...");

    let trans_bus = state.event_bus.clone();
    let transcriber: Option<Arc<dyn gravai_transcription::TranscriptionProvider>> =
        match trans_result {
            Ok(Ok(provider)) => {
                info!("Transcription ready ({})", config.transcription.model);
                Some(Arc::from(provider))
            }
            Ok(Err(e)) => {
                warn!("Transcription not available: {e}");
                trans_bus.publish(GravaiEvent::Error {
                    message: format!(
                        "Transcription unavailable: {}. Go to Settings → Models to download the '{}' model.",
                        e, config.transcription.model
                    ),
                });
                None
            }
            Err(e) => {
                warn!("Transcription load panicked: {e}");
                None
            }
        };

    let echo_enabled = config.features.echo_suppression.enabled;
    let echo_suppressor = Arc::new(tokio::sync::Mutex::new(EchoSuppressor::new(
        config.features.echo_suppression.similarity_threshold,
    )));
    let pipeline_active = Arc::new(AtomicBool::new(true));

    let (diarizer, embedder) = match diar_result {
        Ok((diarizer, embedder)) => (diarizer, embedder),
        Err(error) => {
            warn!("Diarization load panicked: {error}");
            (None, None)
        }
    };
    if diar_enabled && embedder.is_none() {
        warn!("Recording without a speaker embedding model; system audio is labeled Remote");
    }

    let sentiment_engine: Option<Arc<dyn gravai_intelligence::SentimentEngine>> =
        sentiment_result.ok().flatten();

    // Set up LLM correction state (debounced batch, enabled only if configured).
    // Failure to init correction should not prevent the session from starting.
    let correction_provider: Option<Arc<gravai_intelligence::TranscriptCorrectionProvider>> =
        if config.correction.enabled {
            match gravai_intelligence::TranscriptCorrectionProvider::new(
                &config.llm,
                config.correction.model.as_deref(),
                config.correction.custom_prompt.as_deref(),
            )
            .await
            {
                Ok(provider) => Some(Arc::new(provider)),
                Err(e) => {
                    warn!("Correction provider unavailable, continuing without it: {e}");
                    None
                }
            }
        } else {
            None
        };
    // Spawn the correction actor (one task per session) that owns the pending
    // batch and the debounce timer. The writer task (below) sends utterance
    // ids into this channel — no per-utterance task spawn.
    let correction_tx: Option<tokio::sync::mpsc::UnboundedSender<i64>> =
        if let Some(provider) = correction_provider.as_ref() {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<i64>();
            let provider = provider.clone();
            let event_bus_actor = state.event_bus.clone();
            let sid_actor = session_id.clone();
            let batch_size = config.correction.batch_size;
            let debounce = config.correction.debounce_seconds;
            let timeout = config.correction.timeout_seconds;
            let handle = tokio::spawn(run_correction_actor(
                rx,
                provider,
                event_bus_actor,
                sid_actor,
                batch_size,
                debounce,
                timeout,
            ));
            session.add_task(handle).await;
            Some(tx)
        } else {
            None
        };

    // Single per-session writer task: drains `utt_rx` serially and does the
    // DB insert + sentiment + correction send. The on_utterance closure just
    // calls `utt_tx.send(...)` and returns — so the pipeline's async worker
    // is freed immediately AND insert order is deterministic (equal to send
    // order, which equals the pipeline's emit order). Without this, two
    // concurrent `tokio::spawn`s would race for the DB mutex and a later
    // utterance could win a lower row id, displaying out of order on the
    // frontend (which iterates by id).
    let (utt_tx, mut utt_rx) =
        tokio::sync::mpsc::unbounded_channel::<gravai_audio::pipeline::Utterance>();
    let writer_event_bus = state.event_bus.clone();
    let writer_sid = session_id.clone();
    let writer_sentiment = sentiment_engine.clone();
    let writer_correction_tx = correction_tx.clone();
    let writer_handle = tokio::spawn(async move {
        while let Some(utterance) = utt_rx.recv().await {
            let timestamp = utterance.timestamp.to_rfc3339();
            let embedding = utterance.embedding.clone();
            let record = gravai_storage::UtteranceRecord {
                id: 0,
                session_id: writer_sid.clone(),
                timestamp: timestamp.clone(),
                source: utterance.source.clone(),
                speaker: utterance.speaker.clone(),
                text: utterance.text.clone(),
                confidence: None,
                start_ms: Some(utterance.start_ms),
                end_ms: Some(utterance.end_ms),
                sentiment_label: None,
                sentiment_score: None,
                emotions_json: None,
                corrected_text: None,
                correction_status: None,
                correction_provider: None,
                corrected_at: None,
            };

            // SQLite calls are blocking syscalls — run on the blocking pool
            // so this async worker doesn't hold a worker thread.
            let insert_result = tokio::task::spawn_blocking(move || -> Result<i64, String> {
                let db = shared_db().map_err(|e| format!("shared_db: {e}"))?;
                let id = db
                    .insert_utterance(&record)
                    .map_err(|e| format!("insert_utterance: {e}"))?;
                if let Some(embedding) = embedding.as_ref() {
                    if let Err(error) = db.insert_speaker_embedding(id, embedding) {
                        tracing::warn!("Could not store speaker embedding: {error}");
                    }
                }
                Ok(id)
            })
            .await;

            let id = match insert_result {
                Ok(Ok(id)) => id,
                Ok(Err(e)) => {
                    error!("Insert utterance: {e}");
                    continue;
                }
                Err(join_err) => {
                    error!("Insert utterance task panicked: {join_err}");
                    continue;
                }
            };

            writer_event_bus.publish(GravaiEvent::TranscriptUpdated {
                session_id: writer_sid.clone(),
                utterance_id: id,
                source: utterance.source.clone(),
                speaker: utterance.speaker.clone(),
                text: utterance.text.clone(),
                timestamp,
            });

            // Sentiment on system audio only — fire-and-forget, uses shared DB.
            if let Some(engine) = writer_sentiment
                .as_ref()
                .filter(|_| utterance.source == "system_audio" || utterance.source == "system")
            {
                let engine = engine.clone();
                let text = utterance.text.clone();
                tokio::spawn(async move {
                    let result = tokio::task::spawn_blocking(move || engine.analyze(&text)).await;
                    if let Ok(sentiment) = result {
                        let emotions_json = sentiment
                            .emotions
                            .as_ref()
                            .and_then(|e| serde_json::to_string(e).ok());
                        let label = sentiment.label.clone();
                        let score = sentiment.score;
                        let _ = tokio::task::spawn_blocking(move || {
                            if let Ok(db) = shared_db() {
                                let _ = db.update_utterance_sentiment(
                                    id,
                                    &label,
                                    score,
                                    emotions_json.as_deref(),
                                );
                            }
                        })
                        .await;
                    }
                });
            }

            // Hand the id to the correction actor; debouncing + batching
            // happens there, so we never spawn per-utterance debounce tasks.
            if let Some(tx) = &writer_correction_tx {
                let _ = tx.send(id);
            }
        }
    });
    session.add_task(writer_handle).await;

    // The pipeline calls this synchronously from a tokio worker (see
    // crates/gravai-audio/src/pipeline.rs). All it does now is enqueue
    // the utterance for the writer task — the pipeline worker returns
    // immediately and never touches blocking I/O.
    let previous_duration_seconds = session.previous_duration_seconds;
    let on_utterance: pipeline::OnUtterance = Arc::new(move |mut utterance| {
        let offset = (previous_duration_seconds * 1000.0) as i64
            + timeline.offset_ms(&utterance.source) as i64;
        utterance.start_ms += offset;
        utterance.end_ms += offset;
        let _ = utt_tx.send(utterance);
    });

    emit_progress("Starting transcription pipelines...");
    let preview_bus = state.event_bus.clone();
    let preview_for = move |source: &str| -> pipeline::OnPreview {
        let bus = preview_bus.clone();
        let source = source.to_string();
        Arc::new(move |text: &str| {
            bus.publish(GravaiEvent::TranscriptPreview {
                source: source.clone(),
                text: text.to_string(),
            });
        })
    };
    // Spawn transcription pipelines for each LQ source
    if let Some(rx) = mic_lq {
        let vad = gravai_audio::vad::create_vad(&config.vad).map_err(|e| format!("VAD: {e}"))?;
        let input = pipeline::PipelineInput {
            rx,
            source: "microphone".into(),
            vad,
            transcriber: transcriber.clone(),
            echo_suppressor: echo_suppressor.clone(),
            echo_enabled,
            diarizer: None, // mic is always "You"
            embedder: None,
            config: pipeline::PipelineConfig::from_app_config(&config),
            on_utterance: on_utterance.clone(),
            on_preview: Some(preview_for("microphone")),
            active: pipeline_active.clone(),
        };
        let handle = tokio::spawn(async move { pipeline::run_pipeline(input).await });
        session.add_task(handle).await;
    }

    if let Some(rx) = sys_lq {
        let vad = gravai_audio::vad::create_vad(&config.vad).map_err(|e| format!("VAD: {e}"))?;
        let input = pipeline::PipelineInput {
            rx,
            source: "system_audio".into(),
            vad,
            transcriber: transcriber.clone(),
            echo_suppressor: echo_suppressor.clone(),
            echo_enabled,
            diarizer: diarizer.clone(),
            embedder: embedder.clone(),
            config: pipeline::PipelineConfig::from_app_config(&config),
            on_utterance: on_utterance.clone(),
            on_preview: Some(preview_for("system_audio")),
            active: pipeline_active.clone(),
        };
        let handle = tokio::spawn(async move { pipeline::run_pipeline(input).await });
        session.add_task(handle).await;
    }

    // Real-time auto-save task (crash-safe transcript export every 30s)
    if config.export.realtime_save {
        let save_sid = session_id.clone();
        let save_session = session.clone();
        let save_config = config.export.clone();
        let handle = tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                if !save_session.is_active() {
                    break;
                }

                let _ = std::fs::create_dir_all(save_config.transcript_dir());

                if let Ok(db) = shared_db() {
                    if let Ok(utterances) = db.get_utterances(&save_sid) {
                        if !utterances.is_empty() {
                            let bookmarks = db.list_bookmarks(&save_sid).unwrap_or_default();
                            let data = gravai_export::ExportData {
                                session_id: save_sid.clone(),
                                title: None,
                                started_at: utterances[0].timestamp.clone(),
                                ended_at: None,
                                duration_seconds: None,
                                meeting_app: None,
                                utterances: utterances
                                    .iter()
                                    .map(|u| gravai_export::ExportUtterance {
                                        timestamp: u.timestamp.clone(),
                                        source: u.source.clone(),
                                        speaker: u.speaker.clone(),
                                        text: u.text.clone(),
                                    })
                                    .collect(),
                                bookmarks: bookmarks
                                    .iter()
                                    .map(|b| gravai_export::ExportBookmark {
                                        offset_ms: b.offset_ms,
                                        note: b.note.clone(),
                                    })
                                    .collect(),
                                summary: None,
                            };
                            let md = gravai_export::markdown::export_markdown(
                                &data,
                                &gravai_export::ExportOptions::default(),
                            );
                            let path = save_config.markdown_path(&save_sid);
                            let _ = std::fs::write(&path, &md);
                        }
                    }
                }
            }
        });
        session.add_task(handle).await;
    }

    if previous.is_some() {
        shared_db()?
            .reopen_session(&session_id, session.previous_duration_seconds)
            .map_err(|e| e.to_string())?;
    }

    state.event_bus.publish(GravaiEvent::SessionStateChanged {
        state: "recording".into(),
        session_id: Some(session_id.clone()),
    });

    // After the state event, which starts a fresh source check. Tell the user
    // now that all system audio is captured instead of the app they picked.
    let missing_bundle_id = missing_app.lock().unwrap().take();
    if let Some(bundle_id) = missing_bundle_id.filter(|_| config.audio.source_check_secs > 0) {
        let warning = gravai_config::source_check::app_not_running_warning(&bundle_id);
        state.event_bus.publish(GravaiEvent::SourceWarning {
            source: warning.source.into(),
            kind: warning.kind.into(),
            message: warning.message,
        });
    }

    // If a meeting app was open at start, watch for it to close. When an
    // end-of-meeting automation will stop the recording, that countdown is
    // the notice — this path used to say "stop manually" at the same time.
    if let Some(ref app_name) = meeting_app {
        let app = app_name.clone();
        if meeting_end_auto_stop_enabled(&app) {
            info!("Meeting app '{app}' will auto-stop via automation when it ends");
        } else {
            let bus = state.event_bus.clone();
            let session_ref = session.clone();
            // Run meeting monitor on a dedicated OS thread (SCK is not Send)
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs(10));
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(5));
                    if !session_ref.is_active() {
                        break;
                    }
                    let current = gravai_meeting::detector::detect_meeting_apps();
                    let still_running = current.iter().any(|m| m.app_name == app);
                    if !still_running {
                        info!("Meeting app '{app}' closed while recording — notifying user");
                        bus.publish(GravaiEvent::Error {
                            message: format!(
                                "{app} closed. Recording continues — stop manually when ready."
                            ),
                        });
                        break;
                    }
                }
            });
        }
    }

    info!("Session {session_id} started");

    Ok(serde_json::json!({
        "id": session_id,
        "state": "recording",
        "title": session_title,
        "duration_seconds": session.duration_seconds(),
        "meeting_app": meeting_app,
    }))
}

/// Pause the active recording session.
#[tauri::command]
pub async fn pause_session(state: State<'_, Arc<AppState>>) -> Result<serde_json::Value, String> {
    let session_lock = state.session.read().await;
    let session = session_lock.as_ref().ok_or("No active session")?;

    if session.state() != SessionState::Recording {
        return Err("Session is not recording".into());
    }

    session.set_state(SessionState::Paused);
    state.event_bus.publish(GravaiEvent::SessionStateChanged {
        state: "paused".into(),
        session_id: Some(session.id.clone()),
    });

    info!("Session {} paused", session.id);
    Ok(serde_json::json!({"state": "paused"}))
}

/// Resume a paused session.
#[tauri::command]
pub async fn resume_session(state: State<'_, Arc<AppState>>) -> Result<serde_json::Value, String> {
    let session_lock = state.session.read().await;
    let session = session_lock.as_ref().ok_or("No active session")?;

    if session.state() != SessionState::Paused {
        return Err("Session is not paused".into());
    }

    session.set_state(SessionState::Recording);
    state.event_bus.publish(GravaiEvent::SessionStateChanged {
        state: "recording".into(),
        session_id: Some(session.id.clone()),
    });

    info!("Session {} resumed", session.id);
    Ok(serde_json::json!({"state": "recording"}))
}

/// Stop the active recording session.
#[tauri::command]
pub async fn stop_session(state: State<'_, Arc<AppState>>) -> Result<serde_json::Value, String> {
    stop_active_session(state.inner(), true).await
}

/// True while a recording is running (not paused-and-stopped, not idle).
pub(crate) async fn is_recording(state: &Arc<AppState>) -> bool {
    state
        .session
        .read()
        .await
        .as_ref()
        .is_some_and(|s| s.is_active())
}

/// Stops the active session: ends capture, finalizes the audio files and
/// marks it stopped. `compact` re-encodes the audio afterwards in the
/// background; quitting skips it because the process is about to end.
pub(crate) async fn stop_active_session(
    state: &Arc<AppState>,
    compact: bool,
) -> Result<serde_json::Value, String> {
    let _lifecycle_guard = SessionStartGuard::try_acquire()
        .ok_or("A session is starting or stopping; please try again shortly")?;
    let session = {
        let session_lock = state.session.read().await;
        session_lock.as_ref().ok_or("No active session")?.clone()
    };

    if !session.is_active() {
        return Err("Session is not active".into());
    }

    let duration = session.duration_seconds();
    session.set_state(SessionState::Stopped);
    session.abort_tasks().await;

    if session.config.features.diarization.enabled {
        refine_remote_speakers(
            &session.id,
            session.config.features.diarization.max_speakers,
            &state.event_bus,
        );
        if let Ok(db) = shared_db() {
            if let Err(error) =
                gravai_intelligence::diarization::voices::refresh_session_voice_samples(
                    &db,
                    &session.id,
                )
            {
                warn!("Could not refresh saved voices: {error}");
            }
        }
    }

    // Signal the capture thread to stop and release mic + SCK resources
    if let Some(stop_flag) = get_capture_stop().lock().unwrap().take() {
        stop_flag.store(true, Ordering::SeqCst);
        info!("Signaled capture thread to release audio resources");
    }
    wait_for_capture_release().await;

    let rec_cfg = &session.config.audio.recording;
    if compact && rec_cfg.enabled && rec_cfg.auto_compress {
        let dir = session.recording_dir.clone();
        let sid = session.id.clone();
        let bitrate = rec_cfg.aac_bitrate_kbps;
        tokio::task::spawn_blocking(move || {
            match gravai_audio::encoder::compact_session(&dir, bitrate, true) {
                Ok(Some(result)) => info!(
                    "Session {sid} compacted: freed {:.1} MB across {} WAV(s)",
                    result.freed_bytes as f64 / 1_048_576.0,
                    result.removed
                ),
                Ok(None) => info!("Session {sid}: no raw audio to compact"),
                Err(error) => {
                    warn!("Session {sid} auto-compact failed (raw WAVs kept): {error}")
                }
            }
        });
    }

    // Update session record in DB
    if let Ok(db) = shared_db() {
        if let Err(e) = db.update_session_state(
            &session.id,
            "stopped",
            Some(&chrono::Utc::now().to_rfc3339()),
            Some(duration),
        ) {
            error!("Failed to update session: {e}");
        }
    }

    state.event_bus.publish(GravaiEvent::SessionStateChanged {
        state: "stopped".into(),
        session_id: Some(session.id.clone()),
    });

    info!(
        "Session {} stopped (duration: {:.1}s)",
        session.id, duration
    );

    Ok(serde_json::json!({
        "id": session.id,
        "state": "stopped",
        "duration_seconds": duration,
    }))
}

/// Get transcript for a session.
#[tauri::command]
pub async fn get_transcript(session_id: String) -> Result<serde_json::Value, String> {
    let db = shared_db()?;
    let utterances = db.get_utterances(&session_id).map_err(|e| e.to_string())?;
    serde_json::to_value(&utterances).map_err(|e| e.to_string())
}

/// Get transcript utterances added after a given id (exclusive). Used for incremental live-poll.
#[tauri::command]
pub async fn get_transcript_since(
    session_id: String,
    after_id: i64,
) -> Result<serde_json::Value, String> {
    let db = shared_db()?;
    let utterances = db
        .get_utterances_since(&session_id, after_id)
        .map_err(|e| e.to_string())?;
    serde_json::to_value(&utterances).map_err(|e| e.to_string())
}

/// Search utterances across all sessions.
#[tauri::command]
pub async fn search_utterances(query: String) -> Result<serde_json::Value, String> {
    let db = shared_db()?;
    let results = db.search_utterances(&query).map_err(|e| e.to_string())?;
    serde_json::to_value(&results).map_err(|e| e.to_string())
}

/// Rename a speaker within a session — updates every utterance whose speaker
/// exactly matches `old_speaker`. The old name was wrong, so a saved voice it
/// taught in this session forgets it. Says whether the new name can be remembered.
#[tauri::command]
pub async fn rename_speaker_in_session(
    session_id: String,
    old_speaker: String,
    new_speaker: String,
) -> Result<serde_json::Value, String> {
    let new_speaker = new_speaker.trim().to_string();
    if new_speaker.is_empty() {
        return Err("Speaker name cannot be empty".into());
    }
    let db = shared_db()?;
    let outcome = gravai_intelligence::diarization::voices::rename_session_speaker(
        &db,
        &session_id,
        &old_speaker,
        &new_speaker,
    )
    .map_err(|e| e.to_string())?;
    serde_json::to_value(&outcome).map_err(|e| e.to_string())
}

/// Reassign automatic Remote labels from the voice vectors stored during the recording.
fn refine_remote_speakers(session_id: &str, max_speakers: u8, event_bus: &gravai_core::EventBus) {
    let db = match shared_db() {
        Ok(db) => db,
        Err(error) => {
            warn!("Speaker relabel skipped: {error}");
            return;
        }
    };
    let rows = match db.speaker_embeddings_for_session(session_id) {
        Ok(rows) => rows,
        Err(error) => {
            warn!("Speaker relabel skipped: {error}");
            return;
        }
    };
    if rows.is_empty() {
        return;
    }
    let samples: Vec<gravai_intelligence::EmbeddingSample> = rows
        .iter()
        .map(|row| gravai_intelligence::EmbeddingSample {
            utterance_id: row.utterance_id,
            embedding: row.embedding.clone(),
            locked_name: row.locked.then(|| row.speaker.clone()).flatten(),
            start_ms: row.start_ms,
        })
        .collect();
    let assignments =
        gravai_intelligence::cluster_speaker_embeddings(&samples, max_speakers as usize);
    let mut changed = Vec::new();
    for assignment in assignments {
        let current = rows
            .iter()
            .find(|row| row.utterance_id == assignment.utterance_id)
            .and_then(|row| row.speaker.as_deref());
        if current == Some(assignment.speaker.as_str()) {
            continue;
        }
        if let Err(error) =
            db.update_utterance_speaker(assignment.utterance_id, &assignment.speaker)
        {
            warn!(
                "Could not relabel utterance {}: {error}",
                assignment.utterance_id
            );
            continue;
        }
        changed.push(assignment.utterance_id);
    }
    if changed.is_empty() {
        return;
    }
    info!(
        "Relabeled {} remote lines in session {session_id}",
        changed.len()
    );
    event_bus.publish(GravaiEvent::SpeakersRefined {
        session_id: session_id.to_string(),
        utterance_ids: changed,
    });
}

/// Return distinct speaker names from all sessions for autocomplete suggestions.
#[tauri::command]
pub async fn get_speaker_suggestions() -> Result<serde_json::Value, String> {
    let db = shared_db()?;
    let speakers = db.get_distinct_speakers().map_err(|e| e.to_string())?;
    serde_json::to_value(&speakers).map_err(|e| e.to_string())
}

/// List all past sessions.
#[tauri::command]
pub async fn list_sessions() -> Result<serde_json::Value, String> {
    let db = shared_db()?;
    let sessions = db.list_sessions().map_err(|e| e.to_string())?;
    serde_json::to_value(&sessions).map_err(|e| e.to_string())
}

/// Detect running meeting apps.
#[tauri::command]
pub async fn detect_meetings() -> Result<serde_json::Value, String> {
    let meetings = gravai_meeting::detector::detect_meeting_apps();
    serde_json::to_value(&meetings).map_err(|e| e.to_string())
}

/// Apply meeting-start automations for calls already in progress.
///
/// The detector emits those events during startup, often before the window
/// is listening, so a Zoom that is already open would not start a recording.
#[tauri::command]
pub async fn sync_meeting_automations(
    app: tauri::AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    let recording = state
        .session
        .read()
        .await
        .as_ref()
        .is_some_and(|session| session.is_active());
    if recording {
        return Ok(());
    }
    let store = gravai_config::automations::AutomationStore::load();
    for meeting in gravai_meeting::detector::detect_meeting_apps() {
        let runs: Vec<_> = store
            .meeting_start_automations(&meeting.app_name)
            .into_iter()
            .cloned()
            .collect();
        crate::fire_automations(&app, &runs, false, "");
    }
    Ok(())
}

/// Run session-ended automations. Also honors the export setting on the
/// active config, which is the same markdown write.
pub fn run_session_ended_automations(session_id: &str) {
    use gravai_config::automations::{AutomationAction, AutomationStore, AutomationTrigger};

    let store = AutomationStore::load();
    let export_rules: Vec<_> = store
        .automations
        .values()
        .filter(|automation| {
            automation.enabled
                && automation.trigger == AutomationTrigger::SessionEnded
                && automation.conditions_hold(false)
                && automation.actions.iter().any(|action| {
                    matches!(
                        action,
                        AutomationAction::RunExport { format } if format == "markdown"
                    )
                })
        })
        .cloned()
        .collect();
    let config_wants_export = gravai_config::load_config().export.auto_export_transcript;
    if export_rules.is_empty() && !config_wants_export {
        return;
    }
    match export_session_markdown(session_id) {
        Ok(path) => info!("Exported transcript to {}", path.display()),
        Err(err) => {
            info!("Transcript export skipped: {err}");
            return;
        }
    }
    for automation in &export_rules {
        let mut store = AutomationStore::load();
        store.record_run(&automation.id);
        let _ = store.save();
    }
}

fn export_session_markdown(session_id: &str) -> Result<std::path::PathBuf, String> {
    let db = shared_db()?;
    let utterances = db.get_utterances(session_id).map_err(|e| e.to_string())?;
    if utterances.is_empty() {
        return Err("no transcript yet".into());
    }
    let config = gravai_config::load_config();
    std::fs::create_dir_all(config.export.transcript_dir()).map_err(|e| e.to_string())?;
    let bookmarks = db.list_bookmarks(session_id).unwrap_or_default();
    let session = db.get_session(session_id).ok().flatten();
    let data = gravai_export::ExportData {
        session_id: session_id.to_string(),
        title: session.as_ref().and_then(|row| row.title.clone()),
        started_at: utterances[0].timestamp.clone(),
        ended_at: session.as_ref().and_then(|row| row.ended_at.clone()),
        duration_seconds: session.as_ref().and_then(|row| row.duration_seconds),
        meeting_app: session.as_ref().and_then(|row| row.meeting_app.clone()),
        utterances: utterances
            .iter()
            .map(|utterance| gravai_export::ExportUtterance {
                timestamp: utterance.timestamp.clone(),
                source: utterance.source.clone(),
                speaker: utterance.speaker.clone(),
                text: utterance.text.clone(),
            })
            .collect(),
        bookmarks: bookmarks
            .iter()
            .map(|bookmark| gravai_export::ExportBookmark {
                offset_ms: bookmark.offset_ms,
                note: bookmark.note.clone(),
            })
            .collect(),
        summary: None,
    };
    let markdown =
        gravai_export::markdown::export_markdown(&data, &gravai_export::ExportOptions::default());
    let path = config.export.markdown_path(session_id);
    std::fs::write(&path, markdown).map_err(|e| e.to_string())?;
    Ok(path)
}

/// Absolute path of a session's Markdown transcript. The file is rewritten
/// from the saved transcript first, so the path is valid and current even
/// when the real-time save has not caught up with the last utterances.
#[tauri::command]
pub async fn get_session_markdown_path(session_id: String) -> Result<String, String> {
    let path = export_session_markdown(&session_id)?;
    Ok(path.to_string_lossy().into_owned())
}

/// Rename a session — updates the `title` column in the sessions table.
#[tauri::command]
pub async fn rename_session(session_id: String, title: String) -> Result<(), String> {
    let title = title.trim().to_string();
    let db = shared_db()?;
    db.rename_session(&session_id, &title)
        .map_err(|e| e.to_string())
}

/// One-per-session actor that owns the correction batch + debounce timer.
/// Receives utterance ids on an unbounded channel; fires a correction task
/// when the batch fills OR when `debounce_secs` elapse with no new ids.
/// Replaces the previous per-utterance `tokio::spawn(debounce)` storm.
async fn run_correction_actor(
    mut rx: tokio::sync::mpsc::UnboundedReceiver<i64>,
    provider: Arc<gravai_intelligence::TranscriptCorrectionProvider>,
    event_bus: gravai_core::EventBus,
    session_id: String,
    batch_size: usize,
    debounce_secs: u64,
    timeout_secs: u64,
) {
    let mut pending: Vec<i64> = Vec::new();
    let debounce = std::time::Duration::from_secs(debounce_secs);

    loop {
        if pending.is_empty() {
            // Idle — block on the next id (no timer running).
            match rx.recv().await {
                Some(id) => pending.push(id),
                None => return,
            }
            if pending.len() >= batch_size {
                let batch = std::mem::take(&mut pending);
                spawn_correction(
                    batch,
                    provider.clone(),
                    event_bus.clone(),
                    session_id.clone(),
                    timeout_secs,
                );
            }
        } else {
            // Have pending ids — race the next id against the debounce timer.
            let sleep = tokio::time::sleep(debounce);
            tokio::select! {
                maybe_id = rx.recv() => {
                    match maybe_id {
                        Some(id) => {
                            pending.push(id);
                            if pending.len() >= batch_size {
                                let batch = std::mem::take(&mut pending);
                                spawn_correction(
                                    batch,
                                    provider.clone(),
                                    event_bus.clone(),
                                    session_id.clone(),
                                    timeout_secs,
                                );
                            }
                        }
                        None => {
                            // Sender dropped — flush and exit.
                            let batch = std::mem::take(&mut pending);
                            spawn_correction(
                                batch,
                                provider.clone(),
                                event_bus.clone(),
                                session_id.clone(),
                                timeout_secs,
                            );
                            return;
                        }
                    }
                }
                _ = sleep => {
                    let batch = std::mem::take(&mut pending);
                    spawn_correction(
                        batch,
                        provider.clone(),
                        event_bus.clone(),
                        session_id.clone(),
                        timeout_secs,
                    );
                }
            }
        }
    }
}

fn spawn_correction(
    batch: Vec<i64>,
    provider: Arc<gravai_intelligence::TranscriptCorrectionProvider>,
    event_bus: gravai_core::EventBus,
    session_id: String,
    timeout_secs: u64,
) {
    if batch.is_empty() {
        return;
    }
    tokio::spawn(async move {
        run_correction_task(batch, provider, event_bus, session_id, timeout_secs).await;
    });
}

/// Async task that corrects a batch of utterances via LLM and updates the DB.
/// Wraps `provider.correct(...)` in a timeout so a hung LLM never pins tasks.
async fn run_correction_task(
    utterance_ids: Vec<i64>,
    provider: Arc<gravai_intelligence::TranscriptCorrectionProvider>,
    event_bus: gravai_core::EventBus,
    session_id: String,
    timeout_secs: u64,
) {
    use tracing::{info, warn};

    let db = match shared_db() {
        Ok(db) => db,
        Err(e) => {
            warn!("Correction: shared_db unavailable: {e}");
            return;
        }
    };

    // Mark utterances as pending.
    let _ = db.mark_utterances_correction_pending(&utterance_ids);

    // Load knowledge entries and utterance records.
    let knowledge = db.list_knowledge_entries(true).unwrap_or_default();
    let utterances = db.get_utterances_by_ids(&utterance_ids).unwrap_or_default();

    if utterances.is_empty() {
        return;
    }

    info!(
        "Running correction on {} utterances (session {})",
        utterances.len(),
        session_id
    );

    let correct_fut = provider.correct(&utterances, &knowledge);
    let timeout = std::time::Duration::from_secs(timeout_secs.max(1));
    let result = tokio::time::timeout(timeout, correct_fut).await;

    match result {
        Ok(Ok(corrections)) => {
            // Resolve every utterance in the batch. Ids the LLM echoed back get
            // their corrected text; ids it omitted (very common with chatty
            // models like Gemma) are marked `done` with the original text so
            // they don't stay `pending` forever.
            let mut corrected_ids = Vec::new();
            for utt in &utterances {
                let corrected_text = corrections
                    .get(&utt.id)
                    .cloned()
                    .unwrap_or_else(|| utt.text.clone());
                let _ = db.update_utterance_correction(
                    utt.id,
                    &corrected_text,
                    &provider.provider_name,
                    "done",
                );
                corrected_ids.push(utt.id);
            }
            if !corrected_ids.is_empty() {
                event_bus.publish(gravai_core::GravaiEvent::TranscriptCorrected {
                    session_id,
                    utterance_ids: corrected_ids,
                });
            }
        }
        Ok(Err(e)) => {
            warn!("Correction task failed: {e}");
            for id in &utterance_ids {
                let _ = db.mark_utterance_correction_error(*id, &provider.provider_name);
            }
        }
        Err(_elapsed) => {
            warn!(
                "Correction task timed out after {}s on batch of {} utterances",
                timeout.as_secs(),
                utterance_ids.len()
            );
            for id in &utterance_ids {
                let _ = db.mark_utterance_correction_error(*id, &provider.provider_name);
            }
        }
    }
}

/// Record audio chunks from a receiver to a named track file.
async fn record_track(
    mut rx: mpsc::Receiver<AudioChunk>,
    recorder: Arc<std::sync::Mutex<MultiTrackRecorder>>,
    track_name: &str,
) {
    while let Some(chunk) = rx.recv().await {
        let mut rec = recorder.lock().unwrap();
        if let Err(e) = rec.write_track(track_name, &chunk) {
            error!("Write track {track_name}: {e}");
        }
    }
}
