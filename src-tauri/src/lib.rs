//! Gravai Tauri application — thin glue layer between core crates and the UI.

mod captions;
mod commands;
mod shortcuts;
mod ui_ready;
#[cfg(target_os = "macos")]
mod webview_config;

use gravai_config::load_config;
use gravai_core::{AppState, GravaiEvent};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tauri::Emitter;
use tauri::Manager;

/// Build a 22×22 RGBA waveform icon for the macOS menu bar.
///
/// Produces black pixels on a transparent background — `icon_as_template(true)`
/// then lets macOS invert it automatically for dark/light menu bars.
/// Five vertical bars of varying height form a classic audio waveform shape.
fn make_tray_icon() -> tauri::image::Image<'static> {
    const W: usize = 22;
    const H: usize = 22;
    let mut px = vec![0u8; W * H * 4]; // all transparent

    // (x_start, bar_width, bar_height) — centred vertically
    let bars: &[(usize, usize, usize)] =
        &[(1, 3, 6), (5, 3, 12), (9, 3, 18), (13, 3, 12), (17, 3, 6)];

    for &(bx, bw, bh) in bars {
        let top = (H - bh) / 2;
        for y in top..top + bh {
            for x in bx..bx + bw {
                let i = (y * W + x) * 4;
                px[i] = 0;
                px[i + 1] = 0;
                px[i + 2] = 0;
                px[i + 3] = 255;
            }
        }
    }

    tauri::image::Image::new_owned(px, W as u32, H as u32)
}

/// Apply `edit` to the live config and save it, so the next recording uses it.
async fn apply_to_live_config(
    handle: &tauri::AppHandle,
    edit: impl FnOnce(&mut gravai_config::AppConfig),
) {
    let Some(state) = handle.try_state::<Arc<AppState>>() else {
        return;
    };
    let mut config = state.config.write().await;
    edit(&mut config);
    if let Err(err) = gravai_config::save_config(&config) {
        tracing::warn!("Automation: could not save config: {err}");
    }
    let _ = handle.emit("gravai:config-changed", ());
}

/// Execute a list of automation actions by emitting events to the frontend.
/// `currently_recording` is the live recording state at the time of the call.
///
/// Runs on the async runtime, in order, so an apply action has written the
/// config before a following StartRecording reaches the window.
pub(crate) fn run_automation_actions(
    handle: &tauri::AppHandle,
    // Short noun-phrase shown in the auto-stop countdown banner (e.g.
    // "Zoom meeting ended"). Only used by the `StopRecording` action.
    reason: &str,
    actions: &[gravai_config::automations::AutomationAction],
    currently_recording: bool,
) {
    let handle = handle.clone();
    let reason = reason.to_string();
    let actions = actions.to_vec();
    tauri::async_runtime::spawn(async move {
        execute_automation_actions(&handle, &reason, &actions, currently_recording).await;
    });
}

async fn execute_automation_actions(
    handle: &tauri::AppHandle,
    reason: &str,
    actions: &[gravai_config::automations::AutomationAction],
    currently_recording: bool,
) {
    use gravai_config::automations::AutomationAction;
    for action in actions {
        match action {
            AutomationAction::StartRecording => {
                if !currently_recording {
                    tracing::info!("Automation: starting recording");
                    let _ = handle.emit("gravai:automation-start", ());
                }
            }
            AutomationAction::StopRecording => {
                if currently_recording {
                    // Don't stop immediately — start a cancellable countdown so
                    // the user can intervene before the recording ends.
                    tracing::info!("Automation: arming auto-stop countdown");
                    let _ = handle.emit(
                        "gravai:auto-stop-countdown",
                        serde_json::json!({
                            "reason": reason,
                            // Zoom (and any other meeting-end automation) waits
                            // 10s so the user can keep the recording. Silence
                            // uses its own 60s countdown.
                            "seconds": 10,
                        }),
                    );
                }
            }
            AutomationAction::ShowNotification { message } => {
                #[cfg(target_os = "macos")]
                {
                    use tauri_plugin_notification::NotificationExt;
                    let _ = handle
                        .notification()
                        .builder()
                        .title("Gravai Automation")
                        .body(message)
                        .show();
                }
            }
            AutomationAction::ApplySetup { setup_id } => {
                // Runs before StartRecording, which reads the live config.
                let snapshot = match handle.try_state::<Arc<AppState>>() {
                    Some(state) => {
                        let config = state.config.read().await;
                        gravai_config::setups::SetupStore::load(&config)
                            .get(setup_id)
                            .map(|s| s.snapshot.clone())
                    }
                    None => None,
                };
                match snapshot {
                    Some(snapshot) => {
                        apply_to_live_config(handle, |c| snapshot.apply_to(c)).await;
                        tracing::info!("Automation: applied setup {setup_id}");
                    }
                    None => tracing::warn!("Automation: setup '{setup_id}' not found"),
                }
            }
            // Other actions (RunExport) are handled by the frontend
            _ => {
                let _ = handle.emit(
                    "gravai:automation-action",
                    serde_json::to_value(action).ok(),
                );
            }
        }
    }
}

fn mark_automation_ran(id: &str) {
    let mut store = gravai_config::automations::AutomationStore::load();
    store.record_run(id);
    let _ = store.save();
}

pub(crate) fn fire_automations(
    handle: &tauri::AppHandle,
    automations: &[gravai_config::automations::Automation],
    recording: bool,
    stop_reason: &str,
) {
    use gravai_config::automations::AutomationAction;
    for automation in automations {
        if !automation.conditions_hold(recording) {
            continue;
        }
        let reason = if automation
            .actions
            .iter()
            .any(|action| matches!(action, AutomationAction::StopRecording))
        {
            stop_reason
        } else {
            automation.name.as_str()
        };
        run_automation_actions(handle, reason, &automation.actions, recording);
        mark_automation_ran(&automation.id);
    }
}

/// Native notification for an audio source problem.
fn notify_source_warning(handle: &tauri::AppHandle, message: &str) {
    #[cfg(target_os = "macos")]
    {
        use tauri_plugin_notification::NotificationExt;
        let _ = handle
            .notification()
            .builder()
            .title("Gravai — Audio source problem")
            .body(message)
            .show();
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (handle, message);
}

fn emit_source_cleared(handle: &tauri::AppHandle, sources: &[&str]) {
    for source in sources {
        let _ = handle.emit(
            "gravai:source-warning-cleared",
            serde_json::json!({ "source": source }),
        );
    }
}

/// Holds dynamic tray menu item references so the event bridge can update them.
struct TrayItems {
    start: tauri::menu::MenuItem<tauri::Wry>,
    stop: tauri::menu::MenuItem<tauri::Wry>,
    status: tauri::menu::MenuItem<tauri::Wry>,
}
type TrayItemsState = Arc<std::sync::Mutex<TrayItems>>;

/// Passed by the launch agent, so a login launch can open the window the way
/// `startup.window` says while a launch by the user always shows it.
const OPENED_AT_LOGIN_ARG: &str = "--opened-at-login";

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Initialize logging
    gravai_core::logging::init_logging();
    gravai_core::perf::init();
    tracing::info!("Gravai starting up");

    // Load config. Fold in any active profile/preset first, so every copy
    // below sees the values the next recording will use.
    let mut config = load_config();
    gravai_config::migrate_active_bundles(&mut config);
    // First launch after setups: turn presets and profiles into setups.
    let _ = gravai_config::setups::SetupStore::load(&config);

    // Preflight checks touch Core Audio, so they wait for the page to draw
    // (see `ui_ready`). The page runs them itself when it draws; this pass
    // only covers a window that never loads.
    let preflight_config = config.clone();
    tauri::async_runtime::spawn(async move {
        if !ui_ready::wait().await {
            let _ = tokio::task::spawn_blocking(move || {
                gravai_core::preflight::run_preflight_checks(&preflight_config);
            })
            .await;
        }
    });

    // Ensure data directories exist
    let _ = std::fs::create_dir_all(gravai_config::data_dir());
    let _ = std::fs::create_dir_all(gravai_config::sessions_dir());
    let _ = std::fs::create_dir_all(gravai_config::models_dir());

    // Download required models in background (non-blocking)
    let model_config = config.clone();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime for model download");
        rt.block_on(gravai_models::ensure_models(&model_config));
    });

    // Create shared app state
    let app_state = Arc::new(AppState::new(config.clone()));

    // Clone event bus for setup closure
    let event_bus = app_state.event_bus.clone();

    // Register the event bus with the local LLM engine so it can publish
    // `LlmStatus` events during model load/swap.
    gravai_intelligence::local_engine::set_event_bus(event_bus.clone());

    // ── Background meeting detection loop ────────────────────────────────
    // Publishes GravaiEvent::MeetingDetected / MeetingEnded to the event bus,
    // which the event bridge picks up and uses to fire automations.
    {
        let meeting_bus = app_state.event_bus.clone();
        let meeting_config = config.features.meeting_detection.clone();
        let meeting_state = app_state.clone();
        let active = Arc::new(std::sync::atomic::AtomicBool::new(true));
        tauri::async_runtime::spawn(async move {
            // Its microphone scan uses Core Audio: let the page draw first.
            ui_ready::wait().await;
            gravai_meeting::detector::run_detection_loop(
                move || {
                    let meeting_state = meeting_state.clone();
                    async move {
                        meeting_state
                            .config
                            .read()
                            .await
                            .features
                            .meeting_detection
                            .enabled
                    }
                },
                meeting_config,
                meeting_bus,
                active,
            )
            .await;
        });
    }

    // Auto-check for updates once on launch (5 s delay so window is ready)
    let auto_check_updates = config.updates.auto_check;

    let startup_window = if std::env::args().any(|arg| arg == OPENED_AT_LOGIN_ARG) {
        config.startup.window
    } else {
        gravai_config::StartupWindow::Window
    };

    tauri::Builder::default()
        .manage(std::sync::Mutex::new(captions::Captions::default()))
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_notification::init())
        // Visibility is left out: the window starts hidden (tauri.conf.json)
        // and setup decides whether to show it.
        .plugin(
            tauri_plugin_window_state::Builder::default()
                .with_state_flags(
                    tauri_plugin_window_state::StateFlags::all()
                        - tauri_plugin_window_state::StateFlags::VISIBLE,
                )
                .build(),
        )
        .plugin(
            tauri_plugin_autostart::Builder::new()
                .arg(OPENED_AT_LOGIN_ARG)
                .build(),
        )
        .plugin(tauri_plugin_updater::Builder::default().build())
        .plugin(shortcuts::plugin())
        .manage(app_state)
        .setup(move |app| {
            // The main window has `create: false` in tauri.conf.json so it can
            // be built here with Gravai's WebKit settings (webview_config.rs).
            {
                let window_config = app
                    .config()
                    .app
                    .windows
                    .iter()
                    .find(|w| w.label == "main")
                    .cloned()
                    .ok_or("tauri.conf.json has no \"main\" window")?;
                let builder = tauri::WebviewWindowBuilder::from_config(app.handle(), &window_config)?;
                #[cfg(target_os = "macos")]
                let builder = match webview_config::gravai_configuration() {
                    Some(config) => builder.with_webview_configuration(config),
                    None => builder,
                };
                builder.build()?;
            }
            if let Err(e) = shortcuts::register(
                app.handle(),
                &gravai_config::shortcuts::ShortcutStore::load(),
            ) {
                tracing::warn!("Shortcuts: {e}");
            }
            // ── System Tray ──────────────────────────────────────────────
            {
                use tauri::menu::{MenuBuilder, MenuItemBuilder, PredefinedMenuItem};
                use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

                let show_item     = MenuItemBuilder::with_id("show",   "Show Gravai").build(app)?;
                let status_item   = MenuItemBuilder::with_id("status", "◉  Idle").enabled(false).build(app)?;
                let start_item    = MenuItemBuilder::with_id("start",  "⏺  Start Recording").enabled(true).build(app)?;
                let stop_item     = MenuItemBuilder::with_id("stop",   "⏹  Stop Recording").enabled(false).build(app)?;
                let recording_tab = MenuItemBuilder::with_id("go_rec", "Open Recording Tab").build(app)?;
                let settings_tab    = MenuItemBuilder::with_id("go_settings", "Open Settings").build(app)?;
                let quit_item     = MenuItemBuilder::with_id("quit",   "Quit Gravai").build(app)?;
                let sep1 = PredefinedMenuItem::separator(app)?;
                let sep2 = PredefinedMenuItem::separator(app)?;
                let sep3 = PredefinedMenuItem::separator(app)?;

                let menu = MenuBuilder::new(app)
                    .item(&show_item)
                    .item(&sep1)
                    .item(&status_item)
                    .item(&start_item)
                    .item(&stop_item)
                    .item(&sep2)
                    .item(&recording_tab)
                    .item(&settings_tab)
                    .item(&sep3)
                    .item(&quit_item)
                    .build()?;


                let handle_for_tray_click = app.handle().clone();
                let handle_for_menu = app.handle().clone();

                TrayIconBuilder::with_id("gravai-tray")
                    .icon(make_tray_icon())
                    .icon_as_template(true)
                    .menu(&menu)
                    .show_menu_on_left_click(false)
                    .tooltip("Gravai")
                    .on_tray_icon_event(move |_tray, event| {
                        if let TrayIconEvent::Click {
                            button: MouseButton::Left,
                            button_state: MouseButtonState::Up,
                            ..
                        } = event
                        {
                            if let Some(win) = handle_for_tray_click.get_webview_window("main") {
                                let _ = win.show();
                                let _ = win.set_focus();
                            }
                        }
                    })
                    .on_menu_event(move |app, event| {
                        match event.id().as_ref() {
                            "show" => {
                                if let Some(win) = app.get_webview_window("main") {
                                    let _ = win.show();
                                    let _ = win.set_focus();
                                }
                            }
                            "start" => {
                                // Optimistically update tray before session starts
                                if let Some(items) = app.try_state::<TrayItemsState>() {
                                    if let Ok(t) = items.lock() {
                                        let _ = t.start.set_enabled(false);
                                        let _ = t.status.set_text("⏳  Starting...");
                                    }
                                }
                                if let Some(win) = app.get_webview_window("main") {
                                    let _ = win.show();
                                    let _ = win.set_focus();
                                    let _ = win.emit("gravai:automation-start", ());
                                }
                            }
                            "stop" => {
                                // Optimistically update tray before session stops
                                if let Some(items) = app.try_state::<TrayItemsState>() {
                                    if let Ok(t) = items.lock() {
                                        let _ = t.stop.set_enabled(false);
                                        let _ = t.status.set_text("⏳  Stopping...");
                                    }
                                }
                                if let Some(win) = app.get_webview_window("main") {
                                    let _ = win.emit("gravai:stop-session", ());
                                }
                            }
                            "go_rec" => {
                                if let Some(win) = app.get_webview_window("main") {
                                    let _ = win.show();
                                    let _ = win.set_focus();
                                    let _ = win.emit("gravai:navigate", "recording");
                                }
                            }
                            "go_settings" => {
                                if let Some(win) = app.get_webview_window("main") {
                                    let _ = win.show();
                                    let _ = win.set_focus();
                                    let _ = win.emit("gravai:navigate", "settings");
                                }
                            }
                            "quit" => {
                                use tauri_plugin_dialog::DialogExt;
                                let app_handle = handle_for_menu.clone();
                                let state = app_handle.state::<Arc<AppState>>();
                                let state_clone = state.inner().clone();
                                tauri::async_runtime::spawn(async move {
                                    let is_recording = {
                                        let session = state_clone.session.read().await;
                                        session.as_ref().map(|s| s.is_active()).unwrap_or(false)
                                    };
                                    if is_recording {
                                        app_handle.dialog()
                                            .message("A recording is in progress. Quitting will stop it. Are you sure?")
                                            .title("Quit Gravai?")
                                            .kind(tauri_plugin_dialog::MessageDialogKind::Warning)
                                            .buttons(tauri_plugin_dialog::MessageDialogButtons::OkCancel)
                                            .show(move |confirmed| {
                                                if confirmed { app_handle.exit(0); }
                                            });
                                    } else {
                                        app_handle.exit(0);
                                    }
                                });
                            }
                            _ => {}
                        }
                    })
                    .build(app)?;

                // Bundle menu items into managed state for dynamic updates
                let tray_items: TrayItemsState = Arc::new(std::sync::Mutex::new(TrayItems { start: start_item, stop: stop_item, status: status_item }));
                app.manage(tray_items);
            }

            captions::configure(app.handle(), &config.live_captions)?;
            // Startup + daily while open. Each pass skips active recordings and
            // reads policies from session snapshots, never from the selected setup.
            let retention_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    match commands::run_retention_now(retention_handle.clone()).await {
                        Ok(report) => { let _ = retention_handle.emit("gravai:retention", &report); }
                        Err(error) => tracing::info!("Retention deferred: {error}"),
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(86400)).await;
                }
            });

            // ── Clamp restored window size to current monitor ─────────────
            //
            // `tauri_plugin_window_state` restores the previously saved size,
            // which can be larger than the current screen (e.g. it was last
            // used on a bigger external display). Shrink it to fit the active
            // monitor's work area so the window never starts off-screen.
            if let Some(main_window) = app.get_webview_window("main") {
                if let Ok(Some(monitor)) = main_window.current_monitor() {
                    let work = monitor.work_area();
                    if let Ok(size) = main_window.outer_size() {
                        let max_w = work.size.width;
                        let max_h = work.size.height;
                        if size.width > max_w || size.height > max_h {
                            let new_w = size.width.min(max_w);
                            let new_h = size.height.min(max_h);
                            let _ = main_window
                                .set_size(tauri::PhysicalSize::new(new_w, new_h));
                            let _ = main_window.center();
                        }
                    }
                }
            }

            // ── Initial window ────────────────────────────────────────────
            if let Some(main_window) = app.get_webview_window("main") {
                use gravai_config::StartupWindow;
                match startup_window {
                    StartupWindow::Window => {
                        let _ = main_window.show();
                        let _ = main_window.set_focus();
                    }
                    StartupWindow::Minimized => {
                        let _ = main_window.show();
                        let _ = main_window.minimize();
                    }
                    StartupWindow::MenuBar => {}
                }
            }

            // ── Close-to-tray ─────────────────────────────────────────────
            if let Some(main_window) = app.get_webview_window("main") {
                let win_clone = main_window.clone();
                main_window.on_window_event(move |event| {
                    if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                        api.prevent_close();
                        let _ = win_clone.hide();
                    }
                });
            }

            // ── Event Bridge → Frontend + Tray state ─────────────────────
            let handle = app.handle().clone();
            let mut rx = event_bus.subscribe();

            // ── Silence monitoring ──────────────────────────────────────
            //
            // When *both* microphone and system audio have been active and
            // are now silent for 30 s, we emit a `gravai:silence-countdown`
            // start signal. The frontend then runs a 60 s cancellable
            // countdown and auto-stops the recording if it elapses. As soon
            // as audio resumes on either source we emit a cancel signal.
            // A muted mic alone does not arm the countdown while system audio
            // is still present (both sources must have been active first).
            #[derive(Default)]
            struct SourceSilenceState {
                last_audio_time: Option<std::time::Instant>,
                has_been_active: bool,
            }

            const COMBINED_SILENCE_SOURCES: [&str; 2] = ["microphone", "system_audio"];

            fn combined_silence_elapsed(
                map: &std::collections::HashMap<String, SourceSilenceState>,
                threshold_secs: u64,
            ) -> Option<u64> {
                let mut min_elapsed: Option<u64> = None;
                for source in COMBINED_SILENCE_SOURCES {
                    let state = map.get(source)?;
                    if !state.has_been_active {
                        return None;
                    }
                    let t = state.last_audio_time?;
                    let elapsed = t.elapsed().as_secs();
                    if elapsed < threshold_secs {
                        return None;
                    }
                    min_elapsed = Some(min_elapsed.map_or(elapsed, |m| m.min(elapsed)));
                }
                min_elapsed
            }

            let is_recording = Arc::new(AtomicBool::new(false));
            // Set true once the 30 s combined-silence countdown is armed; reset
            // when audio resumes (or the session restarts). Prevents re-arming
            // until audio is heard again, so the user is never nagged twice.
            let countdown_active = Arc::new(AtomicBool::new(false));
            let per_source: Arc<std::sync::Mutex<std::collections::HashMap<String, SourceSilenceState>>> =
                Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));

            let is_recording_silence = is_recording.clone();
            let countdown_active_for_task = countdown_active.clone();
            let per_source_for_task = per_source.clone();
            let handle_for_silence = handle.clone();

            // Silence monitor task — checks every 2s
            tauri::async_runtime::spawn(async move {
                let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(2));
                loop {
                    interval.tick().await;
                    if !is_recording_silence.load(Ordering::Relaxed) {
                        continue;
                    }

                    // Combined silence: mic and system both active before, both
                    // silent for 30+ s. Arm the cancellable auto-stop countdown,
                    // but only if the "silence auto-stop" automation is enabled.
                    if !countdown_active_for_task.load(Ordering::Relaxed) {
                        let map = per_source_for_task.lock().unwrap();
                        if let Some(elapsed) = combined_silence_elapsed(&map, 30) {
                            drop(map);
                            // Gate on the automation toggle. When enabled this
                            // loads once per arming (we set `countdown_active`
                            // below and stop re-entering); when disabled it
                            // re-reads each tick during sustained silence — the
                            // rare non-default case, so acceptable.
                            let enabled = !gravai_config::automations::AutomationStore::load()
                                .find_by_trigger(
                                    &gravai_config::automations::AutomationTrigger::AudioSilent,
                                )
                                .is_empty();
                            if !enabled {
                                continue;
                            }
                            countdown_active_for_task.store(true, Ordering::Relaxed);
                            mark_automation_ran("silence-auto-stop");
                            let _ = handle_for_silence.emit(
                                "gravai:silence-countdown",
                                serde_json::json!({
                                    "active": true,
                                    "elapsed": elapsed,
                                }),
                            );
                            #[cfg(target_os = "macos")]
                            {
                                use tauri_plugin_notification::NotificationExt;
                                let _ = handle_for_silence
                                    .notification()
                                    .builder()
                                    .title("Gravai — Mic and system silent")
                                    .body(
                                        "No audio for 30s. Recording will auto-stop \
                                         in 1 minute unless audio resumes.",
                                    )
                                    .show();
                            }
                        }
                    }
                }
            });

            // ── Source health check ─────────────────────────────────────
            //
            // The decision logic lives in `gravai_config::source_check`. The
            // bridge below feeds it volume levels; this task advances it once
            // per second of recording and shows what it reports, using the
            // audio settings the running session started with.
            let source_health = Arc::new(std::sync::Mutex::new(
                gravai_config::source_check::SourceHealth::default(),
            ));
            let is_recording_health = is_recording.clone();
            let source_health_for_task = source_health.clone();
            let handle_for_health = handle.clone();
            tauri::async_runtime::spawn(async move {
                let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(1));
                loop {
                    interval.tick().await;
                    if !is_recording_health.load(Ordering::Relaxed) {
                        // Between recordings, or paused: the window does not run.
                        // The bridge resets the check when a recording ends.
                        continue;
                    }
                    let Some(state) = handle_for_health.try_state::<Arc<AppState>>() else {
                        continue;
                    };
                    let Some(audio) = state
                        .session
                        .read()
                        .await
                        .as_ref()
                        .map(|session| session.config.audio.clone())
                    else {
                        continue;
                    };
                    let update = source_health_for_task.lock().unwrap().tick(&audio);
                    for warning in &update.raised {
                        let _ = handle_for_health.emit("gravai:source-warning", warning);
                        notify_source_warning(&handle_for_health, &warning.message);
                    }
                    emit_source_cleared(&handle_for_health, &update.cleared);
                }
            });

            // Main event bridge loop
            let handle_for_reset = handle.clone();
            tauri::async_runtime::spawn(async move {
                // Session the source check is running for.
                let mut checked_session: Option<String> = None;
                loop {
                    match rx.recv().await {
                        Ok(event) => {
                            captions::event(&handle, &event);
                            let (event_name, payload) = match &event {
                                GravaiEvent::VolumeLevel { source, db } => {
                                    // -50 dB chosen as a generous threshold:
                                    // higher than typical room noise (~-60 dB)
                                    // but well below normal speech (~-20 dB)
                                    // and especially below pure digital silence
                                    // (-91 dB) which is what SCK delivers when
                                    // the captured app stops playing.
                                    source_health
                                        .lock()
                                        .unwrap()
                                        .record_level(source, *db);
                                    if *db > gravai_config::source_check::AUDIBLE_DB {
                                        let now = std::time::Instant::now();
                                        // Per-source silence reset
                                        let mut map = per_source.lock().unwrap();
                                        let entry = map
                                            .entry(source.clone())
                                            .or_default();
                                        entry.last_audio_time = Some(now);
                                        entry.has_been_active = true;
                                        drop(map);
                                        // Audio resumed — disarm the auto-stop
                                        // countdown if it was running.
                                        if countdown_active.swap(false, Ordering::Relaxed) {
                                            let _ = handle.emit(
                                                "gravai:silence-countdown",
                                                serde_json::json!({ "active": false }),
                                            );
                                        }
                                    } else {
                                        // Even silent samples count as "the
                                        // source exists" — we just don't
                                        // refresh `last_audio_time`. This lets
                                        // us tell the difference between "not
                                        // configured" and "configured but
                                        // silent" without a separate signal.
                                        let mut map = per_source.lock().unwrap();
                                        map.entry(source.clone()).or_default();
                                    }
                                    (
                                        "gravai:volume",
                                        serde_json::json!({ "source": source, "db": db }),
                                    )
                                }
                                GravaiEvent::TranscriptUpdated { session_id, utterance_id, source, speaker, text, timestamp } => (
                                    "gravai:transcript",
                                    serde_json::json!({ "session_id": session_id, "utterance_id": utterance_id, "source": source, "speaker": speaker, "text": text, "timestamp": timestamp }),
                                ),
                                GravaiEvent::TranscriptPreview { source, text } => (
                                    "gravai:transcript-preview",
                                    serde_json::json!({ "source": source, "text": text }),
                                ),
                                GravaiEvent::SessionStateChanged { state, session_id } => {
                                    let recording = state == "recording";
                                    is_recording.store(recording, Ordering::Relaxed);
                                    if state == "stopped" {
                                        if let Some(sid) = session_id.clone() {
                                            std::thread::spawn(move || {
                                                commands::run_session_ended_automations(&sid);
                                            });
                                        }
                                    }
                                    // A new recording gets a fresh source check; resuming
                                    // from pause or a re-sent "recording" event does not.
                                    match state.as_str() {
                                        "recording" if checked_session != *session_id => {
                                            checked_session = session_id.clone();
                                            let cleared = source_health.lock().unwrap().reset();
                                            emit_source_cleared(&handle_for_reset, &cleared);
                                        }
                                        "stopped" => {
                                            checked_session = None;
                                            let cleared = source_health.lock().unwrap().reset();
                                            emit_source_cleared(&handle_for_reset, &cleared);
                                        }
                                        _ => {}
                                    }
                                    if recording {
                                        // Reset all silence trackers at session
                                        // start so previous-session state never
                                        // leaks into the new one.
                                        countdown_active.store(false, Ordering::Relaxed);
                                        per_source.lock().unwrap().clear();
                                    }
                                    // Update tray tooltip and dynamic menu items
                                    if let Some(tray) = handle.tray_by_id("gravai-tray") {
                                        let tooltip = if recording { "Gravai — Recording 🔴" } else { "Gravai" };
                                        let _ = tray.set_tooltip(Some(tooltip));
                                    }
                                    // Update stop button and status label dynamically
                                    if let Some(items) = handle.try_state::<TrayItemsState>() {
                                        if let Ok(t) = items.lock() {
                                            let _ = t.start.set_enabled(!recording);
                                            let _ = t.stop.set_enabled(recording);
                                            let _ = t.status.set_text(if recording { "🔴  Recording" } else { "◉  Idle" });
                                        }
                                    }
                                    (
                                        "gravai:session",
                                        serde_json::json!({ "state": state, "session_id": session_id }),
                                    )
                                }
                                GravaiEvent::SourceWarning { source, kind, message } => {
                                    if kind == gravai_config::source_check::kind::APP_NOT_RUNNING {
                                        source_health.lock().unwrap().set_target_app_missing();
                                    }
                                    notify_source_warning(&handle, message);
                                    (
                                        "gravai:source-warning",
                                        serde_json::json!({ "source": source, "kind": kind, "message": message }),
                                    )
                                }
                                GravaiEvent::MeetingDetected { app_name, window_title } => {
                                    let recording = is_recording.load(Ordering::Relaxed);
                                    let store = gravai_config::automations::AutomationStore::load();
                                    let runs: Vec<_> = store
                                        .meeting_start_automations(app_name)
                                        .into_iter()
                                        .cloned()
                                        .collect();
                                    fire_automations(&handle, &runs, recording, "");
                                    (
                                        "gravai:meeting",
                                        serde_json::json!({ "app_name": app_name, "window_title": window_title }),
                                    )
                                }
                                GravaiEvent::MeetingEnded { app_name } => {
                                    let recording = is_recording.load(Ordering::Relaxed);
                                    let store = gravai_config::automations::AutomationStore::load();
                                    let runs: Vec<_> = store
                                        .find_for_meeting_ended(app_name)
                                        .into_iter()
                                        .cloned()
                                        .collect();
                                    let reason = format!("{app_name} meeting ended");
                                    fire_automations(&handle, &runs, recording, &reason);
                                    (
                                        "gravai:meeting-ended",
                                        serde_json::json!({ "app_name": app_name }),
                                    )
                                }
                                GravaiEvent::Error { message } => (
                                    "gravai:error",
                                    serde_json::json!({ "message": message }),
                                ),
                                GravaiEvent::SessionStartProgress { message } => (
                                    "gravai:start-progress",
                                    serde_json::json!({ "message": message }),
                                ),
                                GravaiEvent::BookmarkCreated { session_id, bookmark_id, offset_ms, note } => (
                                    "gravai:bookmark",
                                    serde_json::json!({ "session_id": session_id, "bookmark_id": bookmark_id, "offset_ms": offset_ms, "note": note }),
                                ),
                                GravaiEvent::TranscriptCorrected { session_id, utterance_ids } => (
                                    "gravai:transcript-corrected",
                                    serde_json::json!({ "session_id": session_id, "utterance_ids": utterance_ids }),
                                ),
                                GravaiEvent::SpeakersRefined { session_id, utterance_ids } => (
                                    "gravai:speakers-refined",
                                    serde_json::json!({ "session_id": session_id, "utterance_ids": utterance_ids }),
                                ),
                                GravaiEvent::LlmStatus { state, model_id, message, progress, phase, eta_seconds } => (
                                    "gravai:llm-status",
                                    serde_json::json!({
                                        "state": state,
                                        "model_id": model_id,
                                        "message": message,
                                        "progress": progress,
                                        "phase": phase,
                                        "eta_seconds": eta_seconds,
                                    }),
                                ),
                                _ => ("gravai:event", serde_json::json!({})),
                            };
                            let _ = handle.emit(event_name, &payload);
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                            tracing::warn!("Event bridge lagged by {n} events");
                        }
                        Err(_) => break,
                    }
                }
            });

            // Auto-update check — fires once 5 s after launch if enabled
            if auto_check_updates {
                use tauri_plugin_updater::UpdaterExt;
                let handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    match handle.updater() {
                        Ok(updater) => match updater.check().await {
                            Ok(Some(update)) => {
                                let _ = handle.emit(
                                    "gravai:update-available",
                                    serde_json::json!({
                                        "version": update.version,
                                        "current_version": update.current_version,
                                        "body": update.body,
                                    }),
                                );
                            }
                            Ok(None) => tracing::info!("Gravai is up to date"),
                            Err(e) => tracing::warn!("Update check failed: {e}"),
                        },
                        Err(e) => tracing::warn!("Updater not available: {e}"),
                    }
                });
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_app_status,
            commands::get_config,
            commands::update_config,
            commands::export_config,
            commands::import_config,
            commands::get_recent_logs,
            commands::get_health_report,
            commands::list_audio_devices,
            commands::switch_microphone,
            commands::list_running_apps,
            commands::list_capturable_apps,
            commands::get_session_audio_path,
            commands::get_session_markdown_path,
            commands::rebuild_session_audio,
            commands::start_session,
            commands::continue_session,
            commands::pause_session,
            commands::resume_session,
            commands::stop_session,
            commands::get_transcript,
            commands::get_transcript_since,
            commands::search_utterances,
            commands::list_sessions,
            commands::detect_meetings,
            commands::sync_meeting_automations,
            // Phase 3: Intelligence
            commands::summarize_session,
            commands::get_session_summary,
            commands::get_export_formats,
            commands::export_session_audio,
            commands::get_session_sentiment,
            // Setups, shortcuts, automations
            commands::list_setups,
            commands::save_current_setup,
            commands::rename_setup,
            commands::delete_setup,
            commands::restore_builtin_setups,
            commands::apply_setup,
            commands::apply_recent,
            commands::apply_snapshot,
            commands::list_recent_starts,
            commands::get_run_summary,
            commands::scan_incomplete_sessions,
            commands::resolve_incomplete_session,
            commands::get_shortcuts,
            commands::rebind_shortcut,
            commands::get_automations,
            commands::toggle_automation,
            commands::save_automation,
            // Phase 4: Search + Chat + Export
            commands::generate_embeddings,
            commands::semantic_search,
            commands::hybrid_search,
            commands::search_sessions_filtered,
            commands::ask_gravai,
            commands::get_chat_history,
            commands::create_chat_conversation,
            commands::list_chat_conversations,
            commands::delete_chat_conversation,
            commands::rename_chat_conversation,
            commands::export_chat_markdown,
            commands::export_chat_markdown_file,
            commands::export_markdown,
            commands::export_markdown_file,
            commands::export_pdf,
            commands::export_obsidian,
            commands::export_notion,
            // Phase 5: Tools
            commands::detect_silence,
            commands::trim_silence,
            commands::get_perf_snapshot,
            // Model management
            commands::get_models_status,
            commands::download_model,
            commands::delete_model,
            // LLM engine lifecycle + model management
            commands::get_llm_status,
            commands::preload_llm_engine,
            commands::unload_llm_engine,
            commands::download_llm_from_url,
            commands::delete_llm_model,
            // Storage management
            commands::get_storage_info,
            commands::run_retention_now,
            commands::get_audio_archival,
            commands::delete_session_audio,
            commands::delete_full_session,
            commands::save_realtime_transcript,
            // Permissions
            commands::open_privacy_settings,
            commands::get_calendar_authorization,
            commands::request_calendar_access,
            // Updates
            commands::get_app_version,
            commands::get_launch_at_login,
            commands::set_launch_at_login,
            commands::check_for_update,
            commands::install_update,
            // Knowledge base
            commands::list_knowledge,
            commands::upsert_knowledge,
            commands::delete_knowledge,
            commands::get_correction_defaults,
            commands::rename_session,
            commands::rename_speaker_in_session,
            commands::get_speaker_suggestions,
            // Saved voices
            commands::get_voice_suggestions,
            commands::confirm_voice_suggestion,
            commands::dismiss_voice_suggestion,
            commands::remember_voice,
            commands::list_voice_profiles,
            commands::rename_voice_profile,
            commands::delete_voice_profile,
            commands::delete_all_voice_profiles,
            // Bookmarks
            captions::get_live_captions,
            captions::toggle_caption_overlay,
            commands::add_bookmark,
            commands::list_bookmarks,
            commands::delete_bookmark,
            commands::update_bookmark_note,
        ])
        .build(tauri::generate_context!())
        .expect("error while building Gravai")
        .run(|_app, _event| {
            // Clicking the Dock icon brings back a window hidden in the menu bar.
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Reopen { has_visible_windows: false, .. } = _event {
                if let Some(win) = _app.get_webview_window("main") {
                    let _ = win.show();
                    let _ = win.set_focus();
                }
            }
            // Every way of quitting (Cmd-Q, Dock, tray, logout) ends here,
            // just before the process exits.
            if let tauri::RunEvent::Exit = _event {
                finish_recording_on_quit(_app);
            }
        });
}

/// Stops a running recording so quitting does not leave it unfinished:
/// capture ends, the audio files are finalized and the session is marked
/// stopped. Capped so a stuck capture cannot hold the quit forever.
fn finish_recording_on_quit(app: &tauri::AppHandle) {
    let Some(state) = app.try_state::<Arc<AppState>>() else {
        return;
    };
    let state = state.inner().clone();
    tauri::async_runtime::block_on(async move {
        if !commands::is_recording(&state).await {
            return;
        }
        tracing::info!("Quitting during a recording: stopping it first");
        let stop = commands::stop_active_session(&state, false);
        match tokio::time::timeout(std::time::Duration::from_secs(10), stop).await {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => tracing::warn!("Could not stop the recording on quit: {error}"),
            Err(_) => tracing::warn!("Stopping the recording on quit took over 10 s; exiting"),
        }
    });
}
