//! Spectral-envelope ("formant") estimation with the iterative True Envelope method
//! (Röbel & Rodet 2005), the second estimator described in Lenarczyk's paper.

use std::sync::Arc;

use realfft::num_complex::Complex32;
use realfft::{ComplexToReal, RealFftPlanner, RealToComplex};

const MAX_ITERATIONS: usize = 8;
/// Stop once no spectral peak sticks out of the envelope by more than this (2 dB, in nepers).
const TOLERANCE: f32 = 0.23;
/// Ignore detail more than 100 dB below the strongest bin.
const DYNAMIC_RANGE: f32 = 11.5;
const ABSOLUTE_FLOOR: f32 = 1.0e-7;

pub struct Envelope {
    nfft: usize,
    fft: Arc<dyn RealToComplex<f32>>,
    ifft: Arc<dyn ComplexToReal<f32>>,
    target: Vec<f32>,
    spec: Vec<Complex32>,
    cepstrum: Vec<f32>,
    scratch: Vec<Complex32>,
    /// Natural-log amplitude envelope, one value per bin.
    ln: Vec<f32>,
}

impl Envelope {
    pub fn new(nfft: usize) -> Self {
        let mut planner = RealFftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(nfft);
        let ifft = planner.plan_fft_inverse(nfft);
        let scratch_len = fft.get_scratch_len().max(ifft.get_scratch_len());
        let bins = nfft / 2 + 1;
        Self {
            nfft,
            fft,
            ifft,
            target: vec![0.0; bins],
            spec: vec![Complex32::default(); bins],
            cepstrum: vec![0.0; nfft],
            scratch: vec![Complex32::default(); scratch_len],
            ln: vec![0.0; bins],
        }
    }

    /// Fits the envelope of `mag`. `order` is the cepstral cutoff in samples: half the pitch
    /// period, so the envelope is as detailed as it can be without following single harmonics.
    pub fn update(&mut self, mag: &[f32], order: f32) {
        let peak = mag.iter().fold(ABSOLUTE_FLOOR, |a, b| a.max(*b)).ln();
        let floor = (peak - DYNAMIC_RANGE).max(ABSOLUTE_FLOOR.ln());
        for (t, m) in self.target.iter_mut().zip(mag) {
            *t = m.max(ABSOLUTE_FLOOR).ln().max(floor);
        }
        self.ln.copy_from_slice(&self.target);

        let half = self.nfft / 2;
        let pass = 0.8 * order;
        let stop = 1.2 * order;
        for _ in 0..MAX_ITERATIONS {
            for (s, v) in self.spec.iter_mut().zip(&self.ln) {
                *s = Complex32::new(*v, 0.0);
            }
            self.ifft
                .process_with_scratch(&mut self.spec, &mut self.cepstrum, &mut self.scratch)
                .expect("envelope FFT buffers are sized at construction");
            for (n, c) in self.cepstrum.iter_mut().enumerate() {
                let quefrency = if n <= half { n } else { self.nfft - n } as f32;
                let taper = ((stop - quefrency) / (stop - pass)).clamp(0.0, 1.0);
                *c *= taper / self.nfft as f32;
            }
            self.fft
                .process_with_scratch(&mut self.cepstrum, &mut self.spec, &mut self.scratch)
                .expect("envelope FFT buffers are sized at construction");

            let mut overshoot = 0.0f32;
            for ((v, s), t) in self.ln.iter_mut().zip(&self.spec).zip(&self.target) {
                overshoot = overshoot.max(t - s.re);
                *v = s.re;
            }
            if overshoot < TOLERANCE {
                return;
            }
            // Lift the smoothed curve to the peaks it missed and smooth again.
            for (v, t) in self.ln.iter_mut().zip(&self.target) {
                *v = v.max(*t);
            }
        }
        // Leave the smooth curve, not the lifted one, as the result.
        for (v, s) in self.ln.iter_mut().zip(&self.spec) {
            *v = s.re;
        }
    }

    /// Log amplitude at a fractional bin.
    #[inline]
    pub fn at(&self, bin: f32) -> f32 {
        let last = self.ln.len() - 1;
        let bin = bin.clamp(0.0, last as f32);
        let i = (bin as usize).min(last - 1);
        let frac = bin - i as f32;
        self.ln[i] + (self.ln[i + 1] - self.ln[i]) * frac
    }
}
