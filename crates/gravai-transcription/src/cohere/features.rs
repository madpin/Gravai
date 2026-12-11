//! Log-mel frontend and chunk boundaries for Cohere Transcribe.
//!
//! Matches the reference ONNX bundle: dither, pre-emphasis, a centered
//! 400-sample window inside a 512-point FFT, the bundled mel matrix, then
//! per-bin mean and sample-standard-deviation normalization. One extra
//! frame is appended and then zeroed so the attention mask can drop it.

use gravai_core::GravaiError;
use rustfft::num_complex::Complex;
use rustfft::FftPlanner;

use super::BundleSpec;

pub struct MelFrontend {
    /// Length `fft_size`. The analysis window sits in the middle; the sides are zero.
    window: Vec<f32>,
    /// Row-major mel matrix, `bins` by `fft_bins`.
    mel: Vec<f32>,
    bins: usize,
    fft_bins: usize,
    fft_size: usize,
    hop: usize,
    dither: f32,
    preemphasis: f32,
}

pub struct MelFeatures {
    /// `[frames, bins]`, including the trailing padded frame.
    pub values: Vec<f32>,
    /// True for real frames. The last frame is always false.
    pub mask: Vec<bool>,
}

impl MelFrontend {
    pub fn load(bytes: &[u8], spec: &BundleSpec) -> Result<Self, GravaiError> {
        if spec.fft_size < spec.window_size || spec.hop == 0 || spec.feature_bins == 0 {
            return Err(model_err(
                "Cohere frontend settings in manifest.json are incomplete",
            ));
        }
        let fft_bins = spec.fft_size / 2 + 1;
        let expected = spec.window_size + spec.feature_bins * fft_bins;
        let samples = read_f32_le(bytes)?;
        if samples.len() != expected {
            return Err(model_err(format!(
                "frontend.f32 has {} values, expected {expected}",
                samples.len()
            )));
        }

        let (window_src, mel) = samples.split_at(spec.window_size);
        let pad = (spec.fft_size - spec.window_size) / 2;
        let mut window = vec![0.0; spec.fft_size];
        window[pad..pad + spec.window_size].copy_from_slice(window_src);

        Ok(Self {
            window,
            mel: mel.to_vec(),
            bins: spec.feature_bins,
            fft_bins,
            fft_size: spec.fft_size,
            hop: spec.hop,
            dither: spec.dither,
            preemphasis: spec.preemphasis,
        })
    }

    /// Features for one chunk. `None` when the chunk is under 20 ms.
    pub fn extract(&self, audio: &[f32]) -> Option<MelFeatures> {
        let valid = audio.len() / self.hop;
        if valid < 2 {
            return None;
        }
        let frames = valid + 1;
        let wave = prepare_wave(audio, self.dither, self.preemphasis);
        let mut values = vec![0.0; frames * self.bins];
        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(self.fft_size);
        let mut spectrum = vec![Complex::new(0.0, 0.0); self.fft_size];
        let mut power = vec![0.0; self.fft_bins];
        let pad = self.fft_size / 2;

        for frame in 0..frames {
            let origin = frame * self.hop;
            for (bin, sample) in spectrum.iter_mut().enumerate() {
                let index = origin as isize + bin as isize - pad as isize;
                let raw = if index >= 0 && (index as usize) < wave.len() {
                    wave[index as usize]
                } else {
                    0.0
                };
                *sample = Complex::new(raw * self.window[bin], 0.0);
            }
            fft.process(&mut spectrum);
            for (bin, coeff) in spectrum.iter().take(self.fft_bins).enumerate() {
                power[bin] = coeff.norm_sqr();
            }
            for mel in 0..self.bins {
                let row = &self.mel[mel * self.fft_bins..(mel + 1) * self.fft_bins];
                let mut energy = 0.0f32;
                for (weight, bin) in row.iter().zip(power.iter()) {
                    energy += weight * bin;
                }
                values[frame * self.bins + mel] = (energy + 2.0f32.powi(-24)).ln();
            }
        }

        normalize_valid_frames(&mut values, frames, valid, self.bins);
        let mut mask = vec![true; frames];
        mask[valid] = false;
        Some(MelFeatures { values, mask })
    }
}

/// Split `audio` into chunks no longer than `max_chunk`, breaking at the
/// quietest window inside the search region before each limit.
pub fn chunk_ranges(
    audio: &[f32],
    max_chunk: usize,
    search: usize,
    window: usize,
) -> Vec<(usize, usize)> {
    if audio.is_empty() {
        return Vec::new();
    }
    if max_chunk == 0 || window == 0 || audio.len() <= max_chunk {
        return vec![(0, audio.len())];
    }

    let mut ranges = Vec::new();
    let mut start = 0;
    while start < audio.len() {
        let mut end = (start + max_chunk).min(audio.len());
        if end < audio.len() {
            let search_start = start.max(end.saturating_sub(search));
            let limit = end.saturating_sub(window);
            let mut best: Option<(f32, usize)> = None;
            let mut offset = search_start;
            while offset < limit {
                let energy = mean_square(&audio[offset..offset + window]);
                let quieter = best.map(|(lowest, _)| energy < lowest).unwrap_or(true);
                if quieter {
                    best = Some((energy, offset));
                }
                offset += window;
            }
            end = best
                .map(|(_, offset)| offset)
                .unwrap_or((search_start + end) / 2);
            if end <= start {
                end = (start + max_chunk).min(audio.len());
            }
        }
        if end <= start {
            break;
        }
        ranges.push((start, end));
        start = end;
    }
    ranges
}

fn prepare_wave(audio: &[f32], dither: f32, preemphasis: f32) -> Vec<f32> {
    let mut wave: Vec<f32> = audio
        .iter()
        .map(|sample| if sample.is_finite() { *sample } else { 0.0 })
        .collect();
    if dither != 0.0 {
        let noise = dither_noise(wave.len(), wave.len() as u64);
        for (sample, offset) in wave.iter_mut().zip(noise) {
            *sample += dither * offset;
        }
    }
    preemphasize(&mut wave, preemphasis);
    wave
}

fn preemphasize(wave: &mut [f32], coefficient: f32) {
    if coefficient == 0.0 || wave.len() < 2 {
        return;
    }
    for index in (1..wave.len()).rev() {
        wave[index] -= coefficient * wave[index - 1];
    }
}

/// Seeded standard-normal noise. The scale is 1e-5, so this only has to be
/// stable and tiny; it is not bit-identical to PyTorch's generator.
fn dither_noise(count: usize, seed: u64) -> Vec<f32> {
    let mut state = seed | 1;
    let mut noise = Vec::with_capacity(count);
    while noise.len() < count {
        let left = uniform(&mut state).max(1e-7);
        let right = uniform(&mut state);
        let radius = (-2.0 * left.ln()).sqrt();
        let angle = std::f32::consts::TAU * right;
        noise.push(radius * angle.cos());
        if noise.len() < count {
            noise.push(radius * angle.sin());
        }
    }
    noise
}

fn uniform(state: &mut u64) -> f32 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    ((*state >> 40) as f32 + 0.5) / 16_777_216.0
}

fn normalize_valid_frames(values: &mut [f32], frames: usize, valid: usize, bins: usize) {
    let mut mean = vec![0.0; bins];
    for frame in values.chunks(bins).take(valid) {
        for (acc, value) in mean.iter_mut().zip(frame) {
            *acc += *value;
        }
    }
    let count = valid as f32;
    for value in &mut mean {
        *value /= count;
    }

    let mut variance = vec![0.0; bins];
    for frame in values.chunks(bins).take(valid) {
        for ((acc, value), avg) in variance.iter_mut().zip(frame).zip(&mean) {
            let delta = value - avg;
            *acc += delta * delta;
        }
    }
    let denom = (valid - 1) as f32;
    for value in &mut variance {
        *value = (*value / denom).sqrt();
    }

    for (frame_index, frame) in values.chunks_mut(bins).enumerate() {
        if frame_index >= valid || frame_index >= frames {
            frame.fill(0.0);
            continue;
        }
        for ((value, avg), std) in frame.iter_mut().zip(&mean).zip(&variance) {
            *value = (*value - avg) / (std + 1e-5);
        }
    }
}

fn mean_square(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    samples.iter().map(|sample| sample * sample).sum::<f32>() / samples.len() as f32
}

fn read_f32_le(bytes: &[u8]) -> Result<Vec<f32>, GravaiError> {
    if !bytes.len().is_multiple_of(4) {
        return Err(model_err(
            "frontend.f32 is not a sequence of float32 values",
        ));
    }
    let (chunks, _) = bytes.as_chunks::<4>();
    Ok(chunks
        .iter()
        .map(|chunk| f32::from_le_bytes(*chunk))
        .collect())
}

fn model_err(message: impl Into<String>) -> GravaiError {
    GravaiError::Model(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_frontend() -> MelFrontend {
        let fft_size = 512;
        let window_size = 400;
        let bins = 4;
        let fft_bins = fft_size / 2 + 1;
        let pad = (fft_size - window_size) / 2;
        let mut window = vec![0.0; fft_size];
        window[pad..pad + window_size].fill(1.0);
        MelFrontend {
            window,
            mel: vec![1.0; bins * fft_bins],
            bins,
            fft_bins,
            fft_size,
            hop: 160,
            dither: 0.0,
            preemphasis: 0.0,
        }
    }

    #[test]
    fn preemphasis_keeps_the_first_sample() {
        let mut wave = vec![1.0, 1.0, 1.0];
        preemphasize(&mut wave, 0.97);
        assert_eq!(wave[0], 1.0);
        assert!((wave[1] - 0.03).abs() < 1e-6);
        assert!((wave[2] - 0.03).abs() < 1e-6);
    }

    #[test]
    fn silence_is_centered_and_the_extra_frame_is_masked() {
        let frontend = test_frontend();
        let features = frontend.extract(&vec![0.0; 1600]).expect("20 ms or more");
        assert_eq!(features.values.len(), 11 * 4);
        assert_eq!(features.mask.len(), 11);
        assert!(features.mask[..10].iter().all(|bit| *bit));
        assert!(!features.mask[10]);
        assert!(features.values[40..].iter().all(|value| *value == 0.0));
        assert!(features.values.iter().all(|value| value.is_finite()));
        // Mean subtraction of identical frames leaves only float noise, not raw log energy.
        let peak = features
            .values
            .iter()
            .fold(0.0f32, |peak, value| peak.max(value.abs()));
        assert!(peak < 1.0, "silence peaked at {peak}");
    }

    #[test]
    fn a_changing_signal_is_not_flattened() {
        let frontend = test_frontend();
        let mut audio = vec![0.0; 3200];
        for (index, sample) in audio.iter_mut().enumerate().skip(1600) {
            *sample = (index as f32 * 0.37).sin();
        }
        let features = frontend.extract(&audio).expect("features");
        assert!(features.values.iter().any(|value| value.abs() > 0.1));
        assert!(features.values.iter().all(|value| value.is_finite()));
        assert!(!features.mask.last().copied().unwrap());
    }

    #[test]
    fn audio_shorter_than_two_frames_is_skipped() {
        let frontend = test_frontend();
        assert!(frontend.extract(&vec![0.1; 160]).is_none());
    }

    #[test]
    fn chunks_cover_the_waveform_and_prefer_silence() {
        let mut audio = vec![1.0; 2500];
        audio[800..850].fill(0.0);
        let ranges = chunk_ranges(&audio, 1000, 200, 50);
        assert_eq!(ranges.first().map(|range| range.0), Some(0));
        assert_eq!(ranges.last().map(|range| range.1), Some(audio.len()));
        for pair in ranges.windows(2) {
            assert_eq!(pair[0].1, pair[1].0);
            assert!(pair[0].1 - pair[0].0 <= 1000);
        }
        assert_eq!(ranges[0].1, 800);

        let short = chunk_ranges(&[0.2; 40], 1000, 200, 50);
        assert_eq!(short, vec![(0, 40)]);
    }
}
