//! Model management commands: list, download status, trigger downloads, LLM engine lifecycle.

use gravai_core::AppState;
use std::sync::Arc;
use tauri::{Emitter, State};
use tracing::info;

// ── Event names & size thresholds ─────────────────────────────────────────────

/// Event name used for download progress / lifecycle messages.
const MODEL_DOWNLOAD_EVENT: &str = "gravai:model-download";

/// A model file smaller than this is treated as corrupted/incomplete.
const MIN_MODEL_SIZE: u64 = 1_000_000;

/// Bytes in one mebibyte, used for human-readable formatting.
const BYTES_PER_MIB: u64 = 1 << 20;

// ── Whisper catalog ───────────────────────────────────────────────────────────

/// All available Whisper models with sizes.
const WHISPER_MODELS: &[(&str, &str, u64)] = &[
    ("tiny", "Tiny — 75 MB, fastest", 75_000_000),
    ("base", "Base — 142 MB", 142_000_000),
    ("small", "Small — 466 MB", 466_000_000),
    ("medium", "Medium — 1.5 GB, balanced", 1_500_000_000),
    (
        "large-v3-turbo",
        "Large v3 Turbo — 1.5 GB, 3–5× faster than large-v3, recommended for Apple Silicon",
        1_600_000_000,
    ),
    (
        "large-v3",
        "Large v3 — 3 GB, highest accuracy",
        3_000_000_000,
    ),
];

/// Static cost hints: approximate memory while in use (GB) and a speed tier
/// the settings screen shows next to each model. Not measured.
fn model_hints(id: &str) -> Option<(f64, &'static str)> {
    Some(match id {
        "tiny" => (0.3, "Fastest, least accurate"),
        "base" => (0.4, "Keeps up easily"),
        "small" => (0.9, "Keeps up easily"),
        "medium" => (2.1, "Keeps up on Apple Silicon"),
        "large-v3-turbo" => (2.3, "Keeps up on M1 Pro and newer"),
        "large-v3" => (3.9, "Most accurate, may fall behind on long calls"),
        "cohere-transcribe-2-onnx-nano" => (1.5, "Fast, 14 languages"),
        "cohere-transcribe-2-onnx" => (5.0, "Most accurate, 14 languages"),
        "qwen3-0.6b" => (0.8, "Very fast, basic summaries"),
        "qwen3-1.7b" => (1.6, "Fast"),
        "qwen3-4b" => (3.2, "Balanced, recommended"),
        "qwen3-8b" => (6.0, "Slower, best quality"),
        "llama-3.2-3b" => (2.6, "Fast"),
        "phi3-mini-q4" => (3.0, "Balanced"),
        "mistral-7b-q4" => (5.5, "Slower"),
        "all-minilm" => (0.1, "Fast, English"),
        "gemma-embed" => (0.5, "Balanced, many languages"),
        "bge-m3" => (1.1, "Best for many languages, slower"),
        _ => return None,
    })
}

/// Add `ram_gb` and `speed` to a status entry when the catalog knows them.
fn with_hints(mut entry: serde_json::Value) -> serde_json::Value {
    let id = entry
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if let (Some((ram, speed)), Some(obj)) = (model_hints(&id), entry.as_object_mut()) {
        obj.insert("ram_gb".into(), serde_json::json!(ram));
        obj.insert("speed".into(), serde_json::json!(speed));
    }
    entry
}

// ── LLM catalogs ──────────────────────────────────────────────────────────────

/// LLM GGUF model IDs (pre-downloaded GGUF files).
const LLM_GGUF_IDS: &[&str] = &[
    "qwen3-0.6b",
    "qwen3-1.7b",
    "qwen3-4b",
    "qwen3-8b",
    "llama-3.2-3b",
    "phi3-mini-q4",
    "mistral-7b-q4",
];

/// Hugging Face models quantized on first launch. Empty: Gemma used this path
/// and the multi-gigabyte download was unreliable. Local models are GGUF only.
const LLM_HF_ISQ_IDS: &[(&str, &str, &str)] = &[];

// ── AI catalog (sentiment, diarization, embeddings, GGUF LLMs) ────────────────

struct AiModelInfo {
    subdir: &'static str,
    /// (filename, primary_url, fallback_url)
    files: &'static [(&'static str, &'static str, Option<&'static str>)],
    description: &'static str,
    approx_size: u64,
    note: Option<&'static str>,
}

macro_rules! cohere_bundle {
    ($repo:literal) => {
        &[
            (
                "encoder/model.onnx",
                concat!(
                    "https://huggingface.co/",
                    $repo,
                    "/resolve/main/encoder/model.onnx"
                ),
                None,
            ),
            (
                "encoder/model.onnx.data",
                concat!(
                    "https://huggingface.co/",
                    $repo,
                    "/resolve/main/encoder/model.onnx.data"
                ),
                None,
            ),
            (
                "cache_init/model.onnx",
                concat!(
                    "https://huggingface.co/",
                    $repo,
                    "/resolve/main/cache_init/model.onnx"
                ),
                None,
            ),
            (
                "cache_init/model.onnx.data",
                concat!(
                    "https://huggingface.co/",
                    $repo,
                    "/resolve/main/cache_init/model.onnx.data"
                ),
                None,
            ),
            (
                "decoder/model.onnx",
                concat!(
                    "https://huggingface.co/",
                    $repo,
                    "/resolve/main/decoder/model.onnx"
                ),
                None,
            ),
            (
                "decoder/model.onnx.data",
                concat!(
                    "https://huggingface.co/",
                    $repo,
                    "/resolve/main/decoder/model.onnx.data"
                ),
                None,
            ),
            (
                "frontend.f32",
                concat!(
                    "https://huggingface.co/",
                    $repo,
                    "/resolve/main/frontend.f32"
                ),
                None,
            ),
            (
                "tokenizer.json",
                concat!(
                    "https://huggingface.co/",
                    $repo,
                    "/resolve/main/tokenizer.json"
                ),
                None,
            ),
            (
                "manifest.json",
                concat!(
                    "https://huggingface.co/",
                    $repo,
                    "/resolve/main/manifest.json"
                ),
                None,
            ),
        ]
    };
}

const COHERE_NANO_FILES: &[(&str, &str, Option<&str>)] =
    cohere_bundle!("melser/cohere-transcribe-2.0-nano-onnx");
const COHERE_FULL_FILES: &[(&str, &str, Option<&str>)] =
    cohere_bundle!("melser/cohere-transcribe-2.0-onnx");

fn ai_model_info(model_id: &str) -> Option<AiModelInfo> {
    match model_id {
        gravai_config::COHERE_STT_NANO => Some(AiModelInfo {
            subdir: "stt/cohere-transcribe-2-onnx-nano",
            files: COHERE_NANO_FILES,
            description: "Cohere Transcribe 2 Nano — fast 14-language speech recognition (482 MB)",
            approx_size: 481_586_277,
            note: Some("Transcribes speech as spoken, including fillers."),
        }),
        gravai_config::COHERE_STT => Some(AiModelInfo {
            subdir: "stt/cohere-transcribe-2-onnx",
            files: COHERE_FULL_FILES,
            description: "Cohere Transcribe 2 — highest-accuracy 14-language speech recognition (3.5 GB)",
            approx_size: 3_464_988_864,
            note: Some("Transcribes speech as spoken. Heavier than Nano."),
        }),
        // ── Semantic search / embedding models ────────────────────────────────
        "all-minilm" => Some(AiModelInfo {
            subdir: "embeddings/all-minilm",
            files: &[
                (
                    "model.onnx",
                    "https://huggingface.co/Xenova/all-MiniLM-L6-v2/resolve/main/onnx/model.onnx",
                    None,
                ),
                (
                    "tokenizer.json",
                    "https://huggingface.co/Xenova/all-MiniLM-L6-v2/resolve/main/tokenizer.json",
                    None,
                ),
            ],
            description: "all-MiniLM-L6-v2 — fast English semantic search, 384-dim (22 MB)",
            approx_size: 23_000_000,
            note: None,
        }),
        "gemma-embed" => Some(AiModelInfo {
            subdir: "embeddings/gemma-embed",
            files: &[
                (
                    "model.onnx",
                    "https://huggingface.co/Xenova/nomic-embed-text-v1.5/resolve/main/onnx/model.onnx",
                    // Fallback to v1 if v1.5 not available
                    Some("https://huggingface.co/Xenova/nomic-embed-text-v1/resolve/main/onnx/model.onnx"),
                ),
                (
                    "tokenizer.json",
                    "https://huggingface.co/Xenova/nomic-embed-text-v1.5/resolve/main/tokenizer.json",
                    Some("https://huggingface.co/Xenova/nomic-embed-text-v1/resolve/main/tokenizer.json"),
                ),
            ],
            description: "nomic-embed-text-v1.5 — balanced multilingual, 768-dim (274 MB)",
            approx_size: 274_000_000,
            note: None,
        }),
        "bge-m3" => Some(AiModelInfo {
            subdir: "embeddings/bge-m3",
            files: &[
                (
                    "model.onnx",
                    "https://huggingface.co/onnx-community/bge-m3/resolve/main/onnx/model.onnx",
                    None,
                ),
                (
                    "tokenizer.json",
                    "https://huggingface.co/onnx-community/bge-m3/resolve/main/tokenizer.json",
                    None,
                ),
            ],
            description: "BGE-M3 — best multilingual quality, 1024-dim (572 MB)",
            approx_size: 572_000_000,
            note: None,
        }),
        // ── Sentiment and diarization ─────────────────────────────────────────
        "go-emotions" => Some(AiModelInfo {
            subdir: "sentiment/go-emotions",
            files: &[
                (
                    "model.onnx",
                    // Dedicated ONNX export repo — publicly accessible
                    "https://huggingface.co/SamLowe/roberta-base-go_emotions-onnx/resolve/main/onnx/model.onnx",
                    None,
                ),
                (
                    "tokenizer.json",
                    "https://huggingface.co/SamLowe/roberta-base-go_emotions-onnx/resolve/main/onnx/tokenizer.json",
                    None,
                ),
            ],
            description: "RoBERTa go-emotions — 28-class emotion detection for participants",
            approx_size: 500_000_000,
            note: None,
        }),
        "pyannote-segmentation" => Some(AiModelInfo {
            subdir: "diarization",
            files: &[(
                "segmentation.onnx",
                "https://huggingface.co/onnx-community/pyannote-segmentation-3.0/resolve/main/onnx/model.onnx",
                None,
            )],
            description: "Pyannote segmentation — speaker turn detection (requires HuggingFace login)",
            approx_size: 90_000_000,
            note: Some("Requires accepting the pyannote license at huggingface.co/pyannote/segmentation-3.0"),
        }),
        "wespeaker-embedding" => Some(AiModelInfo {
            subdir: "diarization",
            files: &[(
                "embedding.onnx",
                "https://github.com/k2-fsa/sherpa-onnx/releases/download/speaker-recongition-models/wespeaker_en_voxceleb_resnet34_LM.onnx",
                None,
            )],
            description: "WeSpeaker ResNet34 — tells remote voices apart (25 MB)",
            approx_size: 26_500_000,
            note: Some("Downloaded when speaker labels are on. English VoxCeleb model; it still separates other languages."),
        }),
        // ── LLM models (local GGUF inference via mistral.rs) ──────────────────
        // Note: Gemma 4 GGUF architecture is NOT supported by mistral.rs 0.8.x.
        // Gemma 4 GGUF files will appear as "Custom" with a warning if downloaded.
        "qwen3-0.6b" => Some(AiModelInfo {
            subdir: "llm",
            files: &[(
                "Qwen3-0.6B-Q4_K_M.gguf",
                "https://huggingface.co/unsloth/Qwen3-0.6B-GGUF/resolve/main/Qwen3-0.6B-Q4_K_M.gguf",
                None,
            )],
            description: "Qwen3 0.6B Q4 — tiny, instant, ~0.5 GB RAM",
            approx_size: 490_000_000,
            note: None,
        }),
        "qwen3-1.7b" => Some(AiModelInfo {
            subdir: "llm",
            files: &[(
                "Qwen3-1.7B-Q4_K_M.gguf",
                "https://huggingface.co/unsloth/Qwen3-1.7B-GGUF/resolve/main/Qwen3-1.7B-Q4_K_M.gguf",
                None,
            )],
            description: "Qwen3 1.7B Q4 — fast, lightweight, ~1.2 GB RAM",
            approx_size: 1_200_000_000,
            note: None,
        }),
        "qwen3-4b" => Some(AiModelInfo {
            subdir: "llm",
            files: &[(
                "Qwen3-4B-Q4_K_M.gguf",
                "https://huggingface.co/unsloth/Qwen3-4B-GGUF/resolve/main/Qwen3-4B-Q4_K_M.gguf",
                None,
            )],
            description: "Qwen3 4B Q4 — good balance of speed and quality, ~2.6 GB RAM",
            approx_size: 2_600_000_000,
            note: None,
        }),
        "qwen3-8b" => Some(AiModelInfo {
            subdir: "llm",
            files: &[(
                "Qwen3-8B-Q4_K_M.gguf",
                "https://huggingface.co/unsloth/Qwen3-8B-GGUF/resolve/main/Qwen3-8B-Q4_K_M.gguf",
                None,
            )],
            description: "Qwen3 8B Q4 — strong multilingual, ~5 GB RAM",
            approx_size: 5_000_000_000,
            note: None,
        }),
        "llama-3.2-3b" => Some(AiModelInfo {
            subdir: "llm",
            files: &[(
                "Llama-3.2-3B-Instruct-Q4_K_M.gguf",
                "https://huggingface.co/bartowski/Llama-3.2-3B-Instruct-GGUF/resolve/main/Llama-3.2-3B-Instruct-Q4_K_M.gguf",
                None,
            )],
            description: "Llama 3.2 3B Q4 — compact, fast, ~2 GB RAM",
            approx_size: 2_020_000_000,
            note: None,
        }),
        "phi3-mini-q4" => Some(AiModelInfo {
            subdir: "llm",
            files: &[(
                "Phi-3-mini-4k-instruct-Q4_K_M.gguf",
                "https://huggingface.co/bartowski/Phi-3-mini-4k-instruct-GGUF/resolve/main/Phi-3-mini-4k-instruct-Q4_K_M.gguf",
                None,
            )],
            description: "Phi-3 Mini 4K Q4 — 3.8B params, ~2.4 GB RAM",
            approx_size: 2_300_000_000,
            note: None,
        }),
        "mistral-7b-q4" => Some(AiModelInfo {
            subdir: "llm",
            files: &[(
                "Mistral-7B-Instruct-v0.3-Q4_K_M.gguf",
                "https://huggingface.co/bartowski/Mistral-7B-Instruct-v0.3-GGUF/resolve/main/Mistral-7B-Instruct-v0.3-Q4_K_M.gguf",
                None,
            )],
            description: "Mistral 7B Instruct v0.3 Q4 — proven quality, ~4.5 GB RAM",
            approx_size: 4_370_000_000,
            note: None,
        }),
        _ => None,
    }
}

// ── Download helpers ──────────────────────────────────────────────────────────

/// Compute progress percentage clamped to 0..=100. Returns 0 when total is 0.
fn pct(downloaded: u64, total: u64) -> u64 {
    (downloaded * 100).checked_div(total).unwrap_or(0).min(100)
}

/// Emit a `gravai:model-download` event with `model_id` + `status` and merged extras.
fn emit_download(app: &tauri::AppHandle, model_id: &str, status: &str, extras: serde_json::Value) {
    let mut payload = serde_json::json!({ "model_id": model_id, "status": status });
    if let (Some(obj), serde_json::Value::Object(extra_map)) = (payload.as_object_mut(), extras) {
        for (k, v) in extra_map {
            obj.insert(k, v);
        }
    }
    let _ = app.emit(MODEL_DOWNLOAD_EVENT, payload);
}

/// Stream `response` into `tmp_path`, calling `on_progress(downloaded, total, pct)`
/// each time the percentage changes. Returns total bytes downloaded.
/// On any error the temp file is removed before returning.
async fn stream_to_temp_file(
    response: reqwest::Response,
    tmp_path: &std::path::Path,
    mut on_progress: impl FnMut(u64, u64, u64),
) -> Result<u64, String> {
    use futures_util::StreamExt;
    use tokio::io::AsyncWriteExt;

    let total = response.content_length().unwrap_or(0);
    let mut file = tokio::fs::File::create(tmp_path)
        .await
        .map_err(|e| format!("Create: {e}"))?;
    let mut stream = response.bytes_stream();
    let mut downloaded: u64 = 0;
    let mut last_pct: u64 = 0;

    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(c) => c,
            Err(e) => {
                let _ = tokio::fs::remove_file(tmp_path).await;
                return Err(format!("Stream: {e}"));
            }
        };
        if let Err(e) = file.write_all(&chunk).await {
            let _ = tokio::fs::remove_file(tmp_path).await;
            return Err(format!("Write: {e}"));
        }
        downloaded += chunk.len() as u64;

        let cur = pct(downloaded, total);
        if cur != last_pct {
            last_pct = cur;
            on_progress(downloaded, total, cur);
        }
    }
    file.flush().await.map_err(|e| format!("Flush: {e}"))?;
    Ok(downloaded)
}

/// Download a single file with optional URL fallback. Streams to a temp file,
/// renames into place on success, emits progress events scoped to `(model_id, fname)`.
async fn download_one_file(
    app: &tauri::AppHandle,
    model_id: &str,
    fname: &str,
    file_path: &std::path::Path,
    urls: &[&str],
) -> Result<u64, String> {
    if let Some(parent) = file_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("Create dir: {e}"))?;
    }

    let client = reqwest::Client::new();
    let temp_path = file_path.with_extension("tmp");
    let mut last_err = String::new();

    for url in urls {
        info!("Downloading {model_id}/{fname} from {url}");
        emit_download(
            app,
            model_id,
            "downloading",
            serde_json::json!({ "progress": 0, "file": fname }),
        );

        let response = match client.get(*url).send().await {
            Ok(r) => r,
            Err(e) => {
                last_err = format!("HTTP: {e}");
                continue;
            }
        };
        if !response.status().is_success() {
            tracing::warn!(
                "URL for {fname} returned {}, trying next",
                response.status()
            );
            last_err = format!("HTTP {}", response.status());
            continue;
        }

        match stream_to_temp_file(response, &temp_path, |downloaded, total, p| {
            emit_download(
                app,
                model_id,
                "downloading",
                serde_json::json!({
                    "progress": p,
                    "downloaded": downloaded,
                    "total": total,
                    "file": fname,
                }),
            );
        })
        .await
        {
            Ok(downloaded) => {
                tokio::fs::rename(&temp_path, file_path)
                    .await
                    .map_err(|e| format!("Rename: {e}"))?;
                return Ok(downloaded);
            }
            Err(e) => {
                last_err = e;
                continue;
            }
        }
    }

    Err(last_err)
}

// ── Status helpers ────────────────────────────────────────────────────────────

/// Build status JSON entries for each catalog model id whose `ai_model_info` matches.
/// A model is `downloaded` only when *all* of its files are present.
fn catalog_models_status(models_dir: &std::path::Path, ids: &[&str]) -> Vec<serde_json::Value> {
    ids.iter()
        .filter_map(|&id| {
            let info = ai_model_info(id)?;
            let dir = models_dir.join(info.subdir);
            let mut downloaded = true;
            let mut actual_size: u64 = 0;
            for (fname, _, _) in info.files {
                match std::fs::metadata(dir.join(fname)) {
                    Ok(m) => actual_size += m.len(),
                    Err(_) => downloaded = false,
                }
            }
            Some(serde_json::json!({
                "id": id,
                "description": info.description,
                "approx_size": info.approx_size,
                "downloaded": downloaded,
                "actual_size": actual_size,
                "note": info.note,
            }))
        })
        .collect()
}

fn embedding_models_status(models_dir: &std::path::Path) -> Vec<serde_json::Value> {
    catalog_models_status(models_dir, &["all-minilm", "gemma-embed", "bge-m3"])
}

fn ai_models_status(models_dir: &std::path::Path) -> Vec<serde_json::Value> {
    catalog_models_status(
        models_dir,
        &[
            "go-emotions",
            "pyannote-segmentation",
            "wespeaker-embedding",
        ],
    )
}

fn llm_models_status(models_dir: &std::path::Path) -> Vec<serde_json::Value> {
    let llm_dir = models_dir.join("llm");
    let uqff_dir = llm_dir.join("uqff");
    let mut results: Vec<serde_json::Value> = Vec::new();

    // HF-ISQ models (Gemma 4) — always "available", downloaded on demand.
    for &(id, desc, note) in LLM_HF_ISQ_IDS {
        let cache_path = uqff_dir.join(format!("{id}.uqff"));
        let cached = cache_path.exists();
        let actual_size = if cached {
            std::fs::metadata(&cache_path).map(|m| m.len()).unwrap_or(0)
        } else {
            0
        };
        results.push(serde_json::json!({
            "id": id,
            "description": desc,
            "approx_size": 0,
            "downloaded": true,
            "actual_size": actual_size,
            "note": if cached { serde_json::Value::Null } else { serde_json::Value::String(note.to_string()) },
            "catalog": true,
            "hf_isq": true,
            "cached": cached,
        }));
    }

    // GGUF catalog models — reuse the generic helper, then mark each as a catalog entry.
    for mut entry in catalog_models_status(models_dir, LLM_GGUF_IDS) {
        if let Some(obj) = entry.as_object_mut() {
            obj.insert("catalog".to_string(), serde_json::Value::Bool(true));
        }
        results.push(entry);
    }

    // Filenames belonging to a catalog entry above — exclude from the "custom" scan.
    let known_files: std::collections::HashSet<String> = LLM_GGUF_IDS
        .iter()
        .filter_map(|id| ai_model_info(id))
        .flat_map(|info| info.files.iter().map(|(f, _, _)| f.to_string()))
        .collect();

    // Scan the llm/ directory for custom GGUF files not covered by the catalog.
    if llm_dir.exists() {
        if let Ok(entries) = std::fs::read_dir(&llm_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if !name.ends_with(".gguf") || known_files.contains(&name) {
                    continue;
                }
                let size = std::fs::metadata(entry.path())
                    .map(|m| m.len())
                    .unwrap_or(0);
                let id = name.trim_end_matches(".gguf").to_string();
                let note = if name.to_lowercase().contains("gemma") {
                    Some("Gemma GGUF is not supported by the inference engine — use Qwen, Llama, Phi, or Mistral")
                } else {
                    None
                };
                results.push(serde_json::json!({
                    "id": id,
                    "description": format!("Custom model — {name}"),
                    "approx_size": size,
                    "downloaded": true,
                    "actual_size": size,
                    "note": note,
                    "catalog": false,
                    "filename": name,
                }));
            }
        }
    }

    results
}

/// Models a snapshot needs that are not on disk: `{id, approx_size}`.
/// Lets the Setups menu say whether a setup is ready to record with.
pub(crate) fn missing_models(snapshot: &gravai_config::setups::Snapshot) -> Vec<serde_json::Value> {
    let dir = gravai_config::models_dir();
    let mut needed: Vec<String> = vec![snapshot.transcription.model.clone()];
    if snapshot.llm.provider == "local" {
        needed.push(snapshot.llm.local_model.clone());
    }
    if snapshot.features.sentiment.enabled {
        needed.push("go-emotions".into());
    }
    if snapshot.features.diarization.enabled {
        needed.push("wespeaker-embedding".into());
        if snapshot.features.diarization.model == "pyannote" {
            needed.push("pyannote-segmentation".into());
        }
    }
    if snapshot.vad.engine == "silero" {
        needed.push("silero_vad".into());
    }
    needed
        .into_iter()
        .filter_map(|id| {
            let (present, size) = if id == "silero_vad" {
                (dir.join(gravai_models::SILERO_VAD_FILE).exists(), 2_300_000)
            } else if let Some(info) = ai_model_info(&id) {
                let sub = dir.join(info.subdir);
                (
                    info.files.iter().all(|(f, _, _)| sub.join(f).exists()),
                    info.approx_size,
                )
            } else if let Some((_, _, size)) = WHISPER_MODELS.iter().find(|(w, _, _)| *w == id) {
                let len = std::fs::metadata(dir.join(format!("ggml-{id}.bin")))
                    .map(|m| m.len())
                    .unwrap_or(0);
                (len >= MIN_MODEL_SIZE, *size)
            } else {
                // A custom GGUF in llm/, or an id we do not know: trust it if the file is there.
                (dir.join("llm").join(format!("{id}.gguf")).exists(), 0)
            };
            (!present).then(|| serde_json::json!({ "id": id, "approx_size": size }))
        })
        .collect()
}

// ── Tauri commands ────────────────────────────────────────────────────────────

/// Get list of all models with download status.
#[tauri::command]
pub async fn get_models_status() -> Result<serde_json::Value, String> {
    let models_dir = gravai_config::models_dir();
    let mut whisper_models: Vec<serde_json::Value> = WHISPER_MODELS
        .iter()
        .map(|(id, desc, approx_size)| {
            let path = models_dir.join(format!("ggml-{id}.bin"));
            let exists = path.exists();
            let actual_size = if exists {
                std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0)
            } else {
                0
            };
            // Flag as corrupted if file exists but is way too small.
            let corrupted = exists && actual_size < MIN_MODEL_SIZE;
            if corrupted {
                tracing::warn!(
                    "Model ggml-{id}.bin appears corrupted ({actual_size} bytes, expected ~{approx_size})"
                );
            }
            with_hints(serde_json::json!({
                "id": id,
                "description": desc,
                "approx_size": approx_size,
                "downloaded": exists && !corrupted,
                "corrupted": corrupted,
                "actual_size": actual_size,
                "path": path.display().to_string(),
            }))
        })
        .collect();
    whisper_models.extend(
        catalog_models_status(&models_dir, gravai_config::COHERE_STT_IDS)
            .into_iter()
            .map(with_hints),
    );

    let silero_path = models_dir.join(gravai_models::SILERO_VAD_FILE);
    let silero_size = std::fs::metadata(&silero_path)
        .map(|m| m.len())
        .unwrap_or(0);
    let silero = serde_json::json!({
        "id": "silero_vad",
        "description": "Silero VAD — voice activity detection",
        "approx_size": 2_300_000,
        "downloaded": silero_path.exists(),
        "actual_size": silero_size,
    });

    Ok(serde_json::json!({
        "whisper_models": whisper_models,
        "silero_vad": silero,
        "ai_models": ai_models_status(&models_dir),
        "embedding_models": embedding_models_status(&models_dir).into_iter().map(with_hints).collect::<Vec<_>>(),
        "llm_models": llm_models_status(&models_dir).into_iter().map(with_hints).collect::<Vec<_>>(),
        "models_dir": models_dir.display().to_string(),
    }))
}

/// Download a specific Whisper model (or AI/embedding/LLM-GGUF catalog model).
/// Emits progress events via `gravai:model-download`.
#[tauri::command]
pub async fn download_model(app: tauri::AppHandle, model_id: String) -> Result<String, String> {
    let models_dir = gravai_config::models_dir();
    let _ = std::fs::create_dir_all(&models_dir);

    if model_id == "silero_vad" {
        let emit = |status: &str, progress: u32, message: Option<String>| {
            let _ = app.emit(
                "gravai:model-download",
                serde_json::json!({ "model_id": "silero_vad", "status": status, "progress": progress, "message": message }),
            );
        };
        emit("downloading", 0, None);
        return match gravai_models::download_silero_vad().await {
            Ok(()) => {
                emit("complete", 100, None);
                Ok("Silero VAD downloaded".into())
            }
            Err(e) => {
                emit("error", 0, Some(e.clone()));
                Err(e)
            }
        };
    }

    let filename = format!("ggml-{model_id}.bin");
    let path = models_dir.join(&filename);

    if path.exists() {
        return Ok(format!("{filename} already downloaded"));
    }

    // Catalog AI / embedding / LLM-GGUF models (one or more files in a subdir).
    if let Some(ai_info) = ai_model_info(&model_id) {
        let dir = models_dir.join(ai_info.subdir);
        let _ = std::fs::create_dir_all(&dir);

        for (fname, primary_url, fallback_url) in ai_info.files {
            let file_path = dir.join(fname);
            if file_path.exists() {
                continue;
            }

            let mut urls: Vec<&str> = vec![primary_url];
            if let Some(fb) = fallback_url {
                urls.push(fb);
            }

            if let Err(e) = download_one_file(&app, &model_id, fname, &file_path, &urls).await {
                return Err(format!("Download failed for {fname}: {e}"));
            }
        }

        emit_download(
            &app,
            &model_id,
            "complete",
            serde_json::json!({ "progress": 100 }),
        );
        return Ok(format!("Downloaded {model_id} model files"));
    }

    // Whisper model — single-file download with size validation.
    let url =
        format!("https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-{model_id}.bin");

    info!("Downloading Whisper model {model_id} from {url}");
    emit_download(
        &app,
        &model_id,
        "downloading",
        serde_json::json!({ "progress": 0 }),
    );

    let client = reqwest::Client::new();
    let response = client
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("HTTP: {e}"))?;

    if !response.status().is_success() {
        let msg = format!("HTTP {}", response.status());
        emit_download(
            &app,
            &model_id,
            "error",
            serde_json::json!({ "message": &msg }),
        );
        return Err(format!("Download failed: {msg}"));
    }

    let temp_path = path.with_extension("tmp");
    let downloaded = stream_to_temp_file(response, &temp_path, |downloaded, total, p| {
        emit_download(
            &app,
            &model_id,
            "downloading",
            serde_json::json!({
                "progress": p,
                "downloaded": downloaded,
                "total": total,
            }),
        );
    })
    .await?;

    if downloaded < MIN_MODEL_SIZE {
        let _ = tokio::fs::remove_file(&temp_path).await;
        let msg = format!(
            "Download appears corrupted ({downloaded} bytes, expected > 1MB). Deleted temp file."
        );
        emit_download(
            &app,
            &model_id,
            "error",
            serde_json::json!({ "message": &msg }),
        );
        return Err(msg);
    }

    tokio::fs::rename(&temp_path, &path)
        .await
        .map_err(|e| format!("Rename: {e}"))?;

    emit_download(
        &app,
        &model_id,
        "complete",
        serde_json::json!({ "progress": 100 }),
    );

    info!(
        "Downloaded Whisper model {model_id} ({} MB)",
        downloaded / BYTES_PER_MIB
    );
    Ok(format!(
        "Downloaded {} ({:.0} MB)",
        filename,
        downloaded as f64 / BYTES_PER_MIB as f64
    ))
}

/// Delete a downloaded model to free disk space.
#[tauri::command]
pub async fn delete_model(model_id: String) -> Result<String, String> {
    let models_dir = gravai_config::models_dir();

    if model_id == "silero_vad" {
        let path = models_dir.join(gravai_models::SILERO_VAD_FILE);
        if path.exists() {
            std::fs::remove_file(&path).map_err(|e| format!("Delete: {e}"))?;
        }
        return Ok("Deleted Silero VAD".into());
    }

    // These two files share `diarization/`. Deleting one must leave the other.
    if model_id == "pyannote-segmentation" || model_id == "wespeaker-embedding" {
        let filename = if model_id == "wespeaker-embedding" {
            "embedding.onnx"
        } else {
            "segmentation.onnx"
        };
        let path = models_dir.join("diarization").join(filename);
        if path.exists() {
            std::fs::remove_file(&path).map_err(|e| format!("Delete: {e}"))?;
        }
        return Ok(format!("Deleted {model_id} model"));
    }

    // Handle AI model deletion (sentiment/diarization subdirs)
    if let Some(info) = ai_model_info(&model_id) {
        let dir = models_dir.join(info.subdir);
        if dir.exists() {
            std::fs::remove_dir_all(&dir).map_err(|e| format!("Delete: {e}"))?;
            info!("Deleted AI model directory: {}", dir.display());
            return Ok(format!("Deleted {model_id} model"));
        }
        return Ok("Model not found".into());
    }

    // Whisper model
    let path = models_dir.join(format!("ggml-{model_id}.bin"));
    if path.exists() {
        std::fs::remove_file(&path).map_err(|e| format!("Delete: {e}"))?;
        info!("Deleted model ggml-{model_id}.bin");
        Ok(format!("Deleted ggml-{model_id}.bin"))
    } else {
        Ok("Model not found".into())
    }
}

// ── LLM engine lifecycle commands ────────────────────────────────────────────

/// Get the current LLM engine status.
#[tauri::command]
pub async fn get_llm_status(state: State<'_, Arc<AppState>>) -> Result<serde_json::Value, String> {
    let config = state.config.read().await;
    let loaded_model = gravai_intelligence::local_engine::engine_status().await;
    Ok(serde_json::json!({
        "provider": config.llm.provider,
        "loaded": loaded_model.is_some(),
        "model_id": loaded_model,
        "configured_model": config.llm.local_model,
    }))
}

/// Eagerly load the local LLM engine for a given model ID.
#[tauri::command]
pub async fn preload_llm_engine(model_id: String) -> Result<String, String> {
    info!("Preloading LLM engine: {model_id}");
    gravai_intelligence::local_engine::get_or_load_engine(&model_id).await?;
    Ok(format!("LLM engine loaded: {model_id}"))
}

/// Unload the local LLM engine to free RAM/VRAM.
#[tauri::command]
pub async fn unload_llm_engine() -> Result<String, String> {
    gravai_intelligence::local_engine::unload_engine().await;
    Ok("LLM engine unloaded".into())
}

/// Download a GGUF model from a custom URL into the llm/ models directory.
#[tauri::command]
pub async fn download_llm_from_url(
    app: tauri::AppHandle,
    url: String,
    filename: String,
) -> Result<String, String> {
    let models_dir = gravai_config::models_dir();
    let llm_dir = models_dir.join("llm");
    let _ = std::fs::create_dir_all(&llm_dir);

    if !filename.ends_with(".gguf") {
        return Err("Filename must end with .gguf".into());
    }

    let path = llm_dir.join(&filename);
    if path.exists() {
        return Ok(format!("{filename} already downloaded"));
    }

    info!("Downloading custom LLM from {url} as {filename}");
    let downloaded = download_one_file(&app, &filename, &filename, &path, &[&url]).await?;

    emit_download(
        &app,
        &filename,
        "complete",
        serde_json::json!({ "progress": 100 }),
    );

    info!("Custom LLM downloaded: {filename} ({downloaded} bytes)");
    Ok(format!("Downloaded {filename}"))
}

/// Delete a specific LLM model file from the llm/ directory.
#[tauri::command]
pub async fn delete_llm_model(model_id: String) -> Result<String, String> {
    let models_dir = gravai_config::models_dir();

    // Check catalog first
    if let Some(info) = ai_model_info(&model_id) {
        if info.subdir == "llm" {
            let dir = models_dir.join("llm");
            for (fname, _, _) in info.files {
                let p = dir.join(fname);
                if p.exists() {
                    std::fs::remove_file(&p).map_err(|e| format!("Delete: {e}"))?;
                }
            }
            info!("Deleted LLM model: {model_id}");
            return Ok(format!("Deleted {model_id}"));
        }
    }

    // Custom model: try filename directly, or with .gguf suffix
    let llm_dir = models_dir.join("llm");
    let candidates = [
        llm_dir.join(format!("{model_id}.gguf")),
        llm_dir.join(&model_id),
    ];
    for p in &candidates {
        if p.exists() {
            std::fs::remove_file(p).map_err(|e| format!("Delete: {e}"))?;
            info!("Deleted custom LLM: {}", p.display());
            return Ok(format!("Deleted {model_id}"));
        }
    }

    Err(format!("LLM model not found: {model_id}"))
}

#[cfg(test)]
mod tests {
    use super::ai_model_info;

    #[test]
    fn cohere_downloads_include_every_bundle_file() {
        for id in gravai_config::COHERE_STT_IDS {
            let info = ai_model_info(id).unwrap_or_else(|| panic!("{id} is not in the catalog"));
            let names: Vec<&str> = info.files.iter().map(|(name, _, _)| *name).collect();
            for required in gravai_config::COHERE_STT_FILES {
                assert!(
                    names.contains(required),
                    "{id} download list is missing {required}"
                );
            }
            assert!(info.subdir.ends_with(id));
        }
    }
}
