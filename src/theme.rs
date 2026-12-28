//! Looks: the enamel housing, paper strip and two ink pens of a chart recorder.

use std::sync::Arc;

use eframe::egui::{
    self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, FontTweak,
    IconData, Shadow, Stroke, TextStyle, vec2,
};

pub const HOUSING: Color32 = Color32::from_rgb(0xC9, 0xD6, 0xCF);
pub const GROOVE: Color32 = Color32::from_rgb(0xAF, 0xC0, 0xB7);
pub const PAPER: Color32 = Color32::from_rgb(0xF5, 0xF9, 0xF4);
pub const GRID: Color32 = Color32::from_rgb(0xD3, 0xE3, 0xD8);
pub const INK: Color32 = Color32::from_rgb(0x16, 0x2B, 0x24);
pub const QUIET: Color32 = Color32::from_rgb(0x42, 0x5A, 0x50);
/// Pen for the speaker's own voice.
pub const VOICE: Color32 = Color32::from_rgb(0x1B, 0x3F, 0xB5);
/// Pen for the changed voice.
pub const CHANGED: Color32 = Color32::from_rgb(0xC1, 0x24, 0x2C);

pub fn apply(ctx: &egui::Context) {
    // Bahnschrift, the DIN lettering of gauges and instruments, ships with Windows 10 and 11.
    // Anywhere it is missing, the built-in font takes over.
    let mut fonts = FontDefinitions::default();
    if let Ok(bytes) = std::fs::read("C:/Windows/Fonts/bahnschrift.ttf") {
        // Its letters sit high in their line; bring them down to the middle of buttons and rows.
        let tweak = FontTweak {
            y_offset_factor: 0.10,
            ..FontTweak::default()
        };
        let font = FontData::from_owned(bytes).tweak(tweak);
        fonts.font_data.insert("bahnschrift".into(), Arc::new(font));
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .insert(0, "bahnschrift".into());
    }
    ctx.set_fonts(fonts);

    ctx.set_theme(egui::Theme::Light);
    ctx.all_styles_mut(|style| {
        for (kind, size) in [
            (TextStyle::Body, 15.0),
            (TextStyle::Button, 15.0),
            (TextStyle::Small, 12.5),
        ] {
            style.text_styles.insert(kind, FontId::proportional(size));
        }
        style.spacing.item_spacing = vec2(8.0, 7.0);
        style.spacing.interact_size.y = 28.0;
        style.spacing.button_padding = vec2(10.0, 5.0);
        style.spacing.slider_rail_height = 5.0;
        style.spacing.combo_height = 320.0;

        let v = &mut style.visuals;
        v.panel_fill = HOUSING;
        v.window_fill = PAPER;
        v.window_stroke = Stroke::new(1.0, QUIET);
        v.extreme_bg_color = PAPER;
        v.override_text_color = Some(INK);
        v.popup_shadow = Shadow {
            offset: [0, 3],
            blur: 10,
            spread: 0,
            color: INK.gamma_multiply(0.25),
        };
        v.menu_corner_radius = CornerRadius::same(3);
        v.selection.bg_fill = Color32::from_rgb(0xA9, 0xC9, 0xBA);
        v.selection.stroke = Stroke::new(1.5, INK);
        v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, GROOVE);
        for (widget, fill, edge) in [
            (&mut v.widgets.inactive, PAPER, GROOVE),
            (&mut v.widgets.hovered, Color32::WHITE, QUIET),
            (&mut v.widgets.active, Color32::WHITE, INK),
            (&mut v.widgets.open, Color32::WHITE, QUIET),
        ] {
            widget.weak_bg_fill = fill;
            widget.bg_fill = fill;
            widget.bg_stroke = Stroke::new(1.0, edge);
            widget.fg_stroke = Stroke::new(1.5, INK);
            widget.corner_radius = CornerRadius::same(3);
            widget.expansion = 0.0;
        }
    });
}

/// Two pen traces on paper.
pub fn icon() -> IconData {
    const SIZE: usize = 64;
    let mut rgba = Vec::with_capacity(SIZE * SIZE * 4);
    for y in 0..SIZE {
        for x in 0..SIZE {
            let wave = (x as f32 / SIZE as f32 * std::f32::consts::TAU).sin() * 7.0;
            let distance = |centre: f32| (y as f32 - centre - wave).abs();
            let color = if distance(22.0) < 4.5 {
                CHANGED
            } else if distance(42.0) < 4.5 {
                VOICE
            } else {
                PAPER
            };
            rgba.extend_from_slice(&color.to_array());
        }
    }
    IconData {
        rgba,
        width: SIZE as u32,
        height: SIZE as u32,
    }
}
