//! Startup health checks.
//!
//! Ported from ears-rust-api preflight.rs, adapted for Gravai.

use serde::Serialize;
use tracing::{info, warn};

#[derive(Debug, Clone, Serialize)]
pub struct HealthCheck {
    pub name: String,
    pub status: String, // "ok", "warn", "error"
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct HealthReport {
    pub checks: Vec<HealthCheck>,
    pub overall: String,
}

/// Run all preflight checks. Returns a HealthReport.
pub fn run_preflight_checks(config: &gravai_config::AppConfig) -> HealthReport {
    let checks = vec![
        check_platform(),
        check_storage(),
        check_microphone_permission(),
        check_screen_recording_permission(),
        check_audio_devices(),
        check_transcription_model(config),
        check_diarization_model(config),
    ];

    let overall = if checks.iter().any(|c| c.status == "error") {
        "error"
    } else if checks.iter().any(|c| c.status == "warn") {
        "warn"
    } else {
        "ok"
    }
    .to_string();

    let report = HealthReport { checks, overall };
    log_preflight_report(&report);
    report
}

fn check_platform() -> HealthCheck {
    let arch = std::env::consts::ARCH;
    let os = std::env::consts::OS;

    if os != "macos" {
        return HealthCheck {
            name: "platform".into(),
            status: "error".into(),
            message: format!("Unsupported OS: {os} (requires macOS)"),
        };
    }

    if arch != "aarch64" {
        return HealthCheck {
            name: "platform".into(),
            status: "warn".into(),
            message: format!(
                "Running on {arch}; Apple Silicon (aarch64) recommended for best performance"
            ),
        };
    }

    HealthCheck {
        name: "platform".into(),
        status: "ok".into(),
        message: format!("macOS {arch}"),
    }
}

fn check_storage() -> HealthCheck {
    let dir = gravai_config::data_dir();
    match std::fs::create_dir_all(&dir) {
        Ok(_) => {
            // Test write
            let test_file = dir.join(".preflight_test");
            match std::fs::write(&test_file, "ok") {
                Ok(_) => {
                    let _ = std::fs::remove_file(&test_file);
                    HealthCheck {
                        name: "storage".into(),
                        status: "ok".into(),
                        message: format!("Data dir writable: {}", dir.display()),
                    }
                }
                Err(e) => HealthCheck {
                    name: "storage".into(),
                    status: "error".into(),
                    message: format!("Cannot write to {}: {e}", dir.display()),
                },
            }
        }
        Err(e) => HealthCheck {
            name: "storage".into(),
            status: "error".into(),
            message: format!("Cannot create {}: {e}", dir.display()),
        },
    }
}

#[cfg(target_os = "macos")]
fn check_microphone_permission() -> HealthCheck {
    use objc2_av_foundation::{AVAuthorizationStatus, AVCaptureDevice, AVMediaTypeAudio};

    // Non-prompting status query — safe to call on any thread at startup.
    let media_type = unsafe { AVMediaTypeAudio }.expect("AVMediaTypeAudio is always set");
    let status = unsafe { AVCaptureDevice::authorizationStatusForMediaType(media_type) };

    match status {
        AVAuthorizationStatus::Authorized => HealthCheck {
            name: "microphone_permission".into(),
            status: "ok".into(),
            message: "Microphone permission granted".into(),
        },
        AVAuthorizationStatus::Denied | AVAuthorizationStatus::Restricted => HealthCheck {
            name: "microphone_permission".into(),
            status: "error".into(),
            message: "Microphone access denied — open System Settings › Privacy & Security › Microphone and re-enable Gravai".into(),
        },
        AVAuthorizationStatus::NotDetermined => HealthCheck {
            name: "microphone_permission".into(),
            status: "warn".into(),
            message: "Microphone permission not yet requested — it will be asked when recording starts".into(),
        },
        _ => HealthCheck {
            name: "microphone_permission".into(),
            status: "warn".into(),
            message: "Microphone permission status unknown".into(),
        },
    }
}

#[cfg(not(target_os = "macos"))]
fn check_microphone_permission() -> HealthCheck {
    HealthCheck {
        name: "microphone_permission".into(),
        status: "ok".into(),
        message: "N/A (non-macOS)".into(),
    }
}

#[cfg(target_os = "macos")]
fn check_screen_recording_permission() -> HealthCheck {
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGPreflightScreenCaptureAccess() -> bool;
    }

    // Non-prompting check — returns false if permission is not yet granted.
    let allowed = unsafe { CGPreflightScreenCaptureAccess() };

    if allowed {
        HealthCheck {
            name: "screen_recording_permission".into(),
            status: "ok".into(),
            message: "Screen Recording permission granted".into(),
        }
    } else {
        HealthCheck {
            name: "screen_recording_permission".into(),
            status: "warn".into(),
            message: "Screen Recording permission not granted — required for system audio capture. Open System Settings › Privacy & Security › Screen & System Audio Recording".into(),
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn check_screen_recording_permission() -> HealthCheck {
    HealthCheck {
        name: "screen_recording_permission".into(),
        status: "ok".into(),
        message: "N/A (non-macOS)".into(),
    }
}

fn check_audio_devices() -> HealthCheck {
    use cpal::traits::{DeviceTrait, HostTrait};

    // Ask only for the default input. `input_devices()` opens an AudioUnit on
    // every device to test for input, which takes seconds per call when
    // coreaudiod is busy at launch and holds up the first screen.
    match cpal::default_host().default_input_device() {
        Some(device) => HealthCheck {
            name: "audio_devices".into(),
            status: "ok".into(),
            message: match device.name() {
                Ok(name) => format!("Default input: {name}"),
                Err(_) => "Default input device available".into(),
            },
        },
        None => HealthCheck {
            name: "audio_devices".into(),
            status: "error".into(),
            message: "No audio input devices found".into(),
        },
    }
}

fn check_transcription_model(config: &gravai_config::AppConfig) -> HealthCheck {
    let model_name = &config.transcription.model;
    if gravai_config::is_cohere_stt(model_name) {
        return check_cohere_model(model_name);
    }
    let model_path = gravai_config::models_dir().join(format!("ggml-{model_name}.bin"));

    if model_path.exists() {
        let size = std::fs::metadata(&model_path).map(|m| m.len()).unwrap_or(0);
        HealthCheck {
            name: "transcription_model".into(),
            status: "ok".into(),
            message: format!(
                "Whisper {model_name} present ({:.0} MB)",
                size as f64 / 1_048_576.0
            ),
        }
    } else {
        HealthCheck {
            name: "transcription_model".into(),
            status: "warn".into(),
            message: format!(
                "Whisper {model_name} not found at {}; will download on first use",
                model_path.display()
            ),
        }
    }
}

fn check_cohere_model(model_name: &str) -> HealthCheck {
    let label = gravai_config::speech_model_label(model_name);
    let dir = gravai_config::cohere_stt_dir(model_name);
    if !gravai_config::cohere_stt_ready(model_name) {
        return HealthCheck {
            name: "transcription_model".into(),
            status: "warn".into(),
            message: format!(
                "{label} is not downloaded. Download it from Speech settings ({})",
                dir.display()
            ),
        };
    }
    let size: u64 = gravai_config::COHERE_STT_FILES
        .iter()
        .map(|name| {
            std::fs::metadata(dir.join(name))
                .map(|meta| meta.len())
                .unwrap_or(0)
        })
        .sum();
    HealthCheck {
        name: "transcription_model".into(),
        status: "ok".into(),
        message: format!("{label} present ({:.0} MB)", size as f64 / 1_048_576.0),
    }
}

fn check_diarization_model(config: &gravai_config::AppConfig) -> HealthCheck {
    if !config.features.diarization.enabled {
        return HealthCheck {
            name: "diarization_model".into(),
            status: "ok".into(),
            message: "Speaker labels are off".into(),
        };
    }
    let embedding_path = gravai_config::models_dir()
        .join("diarization")
        .join("embedding.onnx");
    let segmentation_path = gravai_config::models_dir()
        .join("diarization")
        .join("segmentation.onnx");
    if !embedding_path.exists() {
        return HealthCheck {
            name: "diarization_model".into(),
            status: "warn".into(),
            message: format!(
                "Speaker labels need the voice model at {}. Download Speaker voices from Speech settings. Until then every other person is labeled Remote.",
                embedding_path.display()
            ),
        };
    }
    if config.features.diarization.model == "pyannote" && !segmentation_path.exists() {
        return HealthCheck {
            name: "diarization_model".into(),
            status: "warn".into(),
            message: format!(
                "Voice model is present, but Pyannote segmentation was not found at {}. A sentence with two people stays one line until you download it.",
                segmentation_path.display()
            ),
        };
    }
    let size = std::fs::metadata(&embedding_path)
        .map(|m| m.len())
        .unwrap_or(0);
    HealthCheck {
        name: "diarization_model".into(),
        status: "ok".into(),
        message: format!(
            "Speaker voice model present ({:.0} MB)",
            size as f64 / 1_048_576.0
        ),
    }
}

fn log_preflight_report(report: &HealthReport) {
    info!("Preflight: overall={}", report.overall);
    for check in &report.checks {
        match check.status.as_str() {
            "ok" => info!("  [ok] {}: {}", check.name, check.message),
            "warn" => warn!("  [warn] {}: {}", check.name, check.message),
            _ => warn!("  [error] {}: {}", check.name, check.message),
        }
    }
}
