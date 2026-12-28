//! The paper strip: the speaker's pitch in blue, the changed pitch in red. Dragging it up or down
//! moves the red pen.

use std::collections::VecDeque;

use eframe::egui::{
    Align2, CursorIcon, FontId, Painter, Pos2, Rect, Sense, Shape, Stroke, StrokeKind, Ui, pos2,
    vec2,
};

use crate::theme;

const SECONDS: f64 = 6.0;
/// The strip runs from just below C2 to just above C6.
const LOWEST_HZ: f32 = 46.0;
const OCTAVES: f32 = 5.0;
/// Pitch jumps larger than this lift the pen instead of drawing a line.
const PEN_LIFT_OCTAVES: f32 = 0.35;

struct Point {
    time: f64,
    /// 0 when there is no pitch.
    hz: f32,
    ratio: f32,
}

#[derive(Default)]
pub struct Chart {
    points: VecDeque<Point>,
}

impl Chart {
    pub fn record(&mut self, time: f64, hz: f32, ratio: f32) {
        while self
            .points
            .front()
            .is_some_and(|p| p.time < time - SECONDS - 0.5)
        {
            self.points.pop_front();
        }
        self.points.push_back(Point { time, hz, ratio });
    }

    /// Draws the strip over all remaining space. Returns how many semitones it was dragged by.
    pub fn show(&self, ui: &mut Ui, now: f64, running: bool, pitch: f32) -> f32 {
        let size = vec2(ui.available_width(), ui.available_height().max(80.0));
        let (response, painter) = ui.allocate_painter(size, Sense::click_and_drag());
        let rect = response.rect;
        let response = response.on_hover_cursor(CursorIcon::ResizeVertical);

        painter.rect_filled(rect, 2.0, theme::PAPER);
        // Stop the paper where the recording stopped.
        let end = if running {
            now
        } else {
            self.points.back().map_or(now, |p| p.time)
        };
        self.grid(&painter, rect, end);

        let y = |hz: f32| rect.bottom() - (hz / LOWEST_HZ).log2() / OCTAVES * rect.height();
        let x = |time: f64| rect.right() - 10.0 - ((end - time) / SECONDS) as f32 * rect.width();
        self.trace(
            &painter,
            theme::VOICE,
            |p| (p.hz > 0.0).then(|| pos2(x(p.time), y(p.hz))),
            rect,
        );
        self.trace(
            &painter,
            theme::CHANGED,
            |p| (p.hz > 0.0).then(|| pos2(x(p.time), y(p.hz * p.ratio))),
            rect,
        );

        if self.points.iter().all(|p| p.hz == 0.0) {
            let text = if running {
                "Say something. Blue is your voice, red is what comes out."
            } else {
                "Press Start and speak. Blue is your voice, red is what comes out.\nDrag up or down here to change the pitch."
            };
            let font = FontId::proportional(15.0);
            let galley = painter.layout(text.into(), font, theme::QUIET, rect.width() - 80.0);
            let place = Align2::CENTER_CENTER.anchor_size(rect.center(), galley.size());
            painter.rect_filled(place.expand2(vec2(10.0, 6.0)), 2.0, theme::PAPER);
            painter.galley(place.min, galley, theme::QUIET);
        }
        painter.rect_stroke(
            rect,
            2.0,
            Stroke::new(1.0, theme::QUIET),
            StrokeKind::Inside,
        );

        let dragged = response.drag_delta().y;
        if response.dragged() {
            painter.text(
                rect.right_top() + vec2(-12.0, 10.0),
                Align2::RIGHT_TOP,
                format!("{pitch:+.1} semitones"),
                FontId::proportional(20.0),
                theme::CHANGED,
            );
        }
        -dragged / rect.height() * OCTAVES * 12.0
    }

    fn grid(&self, painter: &Painter, rect: Rect, end: f64) {
        let line = Stroke::new(1.0, theme::GRID);
        // One line per second, moving with the paper.
        let mut time = end.floor();
        while time > end - SECONDS - 1.0 {
            let x = rect.right() - 10.0 - ((end - time) / SECONDS) as f32 * rect.width();
            painter.vline(x, rect.y_range(), line);
            time -= 1.0;
        }
        for (name, hz) in [
            ("C2", 65.4),
            ("C3", 130.8),
            ("C4", 261.6),
            ("C5", 523.3),
            ("C6", 1046.5),
        ] {
            let y = rect.bottom() - (hz / LOWEST_HZ as f64).log2() as f32 / OCTAVES * rect.height();
            painter.hline(rect.x_range(), y, line);
            painter.text(
                pos2(rect.left() + 7.0, y - 1.0),
                Align2::LEFT_BOTTOM,
                name,
                FontId::proportional(12.5),
                theme::QUIET,
            );
        }
    }

    fn trace(
        &self,
        painter: &Painter,
        color: eframe::egui::Color32,
        place: impl Fn(&Point) -> Option<Pos2>,
        rect: Rect,
    ) {
        let stroke = Stroke::new(2.0, color);
        let lift = PEN_LIFT_OCTAVES / OCTAVES * rect.height();
        let mut line: Vec<Pos2> = Vec::new();
        // Anything shorter is a consonant briefly mistaken for a note.
        const SHORTEST: usize = 3;
        let flush = |line: &mut Vec<Pos2>| {
            if line.len() >= SHORTEST {
                painter.add(Shape::line(std::mem::take(line), stroke));
            }
            line.clear();
        };
        for point in &self.points {
            let Some(position) = place(point) else {
                flush(&mut line);
                continue;
            };
            if line
                .last()
                .is_some_and(|last| (last.y - position.y).abs() > lift)
            {
                flush(&mut line);
            }
            line.push(position);
        }
        let tip = self.points.back().and_then(&place);
        flush(&mut line);
        if let Some(tip) = tip {
            painter.circle_filled(tip, 4.0, color);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{Context, Event, Modifiers, PointerButton, RawInput};

    #[test]
    fn dragging_up_raises_the_pitch() {
        let ctx = Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(400.0, 300.0));
        let mut moved = 0.0;
        let press = |pos, pressed| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        let (from, to) = (pos2(200.0, 200.0), pos2(200.0, 150.0));
        for events in [
            vec![Event::PointerMoved(from)],
            vec![press(from, true)],
            vec![Event::PointerMoved(to)],
            vec![press(to, false)],
        ] {
            let input = RawInput {
                screen_rect: Some(screen),
                events,
                ..RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                moved += Chart::default().show(ui, 0.0, true, 0.0);
            });
            // Nothing is drawn here, and egui insists on hearing so.
            output.textures_delta.clear();
        }
        // 50 of roughly 300 points on a five-octave strip.
        assert!((8.0..13.0).contains(&moved), "moved by {moved} semitones");
    }
}
