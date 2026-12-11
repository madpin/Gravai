//! WebKit settings for Gravai's windows.
//!
//! Gravai records audio in Rust, never through the page, so WebKit's
//! camera/microphone capture paths are switched off: its GPU process then
//! skips capture set-up through Core Audio when the page connects. Drawing
//! and media playback stay in the GPU process; on macOS 27 the page renders
//! nothing without it. The GPU process still asks Core Audio for the default
//! device when the page connects (media playback set-up), which is why
//! Gravai's own Core Audio work waits for the page to draw (`ui_ready`).

use std::ffi::{c_char, CStr};

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObjectProtocol};
use objc2::{msg_send, sel, ClassType, MainThreadMarker};
use objc2_web_kit::{WKPreferences, WKWebViewConfiguration};

/// WebKit internal features turned off for Gravai's windows.
const FEATURES_OFF: &[&str] = &[
    "CaptureAudioInGPUProcessEnabled",
    "CaptureVideoInGPUProcessEnabled",
    "UseGPUProcessForDisplayCapture",
];

/// A fresh configuration with Gravai's WebKit settings.
/// Must be called on the main thread (Tauri's `setup` runs there).
pub fn gravai_configuration() -> Option<Retained<WKWebViewConfiguration>> {
    let mtm = MainThreadMarker::new()?;
    let config = unsafe { WKWebViewConfiguration::new(mtm) };
    let prefs = unsafe { config.preferences() };

    // Private WebKit setter. Checked first: an unknown selector would throw.
    if prefs.respondsToSelector(sel!(_setMediaDevicesEnabled:)) {
        let _: () = unsafe { msg_send![&prefs, _setMediaDevicesEnabled: false] };
    }
    for key in FEATURES_OFF {
        if !set_feature(&prefs, key, false) {
            tracing::warn!("WebKit feature {key} not available; left at its default");
        }
    }
    Some(config)
}

/// Sets a WebKit internal feature through the private `_features` /
/// `_setEnabled:forFeature:` API. Returns false when WebKit lacks either the
/// API or the feature, leaving the default in place.
fn set_feature(prefs: &WKPreferences, key: &str, enabled: bool) -> bool {
    let class = WKPreferences::class();
    let has_list: bool = unsafe { msg_send![class, respondsToSelector: sel!(_features)] };
    if !has_list || !prefs.respondsToSelector(sel!(_setEnabled:forFeature:)) {
        return false;
    }
    unsafe {
        let features: *mut AnyObject = msg_send![class, _features];
        if features.is_null() {
            return false;
        }
        let count: usize = msg_send![features, count];
        for i in 0..count {
            let feature: *mut AnyObject = msg_send![features, objectAtIndex: i];
            let name: *mut AnyObject = msg_send![feature, key];
            if name.is_null() {
                continue;
            }
            let utf8: *const c_char = msg_send![name, UTF8String];
            if !utf8.is_null() && CStr::from_ptr(utf8).to_bytes() == key.as_bytes() {
                let _: () = msg_send![prefs, _setEnabled: enabled, forFeature: feature];
                return true;
            }
        }
    }
    false
}
