//! The cells laid along a spiral ([`Shape::Spiral`](super::Shape)): a band
//! wound out from the board's origin, a cell wide each turn, cut across into
//! cells of a square cell's area, round a middle cell.
//!
//! The band's edge is one curve, an Archimedean spiral, `r = bθ`, its turns
//! a cell's width apart; the band at `θ` runs from the curve there out to the
//! curve a turn on, at `θ + 2π`. The band starts a quarter of a turn in, and
//! what's inside its first turn is the middle cell, about two cells' area:
//! started at the very middle, the first turn came to a point there, and the
//! middle cell and the first one round it each had a corner of no angle at
//! all, which padding drew as a spike. A cell's sides are runs of the curve and the
//! straight cuts across the band between cells, and a cut ends on the next
//! turn out partway along a cell's side there. So the corners on the curve
//! are every cut's two ends, each keyed by its cut, and the points between
//! them that follow the curve, keyed by the corner they follow: the same keys
//! for the two cells either side of a run, which is what lets a shape's
//! outline be traced through them ([`Cells::outline`](super::Cells::outline)).

use std::f64::consts::{FRAC_PI_2, PI, TAU};

use super::{Bounds, Cell, Corner};

/// A cut's inner end, `(CUT, n)` for the cut before cell `n`; its outer end,
/// a turn on, `(OUTER, n)`; a point between two corners, the `i`th after
/// `(which, n)`, `(BETWEEN + 2(i - 1) + which, n)`.
const CUT: i64 = 0;
const OUTER: i64 = 1;
const BETWEEN: i64 = 2;

/// How long a piece of the curve between two corners is, at most, as a share
/// of a cell's width: short enough that a side looks curved.
const PIECE: f64 = 1.0 / 6.0;

/// Where along the curve the band starts: a quarter of a turn in, so the
/// middle cell's sharpest corner is near 60°, not 0.
pub(super) const START: f64 = FRAC_PI_2;

#[derive(Debug, Clone, Copy)]
pub(super) struct Spiral {
    width: f64,
    /// How far the curve moves out per radian: a turn is a cell's width.
    b: f64,
}

impl Spiral {
    pub(super) fn new(width: f32) -> Self {
        let width = f64::from(width);
        Spiral { width, b: width / TAU }
    }

    /// Where along the curve the cut before cell `n` is. The band from its
    /// start to `θ` covers `(w²/4π)((θ + π)² − (START + π)²)`, and each cell
    /// a square cell's `w²`; the first cut is at the start.
    fn cut(&self, n: i32) -> f64 {
        if n <= 1 { START } else { (4.0 * PI * f64::from(n - 1) + (START + PI).powi(2)).sqrt() - PI }
    }

    /// The cell of the band at `θ` along the curve.
    fn cell_along(&self, theta: f64) -> i32 {
        let mut n = ((((theta + PI).powi(2) - (START + PI).powi(2)) / (4.0 * PI)).floor() as i32 + 1).max(1);
        // The formula's idea and the cuts' can be a rounding apart.
        while n > 1 && self.cut(n) > theta {
            n -= 1;
        }
        while self.cut(n + 1) <= theta {
            n += 1;
        }
        n
    }

    fn point(&self, theta: f64) -> (f32, f32) {
        let r = self.b * theta;
        ((r * theta.cos()) as f32, (r * theta.sin()) as f32)
    }

    pub(super) fn at(&self, (x, y): (f32, f32)) -> Cell {
        let (x, y) = (f64::from(x), f64::from(y));
        let r = x.hypot(y);
        let phi = y.atan2(x).rem_euclid(TAU);
        // How far along the curve the band there is: the turn the point is
        // out past, or before the band's start, the middle.
        let theta = phi + ((r / self.b - phi) / TAU).floor() * TAU;
        if theta < START {
            return (0, 0);
        }
        (self.cell_along(theta), 0)
    }

    /// A cell's middle: the band's middle, halfway between its cuts; the
    /// middle cell's centroid.
    pub(super) fn center(&self, (n, _): Cell) -> (f32, f32) {
        if n <= 0 {
            let corners: Vec<(f32, f32)> = self.polygon((0, 0)).into_iter().map(|(_, at)| at).collect();
            return centroid(&corners);
        }
        let theta = (self.cut(n) + self.cut(n + 1)) / 2.0;
        let r = self.b * (theta + PI);
        ((r * theta.cos()) as f32, (r * theta.sin()) as f32)
    }

    /// The corners along the curve from one corner on it to another, both
    /// included: the end of every cut between them, and points between those
    /// a piece of the curve apart.
    fn run(&self, from: (Corner, f64), to: (Corner, f64)) -> Vec<(Corner, (f32, f32))> {
        let mut marks = vec![from, to];
        let within = |t: f64| t > from.1 && t < to.1;
        for n in self.cell_along(from.1)..=self.cell_along(to.1) + 1 {
            if within(self.cut(n)) {
                marks.push(((CUT, i64::from(n)), self.cut(n)));
            }
        }
        if to.1 > START + TAU {
            for n in self.cell_along((from.1 - TAU).max(START))..=self.cell_along(to.1 - TAU) + 1 {
                if within(self.cut(n) + TAU) {
                    marks.push(((OUTER, i64::from(n)), self.cut(n) + TAU));
                }
            }
        }
        marks.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)));
        let mut corners = Vec::new();
        for pair in marks.windows(2) {
            let ((key, t0), (_, t1)) = (pair[0], pair[1]);
            corners.push((key, self.point(t0)));
            let along = self.b * (t0 + t1) / 2.0 * (t1 - t0);
            let pieces = (along / (self.width * PIECE)).ceil().clamp(1.0, 64.0) as i64;
            for i in 1..pieces {
                let t = t0 + (t1 - t0) * i as f64 / pieces as f64;
                corners.push(((BETWEEN + 2 * (i - 1) + key.0, key.1), self.point(t)));
            }
        }
        corners.push((to.0, self.point(to.1)));
        corners
    }

    /// A cell's corners, clockwise on screen, the cell on the right of each
    /// side: out along the turn beyond it, then back along the turn within.
    /// The middle cell's are round the first turn, closed by the first cut.
    pub(super) fn polygon(&self, (n, _): Cell) -> Vec<(Corner, (f32, f32))> {
        if n <= 0 {
            return self.run(((CUT, 1), START), ((OUTER, 1), START + TAU));
        }
        let (a, b) = (self.cut(n), self.cut(n + 1));
        let k = i64::from(n);
        let mut corners = self.run(((OUTER, k), a + TAU), ((OUTER, k + 1), b + TAU));
        let mut inner = self.run(((CUT, k), a), ((CUT, k + 1), b));
        inner.reverse();
        corners.extend(inner);
        corners
    }

    /// The cells across a side from one: the next and the last along the
    /// band, and those on the turns within and beyond it.
    pub(super) fn neighbours(&self, (n, _): Cell) -> Vec<Cell> {
        let mut cells = Vec::new();
        let mut overlapping = |from: f64, to: f64| {
            if to <= START {
                return;
            }
            let from = from.max(START);
            for k in self.cell_along(from)..=self.cell_along(to) {
                if self.cut(k + 1) > from && self.cut(k) < to {
                    cells.push((k, 0));
                }
            }
        };
        let n = n.max(0);
        if n == 0 {
            overlapping(START, START + TAU);
        } else {
            let (a, b) = (self.cut(n), self.cut(n + 1));
            overlapping(a - TAU, b - TAU);
            overlapping(a + TAU, b + TAU);
            cells.push((n - 1, 0));
            cells.push((n + 1, 0));
            if a < START + TAU {
                cells.push((0, 0));
            }
        }
        cells.sort_unstable();
        cells.dedup();
        cells.retain(|&c| c != (n, 0));
        cells
    }

    /// The cells a box reaches into, by more than touching: of those where
    /// its angles round the middle and its distances from it meet the band
    /// ([`Spiral::candidates`]), each kept if it and the box overlap.
    pub(super) fn under(&self, b: Bounds) -> Vec<Cell> {
        let mut cells: Vec<Cell> = self.candidates(b).into_iter().filter(|&cell| self.reaches(cell, b)).collect();
        cells.sort_unstable();
        cells.dedup();
        cells
    }

    /// The cells that might reach into a box, from where it lies round the
    /// middle, with no corners worked out: a point `r` out is somewhere along
    /// the curve from `r/b − 2π` to `r/b`, at its own angle a whole number of
    /// turns on. So the box's angles, a turn apart, within what its distances
    /// allow, are the stretches of the band it can be over — the cells along
    /// those, and the middle cell if it's near enough. Picked out by
    /// sampling the box instead, and those beside, a card's claim looked at
    /// ten cells and cost 5.3 ms a frame at 800 cards; this looks at two or
    /// three.
    fn candidates(&self, (x, y, w, h): Bounds) -> Vec<Cell> {
        let (x, y, w, h) = (f64::from(x), f64::from(y), f64::from(w), f64::from(h));
        let corners = [(x, y), (x + w, y), (x, y + h), (x + w, y + h)];
        let near = 0f64.clamp(x, x + w).hypot(0f64.clamp(y, y + h));
        let far = corners.iter().map(|&(cx, cy)| cx.hypot(cy)).fold(0.0, f64::max);
        let (lo, hi) = (near / self.b - TAU, far / self.b);
        let mut cells = Vec::new();
        if lo < START {
            cells.push((0, 0));
        }
        // The box's angles: all of them round a box over the middle; else
        // from its corners', which are its extremes, measured from its own
        // middle's so a box across the turn's start isn't split.
        let (from, to) = if near <= 0.0 {
            (0.0, TAU)
        } else {
            let middle = (y + h / 2.0).atan2(x + w / 2.0);
            let off = |(cx, cy): (f64, f64)| (cy.atan2(cx) - middle + PI).rem_euclid(TAU) - PI;
            let offs = corners.map(off);
            (middle + offs.iter().copied().fold(f64::MAX, f64::min), middle + offs.iter().copied().fold(f64::MIN, f64::max))
        };
        let floor = lo.max(START);
        if hi <= floor {
            return cells;
        }
        let first = ((floor - to) / TAU).floor() as i64;
        let last = ((hi - from) / TAU).ceil() as i64;
        for k in first..=last {
            let turn = k as f64 * TAU;
            let (a, z) = ((from + turn).max(floor), (to + turn).min(hi));
            if a < z {
                cells.extend((self.cell_along(a)..=self.cell_along(z)).map(|n| (n, 0)));
            }
        }
        cells
    }

    /// Whether a box overlaps a cell by more than a sliver: the cell cut to
    /// the box still has some area.
    fn reaches(&self, cell: Cell, (x, y, w, h): Bounds) -> bool {
        let mut shape: Vec<(f32, f32)> = self.polygon(cell).into_iter().map(|(_, p)| p).collect();
        // Each of the box's four sides in turn, as what's kept of the
        // shape: inside, and where a side of the shape crosses it.
        let sides: [(usize, f32, f32); 4] = [(0, x, 1.0), (0, x + w, -1.0), (1, y, 1.0), (1, y + h, -1.0)];
        for (axis, at, way) in sides {
            let inside = |p: (f32, f32)| (if axis == 0 { p.0 } else { p.1 } - at) * way >= 0.0;
            let mut kept = Vec::with_capacity(shape.len() + 4);
            for i in 0..shape.len() {
                let (p, q) = (shape[i], shape[(i + 1) % shape.len()]);
                if inside(p) {
                    kept.push(p);
                }
                if inside(p) != inside(q) {
                    let (a, b) = if axis == 0 { (p.0, q.0) } else { (p.1, q.1) };
                    let t = (at - a) / (b - a);
                    kept.push((p.0 + (q.0 - p.0) * t, p.1 + (q.1 - p.1) * t));
                }
            }
            shape = kept;
            if shape.len() < 3 {
                return false;
            }
        }
        area(&shape) > (self.width * self.width * 1e-6) as f32
    }
}

/// A shape's centroid.
fn centroid(shape: &[(f32, f32)]) -> (f32, f32) {
    let n = shape.len();
    let (mut x, mut y) = (0.0, 0.0);
    for i in 0..n {
        let (p, q) = (shape[i], shape[(i + 1) % n]);
        let cross = p.0 * q.1 - q.0 * p.1;
        x += (p.0 + q.0) * cross;
        y += (p.1 + q.1) * cross;
    }
    let a = area(shape);
    (x / (6.0 * a), y / (6.0 * a))
}

/// A shape's area, positive clockwise on screen.
pub(super) fn area(shape: &[(f32, f32)]) -> f32 {
    let n = shape.len();
    (0..n).map(|i| shape[i].0 * shape[(i + 1) % n].1 - shape[(i + 1) % n].0 * shape[i].1).sum::<f32>() / 2.0
}
