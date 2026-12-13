//! 512-sample Hann-window FFT spectrum visualizer producing perceptual waveform bars.

use crate::audio::capture::VISUALIZER_BUCKETS;
use rustfft::{Fft, FftPlanner, num_complex::Complex32};
use std::sync::{Arc, OnceLock};

const DB_MIN: f32 = -68.0;
const DB_MAX: f32 = -30.0;
const GAIN: f32 = 1.3;
const CURVE_POWER: f32 = 0.7;
const DEFAULT_WINDOW_SIZE: usize = 512;

struct CachedFftPlan {
    fft: Arc<dyn Fft<f32>>,
    window: Vec<f32>,
}

fn default_fft_plan() -> &'static CachedFftPlan {
    static PLAN: OnceLock<CachedFftPlan> = OnceLock::new();
    PLAN.get_or_init(|| {
        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(DEFAULT_WINDOW_SIZE);
        let window = (0..DEFAULT_WINDOW_SIZE)
            .map(|i| {
                0.5 * (1.0
                    - (2.0 * std::f32::consts::PI * i as f32 / DEFAULT_WINDOW_SIZE as f32).cos())
            })
            .collect();
        CachedFftPlan { fft, window }
    })
}

pub struct AudioVisualiser {
    fft: Arc<dyn Fft<f32>>,
    window: &'static [f32],
    bucket_ranges: [(usize, usize); VISUALIZER_BUCKETS],
    fft_input: Vec<Complex32>,
    buffer: Vec<f32>,
    window_size: usize,
}

impl AudioVisualiser {
    pub fn new(sample_rate: u32, freq_min: f32, freq_max: f32) -> Self {
        let cached = default_fft_plan();
        let window_size = DEFAULT_WINDOW_SIZE;

        let nyquist = sample_rate as f32 / 2.0;
        let freq_min = freq_min.min(nyquist);
        let freq_max = freq_max.min(nyquist);

        let mut bucket_ranges = [(0usize, 0usize); VISUALIZER_BUCKETS];
        for (b, slot) in bucket_ranges.iter_mut().enumerate() {
            let log_start = (b as f32 / VISUALIZER_BUCKETS as f32).powi(2);
            let log_end = ((b + 1) as f32 / VISUALIZER_BUCKETS as f32).powi(2);
            let start_hz = freq_min + (freq_max - freq_min) * log_start;
            let end_hz = freq_min + (freq_max - freq_min) * log_end;

            let start_bin = ((start_hz * window_size as f32) / sample_rate as f32) as usize;
            let mut end_bin = ((end_hz * window_size as f32) / sample_rate as f32) as usize;
            if end_bin <= start_bin {
                end_bin = start_bin + 1;
            }
            *slot = (start_bin.min(window_size / 2), end_bin.min(window_size / 2));
        }

        Self {
            fft: Arc::clone(&cached.fft),
            window: &cached.window,
            bucket_ranges,
            fft_input: vec![Complex32::new(0.0, 0.0); window_size],
            buffer: Vec::with_capacity(window_size * 2),
            window_size,
        }
    }

    pub fn feed(&mut self, samples: &[f32]) -> Option<[f32; VISUALIZER_BUCKETS]> {
        self.buffer.extend_from_slice(samples);
        if self.buffer.len() < self.window_size {
            return None;
        }

        let window_samples = &self.buffer[..self.window_size];
        let mean = window_samples.iter().sum::<f32>() / self.window_size as f32;

        for (i, &sample) in window_samples.iter().enumerate() {
            self.fft_input[i] = Complex32::new((sample - mean) * self.window[i], 0.0);
        }

        self.fft.process(&mut self.fft_input);

        let mut buckets = [0.0_f32; VISUALIZER_BUCKETS];
        let inv_window_sq = 1.0 / (self.window_size as f32 * self.window_size as f32);
        for (bucket_idx, &(start_bin, end_bin)) in self.bucket_ranges.iter().enumerate() {
            if start_bin >= end_bin || end_bin > self.fft_input.len() / 2 {
                continue;
            }
            let mut power_sum = 0.0_f32;
            for bin in &self.fft_input[start_bin..end_bin] {
                power_sum += bin.norm_sqr();
            }
            let avg_power = power_sum / (end_bin - start_bin) as f32;
            let db = if avg_power > 1e-12 {
                10.0 * (avg_power * inv_window_sq).log10()
            } else {
                -80.0
            };

            let normalized = ((db - DB_MIN) / (DB_MAX - DB_MIN)).clamp(0.0, 1.0);
            buckets[bucket_idx] = (normalized * GAIN).powf(CURVE_POWER).clamp(0.0, 1.0);
        }

        for i in 1..buckets.len().saturating_sub(1) {
            buckets[i] = buckets[i] * 0.7 + buckets[i - 1] * 0.15 + buckets[i + 1] * 0.15;
        }

        self.buffer.clear();
        Some(buckets)
    }
}
