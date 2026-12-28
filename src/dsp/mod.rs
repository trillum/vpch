//! Real-time, formant-preserving pitch shifting for a single voice.

mod envelope;
mod pitch;
mod shifter;

pub use pitch::PitchDetector;
pub use shifter::{PitchShifter, Quality, VoiceParams};

/// Converts a pitch interval in semitones to a frequency ratio.
pub fn semitones_to_ratio(semitones: f32) -> f32 {
    2f32.powf(semitones / 12.0)
}

/// Periodic Hann window.
fn hann(len: usize) -> Vec<f32> {
    (0..len)
        .map(|i| {
            let x = std::f64::consts::TAU * i as f64 / len as f64;
            (0.5 - 0.5 * x.cos()) as f32
        })
        .collect()
}
