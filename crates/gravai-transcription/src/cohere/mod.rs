//! Cohere Transcribe 2, on device, through three ONNX graphs.
//!
//! Each utterance is cut into chunks of at most 35 seconds. A chunk runs
//! through the acoustic encoder, then a cache initializer that builds the
//! decoder's cross-attention keys and values. The decoder then consumes the
//! language prompt one token at a time and greedy-decodes until end-of-text.
//!
//! Nano and the full model share this path. The bundle's `manifest.json`
//! supplies the prompt and the frontend, and the decoder graph supplies how
//! many layers it has.

mod features;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;

use gravai_config::TranscriptionConfig;
use gravai_core::GravaiError;
use ort::session::builder::GraphOptimizationLevel;
use ort::session::{Session, SessionInputValue, SessionOutputs};
use ort::value::{Tensor, TensorRef, ValueType};
use serde::Deserialize;
use tokenizers::Tokenizer;
use tracing::{debug, info};

use crate::TranscriptionSegment;
use features::{chunk_ranges, MelFeatures, MelFrontend};

const MODE: &str = "verbatim";

pub struct CohereEngine {
    inner: Mutex<Loaded>,
    /// Prompt language. Falls back to `auto` when the bundle has no prompt
    /// for the language selected in settings.
    prompt_language: String,
    label_language: String,
    blocklist: Vec<String>,
}

struct Loaded {
    encoder: Session,
    cache_init: Session,
    decoder: Session,
    tokenizer: Tokenizer,
    frontend: MelFrontend,
    spec: BundleSpec,
    layers: usize,
    self_heads: usize,
    self_head_dim: usize,
}

struct BundleSpec {
    sample_rate: u32,
    feature_bins: usize,
    fft_size: usize,
    window_size: usize,
    hop: usize,
    dither: f32,
    preemphasis: f32,
    max_chunk_samples: usize,
    boundary_search_samples: usize,
    energy_window_samples: usize,
    eos_token_id: u32,
    max_length: usize,
    prompts: BTreeMap<String, BTreeMap<String, Vec<u32>>>,
}

#[derive(Deserialize)]
struct ManifestFile {
    sample_rate: u32,
    feature_bins: usize,
    fft_size: usize,
    window_size: usize,
    hop_size: usize,
    dither: f32,
    preemphasis: f32,
    max_chunk_samples: usize,
    boundary_search_samples: usize,
    energy_window_samples: usize,
    eos_token_id: u32,
    max_length: usize,
    prompts: BTreeMap<String, BTreeMap<String, Vec<u32>>>,
}

struct OwnedTensor<T> {
    shape: Vec<i64>,
    data: Vec<T>,
}

struct LayerCache {
    keys: OwnedTensor<f32>,
    values: OwnedTensor<f32>,
}

impl CohereEngine {
    pub fn new(config: &TranscriptionConfig) -> Result<Self, GravaiError> {
        let label = gravai_config::speech_model_label(&config.model);
        if !gravai_config::cohere_stt_ready(&config.model) {
            return Err(model_err(format!(
                "{label} is not downloaded. Download it in Settings → Speech."
            )));
        }

        let dir = gravai_config::cohere_stt_dir(&config.model);
        let spec = BundleSpec::load(&dir.join("manifest.json"))?;
        let frontend_bytes = std::fs::read(dir.join("frontend.f32")).map_err(|error| {
            model_err(format!("Could not read the Cohere audio frontend: {error}"))
        })?;
        let frontend = MelFrontend::load(&frontend_bytes, &spec)?;
        let tokenizer = Tokenizer::from_file(dir.join("tokenizer.json"))
            .map_err(|error| model_err(format!("Could not read the Cohere tokenizer: {error}")))?;

        let prompt_language = resolve_language(&spec.prompts, &config.language);
        if select_prompt(&spec.prompts, prompt_language).is_none() {
            return Err(model_err(format!(
                "{label} has no {prompt_language} verbatim prompt in manifest.json"
            )));
        }
        if prompt_language != config.language.as_str() && config.language != "auto" {
            info!(
                "{label} has no {} prompt, so it will detect the language",
                config.language
            );
        }

        let threads = inference_threads();
        let optimization = if config.model == gravai_config::COHERE_STT_NANO {
            GraphOptimizationLevel::All
        } else {
            GraphOptimizationLevel::Level1
        };
        info!("Loading {label} ({threads} threads)");
        let encoder = load_session(&dir.join("encoder/model.onnx"), threads, optimization)?;
        let cache_init = load_session(&dir.join("cache_init/model.onnx"), threads, optimization)?;
        let decoder = load_session(&dir.join("decoder/model.onnx"), threads, optimization)?;
        let (layers, self_heads, self_head_dim) = self_attention_spec(&decoder)?;
        info!("{label} ready: {layers} decoder layers, prompt language {prompt_language}");

        Ok(Self {
            inner: Mutex::new(Loaded {
                encoder,
                cache_init,
                decoder,
                tokenizer,
                frontend,
                spec,
                layers,
                self_heads,
                self_head_dim,
            }),
            prompt_language: prompt_language.to_string(),
            label_language: config.language.clone(),
            blocklist: config
                .hallucination_blocklist
                .iter()
                .map(|entry| normalize_text(entry))
                .collect(),
        })
    }
}

impl crate::TranscriptionProvider for CohereEngine {
    fn transcribe(
        &self,
        audio_16khz_mono: &[f32],
    ) -> Result<Vec<TranscriptionSegment>, GravaiError> {
        self.transcribe_live(audio_16khz_mono, &mut |_| {})
    }

    fn streams_live_text(&self) -> bool {
        true
    }

    fn transcribe_live(
        &self,
        audio_16khz_mono: &[f32],
        on_partial: &mut dyn FnMut(&str),
    ) -> Result<Vec<TranscriptionSegment>, GravaiError> {
        let mut loaded = self
            .inner
            .lock()
            .map_err(|error| tx_err(format!("Lock: {error}")))?;
        loaded.transcribe(
            audio_16khz_mono,
            &self.prompt_language,
            &self.label_language,
            &self.blocklist,
            on_partial,
        )
    }

    fn name(&self) -> &str {
        "cohere"
    }
}

impl Loaded {
    fn transcribe(
        &mut self,
        audio: &[f32],
        prompt_language: &str,
        label_language: &str,
        blocklist: &[String],
        on_partial: &mut dyn FnMut(&str),
    ) -> Result<Vec<TranscriptionSegment>, GravaiError> {
        let ranges = chunk_ranges(
            audio,
            self.spec.max_chunk_samples,
            self.spec.boundary_search_samples,
            self.spec.energy_window_samples,
        );
        let mut segments = Vec::new();
        let mut prefix = String::new();
        for (start, end) in ranges {
            let text =
                match self.transcribe_chunk(&audio[start..end], prompt_language, &mut |piece| {
                    if is_blocked(blocklist, piece) {
                        return;
                    }
                    if prefix.is_empty() {
                        on_partial(piece);
                    } else if !is_blocked(blocklist, &format!("{prefix} {piece}")) {
                        on_partial(&format!("{prefix} {piece}"));
                    }
                }) {
                    Ok(text) => text,
                    Err(error) => {
                        debug!("Cohere Transcribe chunk failed: {error}");
                        return Err(error);
                    }
                };
            let text = text.trim().to_string();
            if text.is_empty() || is_blocked(blocklist, &text) {
                if !text.is_empty() {
                    debug!("Hallucination filtered: {}", &text[..text.len().min(60)]);
                }
                continue;
            }
            let start_ms = samples_to_ms(start, self.spec.sample_rate);
            let mut end_ms = samples_to_ms(end, self.spec.sample_rate);
            if end_ms <= start_ms {
                end_ms = start_ms + 1;
            }
            if !prefix.is_empty() {
                prefix.push(' ');
            }
            prefix.push_str(&text);
            segments.push(TranscriptionSegment {
                start_ms,
                end_ms,
                text,
                confidence: 0.0,
                language: Some(label_language.to_string()),
            });
        }
        Ok(segments)
    }

    fn transcribe_chunk(
        &mut self,
        audio: &[f32],
        language: &str,
        on_partial: &mut dyn FnMut(&str),
    ) -> Result<String, GravaiError> {
        let Some(features) = self.frontend.extract(audio) else {
            return Ok(String::new());
        };
        let prompt = select_prompt(&self.spec.prompts, language)
            .ok_or_else(|| tx_err(format!("no {language} verbatim prompt")))?
            .to_vec();
        let (hidden, mask) = self.encode(&features)?;
        let cross = self.cross_cache(&hidden, &mask)?;
        let mut self_cache = empty_self_cache(self.layers, self.self_heads, self.self_head_dim);

        let mut prompt_tokens = prompt.iter().copied();
        let Some(first) = prompt_tokens.next() else {
            return Err(tx_err("verbatim prompt is empty"));
        };
        let mut next = self.decoder_step(&mask, &cross, &mut self_cache, first)?;
        for token in prompt_tokens {
            next = self.decoder_step(&mask, &cross, &mut self_cache, token)?;
        }

        let mut generated = Vec::new();
        let mut shown = String::new();
        let room = self.spec.max_length.saturating_sub(prompt.len());
        for _ in 0..room {
            if next == self.spec.eos_token_id {
                break;
            }
            generated.push(next);
            if let Ok(text) = self.tokenizer.decode(&generated, true) {
                let text = text.trim();
                if !text.is_empty() && text != shown {
                    shown = text.to_string();
                    on_partial(text);
                }
            }
            next = self.decoder_step(&mask, &cross, &mut self_cache, next)?;
        }
        if generated.len() == room && next != self.spec.eos_token_id {
            debug!(
                "Cohere Transcribe reached the {} token limit",
                self.spec.max_length
            );
        }

        self.tokenizer
            .decode(&generated, true)
            .map_err(|error| tx_err(format!("Tokenizer: {error}")))
    }

    fn encode(
        &mut self,
        features: &MelFeatures,
    ) -> Result<(OwnedTensor<f32>, OwnedTensor<i32>), GravaiError> {
        let frames = features.mask.len();
        let values = Tensor::<f32>::from_array((
            vec![1, frames as i64, self.spec.feature_bins as i64],
            features.values.clone(),
        ))
        .map_err(|error| tx_err(format!("feature tensor: {error}")))?;
        let mask = Tensor::<bool>::from_array((vec![1, frames as i64], features.mask.clone()))
            .map_err(|error| tx_err(format!("feature mask: {error}")))?;
        let inputs: Vec<(String, SessionInputValue<'_>)> = vec![
            ("input_features".to_string(), values.into()),
            ("input.attention_mask".to_string(), mask.into()),
        ];
        let outputs = self
            .encoder
            .run(inputs)
            .map_err(|error| tx_err(format!("encoder: {error}")))?;
        let hidden = output_f32(&outputs, "last_hidden_state")?;
        let mask = output_i32(&outputs, "output.attention_mask")?;
        Ok((hidden, mask))
    }

    fn cross_cache(
        &mut self,
        hidden: &OwnedTensor<f32>,
        mask: &OwnedTensor<i32>,
    ) -> Result<Vec<LayerCache>, GravaiError> {
        let hidden_tensor = Tensor::<f32>::from_array((hidden.shape.clone(), hidden.data.clone()))
            .map_err(|error| tx_err(format!("encoder state: {error}")))?;
        let mask_tensor = Tensor::<i32>::from_array((mask.shape.clone(), mask.data.clone()))
            .map_err(|error| tx_err(format!("encoder mask: {error}")))?;
        let inputs: Vec<(String, SessionInputValue<'_>)> = vec![
            (
                "encoder_outputs.last_hidden_state".to_string(),
                hidden_tensor.into(),
            ),
            (
                "encoder_outputs.attention_mask".to_string(),
                mask_tensor.into(),
            ),
        ];
        let outputs = self
            .cache_init
            .run(inputs)
            .map_err(|error| tx_err(format!("cache init: {error}")))?;
        let mut layers = Vec::with_capacity(self.layers);
        for layer in 0..self.layers {
            layers.push(LayerCache {
                keys: output_f32(
                    &outputs,
                    &format!("cache.cross_attention_cache.layers.{layer}.keys"),
                )?,
                values: output_f32(
                    &outputs,
                    &format!("cache.cross_attention_cache.layers.{layer}.values"),
                )?,
            });
        }
        Ok(layers)
    }

    /// One decoder token. `cache` is replaced with the grown self-attention state.
    fn decoder_step(
        &mut self,
        mask: &OwnedTensor<i32>,
        cross: &[LayerCache],
        cache: &mut Vec<LayerCache>,
        token: u32,
    ) -> Result<u32, GravaiError> {
        let outputs = {
            let ids = Tensor::<i64>::from_array((vec![1_i64, 1], vec![i64::from(token)]))
                .map_err(|error| tx_err(format!("token input: {error}")))?;
            let mask_tensor = Tensor::<i32>::from_array((mask.shape.clone(), mask.data.clone()))
                .map_err(|error| tx_err(format!("decoder mask: {error}")))?;

            let mut inputs: Vec<(String, SessionInputValue<'_>)> =
                Vec::with_capacity(2 + cache.len() * 4);
            inputs.push(("decoder_input_ids".to_string(), ids.into()));
            inputs.push((
                "encoder_outputs.attention_mask".to_string(),
                mask_tensor.into(),
            ));
            for (layer, state) in cache.iter().enumerate() {
                inputs.push(view_f32(
                    &format!("input.cache.self_attention_cache.layers.{layer}.keys"),
                    &state.keys,
                )?);
                inputs.push(view_f32(
                    &format!("input.cache.self_attention_cache.layers.{layer}.values"),
                    &state.values,
                )?);
            }
            for (layer, state) in cross.iter().enumerate() {
                inputs.push(view_f32(
                    &format!("input.cache.cross_attention_cache.layers.{layer}.keys"),
                    &state.keys,
                )?);
                inputs.push(view_f32(
                    &format!("input.cache.cross_attention_cache.layers.{layer}.values"),
                    &state.values,
                )?);
            }
            self.decoder
                .run(inputs)
                .map_err(|error| tx_err(format!("decoder: {error}")))?
        };

        let logits = output_f32(&outputs, "logits")?;
        let next = argmax_last(&logits.data, &logits.shape)?;
        let mut grown = Vec::with_capacity(cache.len());
        for layer in 0..cache.len() {
            grown.push(LayerCache {
                keys: output_f32(
                    &outputs,
                    &format!("output.cache.self_attention_cache.layers.{layer}.keys"),
                )?,
                values: output_f32(
                    &outputs,
                    &format!("output.cache.self_attention_cache.layers.{layer}.values"),
                )?,
            });
        }
        *cache = grown;
        Ok(next)
    }
}

impl BundleSpec {
    fn load(path: &Path) -> Result<Self, GravaiError> {
        let text = std::fs::read_to_string(path)
            .map_err(|error| model_err(format!("Could not read {}: {error}", path.display())))?;
        Self::from_json(&text)
    }

    fn from_json(text: &str) -> Result<Self, GravaiError> {
        let file: ManifestFile = serde_json::from_str(text)
            .map_err(|error| model_err(format!("manifest.json: {error}")))?;
        Ok(Self {
            sample_rate: file.sample_rate,
            feature_bins: file.feature_bins,
            fft_size: file.fft_size,
            window_size: file.window_size,
            hop: file.hop_size,
            dither: file.dither,
            preemphasis: file.preemphasis,
            max_chunk_samples: file.max_chunk_samples,
            boundary_search_samples: file.boundary_search_samples,
            energy_window_samples: file.energy_window_samples,
            eos_token_id: file.eos_token_id,
            max_length: file.max_length,
            prompts: file.prompts,
        })
    }
}

fn resolve_language<'a>(
    prompts: &BTreeMap<String, BTreeMap<String, Vec<u32>>>,
    language: &'a str,
) -> &'a str {
    let language = if language.is_empty() {
        "auto"
    } else {
        language
    };
    if prompts.contains_key(language) {
        language
    } else {
        "auto"
    }
}

fn select_prompt<'a>(
    prompts: &'a BTreeMap<String, BTreeMap<String, Vec<u32>>>,
    language: &str,
) -> Option<&'a [u32]> {
    prompts
        .get(language)
        .and_then(|modes| modes.get(MODE))
        .map(Vec::as_slice)
}

fn empty_self_cache(layers: usize, heads: usize, dim: usize) -> Vec<LayerCache> {
    let empty = || OwnedTensor {
        shape: vec![1, heads as i64, 0, dim as i64],
        data: Vec::new(),
    };
    (0..layers)
        .map(|_| LayerCache {
            keys: empty(),
            values: empty(),
        })
        .collect()
}

fn view_f32<'a>(
    name: &str,
    tensor: &'a OwnedTensor<f32>,
) -> Result<(String, SessionInputValue<'a>), GravaiError> {
    // `from_array` rejects a 0 axis. The first decoder step starts with an
    // empty self-attention cache, which ONNX Runtime does accept.
    if tensor.shape.iter().any(|dim| *dim <= 0) {
        let value = Tensor::<f32>::new(&ort::memory::Allocator::default(), tensor.shape.clone())
            .map_err(|error| tx_err(format!("{name}: {error}")))?;
        return Ok((name.to_string(), value.into()));
    }
    let shape: &[i64] = &tensor.shape;
    let value = TensorRef::<f32>::from_array_view((shape, tensor.data.as_slice()))
        .map_err(|error| tx_err(format!("{name}: {error}")))?;
    Ok((name.to_string(), value.into()))
}

fn output_f32(outputs: &SessionOutputs<'_>, name: &str) -> Result<OwnedTensor<f32>, GravaiError> {
    let value = outputs
        .get(name)
        .ok_or_else(|| tx_err(format!("model did not return {name}")))?;
    let (shape, data) = value
        .try_extract_tensor::<f32>()
        .map_err(|error| tx_err(format!("{name}: {error}")))?;
    Ok(OwnedTensor {
        shape: shape.to_vec(),
        data: data.to_vec(),
    })
}

fn output_i32(outputs: &SessionOutputs<'_>, name: &str) -> Result<OwnedTensor<i32>, GravaiError> {
    let value = outputs
        .get(name)
        .ok_or_else(|| tx_err(format!("model did not return {name}")))?;
    let (shape, data) = value
        .try_extract_tensor::<i32>()
        .map_err(|error| tx_err(format!("{name}: {error}")))?;
    Ok(OwnedTensor {
        shape: shape.to_vec(),
        data: data.to_vec(),
    })
}

fn argmax_last(data: &[f32], shape: &[i64]) -> Result<u32, GravaiError> {
    let vocab = match shape.last().copied() {
        Some(size) if size > 0 => size as usize,
        _ => return Err(tx_err("decoder logits have no vocabulary dimension")),
    };
    if data.len() < vocab || !data.len().is_multiple_of(vocab) {
        return Err(tx_err("decoder logits do not match their shape"));
    }
    let row = &data[data.len() - vocab..];
    let mut best_index = 0;
    let mut best_value = f32::NEG_INFINITY;
    for (index, value) in row.iter().copied().enumerate() {
        if value > best_value {
            best_value = value;
            best_index = index;
        }
    }
    Ok(best_index as u32)
}

fn self_attention_spec(session: &Session) -> Result<(usize, usize, usize), GravaiError> {
    let mut layers = 0;
    let mut heads = None;
    let mut dim = None;
    loop {
        let name = format!("input.cache.self_attention_cache.layers.{layers}.keys");
        let Some(input) = session.inputs().iter().find(|input| input.name() == name) else {
            break;
        };
        if heads.is_none() {
            heads = fixed_dim(input.dtype(), 1);
            dim = fixed_dim(input.dtype(), 3);
        }
        layers += 1;
    }
    if layers == 0 {
        return Err(model_err(
            "Cohere decoder is missing its self-attention cache",
        ));
    }
    let heads = heads.ok_or_else(|| model_err("Cohere decoder did not report attention heads"))?;
    let dim = dim.ok_or_else(|| model_err("Cohere decoder did not report its head size"))?;
    Ok((layers, heads, dim))
}

fn fixed_dim(dtype: &ValueType, index: usize) -> Option<usize> {
    let ValueType::Tensor {
        shape,
        dimension_symbols,
        ..
    } = dtype
    else {
        return None;
    };
    let dim = *shape.get(index)?;
    if dim > 0 {
        return usize::try_from(dim).ok();
    }
    dimension_symbols
        .get(index)
        .and_then(|symbol| symbol.parse().ok())
}

fn load_session(
    path: &Path,
    threads: usize,
    optimization: GraphOptimizationLevel,
) -> Result<Session, GravaiError> {
    let session = Session::builder().map_err(|error| model_err(error.to_string()))?;
    let session = session
        .with_intra_threads(threads)
        .map_err(|error| model_err(error.to_string()))?;
    let session = session
        .with_inter_threads(1)
        .map_err(|error| model_err(error.to_string()))?;
    let session = session
        .with_optimization_level(optimization)
        .map_err(|error| model_err(error.to_string()))?;
    let mut session = session
        .with_memory_pattern(false)
        .map_err(|error| model_err(error.to_string()))?;
    session.commit_from_file(path).map_err(|error| {
        model_err(format!(
            "Could not load {} ({error}). Delete the model in Settings → Speech and download it again.",
            path.display()
        ))
    })
}

fn inference_threads() -> usize {
    let cores = std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(4);
    (cores / 2).clamp(2, 4)
}

fn samples_to_ms(samples: usize, sample_rate: u32) -> u64 {
    (samples as u64).saturating_mul(1000) / u64::from(sample_rate.max(1))
}

fn normalize_text(text: &str) -> String {
    text.to_lowercase()
        .trim()
        .trim_matches(|c: char| c.is_ascii_punctuation())
        .to_string()
}

fn is_blocked(blocklist: &[String], text: &str) -> bool {
    let normalized = normalize_text(text);
    blocklist.iter().any(|entry| entry == &normalized)
}

fn model_err(message: impl Into<String>) -> GravaiError {
    GravaiError::Model(message.into())
}

fn tx_err(message: impl Into<String>) -> GravaiError {
    GravaiError::Transcription(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_prompts() -> BTreeMap<String, BTreeMap<String, Vec<u32>>> {
        let mut prompts = BTreeMap::new();
        let mut english = BTreeMap::new();
        english.insert("verbatim".to_string(), vec![1, 2, 3]);
        english.insert("clean".to_string(), vec![9]);
        prompts.insert("en".to_string(), english);
        let mut auto = BTreeMap::new();
        auto.insert("verbatim".to_string(), vec![7]);
        prompts.insert("auto".to_string(), auto);
        prompts
    }

    #[test]
    fn verbatim_prompt_is_selected_and_unknown_languages_detect() {
        let prompts = sample_prompts();
        assert_eq!(resolve_language(&prompts, "en"), "en");
        assert_eq!(resolve_language(&prompts, ""), "auto");
        assert_eq!(resolve_language(&prompts, "ru"), "auto");
        assert_eq!(select_prompt(&prompts, "en"), Some([1, 2, 3].as_slice()));
        assert_eq!(select_prompt(&prompts, "auto"), Some([7].as_slice()));
        assert_eq!(select_prompt(&prompts, "clean-only"), None);
    }

    #[test]
    fn manifest_keeps_the_decoding_limits() {
        let spec = BundleSpec::from_json(
            r#"{
                "sample_rate": 16000,
                "feature_bins": 128,
                "fft_size": 512,
                "window_size": 400,
                "hop_size": 160,
                "dither": 1e-5,
                "preemphasis": 0.97,
                "max_chunk_samples": 560000,
                "boundary_search_samples": 80000,
                "energy_window_samples": 1600,
                "eos_token_id": 3,
                "max_length": 512,
                "prompts": { "en": { "verbatim": [4, 5] } },
                "license_text": "ignored"
            }"#,
        )
        .unwrap();
        assert_eq!(spec.sample_rate, 16_000);
        assert_eq!(spec.hop, 160);
        assert_eq!(spec.max_chunk_samples, 560_000);
        assert_eq!(spec.eos_token_id, 3);
        assert_eq!(select_prompt(&spec.prompts, "en"), Some([4, 5].as_slice()));
    }

    #[test]
    fn argmax_reads_the_last_token_row() {
        // Two positions, vocab 3. The last position's highest score is index 1.
        let logits = [0.1, 0.2, 5.0, 0.0, 1.5, 0.3];
        assert_eq!(argmax_last(&logits, &[1, 2, 3]).unwrap(), 1);
    }

    #[test]
    fn blocklist_ignores_case_and_surrounding_punctuation() {
        let blocklist = vec![normalize_text("Thanks for watching!")];
        assert!(is_blocked(&blocklist, "  thanks for watching! "));
        assert!(!is_blocked(&blocklist, "thanks for watching this"));
    }

    #[test]
    fn zero_length_cache_tensor_is_accepted() {
        let tensor = Tensor::<f32>::new(&ort::memory::Allocator::default(), vec![1_i64, 4, 0, 128]);
        assert!(tensor.is_ok(), "{tensor:?}");
    }
}
