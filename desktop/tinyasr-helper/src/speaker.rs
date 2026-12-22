//! Optional local speaker identification (`Speaker 1`, `Speaker 2`, …) using a
//! pure-Rust `tract-onnx` WeSpeaker ResNet-34 model (Apache-2.0).
//!
//! Only loaded when `--diarize` is requested AND `speaker/wespeaker_resnet34.onnx`
//! is installed in Dingo's persistent Models directory. Zero overhead otherwise.

use std::collections::VecDeque;
use std::f32::consts::PI;
use std::path::Path;

use tract_onnx::prelude::*;

const SAMPLE_RATE: usize = 16_000;
const RING_MAX_SAMPLES: usize = SAMPLE_RATE * 45; // 45s rolling window (~2.8 MB)
const MIN_EMBED_SAMPLES: usize = SAMPLE_RATE * 6 / 10; // 0.6s minimum for stable voiceprint
const MAX_EMBED_SAMPLES: usize = SAMPLE_RATE * 8; // cap per-segment inference to ~8s (~180ms)
const SIMILARITY_THRESHOLD: f32 = 0.55;
const MAX_SPEAKERS: usize = 8;

type RunnableModel = SimplePlan<TypedFact, Box<dyn TypedOp>, Graph<TypedFact, Box<dyn TypedOp>>>;

pub struct SpeakerTracker {
    model: RunnableModel,
    ring: VecDeque<f32>,
    base_sample: usize,
    total_samples: usize,
    centroids: Vec<Vec<f32>>,
    last_speaker: Option<usize>,
}

impl SpeakerTracker {
    pub fn try_load(model_path: &Path) -> Option<Self> {
        if !model_path.is_file() {
            return None;
        }
        let model = tract_onnx::onnx()
            .model_for_path(model_path)
            .ok()?
            .into_optimized()
            .ok()?
            .into_runnable()
            .ok()?;
        Some(Self {
            model,
            ring: VecDeque::with_capacity(SAMPLE_RATE * 10),
            base_sample: 0,
            total_samples: 0,
            centroids: Vec::new(),
            last_speaker: None,
        })
    }

    pub fn push_audio(&mut self, samples: &[f32]) {
        self.ring.extend(samples.iter().copied());
        self.total_samples += samples.len();
        if self.ring.len() > RING_MAX_SAMPLES {
            let excess = self.ring.len() - RING_MAX_SAMPLES;
            self.ring.drain(0..excess);
            self.base_sample += excess;
        }
    }

    pub fn identify(&mut self, start_secs: f32, end_secs: f32) -> Option<String> {
        let start_idx = ((start_secs.max(0.0) * SAMPLE_RATE as f32) as usize).max(self.base_sample);
        let mut end_idx =
            ((end_secs.max(start_secs) * SAMPLE_RATE as f32) as usize).min(self.total_samples);
        if end_idx <= start_idx {
            end_idx = self.total_samples;
        }
        let available = end_idx.saturating_sub(start_idx);
        if available < MIN_EMBED_SAMPLES {
            return self.last_speaker.map(|id| format!("Speaker {}", id + 1));
        }

        // If utterance is very long, take its middle slice (up to 8s) for fast, crisp embedding.
        let (slice_start, slice_len) = if available > MAX_EMBED_SAMPLES {
            let offset = (available - MAX_EMBED_SAMPLES) / 2;
            (start_idx + offset, MAX_EMBED_SAMPLES)
        } else {
            (start_idx, available)
        };
        let rel_start = slice_start.saturating_sub(self.base_sample);
        let rel_end = (rel_start + slice_len).min(self.ring.len());
        if rel_end <= rel_start {
            return self.last_speaker.map(|id| format!("Speaker {}", id + 1));
        }
        let clip: Vec<f32> = self.ring.range(rel_start..rel_end).copied().collect();
        let Some(emb) = self.embed(&clip) else {
            return self.last_speaker.map(|id| format!("Speaker {}", id + 1));
        };

        let speaker_idx = self.assign_cluster(emb);
        self.last_speaker = Some(speaker_idx);
        Some(format!("Speaker {}", speaker_idx + 1))
    }

    fn embed(&self, samples: &[f32]) -> Option<Vec<f32>> {
        let feats = kaldi_fbank_80(samples);
        let frames = feats.len() / 80;
        if frames < 20 {
            return None;
        }
        let arr = tract_ndarray::Array3::from_shape_vec((1, frames, 80), feats).ok()?;
        let outputs = self.model.run(tvec!(Tensor::from(arr).into())).ok()?;
        let raw: Vec<f32> = outputs[0]
            .to_array_view::<f32>()
            .ok()?
            .iter()
            .copied()
            .collect();
        l2_normalize(&raw)
    }

    fn assign_cluster(&mut self, emb: Vec<f32>) -> usize {
        if self.centroids.is_empty() {
            self.centroids.push(emb);
            return 0;
        }
        let mut best_idx = 0usize;
        let mut best_sim = f32::NEG_INFINITY;
        for (i, c) in self.centroids.iter().enumerate() {
            let sim = dot(c, &emb);
            if sim > best_sim {
                best_sim = sim;
                best_idx = i;
            }
        }
        if best_sim >= SIMILARITY_THRESHOLD || self.centroids.len() >= MAX_SPEAKERS {
            // Smoothly adapt centroid with exponential moving average.
            let updated: Vec<f32> = self.centroids[best_idx]
                .iter()
                .zip(emb.iter())
                .map(|(old, new)| old * 0.85 + new * 0.15)
                .collect();
            if let Some(normed) = l2_normalize(&updated) {
                self.centroids[best_idx] = normed;
            }
            best_idx
        } else {
            let idx = self.centroids.len();
            self.centroids.push(emb);
            idx
        }
    }
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b.iter()).map(|(x, y)| x * y).sum()
}

fn l2_normalize(v: &[f32]) -> Option<Vec<f32>> {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm <= 1e-8 || !norm.is_finite() {
        return None;
    }
    Some(v.iter().map(|x| x / norm).collect())
}

fn hz_to_mel(hz: f32) -> f32 {
    1127.0 * (1.0 + hz / 700.0).ln()
}

fn fft_radix2(re: &mut [f32], im: &mut [f32]) {
    let n = re.len();
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let ang = -2.0 * PI / len as f32;
        let (wlen_r, wlen_i) = (ang.cos(), ang.sin());
        for i in (0..n).step_by(len) {
            let (mut wr, mut wi) = (1.0f32, 0.0f32);
            for k in 0..len / 2 {
                let u_r = re[i + k];
                let u_i = im[i + k];
                let v_r = re[i + k + len / 2] * wr - im[i + k + len / 2] * wi;
                let v_i = re[i + k + len / 2] * wi + im[i + k + len / 2] * wr;
                re[i + k] = u_r + v_r;
                im[i + k] = u_i + v_i;
                re[i + k + len / 2] = u_r - v_r;
                im[i + k + len / 2] = u_i - v_i;
                let nwr = wr * wlen_r - wi * wlen_i;
                wi = wr * wlen_i + wi * wlen_r;
                wr = nwr;
            }
        }
        len <<= 1;
    }
}

/// Kaldi-compatible 80-dim log-mel fbank @ 16 kHz (25 ms Povey window, 10 ms hop, preemph 0.97, CMN).
fn kaldi_fbank_80(samples: &[f32]) -> Vec<f32> {
    const SR: f32 = 16_000.0;
    const WIN: usize = 400;
    const HOP: usize = 160;
    const NFFT: usize = 512;
    const NBINS: usize = 80;
    if samples.len() < WIN {
        return Vec::new();
    }
    let num_frames = 1 + (samples.len() - WIN) / HOP;
    let window: Vec<f32> = (0..WIN)
        .map(|i| (0.5 - 0.5 * (2.0 * PI * i as f32 / (WIN - 1) as f32).cos()).powf(0.85))
        .collect();

    let mel_low = hz_to_mel(20.0);
    let mel_high = hz_to_mel(8000.0);
    let mel_step = (mel_high - mel_low) / (NBINS as f32 + 1.0);
    let nspec = NFFT / 2 + 1;
    let mut filters = vec![vec![0.0f32; nspec]; NBINS];
    for m in 0..NBINS {
        let left = mel_low + m as f32 * mel_step;
        let center = mel_low + (m + 1) as f32 * mel_step;
        let right = mel_low + (m + 2) as f32 * mel_step;
        for k in 0..nspec {
            let mel = hz_to_mel(k as f32 * SR / NFFT as f32);
            filters[m][k] = if mel > left && mel < center {
                (mel - left) / (center - left)
            } else if mel >= center && mel < right {
                (right - mel) / (right - center)
            } else {
                0.0
            };
        }
    }

    let mut feats = vec![0.0f32; num_frames * NBINS];
    let mut re = vec![0.0f32; NFFT];
    let mut im = vec![0.0f32; NFFT];
    for f in 0..num_frames {
        let start = f * HOP;
        let frame = &samples[start..start + WIN];
        let mean: f32 = frame.iter().sum::<f32>() / WIN as f32;
        re.fill(0.0);
        im.fill(0.0);
        for i in 0..WIN {
            let cur = frame[i] - mean;
            let prev = if i == 0 { cur } else { frame[i - 1] - mean };
            re[i] = (cur - 0.97 * prev) * window[i];
        }
        fft_radix2(&mut re, &mut im);
        let row = &mut feats[f * NBINS..(f + 1) * NBINS];
        for m in 0..NBINS {
            let mut e = 0.0f32;
            for k in 0..nspec {
                let w = filters[m][k];
                if w > 0.0 {
                    e += w * (re[k] * re[k] + im[k] * im[k]);
                }
            }
            row[m] = e.max(1.192_092_9e-7).ln();
        }
    }
    // Utterance-level Cepstral Mean Normalization (CMN)
    for m in 0..NBINS {
        let mut sum = 0.0f32;
        for f in 0..num_frames {
            sum += feats[f * NBINS + m];
        }
        let mean = sum / num_frames as f32;
        for f in 0..num_frames {
            feats[f * NBINS + m] -= mean;
        }
    }
    feats
}
