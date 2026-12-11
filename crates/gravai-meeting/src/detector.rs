//! Meeting app detection via process monitoring.
//!
//! Uses `ps` to see which meeting apps are running (no Screen Recording
//! permission), then confirms an active call. Zoom, Teams, and the other
//! dedicated meeting apps only open extra UDP sockets once media is flowing.
//! Slack is different: the app stays open all day and its normal traffic is
//! already UDP, so a socket count reports a huddle that is not happening.
//! A Slack huddle is confirmed by the app capturing microphone input.

use serde::Serialize;
use std::collections::{HashMap, HashSet};
use tracing::{debug, info};

/// Describes how to confirm a process is actually in an active meeting.
#[derive(Clone, Copy)]
enum ConfirmStrategy {
    /// Process name alone is sufficient (e.g. CptHost only spawns during Zoom calls).
    ProcessOnly,
    /// Run `lsof -i 4UDP | grep <pattern>` and require count > 1.
    ///
    /// Right for apps that sit idle with at most one UDP socket. Wrong for
    /// Slack, whose everyday traffic is UDP.
    UdpConnections(&'static str),
    /// Bundle id (helpers included) is capturing microphone input.
    MicrophoneInput(&'static str),
}

struct MeetingProcess {
    /// Pattern matched against `ps` output.
    process: &'static str,
    /// Human-readable app name shown in the UI.
    app_name: &'static str,
    /// How to confirm the process represents an active meeting.
    confirm: ConfirmStrategy,
    /// Consecutive polls the signal must hold before a meeting starts, and
    /// stay gone before it ends. One poll is enough for a stable signal.
    /// Slack's microphone opens for voice messages too, so a huddle has to
    /// hold across two polls (about 10 seconds) before it is recorded.
    confirm_polls: u8,
}

/// Known meeting app process names and their display names.
const MEETING_PROCESSES: &[MeetingProcess] = &[
    // zoom.us runs in the background for notifications; UDP > 1 = active meeting.
    MeetingProcess {
        process: "zoom.us",
        app_name: "Zoom",
        confirm: ConfirmStrategy::UdpConnections("zoom"),
        confirm_polls: 1,
    },
    // CptHost is Zoom's dedicated call-host process — only spawns during a call.
    MeetingProcess {
        process: "CptHost",
        app_name: "Zoom",
        confirm: ConfirmStrategy::ProcessOnly,
        confirm_polls: 1,
    },
    // Teams also idles in background; UDP confirms an active call.
    MeetingProcess {
        process: "Microsoft Teams",
        app_name: "Microsoft Teams",
        confirm: ConfirmStrategy::UdpConnections("Teams"),
        confirm_polls: 1,
    },
    // The Slack renderer is open whenever Slack is. QUIC and other idle
    // traffic already use UDP, so a socket count starts a recording with
    // nobody in a huddle. Microphone capture is the huddle signal. The
    // helper's bundle id is `com.tinyspeck.slackmacgap.helper`.
    MeetingProcess {
        process: "Slack Helper (Renderer)",
        app_name: "Slack Huddle",
        confirm: ConfirmStrategy::MicrophoneInput("com.tinyspeck.slackmacgap"),
        confirm_polls: 2,
    },
    MeetingProcess {
        process: "Discord Helper (Renderer)",
        app_name: "Discord",
        confirm: ConfirmStrategy::UdpConnections("Discord"),
        confirm_polls: 1,
    },
    // Webex keeps a process open; UDP gate avoids false positives.
    MeetingProcess {
        process: "Webex",
        app_name: "WebEx",
        confirm: ConfirmStrategy::UdpConnections("Webex"),
        confirm_polls: 1,
    },
    // FaceTime runs as a background app; UDP confirms an active call.
    // callservicesd is the macOS call daemon — it opens UDP during any live call,
    // so we match either process name in the lsof output.
    MeetingProcess {
        process: "FaceTime",
        app_name: "FaceTime",
        confirm: ConfirmStrategy::UdpConnections("FaceTime|callservicesd"),
        confirm_polls: 1,
    },
];

/// Known meeting app bundle IDs (used when SCK is already active during recording).
const MEETING_BUNDLE_IDS: &[(&str, &str)] = &[
    ("us.zoom.xos", "Zoom"),
    ("com.microsoft.teams2", "Microsoft Teams"),
    ("com.microsoft.teams", "Microsoft Teams"),
    ("com.tinyspeck.slackmacgap", "Slack"),
    ("com.apple.facetime", "FaceTime"),
    ("com.discord.Discord", "Discord"),
    ("com.cisco.webexmeetingsapp", "WebEx"),
];

/// Browser URL patterns that indicate a meeting (for future browser title scanning).
#[allow(dead_code)]
const MEETING_URL_PATTERNS: &[(&str, &str)] = &[
    ("meet.google.com", "Google Meet"),
    ("teams.microsoft.com", "Microsoft Teams"),
    ("zoom.us/j/", "Zoom"),
    ("zoom.us/wc/", "Zoom"),
];

/// A detected meeting app.
#[derive(Debug, Clone, Serialize)]
pub struct DetectedMeeting {
    pub app_name: String,
    pub bundle_id: Option<String>,
    pub source: String,
    /// Consecutive polls this signal must hold before the detector reports
    /// the meeting, and stay absent before it reports the end.
    #[serde(skip)]
    pub confirm_polls: u8,
}

/// Check for active meeting apps.
///
/// Two-stage detection:
/// 1. Process check (`ps`) — fast, no permissions required.
/// 2. Network confirmation (`lsof`) — verifies an active call for apps that
///    idle in the background.
pub fn detect_meeting_apps() -> Vec<DetectedMeeting> {
    let running = get_running_process_names();
    let mut detected: Vec<DetectedMeeting> = Vec::new();
    let mut seen_apps: HashSet<String> = HashSet::new();

    for mp in MEETING_PROCESSES {
        if !running.iter().any(|p| p.contains(mp.process)) {
            continue;
        }

        // Skip duplicate app names (e.g. both zoom.us and CptHost detected).
        if seen_apps.contains(mp.app_name) {
            continue;
        }

        let active = match mp.confirm {
            ConfirmStrategy::ProcessOnly => true,
            ConfirmStrategy::UdpConnections(grep_pattern) => {
                is_in_active_meeting_via_udp(grep_pattern)
            }
            ConfirmStrategy::MicrophoneInput(bundle_id) => is_capturing_microphone(bundle_id),
        };

        if !active {
            debug!(
                "{} process found but no active call signal — skipping",
                mp.app_name
            );
            continue;
        }

        let bundle_id = MEETING_BUNDLE_IDS
            .iter()
            .find(|(_, name)| *name == mp.app_name)
            .map(|(id, _)| id.to_string());

        seen_apps.insert(mp.app_name.to_string());
        detected.push(DetectedMeeting {
            app_name: mp.app_name.to_string(),
            bundle_id,
            source: match mp.confirm {
                ConfirmStrategy::ProcessOnly => "process".into(),
                ConfirmStrategy::UdpConnections(_) => "process+udp".into(),
                ConfirmStrategy::MicrophoneInput(_) => "microphone".into(),
            },
            confirm_polls: mp.confirm_polls.max(1),
        });
    }

    if !detected.is_empty() {
        debug!(
            "Detected active meetings: {:?}",
            detected.iter().map(|d| &d.app_name).collect::<Vec<_>>()
        );
    }

    detected
}

/// Capture the title of the active Zoom meeting window via AppleScript.
///
/// Queries `System Events` for the `zoom.us` process windows and returns the
/// first window title that is non-empty and does not start with "zoom" (which
/// filters out the base app window and lobby screen).
///
/// Requires Accessibility permission. Returns `None` silently on any failure.
#[cfg(target_os = "macos")]
pub fn get_zoom_window_title() -> Option<String> {
    let script = r#"
        tell application "System Events"
            if exists process "zoom.us" then
                tell process "zoom.us"
                    set allWindows to every window
                    repeat with w in allWindows
                        try
                            set wTitle to name of w
                            if wTitle is missing value then
                                -- skip inaccessible windows
                            else if wTitle is "" then
                                -- skip untitled windows
                            else if wTitle is "Zoom" then
                                -- skip the base app launcher window
                            else
                                return wTitle
                            end if
                        end try
                    end repeat
                end tell
            end if
        end tell
        return ""
    "#;
    let output = std::process::Command::new("osascript")
        .arg("-e")
        .arg(script)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let title = String::from_utf8_lossy(&output.stdout).trim().to_string();
    // Guard against AppleScript returning the literal string "missing value"
    if title.is_empty() || title == "missing value" {
        None
    } else {
        Some(title)
    }
}

#[cfg(not(target_os = "macos"))]
pub fn get_zoom_window_title() -> Option<String> {
    None
}

/// Returns true if `grep_pattern` has more than one UDP socket open.
///
/// Logic (from community research):
///   0 results  → app not running
///   1 result   → app open but **not** in a meeting (idle listener)
///   > 1 result → **active meeting** (media/SRTP UDP streams open)
///
/// Uses `lsof -i 4UDP` (IPv4 UDP only) to avoid false positives from
/// IPv6 or TCP connections.
fn is_in_active_meeting_via_udp(grep_pattern: &str) -> bool {
    // lsof -i 4UDP lists all IPv4 UDP sockets; we grep for the app's process name.
    let lsof = std::process::Command::new("lsof")
        .args(["-i", "4UDP", "-n", "-P"])
        .output();

    match lsof {
        Ok(output) => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            // grep_pattern may be "A|B" — split on '|' and match any term.
            let terms: Vec<String> = grep_pattern
                .split('|')
                .map(|t| t.trim().to_lowercase())
                .collect();
            let count = stdout
                .lines()
                .filter(|l| {
                    let lower = l.to_lowercase();
                    terms.iter().any(|t| lower.contains(t.as_str()))
                })
                .count();
            debug!("UDP check for '{}': {count} socket(s)", grep_pattern);
            count > 1
        }
        Err(e) => {
            debug!("lsof unavailable ({e}), falling back to process-only detection");
            // If lsof fails (e.g. permissions, missing tool), be optimistic and
            // treat the process as an active meeting rather than silently missing it.
            true
        }
    }
}

/// Get names of running processes using `ps` command (no SCK needed).
fn get_running_process_names() -> Vec<String> {
    match std::process::Command::new("ps")
        .args(["-eo", "comm="])
        .output()
    {
        Ok(output) if output.status.success() => {
            parse_process_names(&String::from_utf8_lossy(&output.stdout))
        }
        _ => Vec::new(),
    }
}

fn parse_process_names(output: &str) -> Vec<String> {
    output
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// True when `bundle_id` is the app or one of its helpers (`<id>.helper`).
fn bundle_belongs_to(bundle_id: &str, app_bundle_id: &str) -> bool {
    bundle_id == app_bundle_id
        || bundle_id
            .strip_prefix(app_bundle_id)
            .is_some_and(|rest| rest.starts_with('.'))
}

/// `running_input` is the bundle id of every process that currently has an
/// active microphone stream.
fn any_bundle_capturing<'a>(
    running_input: impl IntoIterator<Item = &'a str>,
    app_bundle_id: &str,
) -> bool {
    running_input
        .into_iter()
        .any(|bundle_id| bundle_belongs_to(bundle_id, app_bundle_id))
}

/// One app's in-progress start or end. A meeting is reported only after
/// `need` consecutive observations, and ended only after `need` consecutive
/// misses. That keeps a single noisy sample from opening a session.
struct AppSignal {
    seen: u8,
    missed: u8,
    need: u8,
    active: bool,
}

#[derive(Default)]
struct AppSignalMemory {
    tracks: HashMap<String, AppSignal>,
}

impl AppSignalMemory {
    /// `observed` is `(app name, polls required)` for every app whose call
    /// signal is true on this tick.
    fn advance(&mut self, observed: &[(&str, u8)]) -> (Vec<String>, Vec<String>) {
        let mut present: HashMap<&str, u8> = HashMap::new();
        for (name, polls) in observed {
            present.insert(*name, (*polls).max(1));
        }

        let mut started = Vec::new();
        for (name, need) in &present {
            let track = self.tracks.entry((*name).to_string()).or_insert(AppSignal {
                seen: 0,
                missed: 0,
                need: *need,
                active: false,
            });
            track.need = *need;
            track.seen = track.seen.saturating_add(1).min(track.need);
            track.missed = 0;
            if !track.active && track.seen >= track.need {
                track.active = true;
                started.push((*name).to_string());
            }
        }

        let mut ended = Vec::new();
        let names: Vec<String> = self.tracks.keys().cloned().collect();
        for name in names {
            if present.contains_key(name.as_str()) {
                continue;
            }
            let Some(track) = self.tracks.get_mut(&name) else {
                continue;
            };
            track.seen = 0;
            track.missed = track.missed.saturating_add(1);
            if track.active && track.missed >= track.need {
                track.active = false;
                ended.push(name.clone());
            }
            if !track.active {
                self.tracks.remove(&name);
            }
        }

        (started, ended)
    }
}

/// True when `app_bundle_id` or one of its helper processes is capturing the
/// microphone. A query failure is not a meeting: Slack's idle UDP traffic
/// used to take that failure path and record a huddle that was not happening.
fn is_capturing_microphone(app_bundle_id: &str) -> bool {
    match microphone_input_bundle_ids() {
        Some(bundles) => {
            let capturing = any_bundle_capturing(bundles.iter().map(String::as_str), app_bundle_id);
            if capturing {
                debug!("{app_bundle_id} is capturing microphone input");
            }
            capturing
        }
        None => false,
    }
}

#[cfg(target_os = "macos")]
fn microphone_input_bundle_ids() -> Option<Vec<String>> {
    #[repr(C)]
    struct AudioObjectPropertyAddress {
        selector: u32,
        scope: u32,
        element: u32,
    }

    #[link(name = "CoreAudio", kind = "framework")]
    extern "C" {
        fn AudioObjectHasProperty(object_id: u32, address: *const AudioObjectPropertyAddress)
            -> u8;
        fn AudioObjectGetPropertyDataSize(
            object_id: u32,
            address: *const AudioObjectPropertyAddress,
            qualifier_size: u32,
            qualifier: *const std::ffi::c_void,
            out_size: *mut u32,
        ) -> i32;
        fn AudioObjectGetPropertyData(
            object_id: u32,
            address: *const AudioObjectPropertyAddress,
            qualifier_size: u32,
            qualifier: *const std::ffi::c_void,
            io_size: *mut u32,
            out_data: *mut std::ffi::c_void,
        ) -> i32;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFStringGetCString(
            string: *const std::ffi::c_void,
            buffer: *mut i8,
            buffer_size: isize,
            encoding: u32,
        ) -> u8;
        fn CFRelease(value: *const std::ffi::c_void);
    }

    const fn fourcc(bytes: &[u8; 4]) -> u32 {
        u32::from_be_bytes(*bytes)
    }

    const SYSTEM: u32 = 1;
    const SCOPE_GLOBAL: u32 = fourcc(b"glob");
    const PROCESS_LIST: u32 = fourcc(b"prs#");
    const BUNDLE_ID: u32 = fourcc(b"pbid");
    const RUNNING_INPUT: u32 = fourcc(b"piri");
    const UTF8: u32 = 0x0800_0100;
    const MAX_PROCESSES: usize = 1024;

    fn address(selector: u32) -> AudioObjectPropertyAddress {
        AudioObjectPropertyAddress {
            selector,
            scope: SCOPE_GLOBAL,
            element: 0,
        }
    }

    fn running_input(id: u32) -> bool {
        let addr = address(RUNNING_INPUT);
        let mut value = 0u32;
        let mut size = std::mem::size_of_val(&value) as u32;
        let status = unsafe {
            AudioObjectGetPropertyData(
                id,
                &addr,
                0,
                std::ptr::null(),
                &mut size,
                &mut value as *mut u32 as *mut std::ffi::c_void,
            )
        };
        status == 0 && value != 0
    }

    fn bundle_id(id: u32) -> Option<String> {
        let addr = address(BUNDLE_ID);
        let mut string: *const std::ffi::c_void = std::ptr::null();
        let mut size = std::mem::size_of_val(&string) as u32;
        let status = unsafe {
            AudioObjectGetPropertyData(
                id,
                &addr,
                0,
                std::ptr::null(),
                &mut size,
                &mut string as *mut *const std::ffi::c_void as *mut std::ffi::c_void,
            )
        };
        if status != 0 || string.is_null() {
            return None;
        }
        let mut buffer = [0u8; 256];
        let copied = unsafe {
            CFStringGetCString(
                string,
                buffer.as_mut_ptr() as *mut i8,
                buffer.len() as isize,
                UTF8,
            )
        };
        unsafe { CFRelease(string) };
        if copied == 0 {
            return None;
        }
        Some(
            std::ffi::CStr::from_bytes_until_nul(&buffer)
                .ok()?
                .to_string_lossy()
                .into_owned(),
        )
    }

    let list = address(PROCESS_LIST);
    if unsafe { AudioObjectHasProperty(SYSTEM, &list) } == 0 {
        debug!("Core Audio process list is unavailable");
        return None;
    }
    let mut byte_size = 0u32;
    if unsafe { AudioObjectGetPropertyDataSize(SYSTEM, &list, 0, std::ptr::null(), &mut byte_size) }
        != 0
    {
        debug!("Core Audio process list size failed");
        return None;
    }
    let count = (byte_size as usize) / std::mem::size_of::<u32>();
    if count == 0 || count > MAX_PROCESSES {
        debug!("Core Audio process list has {count} entries");
        return None;
    }
    let mut ids = vec![0u32; count];
    let mut io_size = (ids.len() * std::mem::size_of::<u32>()) as u32;
    if unsafe {
        AudioObjectGetPropertyData(
            SYSTEM,
            &list,
            0,
            std::ptr::null(),
            &mut io_size,
            ids.as_mut_ptr() as *mut std::ffi::c_void,
        )
    } != 0
    {
        debug!("Core Audio process list read failed");
        return None;
    }

    let mut capturing = Vec::new();
    for id in ids {
        if running_input(id) {
            if let Some(bundle) = bundle_id(id) {
                capturing.push(bundle);
            }
        }
    }
    Some(capturing)
}

#[cfg(not(target_os = "macos"))]
fn microphone_input_bundle_ids() -> Option<Vec<String>> {
    None
}

/// A background meeting detector that polls periodically.
pub struct MeetingDetector {
    poll_interval: std::time::Duration,
    allowed_apps: HashSet<String>,
    signals: AppSignalMemory,
}

impl MeetingDetector {
    pub fn new(config: &gravai_config::MeetingDetectionConfig) -> Self {
        Self {
            poll_interval: std::time::Duration::from_secs(5),
            allowed_apps: config.allowed_apps.iter().cloned().collect(),
            signals: AppSignalMemory::default(),
        }
    }

    /// Poll once.
    /// Returns `(new_meetings, ended_app_names)` — meetings whose signal has
    /// held long enough to count, and meetings whose signal has been gone
    /// long enough to count as ended.
    pub fn poll(&mut self) -> (Vec<DetectedMeeting>, Vec<String>) {
        let current = detect_meeting_apps();
        let observed: Vec<(&str, u8)> = current
            .iter()
            .map(|meeting| (meeting.app_name.as_str(), meeting.confirm_polls))
            .collect();
        let (started, ended) = self.signals.advance(&observed);
        let started: HashSet<String> = started.into_iter().collect();
        let new_meetings = current
            .into_iter()
            .filter(|meeting| started.contains(&meeting.app_name))
            .collect();
        (new_meetings, ended)
    }

    pub fn is_auto_allowed(&self, app_name: &str) -> bool {
        self.allowed_apps.contains(app_name)
    }

    pub fn poll_interval(&self) -> std::time::Duration {
        self.poll_interval
    }
}

/// Run the meeting detection loop, emitting events when meetings are detected.
///
/// `is_enabled` is checked every poll. Turning meeting detection off in
/// Settings stops the `ps` / `lsof` scan on the next tick, and turning it
/// back on resumes the scan without restarting the app.
pub async fn run_detection_loop<F, Fut>(
    mut is_enabled: F,
    config: gravai_config::MeetingDetectionConfig,
    event_bus: gravai_core::EventBus,
    active: std::sync::Arc<std::sync::atomic::AtomicBool>,
) where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let mut detector = MeetingDetector::new(&config);
    let interval = detector.poll_interval();
    info!("Meeting detection loop started (poll interval: {interval:?})");
    let mut was_enabled = false;

    while active.load(std::sync::atomic::Ordering::Relaxed) {
        if !is_enabled().await {
            if was_enabled {
                debug!("Meeting detection paused");
                was_enabled = false;
            }
            tokio::time::sleep(interval).await;
            continue;
        }
        if !was_enabled {
            info!("Meeting detection scanning");
            was_enabled = true;
        }
        // `ps`, `lsof`, Core Audio and `osascript` all block: keep them off
        // the async workers that serve the UI.
        let polled = tokio::task::spawn_blocking(move || {
            let (new_meetings, ended) = detector.poll();
            let titled: Vec<_> = new_meetings
                .into_iter()
                .map(|meeting| {
                    let title = (meeting.app_name == "Zoom")
                        .then(get_zoom_window_title)
                        .flatten();
                    (meeting, title)
                })
                .collect();
            (detector, titled, ended)
        })
        .await;
        let Ok((returned, new_meetings, ended)) = polled else {
            tracing::warn!("Meeting detection poll panicked; stopping");
            break;
        };
        detector = returned;
        for (meeting, window_title) in new_meetings {
            event_bus.publish(gravai_core::GravaiEvent::MeetingDetected {
                app_name: meeting.app_name,
                window_title,
            });
        }
        for app_name in ended {
            info!("Meeting ended: {app_name}");
            event_bus.publish(gravai_core::GravaiEvent::MeetingEnded { app_name });
        }
        tokio::time::sleep(detector.poll_interval()).await;
    }

    debug!("Meeting detection loop ended");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_names_preserve_spaces_and_skip_empty_lines() {
        // Test the process-list contract without depending on host ps access.
        assert_eq!(parse_process_names(" /sbin/launchd\n\n /Applications/Microsoft Teams.app/Contents/MacOS/Microsoft Teams \n"),
            vec!["/sbin/launchd", "/Applications/Microsoft Teams.app/Contents/MacOS/Microsoft Teams"]);
        assert!(parse_process_names("").is_empty());
    }

    #[test]
    fn meeting_detector_tracks_state() {
        let config = gravai_config::MeetingDetectionConfig::default();
        let mut detector = MeetingDetector::new(&config);
        let _ = detector.poll();
    }

    #[test]
    fn microphone_query_does_not_treat_an_unknown_app_as_a_call() {
        let _ = microphone_input_bundle_ids();
        assert!(!is_capturing_microphone("com.example.gravai-not-a-call"));
    }

    #[test]
    fn udp_check_does_not_panic() {
        // Just verify lsof runs without panicking; result depends on system state.
        let _ = is_in_active_meeting_via_udp("nonexistent_app_xyz");
    }

    #[test]
    fn slack_huddle_requires_microphone_not_a_udp_count() {
        let slack = MEETING_PROCESSES
            .iter()
            .find(|app| app.app_name == "Slack Huddle")
            .expect("slack huddle rule");
        assert!(matches!(
            slack.confirm,
            ConfirmStrategy::MicrophoneInput("com.tinyspeck.slackmacgap")
        ));
        assert_eq!(slack.confirm_polls, 2);
    }

    #[test]
    fn idle_slack_is_not_capturing_and_a_helper_in_a_huddle_is() {
        const SLACK: &str = "com.tinyspeck.slackmacgap";
        // Open Slack registers its audio helper with Core Audio and still
        // has no input stream. Other apps using the mic do not count.
        assert!(!any_bundle_capturing([], SLACK));
        assert!(!any_bundle_capturing(["com.apple.CoreSpeech"], SLACK));
        assert!(!any_bundle_capturing(
            ["com.tinyspeck.slackmacgapextra"],
            SLACK
        ));
        assert!(any_bundle_capturing(
            ["com.tinyspeck.slackmacgap.helper"],
            SLACK
        ));
        assert!(any_bundle_capturing([SLACK], SLACK));
    }

    #[test]
    fn one_slack_blip_does_not_start_or_end_a_meeting() {
        let mut memory = AppSignalMemory::default();
        let (started, ended) = memory.advance(&[("Slack Huddle", 2)]);
        assert!(started.is_empty());
        assert!(ended.is_empty());

        let (started, ended) = memory.advance(&[]);
        assert!(started.is_empty());
        assert!(ended.is_empty());
        assert!(memory.tracks.is_empty());
    }

    #[test]
    fn slack_huddle_starts_after_two_polls_and_ends_after_two_misses() {
        let mut memory = AppSignalMemory::default();
        assert!(memory.advance(&[("Slack Huddle", 2)]).0.is_empty());
        let (started, _) = memory.advance(&[("Slack Huddle", 2)]);
        assert_eq!(started, vec!["Slack Huddle".to_string()]);

        let (started, ended) = memory.advance(&[]);
        assert!(started.is_empty());
        assert!(ended.is_empty());
        let (_, ended) = memory.advance(&[]);
        assert_eq!(ended, vec!["Slack Huddle".to_string()]);
    }

    #[test]
    fn stable_call_signal_still_starts_and_ends_on_one_poll() {
        let mut memory = AppSignalMemory::default();
        let (started, ended) = memory.advance(&[("Zoom", 1)]);
        assert_eq!(started, vec!["Zoom".to_string()]);
        assert!(ended.is_empty());
        let (_, ended) = memory.advance(&[]);
        assert_eq!(ended, vec!["Zoom".to_string()]);
    }
}
