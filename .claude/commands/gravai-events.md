---
description: Guide to Gravai event system — GravaiEvent enum, EventBus, Tauri event bridge, frontend listeners
allowed-tools: Read, Glob, Grep
---

You are helping with the Gravai event system. Events flow from Rust crates → EventBus → lib.rs bridge → Tauri window events → Svelte frontend.

## `GravaiEvent` Enum (gravai-core)
All internal events use this typed enum — no generic `Value` passing.

```rust
pub enum GravaiEvent {
    SessionStateChanged {
        session_id: String,
        state: SessionState,   // Idle/Recording/Paused/Stopped
    },
    TranscriptUpdated {
        session_id: String,
        utterance: UtteranceRecord,  // full utterance with text, speaker, timestamps
    },
    VolumeLevel {
        source: String,   // "mic" or "system"
        level: f32,       // 0.0–1.0 RMS amplitude
    },
    MeetingDetected {
        app_name: String,          // "Zoom", "Microsoft Teams", etc.
        title: Option<String>,     // meeting title from calendar/window
    },
    MeetingEnded {
        app_name: String,
    },
    DownloadProgress {
        model_id: String,
        downloaded: u64,  // bytes
        total: u64,       // bytes
    },
    Error {
        message: String,
    },
    TranscriptCorrected {
        utterance_id: String,
        corrected_text: String,
    },
}
```

## `EventBus` (gravai-core)
```rust
pub struct EventBus {
    sender: broadcast::Sender<GravaiEvent>,
}

impl EventBus {
    pub async fn publish(&self, event: GravaiEvent)
    pub fn subscribe(&self) -> broadcast::Receiver<GravaiEvent>
}
```
- Tokio `broadcast::channel(256)` — all subscribers receive all events
- Any crate that has `&EventBus` can publish or subscribe
- `AppState.event_bus` is the single instance shared across the app

## Event Bridge (`src-tauri/src/lib.rs`)
Converts `GravaiEvent` → Tauri window events. Runs in a `tokio::spawn` loop at startup.

| `GravaiEvent` | Tauri Event String | Notes |
|---------------|-------------------|-------|
| `SessionStateChanged` | `"gravai:session"` | Also updates tray menu enable/disable |
| `TranscriptUpdated` | `"gravai:transcript"` | Payload: serialized `UtteranceRecord` |
| `VolumeLevel` | `"gravai:volume"` | Also updates `last_audio_time` for silence monitor |
| `MeetingDetected` | `"gravai:meeting"` | Also triggers automation evaluation |
| `MeetingEnded` | `"gravai:meeting-ended"` | |
| `DownloadProgress` | `"gravai:model-download"` | |
| `Error` | `"gravai:error"` | |
| `TranscriptCorrected` | `"gravai:correction"` | |

## Publishing Events (Rust)
```rust
// In any async context with access to AppState
state.event_bus.publish(GravaiEvent::TranscriptUpdated {
    session_id: session.id.clone(),
    utterance: record,
}).await;

// From a sync context (e.g., pipeline callback)
let bus = event_bus.clone();
tokio::spawn(async move {
    bus.publish(GravaiEvent::VolumeLevel { source: "mic".into(), level: rms }).await;
});
```

## Subscribing to Events (Rust)
```rust
// In lib.rs event bridge:
let mut rx = state.event_bus.subscribe();
loop {
    match rx.recv().await {
        Ok(GravaiEvent::TranscriptUpdated { session_id, utterance }) => {
            window.emit("gravai:transcript", &utterance).ok();
        }
        Ok(GravaiEvent::VolumeLevel { source, level }) => {
            // update last_audio_time for silence monitor
            window.emit("gravai:volume", json!({ "source": source, "level": level })).ok();
        }
        // ...
    }
}
```

## Listening in Frontend (Svelte)
```typescript
import { listen } from "$lib/tauri";

// In onMount or $effect:
const unlisten = await listen("gravai:transcript", (event) => {
    const utterance = event.payload as UtteranceRecord;
    liveUtterances.update(u => [...u, utterance]);
});

// Cleanup in onDestroy:
onDestroy(() => unlisten());
```

## Silence Monitor
A secondary consumer of `VolumeLevel` events in `lib.rs`:
- Tracks per-source `last_audio_time` / `has_been_active` on every `VolumeLevel` event (audio counts when `db > -50.0`)
- Background task runs every 2s during `Recording` state
- When **both** mic and system audio have been active and are now silent for 30s → emits `"gravai:silence-countdown"` `{ active: true }` (armed once until audio resumes)
- When audio resumes on either source → emits `"gravai:silence-countdown"` `{ active: false }`
- Frontend runs a 60s cancellable countdown and auto-stops the session if it elapses

## Automation Trigger
`MeetingDetected` events are also handled synchronously in the bridge to evaluate automations:
1. Load all enabled `Automation` rules from config
2. Match `AutomationTrigger::MeetingDetected` or `MeetingAppDetected { app_name }`
3. Evaluate conditions (process running, day of week, session state)
4. Execute actions in order on the async runtime (apply a setup, start recording, show notification). `ApplySetup` writes the live config and emits `gravai:config-changed` before a following start.

Other window events emitted directly (not via `GravaiEvent`): `gravai:config-changed` (live config written by an apply), `gravai:shortcut` (global shortcut action id, from `src-tauri/src/shortcuts.rs`).

App run-loop events (`.run(|app, event|)` at the end of `lib.rs`): `RunEvent::Reopen` re-shows a hidden main window; `RunEvent::Exit` (every quit path) calls `finish_recording_on_quit`, which stops an active recording cleanly before the process exits.

Windows: the main window has `create: false` in `tauri.conf.json` and is built in `setup` with `webview_config::gravai_configuration()` (WebKit capture paths off; drawing must stay in the GPU process. Startup Core Audio work — the preflight pass and the meeting detector — waits on `ui_ready::wait()`, which `get_health_report` opens when the page has drawn, so it doesn't stall the GPU process's own Core Audio query — see `src-tauri/src/webview_config.rs`). The captions window uses the same configuration.

---

Now answer the user's question about the Gravai event system: $ARGUMENTS
