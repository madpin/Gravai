//! A gate that opens once the main page has drawn and called the backend.
//!
//! WebKit's GPU process queries Core Audio when the page first connects to it.
//! If Gravai's own process is busy with Core Audio at the same moment (the
//! meeting detector's microphone scan, the startup audio-device check),
//! coreaudiod answers the GPU process slowly, and the page waits out a 15 s
//! rendering timeout before it draws. Startup work that talks to Core Audio
//! waits here first.

use std::sync::LazyLock;
use std::time::Duration;

use tokio::sync::watch;

/// Longest a task waits for the page, so a window that never loads (or loads
/// hidden at login) does not hold work back for good.
const MAX_WAIT: Duration = Duration::from_secs(30);

static READY: LazyLock<watch::Sender<bool>> = LazyLock::new(|| watch::channel(false).0);

/// Called from the first backend call the page makes after it has drawn.
pub fn mark() {
    READY.send_if_modified(|ready| !std::mem::replace(ready, true));
}

/// Waits until the page has drawn, or `MAX_WAIT` has passed.
/// Returns true if the page signalled.
pub async fn wait() -> bool {
    let mut rx = READY.subscribe();
    let signalled = tokio::time::timeout(MAX_WAIT, rx.wait_for(|ready| *ready))
        .await
        .is_ok_and(|result| result.is_ok());
    signalled
}
