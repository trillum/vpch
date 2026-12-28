//! Carries audio from the input device's clock to the output device's clock.
//!
//! The two devices may run at different sample rates, and even at the same nominal rate their
//! crystals disagree by a few parts per million, so a plain queue slowly fills up or runs dry.
//! The reader resamples by a ratio it nudges continuously to keep the queue as short as the
//! devices allow. How short that is depends on how unevenly they deliver, which only running
//! them can tell, so the reader steers by how close the queue has recently come to empty.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
use std::time::Instant;

use rtrb::{Consumer, Producer, RingBuffer};

const QUEUE_SECONDS: f32 = 1.0;
/// Extra audio to collect before starting. Generous, since any excess is worked off later.
const START_RESERVE: f32 = 0.012;
const RESERVE_STEP: f32 = 0.006;
const MAX_RESERVE: f32 = 0.100;
/// Distance from empty that the reader aims for at the worst moment.
const START_MARGIN: f32 = 0.003;
const MARGIN_STEP: f32 = 0.002;
const MAX_MARGIN: f32 = 0.020;
/// How long a close call is remembered: between one and two of these.
const MEMORY_SECONDS: f32 = 4.0;
/// Largest speed correction: half a percent, or 9 cents.
const MAX_CORRECTION: f32 = 0.005;
/// Correction per second of error.
const CORRECTION_GAIN: f32 = 0.15;
/// Skip ahead rather than catch up slowly when the queue is this far over its starting length.
const SKIP_SECONDS: f32 = 0.060;

struct Shared {
    epoch: Instant,
    input_block: AtomicU32,
    /// Microseconds since `epoch`.
    last_write: AtomicU64,
}

pub struct BridgeWriter {
    queue: Producer<f32>,
    shared: Arc<Shared>,
}

pub struct BridgeReader {
    queue: Consumer<f32>,
    shared: Arc<Shared>,
    resampler: Resampler,
    input_rate: f32,
    step: f64,
    reserve: f32,
    margin: f32,
    output_block: f32,
    low_water: LowWater,
    average: f32,
    dropouts: u32,
    running: bool,
    /// Fades in after a gap so that restarting does not click.
    fade: f32,
}

pub fn bridge(input_rate: u32, output_rate: u32) -> (BridgeWriter, BridgeReader) {
    let capacity = (input_rate as f32 * QUEUE_SECONDS) as usize;
    let (producer, consumer) = RingBuffer::new(capacity);
    let shared = Arc::new(Shared {
        epoch: Instant::now(),
        input_block: AtomicU32::new(0),
        last_write: AtomicU64::new(0),
    });
    let step = input_rate as f64 / output_rate as f64;
    let writer = BridgeWriter {
        queue: producer,
        shared: shared.clone(),
    };
    let reader = BridgeReader {
        queue: consumer,
        shared,
        resampler: Resampler::new(step),
        input_rate: input_rate as f32,
        step,
        reserve: START_RESERVE,
        margin: START_MARGIN,
        output_block: 0.0,
        low_water: LowWater::default(),
        average: 0.0,
        dropouts: 0,
        running: false,
        fade: 0.0,
    };
    (writer, reader)
}

impl BridgeWriter {
    pub fn write(&mut self, block: &[f32]) {
        self.write_at(block, self.shared.epoch.elapsed().as_micros() as u64);
    }

    fn write_at(&mut self, block: &[f32], now: u64) {
        self.shared.input_block.store(block.len() as u32, Relaxed);
        self.shared.last_write.store(now, Relaxed);
        // If the output device has stalled the queue is full; the reader skips when it returns.
        let _ = self.queue.push_partial_slice(block);
    }
}

impl BridgeReader {
    /// Average queue length, in seconds.
    pub fn queued_seconds(&self) -> f32 {
        self.average / self.input_rate
    }

    /// Times the queue ran dry since the bridge was created.
    pub fn dropouts(&self) -> u32 {
        self.dropouts
    }

    /// Fills `out` with the next samples at the output rate.
    pub fn read(&mut self, out: &mut [f32]) {
        self.read_at(out, self.shared.epoch.elapsed().as_micros() as u64);
    }

    fn read_at(&mut self, out: &mut [f32], now: u64) {
        if out.is_empty() {
            return;
        }
        let needed = out.len() as f32 * self.step as f32;
        // Follows the usual request size; one oversized request at start-up fades away.
        self.output_block = needed.max(self.output_block * 0.98);
        let input_block = self.shared.input_block.load(Relaxed) as f32;
        let full = self.output_block + input_block + self.reserve * self.input_rate;

        let mut queued = self.queue.slots() as f32;
        if !self.running {
            if input_block == 0.0 || queued < full {
                out.fill(0.0);
                return;
            }
            self.restart(queued);
        } else if queued > full + SKIP_SECONDS * self.input_rate {
            if let Ok(chunk) = self.queue.read_chunk((queued - full) as usize) {
                chunk.commit_all();
            }
            queued = self.queue.slots() as f32;
            self.restart(queued);
        }

        let seconds = needed / self.input_rate;
        self.average += (seconds / 0.5).min(1.0) * (queued - self.average);

        // What this read leaves behind, counting a block that has only just arrived as if it had
        // not. Drifting clocks will eventually make it arrive just too late instead.
        let last_write = self.shared.last_write.load(Relaxed);
        let since_write = now.saturating_sub(last_write) as f32 * 1.0e-6 * self.input_rate;
        let left = queued - needed - (input_block - since_write).max(0.0);
        let low = self.low_water.update(left, seconds);
        let error = low / self.input_rate - self.margin;
        let correction = (error * CORRECTION_GAIN).clamp(-MAX_CORRECTION, MAX_CORRECTION);
        let step = self.step * (1.0 + correction as f64);
        let fade_step = 1.0 / (0.005 * self.input_rate / self.step as f32);

        for i in 0..out.len() {
            match self.resampler.next(step, || self.queue.pop().ok()) {
                Some(sample) => {
                    self.fade = (self.fade + fade_step).min(1.0);
                    out[i] = sample * self.fade;
                }
                None => {
                    out[i..].fill(0.0);
                    self.running = false;
                    self.reserve = (self.reserve + RESERVE_STEP).min(MAX_RESERVE);
                    self.margin = (self.margin + MARGIN_STEP).min(MAX_MARGIN);
                    self.dropouts += 1;
                    return;
                }
            }
        }
    }

    fn restart(&mut self, queued: f32) {
        self.running = true;
        self.fade = 0.0;
        self.average = queued;
        self.low_water = LowWater::default();
    }
}

/// The lowest value seen recently, kept in two alternating buckets.
struct LowWater {
    current: f32,
    previous: f32,
    age: f32,
}

impl Default for LowWater {
    fn default() -> Self {
        Self {
            current: f32::INFINITY,
            previous: f32::INFINITY,
            age: 0.0,
        }
    }
}

impl LowWater {
    fn update(&mut self, value: f32, seconds: f32) -> f32 {
        self.age += seconds;
        if self.age > MEMORY_SECONDS {
            self.age = 0.0;
            self.previous = self.current;
            self.current = f32::INFINITY;
        }
        self.current = self.current.min(value);
        self.current.min(self.previous)
    }
}

/// Windowed-sinc interpolator with a freely variable ratio.
struct Resampler {
    taps: usize,
    /// `PHASES + 1` rows of `taps` coefficients.
    table: Vec<f32>,
    /// The last `taps` inputs, stored twice so that any window of them is contiguous.
    history: Vec<f32>,
    newest: usize,
    /// Position of the next output between two inputs.
    position: f64,
}

const PHASES: usize = 256;

impl Resampler {
    fn new(step: f64) -> Self {
        // Going down in rate needs a lower cutoff, and a longer filter to keep it as steep.
        let squeeze = step.max(1.0);
        let taps = ((32.0 * squeeze).ceil() as usize).next_multiple_of(4);
        let cutoff = 0.92 / squeeze;
        let half = taps as f64 / 2.0;
        let mut table = Vec::with_capacity((PHASES + 1) * taps);
        for phase in 0..=PHASES {
            let shift = phase as f64 / PHASES as f64;
            let row: Vec<f64> = (0..taps)
                .map(|i| {
                    let x = i as f64 - (half - 1.0) - shift;
                    let window = kaiser(x / half, 8.0);
                    let arg = std::f64::consts::PI * cutoff * x;
                    let sinc = if arg.abs() < 1e-9 {
                        1.0
                    } else {
                        arg.sin() / arg
                    };
                    sinc * window
                })
                .collect();
            let sum: f64 = row.iter().sum();
            table.extend(row.iter().map(|v| (v / sum) as f32));
        }
        Self {
            taps,
            table,
            history: vec![0.0; taps * 2],
            newest: 0,
            position: 1.0,
        }
    }

    fn next(&mut self, step: f64, mut pull: impl FnMut() -> Option<f32>) -> Option<f32> {
        while self.position >= 1.0 {
            let sample = pull()?;
            self.newest = (self.newest + 1) % self.taps;
            self.history[self.newest] = sample;
            self.history[self.newest + self.taps] = sample;
            self.position -= 1.0;
        }
        let scaled = self.position * PHASES as f64;
        let phase = (scaled as usize).min(PHASES - 1);
        let frac = (scaled - phase as f64) as f32;
        let row = &self.table[phase * self.taps..(phase + 2) * self.taps];
        let (a, b) = row.split_at(self.taps);
        let oldest = self.newest + 1;
        let window = &self.history[oldest..oldest + self.taps];
        let mut sum = 0.0;
        for ((x, a), b) in window.iter().zip(a).zip(b) {
            sum += x * (a + (b - a) * frac);
        }
        self.position += step;
        Some(sum)
    }
}

/// Kaiser window over -1..1.
fn kaiser(x: f64, beta: f64) -> f64 {
    fn bessel_i0(x: f64) -> f64 {
        let mut term = 1.0;
        let mut sum = 1.0;
        for k in 1..40 {
            term *= (x / (2.0 * k as f64)).powi(2);
            sum += term;
        }
        sum
    }
    if x.abs() >= 1.0 {
        0.0
    } else {
        bessel_i0(beta * (1.0 - x * x).sqrt()) / bessel_i0(beta)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Run {
        output: Vec<f32>,
        early_dropouts: u32,
        late_dropouts: u32,
        queued: f32,
    }

    /// Simulates two devices whose real clocks differ from their nominal rates. With `bursts`,
    /// the input now and then holds a block back and delivers it together with the next one, as
    /// virtual cables do.
    fn simulate(rate_in: u32, rate_out: u32, drift: f64, bursts: bool, secs: f64) -> Run {
        let (mut writer, mut reader) = bridge(rate_in, rate_out);
        let real_in = rate_in as f64 * (1.0 + drift);
        let (block_in, block_out) = (rate_in as usize / 100, rate_out as usize / 100);
        let mut written = 0usize;
        let mut output = Vec::new();
        let mut block = vec![0.0; block_out];
        let mut early_dropouts = 0;
        let mut seed = 3u32;
        let mut held_back = false;
        while (output.len() as f64) < secs * rate_out as f64 {
            let now = output.len() as f64 / rate_out as f64;
            loop {
                let due = (written + block_in) as f64 / real_in;
                if due + if held_back { 0.010 } else { 0.0 } > now {
                    break;
                }
                let input: Vec<f32> = (written..written + block_in)
                    .map(|n| {
                        (std::f64::consts::TAU * 1000.0 * n as f64 / rate_in as f64).sin() as f32
                    })
                    .collect();
                let at = due + if held_back { 0.010 } else { 0.0 };
                writer.write_at(&input, (at * 1.0e6) as u64);
                written += block_in;
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                held_back = bursts && !held_back && (seed >> 16).is_multiple_of(50);
            }
            reader.read_at(&mut block, (now * 1.0e6) as u64);
            output.extend_from_slice(&block);
            if now < 5.0 {
                early_dropouts = reader.dropouts();
            }
        }
        Run {
            output,
            early_dropouts,
            late_dropouts: reader.dropouts() - early_dropouts,
            queued: reader.queued_seconds(),
        }
    }

    #[test]
    fn survives_clock_drift_without_dropouts() {
        for (rate_in, rate_out) in [
            (48_000, 48_000),
            (44_100, 48_000),
            (48_000, 44_100),
            (16_000, 48_000),
        ] {
            for drift in [-300e-6, 0.0, 300e-6] {
                let run = simulate(rate_in, rate_out, drift, false, 60.0);
                let name = format!("{rate_in}->{rate_out} drift {drift}");
                assert_eq!(run.early_dropouts + run.late_dropouts, 0, "{name}");
                assert!(run.queued < 0.030, "{name}: {} s queued", run.queued);
            }
        }
    }

    #[test]
    fn learns_how_unevenly_a_device_delivers() {
        for drift in [-100e-6, 100e-6] {
            let run = simulate(48_000, 48_000, drift, true, 120.0);
            assert!(
                run.early_dropouts <= 1,
                "{} early dropouts",
                run.early_dropouts
            );
            assert!(
                run.late_dropouts <= 1,
                "{} late dropouts",
                run.late_dropouts
            );
            assert!(run.queued < 0.045, "{} s queued", run.queued);
        }
    }

    #[test]
    fn output_is_a_clean_tone() {
        for (rate_in, rate_out) in [(48_000u32, 48_000u32), (44_100, 48_000), (48_000, 16_000)] {
            let run = simulate(rate_in, rate_out, 50e-6, false, 12.0);
            // Fit the tone in short windows, since its frequency is allowed to creep.
            let len = rate_out as usize / 50;
            let tail = &run.output[run.output.len() - len * 50..];
            for window in tail.chunks_exact(len) {
                let (mut s, mut c) = (0.0f64, 0.0f64);
                let w = std::f64::consts::TAU * 1000.0 / rate_out as f64;
                for (n, x) in window.iter().enumerate() {
                    s += *x as f64 * (w * n as f64).sin();
                    c += *x as f64 * (w * n as f64).cos();
                }
                let (s, c) = (2.0 * s / len as f64, 2.0 * c / len as f64);
                let noise: f64 = window
                    .iter()
                    .enumerate()
                    .map(|(n, x)| {
                        let fit = s * (w * n as f64).sin() + c * (w * n as f64).cos();
                        (*x as f64 - fit).powi(2)
                    })
                    .sum::<f64>()
                    / len as f64;
                let amplitude = s.hypot(c);
                assert!(
                    (amplitude - 1.0).abs() < 0.02,
                    "{rate_in}->{rate_out}: {amplitude}"
                );
                assert!(
                    noise.sqrt() < 0.05,
                    "{rate_in}->{rate_out}: residual {}",
                    noise.sqrt()
                );
            }
        }
    }

    #[test]
    fn recovers_from_a_stalled_input() {
        let (mut writer, mut reader) = bridge(48_000, 48_000);
        let mut out = vec![0.0; 480];
        let mut now = 0;
        for _ in 0..50 {
            now += 10_000;
            writer.write_at(&[0.5; 480], now);
            reader.read_at(&mut out, now);
        }
        assert!(out.iter().all(|x| (x - 0.5).abs() < 0.01));
        for _ in 0..20 {
            now += 10_000;
            reader.read_at(&mut out, now);
        }
        assert_eq!(out[479], 0.0);
        assert_eq!(reader.dropouts(), 1);
        for _ in 0..50 {
            now += 10_000;
            writer.write_at(&[0.5; 480], now);
            reader.read_at(&mut out, now);
        }
        assert!(out.iter().all(|x| (x - 0.5).abs() < 0.01));
    }

    #[test]
    fn a_stalled_output_does_not_leave_lasting_delay() {
        let (mut writer, mut reader) = bridge(48_000, 48_000);
        let mut out = vec![0.0; 480];
        let mut now = 0;
        for _ in 0..80 {
            now += 10_000;
            writer.write_at(&[0.5; 480], now);
        }
        for _ in 0..100 {
            now += 10_000;
            writer.write_at(&[0.5; 480], now);
            reader.read_at(&mut out, now);
        }
        assert!(
            reader.queued_seconds() < 0.040,
            "{}",
            reader.queued_seconds()
        );
    }
}
