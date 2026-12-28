//! Fundamental-frequency tracking.
//!
//! Autocorrelation of a windowed frame, divided by the autocorrelation of the window itself so
//! that long periods are not penalised (Boersma's method). The shifter only uses the result to
//! keep harmonics phase-aligned, so a missed detection costs a little quality, never the sound.

use std::sync::Arc;

use realfft::num_complex::Complex32;
use realfft::{ComplexToReal, RealFftPlanner, RealToComplex};

use super::hann;

const MIN_HZ: f32 = 65.0;
const MAX_HZ: f32 = 700.0;
/// Frame length. Three periods of the lowest voice we care about.
const FRAME_SECONDS: f32 = 0.0427;
/// Frames quieter than this are treated as silence.
const SILENCE_RMS: f32 = 1.0e-4;
/// Normalised correlation needed to start and to keep calling a frame voiced.
const VOICED_ON: f32 = 0.55;
const VOICED_OFF: f32 = 0.42;

pub struct PitchDetector {
    sample_rate: f32,
    len: usize,
    window: Vec<f32>,
    window_acf: Vec<f32>,
    band: Vec<f32>,
    fft: Arc<dyn RealToComplex<f32>>,
    ifft: Arc<dyn ComplexToReal<f32>>,
    time: Vec<f32>,
    spec: Vec<Complex32>,
    scratch: Vec<Complex32>,
    previous: Option<f32>,
}

impl PitchDetector {
    pub fn new(sample_rate: f32) -> Self {
        let len = (sample_rate * FRAME_SECONDS).round() as usize;
        let max_lag = (sample_rate / MIN_HZ).ceil() as usize + 2;
        let nfft = (len + max_lag).next_power_of_two();
        let mut planner = RealFftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(nfft);
        let ifft = planner.plan_fft_inverse(nfft);
        let scratch_len = fft.get_scratch_len().max(ifft.get_scratch_len());

        // Voiced speech carries its periodicity below ~1.5 kHz; above that is mostly breath.
        let band = (0..=nfft / 2)
            .map(|k| {
                let hz = k as f32 * sample_rate / nfft as f32;
                let low = ((hz - 30.0) / 30.0).clamp(0.0, 1.0);
                let high = ((2400.0 - hz) / 1200.0).clamp(0.0, 1.0);
                low * high
            })
            .collect();

        let mut detector = Self {
            sample_rate,
            len,
            window: hann(len),
            window_acf: Vec::new(),
            band,
            fft,
            ifft,
            time: vec![0.0; nfft],
            spec: vec![Complex32::default(); nfft / 2 + 1],
            scratch: vec![Complex32::default(); scratch_len],
            previous: None,
        };
        detector.time[..len].copy_from_slice(&detector.window);
        detector.autocorrelate(false);
        let peak = detector.time[0];
        detector.window_acf = detector.time[..max_lag].iter().map(|v| v / peak).collect();
        detector
    }

    /// Number of most-recent samples `detect` looks at.
    pub fn frame_len(&self) -> usize {
        self.len
    }

    fn autocorrelate(&mut self, band_limit: bool) {
        self.fft
            .process_with_scratch(&mut self.time, &mut self.spec, &mut self.scratch)
            .expect("pitch FFT buffers are sized at construction");
        for (bin, weight) in self.spec.iter_mut().zip(&self.band) {
            let w = if band_limit { *weight } else { 1.0 };
            *bin = Complex32::new(bin.norm_sqr() * w, 0.0);
        }
        self.ifft
            .process_with_scratch(&mut self.spec, &mut self.time, &mut self.scratch)
            .expect("pitch FFT buffers are sized at construction");
    }

    /// Returns the fundamental in Hz, or `None` for unvoiced or silent frames.
    pub fn detect(&mut self, frame: &[f32]) -> Option<f32> {
        debug_assert_eq!(frame.len(), self.len);
        let energy: f32 = frame.iter().map(|x| x * x).sum();
        if (energy / self.len as f32).sqrt() < SILENCE_RMS {
            self.previous = None;
            return None;
        }

        self.time.fill(0.0);
        for ((t, x), w) in self.time.iter_mut().zip(frame).zip(&self.window) {
            *t = x * w;
        }
        self.autocorrelate(true);

        let zero_lag = self.time[0];
        if zero_lag <= 0.0 {
            self.previous = None;
            return None;
        }
        let score = |lag: usize| self.time[lag] / zero_lag / self.window_acf[lag];

        let first = (self.sample_rate / MAX_HZ).floor().max(2.0) as usize;
        let last = (self.sample_rate / MIN_HZ) as usize;
        let mut best: Option<(f32, f32, f32)> = None; // (ranking, strength, hz)
        for lag in first..=last {
            let (l, c, r) = (score(lag - 1), score(lag), score(lag + 1));
            if c < 0.3 || c < l || c <= r {
                continue;
            }
            let curve = l - 2.0 * c + r;
            let offset = if curve < 0.0 {
                0.5 * (l - r) / curve
            } else {
                0.0
            };
            let strength = (c - 0.25 * (l - r) * offset).min(1.0);
            let hz = self.sample_rate / (lag as f32 + offset);
            // A period's multiples correlate just as well, so lean towards the shortest one...
            let mut ranking = strength + 0.02 * (hz / MIN_HZ).log2();
            // ...and towards wherever the voice already was.
            if let Some(previous) = self.previous {
                let octaves = (hz / previous).log2().abs();
                ranking += 0.12 * (1.0 - octaves / 0.25).max(0.0);
            }
            if best.is_none_or(|(top, _, _)| ranking > top) {
                best = Some((ranking, strength, hz));
            }
        }

        let threshold = if self.previous.is_some() {
            VOICED_OFF
        } else {
            VOICED_ON
        };
        self.previous = best
            .filter(|(_, strength, _)| *strength > threshold)
            .map(|(_, _, hz)| hz);
        self.previous
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pulse_train(hz: f32, fs: f32, len: usize) -> Vec<f32> {
        let mut phase = 0.0;
        let mut lp = 0.0;
        (0..len)
            .map(|_| {
                phase += hz / fs;
                let pulse = if phase >= 1.0 {
                    phase -= 1.0;
                    1.0
                } else {
                    0.0
                };
                lp += 0.2 * (pulse - lp);
                lp
            })
            .collect()
    }

    #[test]
    fn tracks_the_speaking_range() {
        for fs in [16_000.0, 44_100.0, 48_000.0, 96_000.0] {
            for hz in [75.0, 110.0, 180.0, 260.0, 440.0, 620.0] {
                let mut detector = PitchDetector::new(fs);
                let signal = pulse_train(hz, fs, detector.frame_len());
                let found = detector.detect(&signal).expect("periodic input is voiced");
                let error = (found / hz - 1.0).abs();
                assert!(error < 0.02, "{hz} Hz at {fs}: found {found}");
            }
        }
    }

    #[test]
    fn noise_and_silence_are_unvoiced() {
        let mut detector = PitchDetector::new(48_000.0);
        assert_eq!(detector.detect(&vec![0.0; detector.frame_len()]), None);

        let mut seed = 1u32;
        let mut voiced = 0;
        for _ in 0..50 {
            let noise: Vec<f32> = (0..detector.frame_len())
                .map(|_| {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    (seed >> 8) as f32 / (1 << 23) as f32 - 1.0
                })
                .collect();
            voiced += detector.detect(&noise).is_some() as u32;
        }
        assert!(
            voiced <= 5,
            "{voiced} of 50 noise frames were called voiced"
        );
    }
}
