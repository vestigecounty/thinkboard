//! Topic cells on the board (`core::cells`): each topic's cells filled
//! faintly as one shape, padded in from its edge, the vacant ones left as
//! open board — only with the clusters, and only for a while: as a cluster
//! is dragged, to see where it lands; as "Tidy clusters" seats them; and
//! as their size is changed in Settings.
//! Shown all the time, the honeycomb drew the eye from the clusters on it.
//! They fade in and out, slowly, rather than blink.

use std::time::Instant;

use iced::widget::canvas::{Fill, Frame, Path, Style, fill};
use iced::{Point, Vector};
use thinkboard_core::cells;

use super::{Board, fade};

/// How long the cells take to fade in and out, in seconds, before the
/// animation scale.
pub const CELLS_FADE_IN: f32 = 0.5;
pub const CELLS_FADE_OUT: f32 = 0.9;

/// How far shown the cells are `t` seconds into a flash held up for `hold`
/// seconds — a tidy's, or a new size's — faded in and out over `fade`, as a
/// drag's are. Worked out from the clock alone, by the app, rather than
/// faded by the board's own redraws: under the settings form, where a size
/// is chosen, the board has none.
pub fn cells_flash(t: f32, hold: f32, fade: (f32, f32)) -> f32 {
    let ease = |x: f32| {
        let x = x.clamp(0.0, 1.0);
        x * x * (3.0 - 2.0 * x)
    };
    ease(t / fade.0).min(1.0 - ease((t - hold) / fade.1))
}

/// How far a shape's fill stands in from its cells' edges, and how round its
/// corners are, in screen px: the same at any zoom.
const PADDING: f32 = 6.0;
const CORNER: f32 = 8.0;
/// How strong the fill is: fainter than lines were, a fill being so much
/// more of the board.
const FILL: f32 = 0.08;

/// The taken cells' shapes in world units, padded, and what they were
/// worked out for. A flash or a drag's fade draws them on every frame, and
/// the board's scene cache, cleared by a pan, can't hold them; along a
/// spiral, they take a millisecond or two at 800 cards.
pub struct CellShapes {
    grid: cells::Cells,
    padding: f32,
    claimed: Vec<Vec<cells::Bounds>>,
    outlines: Vec<Vec<(f32, f32)>>,
}

/// The cells fading toward shown or hidden: from where they were when the
/// way they're going last changed.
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
    /// How long the cells' fades take here, in and out.
    pub(super) fn cells_fade_secs(&self) -> (f32, f32) {
        (self.config.anim_secs(CELLS_FADE_IN), self.config.anim_secs(CELLS_FADE_OUT))
    }

    /// The taken cells, each shape's cells filled faintly as one, padded in
    /// from its edge, `strength` of the way in — the drag's fade or the
    /// app's flash, whichever is further — and only as far as the clusters
    /// are shown, fading with them as the board zooms in. Padded, two shapes
    /// side by side read as two. Drawn uncached, as they fade frame by
    /// frame, and only while they do or are up; their shapes are kept from
    /// frame to frame till a card moves ([`CellShapes`]).
    pub(super) fn draw_cells(&self, frame: &mut Frame, strength: f32) {
        let Some(grid) = self.config.topic_grid() else {
            return;
        };
        let zoom = self.camera.zoom;
        let shown = strength * self.cluster_weight() * grid.legible(zoom) * self.scene_alpha();
        if shown <= 0.0 {
            return;
        }
        // From the clusters the board has, not grouped again: this is drawn
        // on every frame of a pan or a zoom (`cells::topics_of`).
        let groups = self.clusters.iter().map(|c| ((c.bounds.x, c.bounds.y, c.bounds.width, c.bounds.height), c.members.as_slice()));
        let claimed = cells::topics_of(self.nodes, groups, self.cluster_links).claimed(self.nodes);
        let padding = PADDING / zoom;
        let mut kept = self.cache.cells.borrow_mut();
        if !kept.as_ref().is_some_and(|kept| kept.grid == grid && kept.padding == padding && kept.claimed == claimed) {
            let outlines = grid.regions(&claimed).iter().flat_map(|region| grid.outline(region, padding)).collect();
            *kept = Some(CellShapes { grid, padding, claimed, outlines });
        }
        let outlines = &kept.as_ref().expect("just kept").outlines;
        let screen = |&(x, y): &(f32, f32)| self.camera.to_screen(Point::new(x, y));
        let shapes = Path::new(|p| {
            for outline in outlines {
                let corners: Vec<Point> = outline.iter().map(screen).collect();
                rounded(p, &corners, CORNER);
            }
        });
        // One fill for them all: a hole's outline runs the other way round,
        // and leaves it unfilled.
        frame.fill(
            &shapes,
            Fill { style: Style::Solid(fade(self.theme.text_muted, FILL * shown)), rule: fill::Rule::NonZero },
        );
    }
}

/// A closed loop through `corners`, each rounded — the round starting no
/// further from its corner than the middle of either side beside it, or two
/// rounds would overlap, and a round would start behind where the last one
/// ended: the line doubled back to it, a sliver. A round starts `r / tan(θ/2)`
/// from a corner of angle `θ`, so a sharp corner is rounded less — a
/// spiral's middle cell has one of 57°, and its sides are short pieces of
/// its curve.
pub fn rounded(p: &mut iced::widget::canvas::path::Builder, corners: &[Point], radius: f32) {
    let n = corners.len();
    if n < 3 {
        return;
    }
    let middle = |a: Point, b: Point| a + (b - a) * 0.5;
    let length = |v: Vector| v.x.hypot(v.y);
    p.move_to(middle(corners[n - 1], corners[0]));
    for i in 0..n {
        let (before, at, after) = (corners[(i + n - 1) % n], corners[i], corners[(i + 1) % n]);
        let (back, on) = (before - at, after - at);
        let (a, b) = (length(back), length(on));
        let half_angle = ((back.x * on.x + back.y * on.y) / (a * b).max(f32::EPSILON)).clamp(-1.0, 1.0).acos() / 2.0;
        let r = radius.min(a.min(b) / 2.0 * half_angle.tan());
        p.arc_to(at, middle(at, after), r.max(0.0));
    }
    p.close();
}
