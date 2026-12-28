//! The pitch shifter: a phase vocoder that works on the voice with its formants divided out, then
//! multiplies them back in, following Lenarczyk (Interspeech 2017).
//!
//! Per frame:
//! 1. windowed FFT, centred so a steady partial has the same phase across its whole peak;
//! 2. estimate the spectral envelope (formants) and the fundamental;
//! 3. cut the spectrum into one region per peak and slide each region to its new frequency,
//!    rotating all of its bins by one common phase (peak locking, Laroche & Dolson 1999);
//! 4. swap the envelope value under the old position for the one at the new position;
//! 5. inverse FFT and overlap-add.
//!
//! On voiced frames every region's rotation is an integer multiple of a single fundamental phase.
//! That keeps the harmonics aligned with each other, which is what stops a phase vocoder from
//! making speech sound hollow and reverberant.

use std::f32::consts::{PI, TAU};
use std::sync::Arc;

use realfft::num_complex::Complex32;
use realfft::{ComplexToReal, RealFftPlanner, RealToComplex};

use super::envelope::Envelope;
use super::{PitchDetector, hann};

/// Frames overlapping any given sample.
const OVERLAP: usize = 8;
/// Half-width of the window's spectral peak, in bins (Hann, two-fold zero padding).
const MAIN_LOBE: f32 = 4.0;
/// Harmonics used to locate the glottal pulse.
const MAX_PULSE_HARMONICS: usize = 40;
/// Gaps in voicing up to this many frames do not reset the output's phase.
const HOLD_FRAMES: u32 = 6;
/// Envelope correction limits, in nepers (-60 dB to +30 dB).
const MIN_GAIN: f32 = -6.9;
const MAX_GAIN: f32 = 3.45;

/// Analysis window length. The window is also the shifter's delay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Quality {
    /// About 21 ms. Best for higher voices.
    Fast,
    /// About 32 ms.
    Balanced,
    /// About 43 ms. Cleanest on deep voices.
    Best,
}

impl Quality {
    fn window_seconds(self) -> f32 {
        match self {
            Quality::Fast => 1024.0 / 48_000.0,
            Quality::Balanced => 1536.0 / 48_000.0,
            Quality::Best => 2048.0 / 48_000.0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VoiceParams {
    /// Pitch multiplier. 2.0 is one octave up.
    pub pitch: f32,
    /// Formant multiplier. 1.0 keeps the speaker's own vocal-tract size.
    pub formant: f32,
    /// Pass the original voice through, at the same delay.
    pub bypass: bool,
}

impl Default for VoiceParams {
    fn default() -> Self {
        Self {
            pitch: 1.0,
            formant: 1.0,
            bypass: false,
        }
    }
}

struct Peak {
    /// Region of influence, in bins: `start..end`.
    start: usize,
    end: usize,
    bin: usize,
    /// Interpolated peak position, in bins.
    freq: f32,
}

pub struct PitchShifter {
    sample_rate: f32,
    win: usize,
    hop: usize,
    nfft: usize,

    window: Vec<f32>,
    fft: Arc<dyn RealToComplex<f32>>,
    ifft: Arc<dyn ComplexToReal<f32>>,
    scratch: Vec<Complex32>,
    time: Vec<f32>,
    input: Vec<Complex32>,
    output: Vec<Complex32>,
    mag: Vec<f32>,

    /// Recent input, oldest first.
    history: Vec<f32>,
    overlap_add: Vec<f32>,
    hop_in: Vec<f32>,
    hop_out: Vec<f32>,
    hop_pos: usize,

    detector: PitchDetector,
    envelope: Envelope,
    peaks: Vec<Peak>,
    /// Phase rotation applied to each analysis bin in the previous frame.
    rotation: Vec<f32>,
    rotation_next: Vec<f32>,
    /// Fundamental of the current frame, in bins. `None` while unvoiced.
    fundamental: Option<f32>,
    /// Phase of the speaker's glottal pulse at the centre of the current frame.
    pulse_in: f32,
    /// The same for the voice being produced.
    pulse_out: f32,
    /// Last known fundamental and how many frames ago it was seen.
    last_fundamental: f32,
    frames_since_voiced: u32,
    /// Period that sets the envelope detail; held through unvoiced sounds.
    envelope_order: f32,
    /// 1.0 = shifted voice, 0.0 = original.
    wet: f32,
    detected_hz: Option<f32>,
}

impl PitchShifter {
    pub fn new(sample_rate: f32, quality: Quality) -> Self {
        let hop = fft_friendly(sample_rate * quality.window_seconds() / OVERLAP as f32);
        let win = hop * OVERLAP;
        let nfft = win * 2;
        let mut planner = RealFftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(nfft);
        let ifft = planner.plan_fft_inverse(nfft);
        let scratch_len = fft.get_scratch_len().max(ifft.get_scratch_len());
        let bins = nfft / 2 + 1;
        let detector = PitchDetector::new(sample_rate);

        Self {
            sample_rate,
            win,
            hop,
            nfft,
            window: hann(win),
            fft,
            ifft,
            scratch: vec![Complex32::default(); scratch_len],
            time: vec![0.0; nfft],
            input: vec![Complex32::default(); bins],
            output: vec![Complex32::default(); bins],
            mag: vec![0.0; bins],
            history: vec![0.0; win.max(detector.frame_len())],
            overlap_add: vec![0.0; win],
            hop_in: vec![0.0; hop],
            hop_out: vec![0.0; hop],
            hop_pos: 0,
            detector,
            envelope: Envelope::new(nfft),
            peaks: Vec::with_capacity(bins),
            rotation: vec![0.0; bins],
            rotation_next: vec![0.0; bins],
            fundamental: None,
            pulse_in: 0.0,
            pulse_out: 0.0,
            last_fundamental: 0.0,
            frames_since_voiced: u32::MAX,
            envelope_order: sample_rate / 300.0,
            wet: 1.0,
            detected_hz: None,
        }
    }

    /// Exact delay from input to output, in samples.
    pub fn latency(&self) -> usize {
        self.win
    }

    /// The speaker's current pitch, or `None` during silence and unvoiced sounds.
    pub fn detected_hz(&self) -> Option<f32> {
        self.detected_hz
    }

    /// Processes a block of any size in place. Does not allocate.
    pub fn process(&mut self, block: &mut [f32], params: VoiceParams) {
        for sample in block {
            self.hop_in[self.hop_pos] = if sample.is_finite() { *sample } else { 0.0 };
            *sample = self.hop_out[self.hop_pos];
            self.hop_pos += 1;
            if self.hop_pos == self.hop {
                self.hop_pos = 0;
                self.frame(params);
            }
        }
    }

    fn frame(&mut self, params: VoiceParams) {
        let len = self.history.len();
        self.history.copy_within(self.hop.., 0);
        self.history[len - self.hop..].copy_from_slice(&self.hop_in);

        self.analyse();
        self.track_pitch(params.pitch);
        self.envelope.update(&self.mag, self.envelope_order);
        self.shift(params);
        self.synthesise(params.bypass);
    }

    fn analyse(&mut self) {
        let frame = &self.history[self.history.len() - self.win..];
        let half = self.win / 2;
        self.time.fill(0.0);
        for i in 0..half {
            self.time[i] = frame[half + i] * self.window[half + i];
            self.time[self.nfft - half + i] = frame[i] * self.window[i];
        }
        self.fft
            .process_with_scratch(&mut self.time, &mut self.input, &mut self.scratch)
            .expect("FFT buffers are sized at construction");
        for (m, x) in self.mag.iter_mut().zip(&self.input) {
            *m = x.norm();
        }
        self.find_peaks();
    }

    fn find_peaks(&mut self) {
        const REACH: usize = 3;
        self.peaks.clear();
        let mag = &self.mag;
        let last = mag.len() - 1;
        // Whatever lies below the first peak is rumble, not voice. Giving it a region of its own
        // at zero frequency leaves it in place; moved with the first harmonic it would turn into
        // an audible tone under the new pitch.
        self.peaks.push(Peak {
            start: 0,
            end: last + 1,
            bin: 0,
            freq: 0.0,
        });
        let mut bin = 1;
        while bin < last {
            let from = bin.saturating_sub(REACH);
            let to = (bin + REACH).min(last);
            let is_peak = mag[from..bin].iter().all(|m| *m < mag[bin])
                && mag[bin + 1..=to].iter().all(|m| *m <= mag[bin]);
            if !is_peak {
                bin += 1;
                continue;
            }
            let ln = |k: usize| mag[k].max(1.0e-12).ln();
            let (l, c, r) = (ln(bin - 1), ln(bin), ln(bin + 1));
            let curve = l - 2.0 * c + r;
            let offset = if curve < 0.0 {
                (0.5 * (l - r) / curve).clamp(-0.5, 0.5)
            } else {
                0.0
            };
            // Regions meet at the quietest bin between neighbouring peaks.
            let previous = self
                .peaks
                .last_mut()
                .expect("the rumble region is always present");
            let start = (previous.bin + 1..=bin)
                .min_by(|a, b| mag[*a].total_cmp(&mag[*b]))
                .unwrap_or(bin);
            previous.end = start;
            self.peaks.push(Peak {
                start,
                end: last + 1,
                bin,
                freq: bin as f32 + offset,
            });
            bin += 1;
        }
    }

    /// Updates the fundamental and the phase of the glottal pulse, going in and coming out.
    fn track_pitch(&mut self, pitch: f32) {
        let frame = &self.history[self.history.len() - self.detector.frame_len()..];
        self.detected_hz = self.detector.detect(frame);
        self.fundamental = self
            .detected_hz
            .map(|hz| self.refine(hz * self.nfft as f32 / self.sample_rate));

        let Some(now) = self.fundamental else {
            // Keep time through short gaps, so that a missed detection does not cause a jump.
            self.pulse_out = wrap(self.pulse_out + self.turn(self.last_fundamental * pitch));
            self.frames_since_voiced = self.frames_since_voiced.saturating_add(1);
            return;
        };

        let before = self.last_fundamental;
        let steady = before > 0.0 && (now / before).log2().abs() < 0.3;
        let average = if steady { 0.5 * (before + now) } else { now };
        let mut advance = self.turn(average);
        if self.frames_since_voiced == 0 && steady {
            let expected = self.pulse_in + advance;
            let error = self.find_pulse(now, expected, 0.8) - expected;
            // Only the slow part of the error is real; the rest is estimation noise.
            advance += 0.15 * error;
            self.pulse_in = wrap(self.pulse_in + advance);
        } else {
            self.pulse_in = wrap(self.find_pulse(now, 0.0, PI));
        }
        // Following the input pulse, corrections included, makes the two sides' errors cancel.
        self.pulse_out = if self.frames_since_voiced <= HOLD_FRAMES {
            wrap(self.pulse_out + advance * pitch)
        } else {
            self.pulse_in
        };
        self.last_fundamental = now;
        self.frames_since_voiced = 0;

        let period = self.nfft as f32 / now;
        let order = (0.5 * period).clamp(self.sample_rate / 1000.0, self.sample_rate / 160.0);
        self.envelope_order += 0.3 * (order - self.envelope_order);
    }

    /// Finds the phase within `centre ± range` at which the harmonics line up into a pulse.
    fn find_pulse(&self, fundamental: f32, centre: f32, range: f32) -> f32 {
        const STEPS: i32 = 64;
        let limit =
            (4000.0 * self.nfft as f32 / self.sample_rate).min(self.input.len() as f32 - 2.0);
        let count = ((limit / fundamental) as usize).clamp(1, MAX_PULSE_HARMONICS);
        let mut harmonics = [Complex32::default(); MAX_PULSE_HARMONICS];
        for (h, c) in harmonics[..count].iter_mut().enumerate() {
            let value = sample(&self.input, (h + 1) as f32 * fundamental);
            // Square-root weighting: strong harmonics lead without drowning out the others.
            *c = value / value.norm().sqrt().max(1.0e-9);
        }
        let sharpness = |phase: f32| {
            let step = Complex32::from_polar(1.0, -phase);
            let mut turn = step;
            let mut sum = Complex32::default();
            for c in &harmonics[..count] {
                sum += c * turn;
                turn *= step;
            }
            sum.norm_sqr()
        };
        let at = |i: i32| centre + range * i as f32 / STEPS as f32;
        let (mut best, mut top) = (0, f32::MIN);
        for i in -STEPS..=STEPS {
            let value = sharpness(at(i));
            if value > top {
                (best, top) = (i, value);
            }
        }
        let (l, r) = (sharpness(at(best - 1)), sharpness(at(best + 1)));
        let curve = l - 2.0 * top + r;
        let offset = if curve < 0.0 {
            (0.5 * (l - r) / curve).clamp(-0.5, 0.5)
        } else {
            0.0
        };
        at(best) + range * offset / STEPS as f32
    }

    /// Phase a partial at `freq` bins turns through in one hop.
    fn turn(&self, freq: f32) -> f32 {
        TAU * freq * self.hop as f32 / self.nfft as f32
    }

    /// Fits the fundamental to the harmonic peaks. High harmonics magnify any error, so an
    /// estimate that explains twenty of them is far tighter than one taken from the period.
    fn refine(&self, estimate: f32) -> f32 {
        let mut fundamental = estimate;
        let (mut weighted, mut total) = (0.0f32, 0.0f32);
        let mut peaks = self.peaks.iter().peekable();
        for harmonic in 1..=20 {
            let h = harmonic as f32;
            let expected = h * fundamental;
            while peaks
                .next_if(|p| p.freq < expected - 0.25 * fundamental)
                .is_some()
            {}
            let Some(peak) = peaks.next_if(|p| p.freq < expected + 0.25 * fundamental) else {
                continue;
            };
            let weight = self.mag[peak.bin];
            weighted += weight * h * peak.freq;
            total += weight * h * h;
            let fitted = weighted / total;
            if (fitted / estimate - 1.0).abs() < 0.03 {
                fundamental = fitted;
            }
        }
        fundamental
    }

    fn shift(&mut self, params: VoiceParams) {
        self.output.fill(Complex32::default());
        match self.fundamental {
            Some(fundamental) => self.shift_voiced(fundamental, params),
            None => self.shift_unvoiced(params),
        }
    }

    /// Builds each new harmonic out of the original one closest to where it will end up. Nothing
    /// moves by more than half the original pitch, so formants, breath and treble stay natural.
    fn shift_voiced(&mut self, fundamental: f32, params: VoiceParams) {
        let last = self.output.len() - 1;
        let spacing = fundamental * params.pitch;
        // The same envelope holds more harmonics at a low pitch than at a high one; even that
        // out so the loudness stays put.
        let level = params.pitch.sqrt();
        let half_width = (0.5 * spacing).max(MAIN_LOBE).min(0.5 * fundamental);

        // Rumble below the voice stays as it is.
        let rumble = (0.4 * fundamental.min(spacing)) as usize;
        self.output[..rumble].copy_from_slice(&self.input[..rumble]);

        self.rotation.fill(0.0);
        for harmonic in 1.. {
            let target = harmonic as f32 * spacing;
            let origin = (target / params.formant / fundamental).round().max(1.0);
            let source = origin * fundamental;
            if target >= last as f32 || source + half_width >= last as f32 {
                break;
            }
            let rotation = wrap(harmonic as f32 * self.pulse_out - origin * self.pulse_in);
            let turn = Complex32::from_polar(level, rotation);
            let from = (target - half_width).ceil().max(0.0) as usize;
            let to = (target + half_width).ceil().min(last as f32 + 1.0) as usize;
            for k in from..to {
                let bin = k as f32 - target + source;
                let gain = self.envelope.at(k as f32 / params.formant) - self.envelope.at(bin);
                let gain = gain.clamp(MIN_GAIN, MAX_GAIN).exp();
                self.output[k] += sample(&self.input, bin) * turn * gain;
            }
            let from = (source - half_width).ceil().max(0.0) as usize;
            let to = (source + half_width).ceil() as usize;
            self.rotation[from..to].fill(rotation);
        }
    }

    /// Moves each spectral peak by the pitch ratio and corrects the formants afterwards. Needs no
    /// idea of the pitch, so it also covers creaky or noisy speech the tracker gives up on.
    fn shift_unvoiced(&mut self, params: VoiceParams) {
        let last = self.output.len() - 1;
        let level = params.pitch.sqrt();
        let turn_per_bin = self.turn(1.0);
        // Lowering the pitch leaves the top of the band empty. The paper fills it with noise;
        // the voice's own treble is a better match, so that is left in place instead.
        let ceiling = params.pitch * last as f32;
        let fade_from = if params.pitch < 1.0 {
            0.92 * ceiling
        } else {
            f32::INFINITY
        };
        let fade = (ceiling - fade_from).max(1.0);

        for peak in &self.peaks {
            let offset = peak.freq * (params.pitch - 1.0);
            let rotation = wrap(self.rotation[peak.bin] + turn_per_bin * offset);
            self.rotation_next[peak.start..peak.end].fill(rotation);

            let turn = Complex32::from_polar(level, rotation);
            let from = (peak.start as f32 + offset).ceil().max(0.0) as usize;
            let to = (peak.end as f32 + offset)
                .ceil()
                .clamp(0.0, last as f32 + 1.0) as usize;
            for target in from..to {
                let source = target as f32 - offset;
                let gain =
                    self.envelope.at(target as f32 / params.formant) - self.envelope.at(source);
                let mut gain = gain.clamp(MIN_GAIN, MAX_GAIN).exp();
                if target as f32 > fade_from {
                    let x = ((target as f32 - fade_from) / fade).min(1.0);
                    gain *= (0.5 * PI * x).cos();
                }
                self.output[target] += sample(&self.input, source) * turn * gain;
            }
        }
        std::mem::swap(&mut self.rotation, &mut self.rotation_next);

        if fade_from.is_finite() {
            for target in fade_from.ceil() as usize..=last {
                let x = ((target as f32 - fade_from) / fade).min(1.0);
                let gain = self.envelope.at(target as f32 / params.formant)
                    - self.envelope.at(target as f32);
                let gain = gain.clamp(MIN_GAIN, MAX_GAIN).exp() * (0.5 * PI * x).sin();
                self.output[target] += self.input[target] * gain;
            }
        }
    }

    fn synthesise(&mut self, bypass: bool) {
        let last = self.output.len() - 1;
        self.output[0].im = 0.0;
        self.output[last].im = 0.0;
        self.ifft
            .process_with_scratch(&mut self.output, &mut self.time, &mut self.scratch)
            .expect("FFT buffers are sized at construction");

        // Squared Hann windows at this overlap sum to 3/8 of the overlap count.
        let scale = 1.0 / (self.nfft as f32 * 0.375 * OVERLAP as f32);
        let half = self.win / 2;
        for i in 0..half {
            self.overlap_add[i] += self.time[self.nfft - half + i] * self.window[i] * scale;
            self.overlap_add[half + i] += self.time[i] * self.window[half + i] * scale;
        }

        let start = self.history.len() - self.win;
        let target = if bypass { 0.0 } else { 1.0 };
        let step = (target - self.wet) / self.hop as f32;
        for i in 0..self.hop {
            let wet = self.wet + step * i as f32;
            let original = self.history[start + i];
            self.hop_out[i] = original + (self.overlap_add[i] - original) * wet;
        }
        self.wet = target;
        self.overlap_add.copy_within(self.hop.., 0);
        self.overlap_add[self.win - self.hop..].fill(0.0);
    }
}

/// Reads a spectrum between bins.
#[inline]
fn sample(spectrum: &[Complex32], bin: f32) -> Complex32 {
    let i = (bin.max(0.0) as usize).min(spectrum.len() - 2);
    let frac = bin - i as f32;
    spectrum[i] * (1.0 - frac) + spectrum[i + 1] * frac
}

fn wrap(phase: f32) -> f32 {
    phase - TAU * (phase / TAU).round()
}

/// Nearest length whose only prime factors are 2 and 3, at least 8.
fn fft_friendly(target: f32) -> usize {
    let mut best = 8usize;
    let mut three = 1usize;
    while three <= 27 {
        let mut n = three * 8;
        while n <= 1 << 16 {
            if (n as f32 - target).abs() < (best as f32 - target).abs() {
                best = n;
            }
            n *= 2;
        }
        three *= 3;
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::semitones_to_ratio;

    const FS: f32 = 48_000.0;
    const QUALITIES: [Quality; 3] = [Quality::Fast, Quality::Balanced, Quality::Best];

    /// A steady vowel: a pulse train through three formant resonators.
    fn vowel(hz: f32, fs: f32, seconds: f32) -> Vec<f32> {
        let mut phase = 0.0f64;
        let mut source: Vec<f64> = (0..(fs * seconds) as usize)
            .map(|_| {
                phase += hz as f64 / fs as f64;
                if phase >= 1.0 {
                    phase -= 1.0;
                    1.0
                } else {
                    0.0
                }
            })
            .collect();
        for (freq, width) in [(700.0, 90.0), (1220.0, 110.0), (2600.0, 160.0)] {
            let r = (-std::f64::consts::PI * width / fs as f64).exp();
            let a1 = 2.0 * r * (std::f64::consts::TAU * freq / fs as f64).cos();
            let (mut y1, mut y2) = (0.0, 0.0);
            for x in &mut source {
                let y = *x + a1 * y1 - r * r * y2;
                (y2, y1) = (y1, y);
                *x = y;
            }
        }
        let top = source.iter().fold(0.0f64, |a, b| a.max(b.abs()));
        source.iter().map(|x| (0.3 * x / top) as f32).collect()
    }

    fn render(input: &[f32], fs: f32, quality: Quality, params: VoiceParams) -> Vec<f32> {
        let mut out = input.to_vec();
        let mut shifter = PitchShifter::new(fs, quality);
        for block in out.chunks_mut(480) {
            shifter.process(block, params);
        }
        out
    }

    fn params(pitch: f32, formant: f32) -> VoiceParams {
        VoiceParams {
            pitch: semitones_to_ratio(pitch),
            formant: semitones_to_ratio(formant),
            bypass: false,
        }
    }

    /// Amplitude of one frequency in dB, over a Hann window.
    fn level(signal: &[f32], fs: f32, hz: f32) -> f32 {
        let window = hann(signal.len());
        let mut sum = realfft::num_complex::Complex64::default();
        for (n, (x, w)) in signal.iter().zip(&window).enumerate() {
            let angle = std::f64::consts::TAU * hz as f64 * n as f64 / fs as f64;
            sum += realfft::num_complex::Complex64::from_polar((x * w) as f64, -angle);
        }
        20.0 * (sum.norm() as f32 * 4.0 / signal.len() as f32 + 1.0e-9).log10()
    }

    fn rms(signal: &[f32]) -> f32 {
        (signal.iter().map(|x| x * x).sum::<f32>() / signal.len() as f32).sqrt()
    }

    #[test]
    fn moves_the_pitch_and_nothing_is_left_behind() {
        let input = vowel(120.0, FS, 1.5);
        for quality in QUALITIES {
            for shift in [-12.0, -7.0, -3.0, 4.0, 7.0, 12.0] {
                let out = render(&input, FS, quality, params(shift, 0.0));
                let tail = &out[out.len() / 2..];
                let hz = 120.0 * semitones_to_ratio(shift);
                for harmonic in [1.0, 2.0, 3.0] {
                    let on = level(tail, FS, hz * harmonic);
                    let off = level(tail, FS, hz * (harmonic - 0.5));
                    assert!(
                        on - off > 25.0,
                        "{quality:?} {shift:+} h{harmonic}: {on} vs {off}"
                    );
                }
            }
        }
    }

    #[test]
    fn keeps_the_formants() {
        // An A at 120 Hz peaks near 700 and 1220 Hz and dips between 1220 and 2600 Hz. With
        // formants kept, a shifted vowel looks like a vowel sung at the new pitch.
        let input = vowel(120.0, FS, 1.5);
        for shift in [-5.0, 5.0] {
            let hz = 120.0 * semitones_to_ratio(shift);
            let reference = vowel(hz, FS, 1.5);
            let out = render(&input, FS, Quality::Best, params(shift, 0.0));
            let half = out.len() / 2;
            let difference = |harmonic: usize| {
                let f = hz * harmonic as f32;
                level(&out[half..], FS, f) - level(&reference[half..], FS, f)
            };
            let harmonics: Vec<usize> = (1..=(3000.0 / hz) as usize).collect();
            let mean =
                harmonics.iter().map(|h| difference(*h)).sum::<f32>() / harmonics.len() as f32;
            for h in harmonics {
                let error = difference(h) - mean;
                assert!(
                    error.abs() < 6.0,
                    "{shift:+}: harmonic {h} is off by {error} dB"
                );
            }
        }
    }

    #[test]
    fn rumble_does_not_become_a_tone() {
        // DC and hum used to be shifted along with the first harmonic.
        let mut input = vowel(150.0, FS, 1.5);
        for (n, x) in input.iter_mut().enumerate() {
            *x += 0.02 + 0.01 * (TAU * 12.0 * n as f32 / FS).sin();
        }
        let out = render(&input, FS, Quality::Best, params(12.0, 0.0));
        let tail = &out[out.len() / 2..];
        let (voice, stray) = (level(tail, FS, 300.0), level(tail, FS, 150.0));
        assert!(
            voice - stray > 35.0,
            "stray tone only {} dB down",
            voice - stray
        );
    }

    #[test]
    fn neutral_settings_return_the_input_after_the_stated_delay() {
        let mut input = vowel(140.0, FS, 1.0);
        input[..12_000].fill(0.0);
        for quality in QUALITIES {
            for bypass in [false, true] {
                let settings = VoiceParams {
                    bypass,
                    ..VoiceParams::default()
                };
                let out = render(&input, FS, quality, settings);
                let delay = PitchShifter::new(FS, quality).latency();
                let error: Vec<f32> = out[delay..]
                    .iter()
                    .zip(&input)
                    .map(|(a, b)| a - b)
                    .collect();
                let ratio = rms(&error) / rms(&input);
                assert!(ratio < 0.05, "{quality:?} bypass={bypass}: error {ratio}");
            }
        }
    }

    #[test]
    fn loudness_does_not_depend_on_pitch() {
        let input = vowel(130.0, FS, 1.5);
        for shift in [-12.0, -5.0, 5.0, 12.0] {
            let out = render(&input, FS, Quality::Balanced, params(shift, 0.0));
            let change = 20.0 * (rms(&out[24_000..]) / rms(&input[24_000..])).log10();
            assert!(
                change.abs() < 3.0,
                "{shift:+} changed the level by {change} dB"
            );
        }
    }

    #[test]
    fn block_size_does_not_matter() {
        let input = vowel(200.0, FS, 0.4);
        let expected = render(&input, FS, Quality::Balanced, params(4.0, 1.0));
        let mut shifter = PitchShifter::new(FS, Quality::Balanced);
        let mut out = input;
        let mut rest = out.as_mut_slice();
        for size in [1usize, 7, 64, 333, 1024].into_iter().cycle() {
            if rest.is_empty() {
                break;
            }
            let (block, next) = rest.split_at_mut(size.min(rest.len()));
            shifter.process(block, params(4.0, 1.0));
            rest = next;
        }
        assert_eq!(out, expected);
    }

    #[test]
    fn survives_any_input_rate_and_setting() {
        let mut seed = 7u32;
        for fs in [8_000.0, 16_000.0, 44_100.0, 96_000.0, 192_000.0] {
            for quality in QUALITIES {
                let mut input = vowel(110.0, fs, 0.3);
                for (n, x) in input.iter_mut().enumerate() {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    *x += (seed >> 8) as f32 / (1 << 23) as f32 - 1.0;
                    if n % 1000 == 0 {
                        *x = f32::NAN;
                    }
                }
                for (pitch, formant) in [(-24.0, -12.0), (24.0, 12.0), (-24.0, 12.0), (24.0, -12.0)]
                {
                    let out = render(&input, fs, quality, params(pitch, formant));
                    let peak = out.iter().fold(0.0f32, |a, b| a.max(b.abs()));
                    assert!(
                        out.iter().all(|x| x.is_finite()) && peak < 30.0,
                        "{fs} {quality:?}: {peak}"
                    );
                }
            }
        }
    }
}
