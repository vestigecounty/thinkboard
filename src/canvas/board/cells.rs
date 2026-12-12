//! Topic cells on the board (`core::cells`): each topic's cells outlined
//! as one shape by its joints — a "Y" at each corner, fading out along the
//! sides — the vacant ones left as open board; only once zoomed out,
//! and only for a while: as a cluster is dragged, to see where it lands; as
//! "Tidy clusters" flashes them; and as the board is zoomed, till a moment
//! after it stops. They fade in and out, slowly, rather than blink.

use std::time::{Duration, Instant};

use iced::widget::canvas::{Fill, Frame, Path, Style, fill, gradient};
use iced::{Color, Point, Vector};
use thinkboard_core::cells;

use super::{Board, fade};

/// How long the borders take to fade in and out, in seconds, before the
/// animation scale.
pub(super) const CELLS_FADE_IN: f32 = 0.5;
pub(super) const CELLS_FADE_OUT: f32 = 0.9;
/// How long the borders stay after the zoom last changed.
pub(super) const CELLS_AFTER_ZOOM: Duration = Duration::from_millis(600);

/// A joint's arms' layers, widest first, as (width in px, share of their
/// strength): a thin line, feathered out to its widest.
const FEATHER: [(f32, f32); 3] = [(3.5, 0.25), (2.0, 0.35), (1.0, 0.6)];
/// How long a joint's arms are, as a share of a cell's side — the rest of
/// the side left out — and how strong, at the corner, where all three
/// layers lie over each other; they fade out along their length.
const JOINT_ARM: f32 = 0.22;
const JOINT_STRENGTH: f32 = 0.35;

/// The borders fading toward shown or hidden: from where they were when
/// the way they're going last changed.
#[derive(Debug, Default, Clone, Copy)]
pub struct CellsFade {
    since: Option<Instant>,
    from: f32,
    to: f32,
}

impl CellsFade {
    /// How far shown, 0 to 1, eased; `secs` is how long a whole fade in and
    /// out take.
    pub(super) fn value(&self, now: Instant, secs: (f32, f32)) -> f32 {
        let Some(since) = self.since else {
            return self.to;
        };
        let length = if self.to > self.from { secs.0 } else { secs.1 } * (self.to - self.from).abs();
        let t = (now.saturating_duration_since(since).as_secs_f32() / length.max(0.001)).clamp(0.0, 1.0);
        self.from + (self.to - self.from) * t * t * (3.0 - 2.0 * t)
    }

    /// Turns toward `to`, from wherever the fade has got to.
    pub(super) fn aim(&mut self, to: f32, now: Instant, secs: (f32, f32)) {
        if to != self.to {
            *self = CellsFade { since: Some(now), from: self.value(now, secs), to };
        }
    }

    /// Whether it's still on its way.
    pub(super) fn moving(&self, now: Instant, secs: (f32, f32)) -> bool {
        (self.value(now, secs) - self.to).abs() > 1e-3
    }
}

impl Board<'_> {
    /// How long the borders' fades take here, in and out.
    pub(super) fn cells_fade_secs(&self) -> (f32, f32) {
        (self.config.anim_secs(CELLS_FADE_IN), self.config.anim_secs(CELLS_FADE_OUT))
    }

    /// The taken cells in view: each shape's outline, every side once, as a
    /// thin line feathered at its edges, `strength` of the way in — once
    /// zoomed out, as the cells always are.
    pub(super) fn draw_cells(&self, frame: &mut Frame, strength: f32) {
        let Some(grid) = self.config.topic_grid() else {
            return;
        };
        let (zoom, window) = (self.camera.zoom, self.camera.viewport);
        let shown = grid.shown(zoom, window.width) * strength * self.scene_alpha();
        if shown <= 0.0 {
            return;
        }
        let corner = self.camera.to_world(Point::ORIGIN);
        let view = (corner.x, corner.y, window.width / zoom, window.height / zoom);
        let claimed = cells::topics(self.nodes, self.edges).claimed(self.nodes);
        let screen = |(x, y): (f32, f32)| self.camera.to_screen(Point::new(x, y));
        // A "Y" at each corner of a shape's outline, each arm fading out
        // along its side. Each arm is its own fill, for its fade, so each
        // keeps to its third of the turn round the corner — a wedge between
        // its neighbours' — or where they overlapped the corner would show
        // twice.
        let arms: Vec<(Point, Point)> = grid
            .joints(&grid.lines(&claimed, view), JOINT_ARM)
            .into_iter()
            .map(|(a, b)| (screen(a), screen(b)))
            .collect();
        for (width, share) in FEATHER {
            let half = width / 2.0;
            let ink = fade(self.theme.text_muted, JOINT_STRENGTH * share * shown);
            for &(at, tip) in &arms {
                let along = tip - at;
                let length = along.x.hypot(along.y);
                if length < 0.01 {
                    continue;
                }
                let (way, across) = (along * (1.0 / length), Vector::new(-along.y, along.x) * (half / length));
                // Where the band's edges meet the wedge's, a sixth of a
                // turn either side of the arm.
                let turn = |v: Vector, angle: f32| {
                    Vector::new(v.x * angle.cos() - v.y * angle.sin(), v.x * angle.sin() + v.y * angle.cos())
                };
                let reach = half / (std::f32::consts::FRAC_PI_3).sin();
                let arm = Path::new(|p| {
                    p.move_to(at);
                    p.line_to(at + turn(way, std::f32::consts::FRAC_PI_3) * reach);
                    p.line_to(tip + across);
                    p.line_to(tip - across);
                    p.line_to(at + turn(way, -std::f32::consts::FRAC_PI_3) * reach);
                    p.close();
                });
                let fading = gradient::Linear::new(at, tip)
                    .add_stop(0.0, ink)
                    .add_stop(0.4, Color { a: ink.a * 0.75, ..ink })
                    .add_stop(1.0, Color { a: 0.0, ..ink });
                frame.fill(&arm, Fill { style: Style::Gradient(fading.into()), rule: fill::Rule::NonZero });
            }
        }
    }
}
