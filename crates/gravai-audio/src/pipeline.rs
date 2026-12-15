//! VAD-triggered transcription pipeline.
//!
//! Ported from ears-rust-api session.rs process_source + finalize_utterance.
//! Receives 16kHz mono audio, runs VAD, accumulates speech, transcribes on pause.

use std::sync::Arc;

use tokio::sync::mpsc;
use tracing::{debug, info};

use crate::echo::EchoSuppressor;
use crate::vad::VadProvider;

/// Result of processing a finalized utterance.
#[derive(Debug, Clone)]
pub struct Utterance {
    pub text: String,
    pub source: String,
    pub speaker: Option<String>,
    pub timestamp: chrono::DateTime<chrono::Utc>,
    /// Milliseconds from the start of the recording session when speech began.
    pub start_ms: i64,
    /// Milliseconds from the start of the recording session when speech ended.
    pub end_ms: i64,
    /// Voice vector for this line, stored so the recording can be relabeled on stop.
    pub embedding: Option<Vec<f32>>,
}

/// Callback invoked when a new utterance is finalized.
pub type OnUtterance = Arc<dyn Fn(Utterance) + Send + Sync>;

/// Live text for the sentence still being recognized. Empty text clears it.
pub type OnPreview = Arc<dyn Fn(&str) + Send + Sync>;

/// Start a Cohere preview once this much speech has arrived.
const PREVIEW_MIN_SAMPLES: usize = 6_400;
/// Wait for this much new audio before transcribing the buffer again.
const PREVIEW_STEP_SAMPLES: usize = 8_000;
/// A preview only listens to this much of the newest speech, so a long line
/// keeps updating instead of re-reading everything from its start each time.
const PREVIEW_WINDOW_SAMPLES: usize = 16_000 * 8;
/// A finished preview can stand in for the final pass when the buffer barely grew.
const PREVIEW_REUSE_SLACK: usize = 4_800;
/// Trial: Cohere waits at least this long before saving a line. Revert the
/// commit that introduced this constant to follow "End a sentence after" again.
const LIVE_COMMIT_PAUSE_SECONDS: f32 = 2.0;
/// Trial: continuous Cohere speech stays on one line at least this long.
const LIVE_MIN_LINE_SECONDS: f32 = 30.0;

fn commit_pause_seconds(configured: f32, live: bool) -> f32 {
    if live {
        configured.max(LIVE_COMMIT_PAUSE_SECONDS)
    } else {
        configured
    }
}

fn line_limit_seconds(configured: f32, live: bool) -> f32 {
    if live {
        configured.max(LIVE_MIN_LINE_SECONDS)
    } else {
        configured
    }
}

/// Configuration for the pipeline.
pub struct PipelineConfig {
    pub pause_seconds: f32,
    pub min_utterance_seconds: f32,
    pub max_utterance_seconds: f32,
    pub sample_rate: u32, // 16000 for transcription path
    /// How many other people this recording can name.
    pub max_speakers: u8,
}

impl Default for PipelineConfig {
    fn default() -> Self {
        Self {
            pause_seconds: 0.5,
            min_utterance_seconds: 0.3,
            max_utterance_seconds: 30.0,
            sample_rate: 16000,
            max_speakers: 10,
        }
    }
}

impl PipelineConfig {
    pub fn from_app_config(config: &gravai_config::AppConfig) -> Self {
        Self {
            pause_seconds: config.vad.pause_seconds,
            min_utterance_seconds: config.vad.silero.min_utterance_seconds,
            max_utterance_seconds: config.vad.silero.max_utterance_seconds,
            sample_rate: 16000,
            max_speakers: config.features.diarization.max_speakers,
        }
    }
}

/// All inputs needed to run a transcription pipeline for one audio source.
pub struct PipelineInput {
    pub rx: mpsc::Receiver<Vec<f32>>,
    pub source: String,
    pub vad: Box<dyn VadProvider>,
    pub transcriber: Option<Arc<dyn gravai_transcription::TranscriptionProvider>>,
    pub echo_suppressor: Arc<tokio::sync::Mutex<EchoSuppressor>>,
    /// When false, skip the cross-source similarity check entirely.
    pub echo_enabled: bool,
    pub diarizer: Option<Arc<dyn gravai_intelligence::DiarizationProvider>>,
    /// Voice model that keeps Remote 1 and Remote 2 stable across sentences.
    pub embedder: Option<Arc<dyn gravai_intelligence::SpeakerEmbedder>>,
    pub config: PipelineConfig,
    pub on_utterance: OnUtterance,
    /// Shows words before the sentence is committed. Unused for Whisper.
    pub on_preview: Option<OnPreview>,
    pub active: Arc<std::sync::atomic::AtomicBool>,
}

/// Run the VAD-triggered transcription pipeline for one audio source.
///
/// This is the core audio processing loop ported from ears' `process_source`.
/// It receives 16kHz mono audio chunks, runs VAD, accumulates speech segments,
/// and calls the transcription provider when silence is detected.
pub async fn run_pipeline(input: PipelineInput) {
    let PipelineInput {
        mut rx,
        source,
        mut vad,
        transcriber,
        echo_suppressor,
        echo_enabled,
        diarizer,
        embedder,
        config: pipeline_config,
        on_utterance,
        on_preview,
        active,
    } = input;

    let live_text = transcriber
        .as_ref()
        .is_some_and(|engine| engine.streams_live_text());
    let mut preview: Option<RunningPreview> = None;
    let mut last_preview_samples: usize = 0;
    let preview_line = Arc::new(std::sync::Mutex::new(String::new()));

    let sr = pipeline_config.sample_rate;
    let pause_samples =
        (sr as f32 * commit_pause_seconds(pipeline_config.pause_seconds, live_text)) as usize;
    let min_samples = (sr as f32 * pipeline_config.min_utterance_seconds) as usize;
    let max_samples =
        (sr as f32 * line_limit_seconds(pipeline_config.max_utterance_seconds, live_text)) as usize;

    let mut speech_buffer: Vec<f32> = Vec::new();
    let mut silence_count: usize = 0;
    let mut last_text: Option<String> = None;
    let mut speaker_bank = embedder
        .as_ref()
        .map(|_| gravai_intelligence::SpeakerBank::new(pipeline_config.max_speakers as usize));

    let mut total_samples: usize = 0;
    let mut speech_start_sample: usize = 0;
    let mut speech_end_sample: usize = 0;

    info!(
        "Transcription pipeline started for source: {source} (live text {live_text}, previews {})",
        on_preview.is_some()
    );

    while active.load(std::sync::atomic::Ordering::Relaxed) {
        let chunk = tokio::select! {
            c = rx.recv() => {
                match c {
                    Some(c) => c,
                    None => break,
                }
            }
            _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => {
                continue;
            }
        };

        let is_speech = vad.is_speech(&chunk);

        if is_speech {
            if speech_buffer.is_empty() {
                speech_start_sample = total_samples;
            }
            speech_end_sample = total_samples + chunk.len();

            speech_buffer.extend_from_slice(&chunk);
            silence_count = 0;

            // Force-split long utterances
            if speech_buffer.len() >= max_samples {
                commit_speech(
                    &mut speech_buffer,
                    &mut preview,
                    &source,
                    &transcriber,
                    &echo_suppressor,
                    echo_enabled,
                    &mut last_text,
                    &diarizer,
                    &embedder,
                    speaker_bank.as_mut(),
                    speech_start_sample,
                    speech_end_sample,
                    sr,
                    &on_utterance,
                    &on_preview,
                    min_samples,
                    &mut last_preview_samples,
                )
                .await;
            } else if live_text {
                maybe_start_preview(
                    &mut preview,
                    &mut last_preview_samples,
                    &speech_buffer,
                    &transcriber,
                    &on_preview,
                    &preview_line,
                )
                .await;
            }
        } else {
            silence_count += chunk.len();
            if !speech_buffer.is_empty() && silence_count >= pause_samples {
                commit_speech(
                    &mut speech_buffer,
                    &mut preview,
                    &source,
                    &transcriber,
                    &echo_suppressor,
                    echo_enabled,
                    &mut last_text,
                    &diarizer,
                    &embedder,
                    speaker_bank.as_mut(),
                    speech_start_sample,
                    speech_end_sample,
                    sr,
                    &on_utterance,
                    &on_preview,
                    min_samples,
                    &mut last_preview_samples,
                )
                .await;
                silence_count = 0;
            }
        }

        total_samples += chunk.len();
    }

    // Flush remaining speech
    if !speech_buffer.is_empty() {
        commit_speech(
            &mut speech_buffer,
            &mut preview,
            &source,
            &transcriber,
            &echo_suppressor,
            echo_enabled,
            &mut last_text,
            &diarizer,
            &embedder,
            speaker_bank.as_mut(),
            speech_start_sample,
            speech_end_sample,
            sr,
            &on_utterance,
            &on_preview,
            min_samples,
            &mut last_preview_samples,
        )
        .await;
    }

    debug!("Transcription pipeline for {source} ended");
}

/// Result of finalize: one speaker turn of transcribed text.
struct FinalizeResult {
    text: String,
    speaker: Option<String>,
    embedding: Option<Vec<f32>>,
    start_offset_ms: i64,
    end_offset_ms: i64,
}

struct SpeechTurn {
    start_ms: u64,
    end_ms: u64,
    speaker: String,
    embedding: Option<Vec<f32>>,
}

fn emit_lines(
    results: Vec<FinalizeResult>,
    last_text: &mut Option<String>,
    speech_start_sample: usize,
    speech_end_sample: usize,
    sample_rate: u32,
    source: &str,
    on_utterance: &OnUtterance,
) {
    if results.is_empty() {
        return;
    }
    *last_text = Some(
        results
            .iter()
            .map(|result| result.text.as_str())
            .collect::<Vec<_>>()
            .join(" "),
    );
    for result in results {
        let (start_ms, end_ms) =
            utterance_window_ms(speech_start_sample, speech_end_sample, sample_rate, &result);
        on_utterance(Utterance {
            text: result.text,
            source: source.to_string(),
            speaker: result.speaker,
            timestamp: chrono::Utc::now(),
            start_ms,
            end_ms,
            embedding: result.embedding,
        });
    }
}

fn utterance_window_ms(
    speech_start_sample: usize,
    speech_end_sample: usize,
    sample_rate: u32,
    result: &FinalizeResult,
) -> (i64, i64) {
    let utterance_start_ms = (speech_start_sample as i64 * 1000) / sample_rate as i64;
    let utterance_end_ms = (speech_end_sample as i64 * 1000) / sample_rate as i64;
    let utterance_duration_ms = (utterance_end_ms - utterance_start_ms).max(0);

    let start_offset_ms = result.start_offset_ms.clamp(0, utterance_duration_ms);
    let end_offset_ms = result
        .end_offset_ms
        .clamp(start_offset_ms, utterance_duration_ms);

    (
        utterance_start_ms + start_offset_ms,
        utterance_start_ms + end_offset_ms,
    )
}

struct RunningPreview {
    task: tokio::task::JoinHandle<Result<String, ()>>,
    samples: usize,
    /// The preview heard only the end of the buffer, so it can't be the final text.
    windowed: bool,
}

fn spawn_preview(
    engine: Arc<dyn gravai_transcription::TranscriptionProvider>,
    audio: Vec<f32>,
    on_preview: OnPreview,
    line: Arc<std::sync::Mutex<String>>,
) -> RunningPreview {
    let samples = audio.len();
    let windowed = samples > PREVIEW_WINDOW_SAMPLES;
    let task = tokio::task::spawn_blocking(move || {
        let started = std::time::Instant::now();
        debug!(
            "Preview pass starting: line {:.1}s, windowed {windowed}",
            samples as f32 / 16_000.0
        );
        let mut first_ms: Option<u128> = None;
        let mut partials = 0usize;
        let mut shown = String::new();
        let tail = &audio[samples.saturating_sub(PREVIEW_WINDOW_SAMPLES)..];
        // Fold what this pass heard into the whole line and show that.
        let mut show = |text: &str, last: bool| {
            let mut line = line.lock().unwrap_or_else(|e| e.into_inner());
            let next = if windowed {
                match merge_live(&line, text) {
                    Some(merged) => merged,
                    None if last && !text.trim().is_empty() => {
                        format!("{} {}", line.trim(), text.trim())
                            .trim()
                            .to_string()
                    }
                    None => return,
                }
            } else {
                let text = text.trim();
                // A fresh pass starts again from the first words. Wait until it
                // has caught up with what is showing instead of cutting it short.
                if !last && text.split_whitespace().count() < line.split_whitespace().count() {
                    return;
                }
                text.to_string()
            };
            *line = next.clone();
            if next != shown {
                shown = next.clone();
                on_preview(&next);
            }
        };
        let result = engine.transcribe_live(tail, &mut |text| {
            partials += 1;
            first_ms.get_or_insert(started.elapsed().as_millis());
            show(text, false);
        });
        debug!(
            "Preview pass: line {:.1}s, heard {:.1}s, first text after {:?} ms, {} partials, done in {} ms",
            samples as f32 / 16_000.0,
            tail.len() as f32 / 16_000.0,
            first_ms,
            partials,
            started.elapsed().as_millis()
        );
        match result {
            Ok(segments) => {
                let text = segments
                    .iter()
                    .map(|segment| segment.text.as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                let text = text.trim().to_string();
                if !text.is_empty() {
                    show(&text, true);
                }
                Ok(text)
            }
            Err(error) => {
                debug!("Live transcription failed: {error}");
                Err(())
            }
        }
    });
    RunningPreview {
        task,
        samples,
        windowed,
    }
}

fn live_word(word: &str) -> String {
    word.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// Join text heard from the newest audio onto the line already shown, by finding
/// where the shown line's ending reappears. `None` when they share nothing yet.
fn merge_live(shown: &str, heard: &str) -> Option<String> {
    let shown_words: Vec<&str> = shown.split_whitespace().collect();
    let heard_words: Vec<&str> = heard.split_whitespace().collect();
    if shown_words.is_empty() {
        return (!heard_words.is_empty()).then(|| heard_words.join(" "));
    }
    if heard_words.is_empty() {
        return None;
    }
    let shown_norm: Vec<String> = shown_words.iter().map(|w| live_word(w)).collect();
    let heard_norm: Vec<String> = heard_words.iter().map(|w| live_word(w)).collect();
    // The last words of the line may have been reworded, so also try without them.
    for dropped in 0..=2usize {
        let Some(end) = shown_words.len().checked_sub(dropped) else {
            break;
        };
        for run in (1..=end.min(10)).rev() {
            let lone_short = run == 1 && shown_norm[end - 1].len() < 5;
            if run == 1 && lone_short || shown_norm[end - run..end].iter().any(String::is_empty) {
                continue;
            }
            let needle = &shown_norm[end - run..end];
            let Some(at) = heard_norm.windows(run).position(|w| w == needle) else {
                continue;
            };
            let mut merged: Vec<&str> = shown_words[..end].to_vec();
            merged.extend_from_slice(&heard_words[at + run..]);
            if merged.len() < shown_words.len() {
                return Some(shown_words.join(" "));
            }
            return Some(merged.join(" "));
        }
    }
    None
}

async fn maybe_start_preview(
    preview: &mut Option<RunningPreview>,
    last_preview_samples: &mut usize,
    speech: &[f32],
    transcriber: &Option<Arc<dyn gravai_transcription::TranscriptionProvider>>,
    on_preview: &Option<OnPreview>,
    line: &Arc<std::sync::Mutex<String>>,
) {
    if let Some(job) = preview.as_mut() {
        if job.task.is_finished() {
            let job = preview.take().expect("preview just checked");
            if let Err(error) = job.task.await {
                tracing::warn!("Preview pass crashed: {error}");
            }
            *last_preview_samples = job.samples;
        }
    }
    let Some(on_preview) = on_preview.clone() else {
        return;
    };
    let Some(engine) = transcriber.clone() else {
        return;
    };
    if preview.is_some() || speech.len() < PREVIEW_MIN_SAMPLES {
        return;
    }
    if *last_preview_samples != 0
        && speech.len() < last_preview_samples.saturating_add(PREVIEW_STEP_SAMPLES)
    {
        return;
    }
    if *last_preview_samples == 0 {
        line.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
    *preview = Some(spawn_preview(
        engine,
        speech.to_vec(),
        on_preview,
        Arc::clone(line),
    ));
}

fn preview_matches(buffer_len: usize, covered: usize) -> bool {
    buffer_len.saturating_sub(covered) < PREVIEW_REUSE_SLACK
}

async fn reusable_preview(
    preview: &mut Option<RunningPreview>,
    buffer_len: usize,
) -> Option<String> {
    let job = preview.take()?;
    let samples = job.samples;
    let windowed = job.windowed;
    let text = match job.task.await {
        Ok(Ok(text)) => text,
        _ => return None,
    };
    if windowed || text.is_empty() || !preview_matches(buffer_len, samples) {
        None
    } else {
        Some(text)
    }
}

#[allow(clippy::too_many_arguments)]
async fn commit_speech(
    speech_buffer: &mut Vec<f32>,
    preview: &mut Option<RunningPreview>,
    source: &str,
    transcriber: &Option<Arc<dyn gravai_transcription::TranscriptionProvider>>,
    echo_suppressor: &Arc<tokio::sync::Mutex<EchoSuppressor>>,
    echo_enabled: bool,
    last_text: &mut Option<String>,
    diarizer: &Option<Arc<dyn gravai_intelligence::DiarizationProvider>>,
    embedder: &Option<Arc<dyn gravai_intelligence::SpeakerEmbedder>>,
    speaker_bank: Option<&mut gravai_intelligence::SpeakerBank>,
    speech_start_sample: usize,
    speech_end_sample: usize,
    sample_rate: u32,
    on_utterance: &OnUtterance,
    on_preview: &Option<OnPreview>,
    min_samples: usize,
    last_preview_samples: &mut usize,
) {
    if speech_buffer.len() < min_samples {
        if let Some(job) = preview.take() {
            let _ = job.task.await;
        }
        speech_buffer.clear();
        *last_preview_samples = 0;
        if let Some(preview) = on_preview {
            preview("");
        }
        return;
    }
    let reused = reusable_preview(preview, speech_buffer.len()).await;
    let results = finalize(
        speech_buffer,
        source,
        transcriber,
        echo_suppressor,
        echo_enabled,
        last_text,
        diarizer,
        embedder,
        speaker_bank,
        on_preview,
        reused,
    )
    .await;
    if results.is_empty() {
        if let Some(preview) = on_preview {
            preview("");
        }
    }
    emit_lines(
        results,
        last_text,
        speech_start_sample,
        speech_end_sample,
        sample_rate,
        source,
        on_utterance,
    );
    speech_buffer.clear();
    *last_preview_samples = 0;
}

/// Transcribe accumulated audio, label who is speaking, and apply filters.
#[allow(clippy::too_many_arguments)]
async fn finalize(
    audio: &[f32],
    source: &str,
    transcriber: &Option<Arc<dyn gravai_transcription::TranscriptionProvider>>,
    echo_suppressor: &Arc<tokio::sync::Mutex<EchoSuppressor>>,
    echo_enabled: bool,
    last_text: &Option<String>,
    diarizer: &Option<Arc<dyn gravai_intelligence::DiarizationProvider>>,
    embedder: &Option<Arc<dyn gravai_intelligence::SpeakerEmbedder>>,
    speaker_bank: Option<&mut gravai_intelligence::SpeakerBank>,
    on_preview: &Option<OnPreview>,
    reused_text: Option<String>,
) -> Vec<FinalizeResult> {
    let Some(engine) = transcriber.as_ref() else {
        return Vec::new();
    };

    let segments = if let Some(text) = reused_text.filter(|text| !text.is_empty()) {
        let end_ms = ((audio.len() as u64) * 1000) / 16_000;
        vec![gravai_transcription::TranscriptionSegment {
            start_ms: 0,
            end_ms: end_ms.max(1),
            text,
            confidence: 0.0,
            language: None,
        }]
    } else {
        let engine = Arc::clone(engine);
        let audio_owned = audio.to_vec();
        let on_preview = on_preview.clone();
        let live = engine.streams_live_text();
        match tokio::task::spawn_blocking(move || {
            if live {
                let mut shown = String::new();
                engine.transcribe_live(&audio_owned, &mut |text| {
                    if text != shown {
                        shown = text.to_string();
                        if let Some(preview) = &on_preview {
                            preview(text);
                        }
                    }
                })
            } else {
                engine.transcribe(&audio_owned)
            }
        })
        .await
        {
            Ok(Ok(segments)) => segments,
            Ok(Err(error)) => {
                debug!("Transcription failed: {error}");
                return Vec::new();
            }
            Err(error) => {
                debug!("Transcription task failed: {error}");
                return Vec::new();
            }
        }
    };
    if segments.is_empty() {
        return Vec::new();
    }

    let text = segments
        .iter()
        .map(|segment| segment.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let text = text.trim().to_string();
    if text.is_empty() {
        return Vec::new();
    }

    if let Some(previous) = last_text {
        if text.trim().to_lowercase() == previous.trim().to_lowercase() {
            debug!(
                "Repeat suppressed ({source}): {}",
                &text[..text.len().min(60)]
            );
            return Vec::new();
        }
    }

    if echo_enabled {
        let mut suppressor = echo_suppressor.lock().await;
        if suppressor.is_echo(&text, source) {
            debug!(
                "Echo suppressed ({source}): {}",
                &text[..text.len().min(60)]
            );
            return Vec::new();
        }
        suppressor.add(&text, source);
    }

    let audio_ms = ((audio.len() as u64) * 1000) / 16_000;
    let turns = if source == "microphone" || source == "mic" {
        vec![SpeechTurn {
            start_ms: 0,
            end_ms: audio_ms.max(1),
            speaker: "You".to_string(),
            embedding: None,
        }]
    } else {
        label_remote_turns(audio, diarizer, embedder, speaker_bank).await
    };
    split_by_turns(&segments, &turns)
}

async fn label_remote_turns(
    audio: &[f32],
    diarizer: &Option<Arc<dyn gravai_intelligence::DiarizationProvider>>,
    embedder: &Option<Arc<dyn gravai_intelligence::SpeakerEmbedder>>,
    mut speaker_bank: Option<&mut gravai_intelligence::SpeakerBank>,
) -> Vec<SpeechTurn> {
    let audio_ms = ((audio.len() as u64) * 1000) / 16_000;
    let whole = || SpeechTurn {
        start_ms: 0,
        end_ms: audio_ms.max(1),
        speaker: "Remote".to_string(),
        embedding: None,
    };
    let Some(embedder) = embedder else {
        return vec![whole()];
    };

    let audio_owned = audio.to_vec();
    let diarizer = diarizer.clone();
    let embedder = Arc::clone(embedder);
    let prepared = tokio::task::spawn_blocking(move || {
        prepare_speaker_groups(&audio_owned, diarizer.as_deref(), embedder.as_ref())
    })
    .await
    .unwrap_or_default();
    if prepared.is_empty() {
        return vec![whole()];
    }

    let mut turns = Vec::new();
    for group in prepared {
        let speaker = match (speaker_bank.as_deref_mut(), group.embedding.as_ref()) {
            (Some(bank), Some(embedding)) => bank.assign(embedding, group.duration_ms),
            _ => "Remote".to_string(),
        };
        for (start_ms, end_ms) in group.ranges {
            turns.push(SpeechTurn {
                start_ms,
                end_ms,
                speaker: speaker.clone(),
                embedding: group.embedding.clone(),
            });
        }
    }
    if turns.is_empty() {
        vec![whole()]
    } else {
        turns
    }
}

struct PreparedGroup {
    ranges: Vec<(u64, u64)>,
    embedding: Option<Vec<f32>>,
    duration_ms: u64,
}

fn prepare_speaker_groups(
    audio: &[f32],
    diarizer: Option<&dyn gravai_intelligence::DiarizationProvider>,
    embedder: &dyn gravai_intelligence::SpeakerEmbedder,
) -> Vec<PreparedGroup> {
    let total_ms = ((audio.len() as u64) * 1000) / 16_000;
    let mut groups: Vec<(Vec<(u64, u64)>, u64)> = Vec::new();
    let segmented = diarizer
        .filter(|diarizer| diarizer.name() != "energy" && audio.len() >= 8_000)
        .and_then(|diarizer| diarizer.diarize(audio).ok())
        .filter(|segments| segments.len() >= 2);
    if let Some(segments) = segmented {
        let mut order = Vec::new();
        let mut ranges: std::collections::HashMap<String, Vec<(u64, u64)>> =
            std::collections::HashMap::new();
        for segment in segments {
            if segment.end_ms <= segment.start_ms {
                continue;
            }
            if !ranges.contains_key(&segment.speaker_id) {
                order.push(segment.speaker_id.clone());
            }
            ranges
                .entry(segment.speaker_id)
                .or_default()
                .push((segment.start_ms, segment.end_ms));
        }
        for speaker_id in order {
            if let Some(speaker_ranges) = ranges.remove(&speaker_id) {
                let duration_ms = speaker_ranges
                    .iter()
                    .map(|(start, end)| end.saturating_sub(*start))
                    .sum();
                groups.push((speaker_ranges, duration_ms));
            }
        }
        groups.sort_by_key(|(ranges, _)| ranges.first().map(|(start, _)| *start).unwrap_or(0));
    }
    if groups.is_empty() {
        groups.push((vec![(0, total_ms.max(1))], total_ms.max(1)));
    }

    groups
        .into_iter()
        .map(|(ranges, duration_ms)| {
            let slice = slice_audio(audio, &ranges);
            let embedding = embedder
                .embed(&slice)
                .ok()
                .filter(|vector| !vector.is_empty());
            PreparedGroup {
                ranges,
                embedding,
                duration_ms,
            }
        })
        .collect()
}

fn slice_audio(audio: &[f32], ranges: &[(u64, u64)]) -> Vec<f32> {
    let mut out = Vec::new();
    for &(start_ms, end_ms) in ranges {
        let start = ((start_ms as usize) * 16_000) / 1000;
        let end = ((end_ms as usize) * 16_000) / 1000;
        let start = start.min(audio.len());
        let end = end.min(audio.len()).max(start);
        out.extend_from_slice(&audio[start..end]);
    }
    out
}

/// Assign each Whisper segment to the turn it overlaps most, then merge
/// consecutive segments from the same person into one line.
fn split_by_turns(
    segments: &[gravai_transcription::TranscriptionSegment],
    turns: &[SpeechTurn],
) -> Vec<FinalizeResult> {
    if segments.is_empty() {
        return Vec::new();
    }
    if turns.is_empty() {
        let text = segments
            .iter()
            .map(|segment| segment.text.trim())
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if text.is_empty() {
            return Vec::new();
        }
        let start_ms = segments
            .iter()
            .map(|segment| segment.start_ms)
            .min()
            .unwrap_or(0);
        let end_ms = segments
            .iter()
            .map(|segment| segment.end_ms)
            .max()
            .unwrap_or(start_ms);
        return vec![FinalizeResult {
            text,
            speaker: Some("Remote".to_string()),
            embedding: None,
            start_offset_ms: start_ms as i64,
            end_offset_ms: end_ms as i64,
        }];
    }

    let mut grouped: Vec<(usize, Vec<usize>)> = Vec::new();
    for (index, segment) in segments.iter().enumerate() {
        let turn = best_turn(segment, turns);
        let same_speaker = grouped
            .last()
            .is_some_and(|(first_turn, _)| turns[*first_turn].speaker == turns[turn].speaker);
        if same_speaker {
            grouped.last_mut().unwrap().1.push(index);
        } else {
            grouped.push((turn, vec![index]));
        }
    }

    grouped
        .into_iter()
        .filter_map(|(turn, indexes)| {
            let text = indexes
                .iter()
                .map(|index| segments[*index].text.trim())
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            if text.is_empty() {
                return None;
            }
            let start_ms = indexes
                .iter()
                .map(|index| segments[*index].start_ms)
                .min()
                .unwrap_or(0);
            let end_ms = indexes
                .iter()
                .map(|index| segments[*index].end_ms)
                .max()
                .unwrap_or(start_ms);
            Some(FinalizeResult {
                text,
                speaker: Some(turns[turn].speaker.clone()),
                embedding: turns[turn].embedding.clone(),
                start_offset_ms: start_ms as i64,
                end_offset_ms: end_ms as i64,
            })
        })
        .collect()
}

fn best_turn(segment: &gravai_transcription::TranscriptionSegment, turns: &[SpeechTurn]) -> usize {
    let mut best_index = 0usize;
    let mut best_overlap = 0u64;
    for (index, turn) in turns.iter().enumerate() {
        let start = segment.start_ms.max(turn.start_ms);
        let end = segment.end_ms.min(turn.end_ms);
        let overlap = end.saturating_sub(start);
        if overlap > best_overlap {
            best_overlap = overlap;
            best_index = index;
        }
    }
    if best_overlap > 0 {
        return best_index;
    }
    let midpoint = segment.start_ms / 2 + segment.end_ms / 2;
    turns
        .iter()
        .enumerate()
        .min_by_key(|(_, turn)| {
            let center = turn.start_ms / 2 + turn.end_ms / 2;
            midpoint.abs_diff(center)
        })
        .map(|(index, _)| index)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utterance_window_uses_transcription_segment_offsets() {
        let result = FinalizeResult {
            text: "hello there".into(),
            speaker: Some("You".into()),
            embedding: None,
            start_offset_ms: 420,
            end_offset_ms: 1310,
        };

        let (start_ms, end_ms) = utterance_window_ms(16000, 48000, 16000, &result);

        assert_eq!(start_ms, 1420);
        assert_eq!(end_ms, 2310);
    }

    #[test]
    fn utterance_window_clamps_invalid_offsets_to_vad_window() {
        let result = FinalizeResult {
            text: "hello there".into(),
            speaker: Some("You".into()),
            embedding: None,
            start_offset_ms: -200,
            end_offset_ms: 5000,
        };

        let (start_ms, end_ms) = utterance_window_ms(8000, 12000, 16000, &result);

        assert_eq!(start_ms, 500);
        assert_eq!(end_ms, 750);
    }

    fn segment(
        start_ms: u64,
        end_ms: u64,
        text: &str,
    ) -> gravai_transcription::TranscriptionSegment {
        gravai_transcription::TranscriptionSegment {
            start_ms,
            end_ms,
            text: text.into(),
            confidence: 1.0,
            language: None,
        }
    }

    fn turn(start_ms: u64, end_ms: u64, speaker: &str) -> SpeechTurn {
        SpeechTurn {
            start_ms,
            end_ms,
            speaker: speaker.into(),
            embedding: Some(vec![1.0, 0.0]),
        }
    }

    #[test]
    fn two_speakers_in_one_chunk_become_two_lines() {
        let segments = vec![
            segment(0, 1_000, "hello there"),
            segment(1_000, 2_000, "good morning"),
        ];
        let turns = vec![turn(0, 1_000, "Remote 1"), turn(1_000, 2_000, "Remote 2")];
        let lines = split_by_turns(&segments, &turns);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].text, "hello there");
        assert_eq!(lines[0].speaker.as_deref(), Some("Remote 1"));
        assert_eq!(lines[1].text, "good morning");
        assert_eq!(lines[1].speaker.as_deref(), Some("Remote 2"));
        assert!(lines[0].embedding.is_some());
    }

    #[test]
    fn live_transcription_waits_through_a_short_pause() {
        assert!((commit_pause_seconds(0.5, true) - 2.0).abs() < 0.01);
        assert!((commit_pause_seconds(3.0, true) - 3.0).abs() < 0.01);
        assert!((commit_pause_seconds(0.5, false) - 0.5).abs() < 0.01);
        assert!((line_limit_seconds(12.0, true) - 30.0).abs() < 0.01);
        assert!((line_limit_seconds(12.0, false) - 12.0).abs() < 0.01);
    }

    #[test]
    fn newest_words_join_the_line_on_their_overlap() {
        let shown = "I think you have made the point";
        let heard = "you have made the point the harsh truth";
        assert_eq!(
            merge_live(shown, heard).as_deref(),
            Some("I think you have made the point the harsh truth")
        );
        // Rewording of the last word still lines up on the words before it.
        assert_eq!(
            merge_live("the harsh Bri", "the harsh Brian is sixty").as_deref(),
            Some("the harsh Brian is sixty")
        );
        assert_eq!(merge_live("alpha beta gamma", "nothing shared here"), None);
    }

    #[test]
    fn a_fresh_preview_can_stand_in_for_the_final_pass() {
        assert!(preview_matches(16_000, 14_000));
        assert!(!preview_matches(16_000, 8_000));
    }

    #[test]
    fn one_speaker_stays_one_line() {
        let segments = vec![segment(0, 800, "hello"), segment(800, 1_600, "there")];
        let turns = vec![turn(0, 2_000, "Remote 1")];
        let lines = split_by_turns(&segments, &turns);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, "hello there");
        assert_eq!(lines[0].speaker.as_deref(), Some("Remote 1"));
        assert_eq!(lines[0].start_offset_ms, 0);
        assert_eq!(lines[0].end_offset_ms, 1_600);
    }

    struct AlwaysSpeech;
    impl VadProvider for AlwaysSpeech {
        fn is_speech(&mut self, audio: &[f32]) -> bool {
            audio.first().is_some_and(|v| *v != 0.0)
        }
        fn reset(&mut self) {}
        fn name(&self) -> &str {
            "test"
        }
    }

    /// Streams one word per 20 ms, like an engine that decodes token by token.
    struct Talker;
    impl gravai_transcription::TranscriptionProvider for Talker {
        fn transcribe(
            &self,
            audio: &[f32],
        ) -> Result<Vec<gravai_transcription::TranscriptionSegment>, gravai_core::GravaiError>
        {
            self.transcribe_live(audio, &mut |_| {})
        }
        fn streams_live_text(&self) -> bool {
            true
        }
        fn transcribe_live(
            &self,
            audio: &[f32],
            on_partial: &mut dyn FnMut(&str),
        ) -> Result<Vec<gravai_transcription::TranscriptionSegment>, gravai_core::GravaiError>
        {
            // One word per half second of audio, as the real model would hear it.
            let words = audio.len() / 8_000;
            let mut text = String::new();
            for n in 0..words {
                std::thread::sleep(std::time::Duration::from_millis(20));
                if !text.is_empty() {
                    text.push(' ');
                }
                text.push_str(&format!("w{n}"));
                on_partial(&text);
            }
            Ok(vec![gravai_transcription::TranscriptionSegment {
                start_ms: 0,
                end_ms: 1,
                text,
                confidence: 0.0,
                language: None,
            }])
        }
        fn name(&self) -> &str {
            "talker"
        }
    }

    #[tokio::test]
    async fn long_speech_shows_text_while_it_is_still_going() {
        let (tx, rx) = mpsc::channel(64);
        let previews = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = previews.clone();
        let input = PipelineInput {
            rx,
            source: "system_audio".into(),
            vad: Box::new(AlwaysSpeech),
            transcriber: Some(Arc::new(Talker)),
            echo_suppressor: Arc::new(tokio::sync::Mutex::new(EchoSuppressor::new(0.9))),
            echo_enabled: false,
            diarizer: None,
            embedder: None,
            config: PipelineConfig {
                pause_seconds: 1.0,
                min_utterance_seconds: 0.3,
                max_utterance_seconds: 60.0,
                sample_rate: 16_000,
                max_speakers: 2,
            },
            on_utterance: Arc::new(|_| {}),
            on_preview: Some(Arc::new(move |text: &str| {
                seen.lock().unwrap().push(text.to_string());
            })),
            active: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        let run = tokio::spawn(run_pipeline(input));
        // 20 s of speech, in 0.1 s chunks, paced like live audio at 10x speed.
        for _ in 0..200 {
            tx.send(vec![0.1; 1_600]).await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let during = previews.lock().unwrap().clone();
        drop(tx);
        let _ = run.await;
        eprintln!("previews while speaking: {}", during.len());
        for text in during.iter().step_by(during.len().max(10) / 10) {
            eprintln!("  {} words", text.split_whitespace().count());
        }
        assert!(during.len() > 5, "only {} previews", during.len());
        let longest = during.iter().map(|t| t.split_whitespace().count()).max();
        assert!(longest.unwrap_or(0) > 10, "longest preview {longest:?}");
    }
}
