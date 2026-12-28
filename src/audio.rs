//! Audio devices and the running voice changer.
//!
//! Streams live on their own thread: opening a device can block for a second or more (Bluetooth
//! headsets especially), and the window must not freeze while that happens.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{ErrorKind, FromSample, I24, Sample, SampleFormat, SizedSample, Stream, StreamConfig};

use serde::{Deserialize, Serialize};

use crate::bridge::{BridgeReader, BridgeWriter, bridge};
use crate::dsp::{PitchShifter, Quality, VoiceParams, semitones_to_ratio};

const OPEN_TIMEOUT: Duration = Duration::from_secs(5);
/// Largest block handed to the shifter at once.
const MAX_BLOCK: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceInfo {
    /// Stable across restarts and re-plugging.
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Default)]
pub struct DeviceList {
    pub inputs: Vec<DeviceInfo>,
    pub outputs: Vec<DeviceInfo>,
    pub default_input: Option<String>,
    pub default_output: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum Status {
    #[default]
    Stopped,
    Starting,
    Running,
    Failed(String),
}

/// An `f32` that can be shared with the audio threads.
#[derive(Default)]
pub struct AtomicF32(AtomicU32);

impl AtomicF32 {
    pub fn new(value: f32) -> Self {
        Self(AtomicU32::new(value.to_bits()))
    }
    pub fn get(&self) -> f32 {
        f32::from_bits(self.0.load(Relaxed))
    }
    pub fn set(&self, value: f32) {
        self.0.store(value.to_bits(), Relaxed);
    }
    /// Raises the stored value to `value` if that is higher.
    fn raise(&self, value: f32) {
        let _ = self.0.try_update(Relaxed, Relaxed, |bits| {
            (value > f32::from_bits(bits)).then_some(value.to_bits())
        });
    }
    pub fn take(&self) -> f32 {
        f32::from_bits(self.0.swap(0, Relaxed))
    }
}

/// Settings the window writes and readings the audio threads write.
pub struct Controls {
    pub pitch_semitones: AtomicF32,
    pub formant_semitones: AtomicF32,
    /// Linear output gain.
    pub volume: AtomicF32,
    pub bypass: AtomicBool,

    /// Highest sample magnitude since last read.
    pub input_peak: AtomicF32,
    pub output_peak: AtomicF32,
    /// Speaker's pitch, or 0 when there is none.
    pub voice_hz: AtomicF32,
    pub latency_ms: AtomicF32,
    pub dropouts: AtomicU32,
}

impl Default for Controls {
    fn default() -> Self {
        Self {
            pitch_semitones: AtomicF32::default(),
            formant_semitones: AtomicF32::default(),
            volume: AtomicF32::new(1.0),
            bypass: AtomicBool::new(false),
            input_peak: AtomicF32::default(),
            output_peak: AtomicF32::default(),
            voice_hz: AtomicF32::default(),
            latency_ms: AtomicF32::default(),
            dropouts: AtomicU32::new(0),
        }
    }
}

enum Command {
    Start {
        input: String,
        output: String,
        quality: Quality,
    },
    Stop,
    Refresh,
    Quit,
    /// A stream with this session number broke.
    Lost {
        session: u64,
        message: String,
    },
}

#[derive(Default)]
struct Published {
    devices: DeviceList,
    status: Status,
}

/// Handle to the audio thread. Dropping it stops all audio.
pub struct Audio {
    pub controls: Arc<Controls>,
    commands: Sender<Command>,
    published: Arc<Mutex<Published>>,
    thread: Option<JoinHandle<()>>,
}

impl Audio {
    /// `wake` is called whenever the status or device list changes.
    pub fn new(wake: impl Fn() + Send + 'static) -> Self {
        let controls = Arc::new(Controls::default());
        let published = Arc::new(Mutex::new(Published::default()));
        let (commands, inbox) = channel();
        let worker = Worker {
            host: None,
            controls: controls.clone(),
            published: published.clone(),
            commands: commands.clone(),
            session: 0,
            streams: None,
            wake: Box::new(wake),
        };
        let thread = thread::Builder::new()
            .name("vpch-audio".into())
            .spawn(move || worker.run(inbox))
            .expect("the system can start a thread");
        let _ = commands.send(Command::Refresh);
        Self {
            controls,
            commands,
            published,
            thread: Some(thread),
        }
    }

    pub fn start(&self, input: &str, output: &str, quality: Quality) {
        // Shown at once, so that the window never lags behind a click.
        self.lock().status = Status::Starting;
        let _ = self.commands.send(Command::Start {
            input: input.into(),
            output: output.into(),
            quality,
        });
    }

    pub fn stop(&self) {
        let _ = self.commands.send(Command::Stop);
    }

    pub fn refresh_devices(&self) {
        let _ = self.commands.send(Command::Refresh);
    }

    pub fn status(&self) -> Status {
        self.lock().status.clone()
    }

    pub fn devices(&self) -> DeviceList {
        self.lock().devices.clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Published> {
        self.published
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Quit);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Worker {
    host: Option<cpal::Host>,
    controls: Arc<Controls>,
    published: Arc<Mutex<Published>>,
    commands: Sender<Command>,
    session: u64,
    streams: Option<(Stream, Stream)>,
    wake: Box<dyn Fn() + Send>,
}

impl Worker {
    fn run(mut self, inbox: Receiver<Command>) {
        self.host = Some(cpal::default_host());
        while let Ok(command) = inbox.recv() {
            match command {
                Command::Start {
                    input,
                    output,
                    quality,
                } => {
                    self.close();
                    let status = match self.open(&input, &output, quality) {
                        Ok(()) => Status::Running,
                        Err(message) => {
                            self.close();
                            Status::Failed(message)
                        }
                    };
                    self.publish(|p| p.status = status);
                }
                Command::Stop => {
                    self.close();
                    self.publish(|p| p.status = Status::Stopped);
                }
                Command::Lost { session, message } => {
                    // Ignore late reports from streams that are already closed.
                    if session == self.session && self.streams.is_some() {
                        self.close();
                        let devices = self.list_devices();
                        self.publish(|p| {
                            p.status = Status::Failed(message);
                            p.devices = devices;
                        });
                    }
                }
                Command::Refresh => {
                    let devices = self.list_devices();
                    self.publish(|p| p.devices = devices);
                }
                Command::Quit => return,
            }
        }
    }

    fn publish(&self, change: impl FnOnce(&mut Published)) {
        change(
            &mut self
                .published
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        (self.wake)();
    }

    fn host(&self) -> &cpal::Host {
        self.host
            .as_ref()
            .expect("the host is created when the thread starts")
    }

    fn list_devices(&self) -> DeviceList {
        let host = self.host();
        let id = |device: cpal::Device| device.id().ok().map(|id| id.to_string());
        let mut list = DeviceList {
            default_input: host.default_input_device().and_then(id),
            default_output: host.default_output_device().and_then(id),
            ..DeviceList::default()
        };
        for device in host.devices().into_iter().flatten() {
            let (Ok(id), Ok(description)) = (device.id(), device.description()) else {
                continue;
            };
            let info = DeviceInfo {
                id: id.to_string(),
                name: description.name().to_string(),
            };
            // `supports_input` would open every device to try its formats; the direction is
            // already known.
            if description.supports_input() {
                list.inputs.push(info.clone());
            }
            if description.supports_output() {
                list.outputs.push(info);
            }
        }
        list.inputs.sort_by_key(|d| d.name.to_lowercase());
        list.outputs.sort_by_key(|d| d.name.to_lowercase());
        list
    }

    fn close(&mut self) {
        self.streams = None;
        self.session += 1;
        for reading in [
            &self.controls.input_peak,
            &self.controls.output_peak,
            &self.controls.voice_hz,
            &self.controls.latency_ms,
        ] {
            reading.set(0.0);
        }
        self.controls.dropouts.store(0, Relaxed);
    }

    fn open(&mut self, input: &str, output: &str, quality: Quality) -> Result<(), String> {
        let find = |id: &str| id.parse().ok().and_then(|id| self.host().device_by_id(&id));
        let microphone = find(input).ok_or("That microphone is not connected.")?;
        let speaker = find(output).ok_or("That output is not connected.")?;

        let input_config = microphone
            .default_input_config()
            .map_err(|e| explain("microphone", &e))?;
        let output_config = speaker
            .default_output_config()
            .map_err(|e| explain("output", &e))?;

        let (writer, reader) = bridge(input_config.sample_rate(), output_config.sample_rate());
        let capture = Capture::new(
            input_config.sample_rate(),
            quality,
            writer,
            self.controls.clone(),
        );
        let playback = Playback::new(
            reader,
            capture.shifter.latency() as f32 / input_config.sample_rate() as f32,
            self.controls.clone(),
        );

        // Output first, so that it is already waiting when the microphone starts.
        let on_output_error = self.error_handler("output");
        let on_input_error = self.error_handler("microphone");
        let output_stream = open_output(&speaker, output_config, playback, on_output_error)
            .map_err(|e| explain("output", &e))?;
        let input_stream = open_input(&microphone, input_config, capture, on_input_error)
            .map_err(|e| explain("microphone", &e))?;
        output_stream.play().map_err(|e| explain("output", &e))?;
        input_stream.play().map_err(|e| explain("microphone", &e))?;
        self.streams = Some((input_stream, output_stream));
        Ok(())
    }

    fn error_handler(&self, which: &'static str) -> impl FnMut(cpal::Error) + Send + 'static {
        let commands = self.commands.clone();
        let session = self.session;
        move |error| match error.kind() {
            // The stream carries on after these; the queue already copes with the gap.
            ErrorKind::Xrun | ErrorKind::RealtimeDenied | ErrorKind::DeviceChanged => {}
            _ => {
                let message = explain(which, &error);
                let _ = commands.send(Command::Lost { session, message });
            }
        }
    }
}

/// Says what went wrong and what to do about it.
fn explain(which: &str, error: &cpal::Error) -> String {
    match error.kind() {
        ErrorKind::PermissionDenied if which == "microphone" => {
            "Windows is blocking microphone access. Allow desktop apps under Settings > Privacy & \
             security > Microphone, then start again."
                .into()
        }
        ErrorKind::DeviceBusy => {
            format!("Another app has exclusive use of the {which}. Close it, then start again.")
        }
        ErrorKind::DeviceNotAvailable => {
            format!("The {which} was disconnected. Reconnect it or pick another, then start again.")
        }
        ErrorKind::StreamInvalidated => {
            format!("The {which}'s settings changed in Windows. Start again to use the new ones.")
        }
        _ => format!("The {which} could not be used: {error}"),
    }
}

/// Everything that runs on the input device's thread.
struct Capture {
    shifter: PitchShifter,
    writer: BridgeWriter,
    controls: Arc<Controls>,
    mono: Vec<f32>,
}

impl Capture {
    fn new(rate: u32, quality: Quality, writer: BridgeWriter, controls: Arc<Controls>) -> Self {
        Self {
            shifter: PitchShifter::new(rate as f32, quality),
            writer,
            controls,
            mono: Vec::with_capacity(MAX_BLOCK),
        }
    }

    fn process<T: Sample>(&mut self, data: &[T], channels: usize)
    where
        f32: FromSample<T>,
    {
        let params = VoiceParams {
            pitch: semitones_to_ratio(self.controls.pitch_semitones.get()),
            formant: semitones_to_ratio(self.controls.formant_semitones.get()),
            bypass: self.controls.bypass.load(Relaxed),
        };
        for block in data.chunks(MAX_BLOCK * channels) {
            self.mono.clear();
            self.mono.extend(block.chunks_exact(channels).map(|frame| {
                frame.iter().map(|s| f32::from_sample(*s)).sum::<f32>() / channels as f32
            }));
            self.controls.input_peak.raise(peak(&self.mono));
            self.shifter.process(&mut self.mono, params);
            self.writer.write(&self.mono);
        }
        self.controls
            .voice_hz
            .set(self.shifter.detected_hz().unwrap_or(0.0));
    }
}

/// Everything that runs on the output device's thread.
struct Playback {
    reader: BridgeReader,
    shifter_seconds: f32,
    controls: Arc<Controls>,
    mono: Vec<f32>,
    gain: f32,
}

impl Playback {
    fn new(reader: BridgeReader, shifter_seconds: f32, controls: Arc<Controls>) -> Self {
        let gain = controls.volume.get();
        Self {
            reader,
            shifter_seconds,
            controls,
            mono: vec![0.0; MAX_BLOCK],
            gain,
        }
    }

    fn process<T: Sample + FromSample<f32>>(
        &mut self,
        data: &mut [T],
        channels: usize,
        ahead: f32,
    ) {
        let volume = self.controls.volume.get();
        for block in data.chunks_mut(MAX_BLOCK * channels) {
            let mono = &mut self.mono[..block.len() / channels];
            self.reader.read(mono);
            for sample in mono.iter_mut() {
                self.gain += 0.002 * (volume - self.gain);
                *sample = soft_limit(*sample * self.gain);
            }
            self.controls.output_peak.raise(peak(mono));
            for (frame, sample) in block.chunks_exact_mut(channels).zip(mono.iter()) {
                // Front left and right only; the rest of a surround layout stays silent.
                for (channel, out) in frame.iter_mut().enumerate() {
                    *out = T::from_sample(if channel < 2 { *sample } else { 0.0 });
                }
            }
        }
        let seconds = self.shifter_seconds + self.reader.queued_seconds() + ahead;
        self.controls.latency_ms.set(seconds * 1000.0);
        self.controls
            .dropouts
            .store(self.reader.dropouts(), Relaxed);
    }
}

fn peak(block: &[f32]) -> f32 {
    block.iter().fold(0.0, |top, x| top.max(x.abs()))
}

/// Leaves normal levels alone and rounds off anything that would clip.
fn soft_limit(x: f32) -> f32 {
    const KNEE: f32 = 0.8;
    let level = x.abs();
    if level <= KNEE {
        x
    } else {
        (KNEE + (1.0 - KNEE) * ((level - KNEE) / (1.0 - KNEE)).tanh()).copysign(x)
    }
}

/// Runs `$run::<T>` with the sample type that matches a runtime format.
macro_rules! with_sample_type {
    ($format:expr, $run:ident ( $($arg:expr),* )) => {
        match $format {
            SampleFormat::F32 => $run::<f32>($($arg),*),
            SampleFormat::I16 => $run::<i16>($($arg),*),
            SampleFormat::I24 => $run::<I24>($($arg),*),
            SampleFormat::I32 => $run::<i32>($($arg),*),
            SampleFormat::U8 => $run::<u8>($($arg),*),
            SampleFormat::U16 => $run::<u16>($($arg),*),
            SampleFormat::F64 => $run::<f64>($($arg),*),
            _ => Err(ErrorKind::UnsupportedConfig.into()),
        }
    };
}

fn open_input(
    device: &cpal::Device,
    config: cpal::SupportedStreamConfig,
    capture: Capture,
    on_error: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<Stream, cpal::Error> {
    fn run<T>(
        device: &cpal::Device,
        config: StreamConfig,
        mut capture: Capture,
        on_error: impl FnMut(cpal::Error) + Send + 'static,
    ) -> Result<Stream, cpal::Error>
    where
        T: SizedSample,
        f32: FromSample<T>,
    {
        let channels = config.channels as usize;
        device.build_input_stream(
            config,
            move |data: &[T], _| capture.process(data, channels),
            on_error,
            Some(OPEN_TIMEOUT),
        )
    }
    with_sample_type!(
        config.sample_format(),
        run(device, config.config(), capture, on_error)
    )
}

fn open_output(
    device: &cpal::Device,
    config: cpal::SupportedStreamConfig,
    playback: Playback,
    on_error: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<Stream, cpal::Error> {
    fn run<T>(
        device: &cpal::Device,
        config: StreamConfig,
        mut playback: Playback,
        on_error: impl FnMut(cpal::Error) + Send + 'static,
    ) -> Result<Stream, cpal::Error>
    where
        T: SizedSample + FromSample<f32>,
    {
        let channels = config.channels as usize;
        device.build_output_stream(
            config,
            move |data: &mut [T], info| {
                let time = info.timestamp();
                let ahead = time.playback.duration_since(time.callback).as_secs_f32();
                playback.process(data, channels, ahead);
            },
            on_error,
            Some(OPEN_TIMEOUT),
        )
    }
    with_sample_type!(
        config.sample_format(),
        run(device, config.config(), playback, on_error)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limiter_is_transparent_then_bounded() {
        for x in [-0.8, -0.3, 0.0, 0.5, 0.8] {
            assert_eq!(soft_limit(x), x);
        }
        assert!(soft_limit(0.9) > 0.8 && soft_limit(0.9) < 0.9);
        assert!(soft_limit(50.0) <= 1.0);
        assert!(soft_limit(-50.0) >= -1.0);
    }

    #[test]
    fn stereo_microphones_are_mixed_down() {
        let (writer, _reader) = bridge(48_000, 48_000);
        let controls = Arc::new(Controls::default());
        let mut capture = Capture::new(48_000, Quality::Fast, writer, controls.clone());
        capture.process(&[1.0f32, 0.0, 0.5, 0.5], 2);
        assert_eq!(controls.input_peak.take(), 0.5);
        assert_eq!(controls.input_peak.take(), 0.0);
    }
}
