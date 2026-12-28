#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod chart;
mod theme;

use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use eframe::egui::{
    self, Align, Color32, ComboBox, Layout, PointerButton, Rect, Response, RichText, Sense, Slider,
    Ui, vec2,
};
use serde::{Deserialize, Serialize};
use vpch::audio::{Audio, DeviceInfo, DeviceList, Status};
use vpch::dsp::{Quality, semitones_to_ratio};

use chart::Chart;

const PITCH_RANGE: f32 = 12.0;
const FORMANT_RANGE: f32 = 6.0;
const LABEL_WIDTH: f32 = 86.0;

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([560.0, 680.0])
            .with_min_inner_size([460.0, 560.0])
            .with_icon(theme::icon()),
        ..Default::default()
    };
    eframe::run_native("vpch", options, Box::new(|cc| Ok(Box::new(App::new(cc)))))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Delay {
    Shortest,
    Balanced,
    Clearest,
}

impl Delay {
    fn quality(self) -> Quality {
        match self {
            Delay::Shortest => Quality::Fast,
            Delay::Balanced => Quality::Balanced,
            Delay::Clearest => Quality::Best,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
struct Settings {
    /// Kept with their names, so that an unplugged device can still be shown.
    input: Option<DeviceInfo>,
    output: Option<DeviceInfo>,
    pitch: f32,
    formant: f32,
    volume_percent: f32,
    delay: Delay,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            input: None,
            output: None,
            pitch: 4.0,
            formant: 0.0,
            volume_percent: 100.0,
            delay: Delay::Balanced,
        }
    }
}

struct App {
    audio: Audio,
    settings: Settings,
    chart: Chart,
    /// Not saved: opening the app to find it doing nothing would be confusing.
    normal_voice: bool,
    input_level: f32,
    output_level: f32,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        theme::apply(&cc.egui_ctx);
        let ctx = cc.egui_ctx.clone();
        let settings = cc
            .storage
            .and_then(|storage| eframe::get_value(storage, eframe::APP_KEY))
            .unwrap_or_default();
        Self {
            audio: Audio::new(move || ctx.request_repaint()),
            settings,
            chart: Chart::default(),
            normal_voice: false,
            input_level: 0.0,
            output_level: 0.0,
        }
    }

    fn start(&self) {
        if let (Some(input), Some(output)) = (&self.settings.input, &self.settings.output) {
            self.audio
                .start(&input.id, &output.id, self.settings.delay.quality());
        }
    }

    fn push_controls(&self) {
        let controls = &self.audio.controls;
        controls.pitch_semitones.set(self.settings.pitch);
        controls.formant_semitones.set(self.settings.formant);
        controls.volume.set(self.settings.volume_percent / 100.0);
        controls.bypass.store(self.normal_voice, Relaxed);
    }

    fn read_levels(&mut self, seconds: f32) {
        // Jump up, fall back slowly, like a needle.
        let fall = (-seconds * 9.0).exp();
        let controls = &self.audio.controls;
        self.input_level = controls.input_peak.take().max(self.input_level * fall);
        self.output_level = controls.output_peak.take().max(self.output_level * fall);
    }

    /// Returns true if a different device was picked.
    fn device_rows(&mut self, ui: &mut Ui, devices: &DeviceList) -> bool {
        let settings = &mut self.settings;
        let mut changed = device_row(ui, "Microphone", &devices.inputs, &mut settings.input);
        level_row(ui, self.input_level, theme::VOICE);
        ui.add_space(6.0);
        changed |= device_row(ui, "Send to", &devices.outputs, &mut settings.output);
        level_row(ui, self.output_level, theme::CHANGED);
        if let Some(text) = routing_hint(settings, devices) {
            ui.horizontal(|ui| {
                ui.add_space(LABEL_WIDTH + ui.spacing().item_spacing.x);
                ui.add(egui::Label::new(RichText::new(text).color(theme::QUIET)).wrap());
            });
        }
        changed
    }

    fn slider_rows(&mut self, ui: &mut Ui) {
        let settings = &mut self.settings;
        slider_row(ui, "Pitch", &mut settings.pitch, 0.0, PITCH_RANGE).on_hover_text(
            "How far to move your voice. 12 semitones is one octave. Double-click to reset.",
        );
        slider_row(ui, "Formant", &mut settings.formant, 0.0, FORMANT_RANGE).on_hover_text(
            "How large the speaker sounds, separately from pitch. Lower is a bigger person, \
             higher a smaller one. Double-click to reset.",
        );
        slider_row(ui, "Volume", &mut settings.volume_percent, 100.0, 300.0)
            .on_hover_text("Loudness of the changed voice. Double-click to reset.");
    }

    /// Returns true if the setting changed.
    fn delay_row(&mut self, ui: &mut Ui) -> bool {
        let before = self.settings.delay;
        ui.horizontal(|ui| {
            row_label(ui, "Delay");
            for (delay, name, hint) in [
                (Delay::Shortest, "Shortest", "Processing takes 21 ms."),
                (Delay::Balanced, "Balanced", "Processing takes 32 ms."),
                (
                    Delay::Clearest,
                    "Clearest",
                    "Processing takes 43 ms. Helps most on deep voices.",
                ),
            ] {
                ui.selectable_value(&mut self.settings.delay, delay, name)
                    .on_hover_text(hint);
            }
        });
        self.settings.delay != before
    }

    fn footer(&mut self, ui: &mut Ui, status: &Status) {
        ui.horizontal(|ui| {
            let active = is_active(status);
            let ready = self.settings.input.is_some() && self.settings.output.is_some();
            let (text, fill) = if active {
                ("Stop", theme::CHANGED)
            } else {
                ("Start", theme::INK)
            };
            let button = egui::Button::new(RichText::new(text).size(17.0).color(theme::PAPER))
                .fill(fill)
                .min_size(vec2(112.0, 40.0));
            if ui.add_enabled(active || ready, button).clicked() {
                if active {
                    self.audio.stop()
                } else {
                    self.start()
                }
            }
            ui.add_space(6.0);
            ui.checkbox(&mut self.normal_voice, "Use my normal voice")
                .on_hover_text("Lets your own voice through without stopping.");

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| match status {
                Status::Running => {
                    let latency = self.audio.controls.latency_ms.get();
                    let dropouts = self.audio.controls.dropouts.load(Relaxed);
                    ui.label(format!("{latency:.0} ms total delay"))
                        .on_hover_text(format!(
                            "Processing plus buffering, not counting the devices' own hardware.\n\
                         Gaps in the sound since starting: {dropouts}"
                        ));
                }
                Status::Starting => {
                    ui.label("Starting");
                }
                Status::Stopped | Status::Failed(_) => {
                    ui.label(RichText::new("Off").color(theme::QUIET));
                }
            });
        });
        if let Status::Failed(message) = status {
            ui.add(egui::Label::new(RichText::new(message).color(theme::CHANGED)).wrap());
        }
    }

    fn chart(&mut self, ui: &mut Ui, running: bool) {
        let now = ui.input(|i| i.time);
        if running {
            let hz = self.audio.controls.voice_hz.get();
            let shift = if self.normal_voice {
                0.0
            } else {
                self.settings.pitch
            };
            self.chart.record(now, hz, semitones_to_ratio(shift));
        }
        let dragged = self.chart.show(ui, now, running, self.settings.pitch);
        if dragged != 0.0 {
            let pitch = self.settings.pitch + dragged;
            self.settings.pitch = pitch.clamp(-PITCH_RANGE, PITCH_RANGE);
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        // Devices come and go while the user is in Windows' settings or plugging things in.
        if ui.input(|i| i.events.contains(&egui::Event::WindowFocused(true))) {
            self.audio.refresh_devices();
        }
        let status = self.audio.status();
        let devices = self.audio.devices();
        self.read_levels(ui.input(|i| i.stable_dt).min(0.1));
        let settings = &mut self.settings;
        choose_default(&mut settings.input, &devices.inputs, &devices.default_input);
        choose_default(
            &mut settings.output,
            &devices.outputs,
            &devices.default_output,
        );

        let frame = egui::Frame::NONE.fill(theme::HOUSING).inner_margin(18.0);
        let mut restart = false;
        egui::Panel::bottom("controls")
            .frame(frame)
            .show_separator_line(false)
            .show(ui, |ui| {
                self.slider_rows(ui);
                restart |= self.delay_row(ui);
                ui.add_space(10.0);
                self.footer(ui, &status);
            });
        let frame = frame.inner_margin(egui::Margin {
            left: 18,
            right: 18,
            top: 18,
            bottom: 0,
        });
        egui::CentralPanel::default().frame(frame).show(ui, |ui| {
            restart |= self.device_rows(ui, &devices);
            ui.add_space(10.0);
            self.chart(ui, status == Status::Running);
        });

        if restart && is_active(&status) {
            self.start();
        }
        self.push_controls();
        if status == Status::Running || self.input_level.max(self.output_level) > 0.001 {
            ui.ctx().request_repaint_after(Duration::from_millis(16));
        }
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, eframe::APP_KEY, &self.settings);
    }
}

fn is_active(status: &Status) -> bool {
    matches!(status, Status::Running | Status::Starting)
}

/// Picks Windows' default device the first time the app is used.
fn choose_default(choice: &mut Option<DeviceInfo>, list: &[DeviceInfo], default: &Option<String>) {
    if choice.is_none() {
        let device = list.iter().find(|d| Some(&d.id) == default.as_ref());
        *choice = device.or(list.first()).cloned();
    }
}

/// Returns the label's id, for tying it to the control it names.
fn row_label(ui: &mut Ui, text: &str) -> egui::Id {
    let size = vec2(LABEL_WIDTH, ui.spacing().interact_size.y);
    ui.allocate_ui_with_layout(size, Layout::left_to_right(Align::Center), |ui| {
        ui.set_min_width(LABEL_WIDTH);
        ui.label(text).id
    })
    .inner
}

/// Returns true if a different device was picked.
fn device_row(
    ui: &mut Ui,
    label: &str,
    list: &[DeviceInfo],
    choice: &mut Option<DeviceInfo>,
) -> bool {
    let mut picked = None;
    ui.horizontal(|ui| {
        let name = row_label(ui, label);
        let text = match choice {
            None => "Nothing connected".into(),
            Some(device) if list.is_empty() || list.iter().any(|d| d.id == device.id) => {
                device.name.clone()
            }
            Some(device) => format!("{} (not connected)", device.name),
        };
        ComboBox::from_id_salt(label)
            .width(ui.available_width())
            .truncate()
            .selected_text(text)
            .show_ui(ui, |ui| {
                for device in list {
                    let selected = choice.as_ref().is_some_and(|c| c.id == device.id);
                    if ui.selectable_label(selected, &device.name).clicked() && !selected {
                        picked = Some(device.clone());
                    }
                }
            })
            .response
            .labelled_by(name);
    });
    let changed = picked.is_some();
    if changed {
        *choice = picked;
    }
    changed
}

/// A thin level bar under its device, from -60 dB to full scale.
fn level_row(ui: &mut Ui, level: f32, color: Color32) {
    let height = 5.0;
    ui.add_space(-2.0);
    ui.allocate_ui(vec2(ui.available_width(), height), |ui| {
        ui.spacing_mut().interact_size.y = height;
        ui.horizontal(|ui| {
            ui.add_space(LABEL_WIDTH + ui.spacing().item_spacing.x);
            let size = vec2(ui.available_width(), height);
            let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
            ui.painter().rect_filled(rect, 1.0, theme::GROOVE);
            let shown = (1.0 + level.max(1.0e-6).log10() / 3.0).clamp(0.0, 1.0);
            let bar = Rect::from_min_size(rect.min, vec2(rect.width() * shown, height));
            ui.painter().rect_filled(bar, 1.0, color);
        });
    });
}

/// `neutral` is the double-click value. When it is zero the slider counts semitones either way of
/// it; otherwise it is a percentage from zero up.
fn slider_row(ui: &mut Ui, label: &str, value: &mut f32, neutral: f32, limit: f32) -> Response {
    ui.horizontal(|ui| {
        let name = row_label(ui, label);
        // Leave room for the number beside the rail.
        let width = (ui.available_width() - 84.0).max(80.0);
        ui.spacing_mut().slider_width = width;
        let slider = if neutral == 0.0 {
            Slider::new(value, -limit..=limit)
                .step_by(0.1)
                .custom_formatter(|v, _| {
                    if v.abs() < 0.05 {
                        "0.0 st".into()
                    } else {
                        format!("{v:+.1} st")
                    }
                })
        } else {
            Slider::new(value, 0.0..=limit)
                .step_by(1.0)
                .fixed_decimals(0)
                .suffix("%")
        };
        let response = ui.add(slider).labelled_by(name);

        let rail = Rect::from_min_size(response.rect.min, vec2(width, response.rect.height()));
        let double_click = ui.input(|i| i.pointer.button_double_clicked(PointerButton::Primary));
        if double_click && ui.rect_contains_pointer(rail) {
            *value = neutral;
        }
        response
    })
    .inner
}

/// What the current devices mean for getting the voice into another app.
fn routing_hint(settings: &Settings, devices: &DeviceList) -> Option<&'static str> {
    let input = &settings.input.as_ref()?.name;
    let output = &settings.output.as_ref()?.name;
    if input.contains("CABLE Output") && output.contains("CABLE Input") {
        return Some(
            "These are two ends of one cable, so the sound would loop. Pick your real microphone.",
        );
    }
    if output.contains("CABLE Input") {
        return Some("In Discord or your game, choose CABLE Output as the microphone.");
    }
    if output.to_lowercase().contains("voicemeeter") {
        return None;
    }
    Some(
        if devices
            .outputs
            .iter()
            .any(|d| d.name.contains("CABLE Input"))
        {
            "You will hear yourself, so wear headphones. For Discord or games, choose CABLE Input here."
        } else {
            "You will hear yourself, so wear headphones. For Discord or games, install a virtual \
         cable such as VB-CABLE and choose it here."
        },
    )
}
