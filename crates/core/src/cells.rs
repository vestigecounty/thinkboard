//! Topic cells: large hexagons laid over the board, each the room for one
//! topic — a stretch of cards that belong together.
//!
//! The hexagons stand on a point, so each has a neighbour to its left and
//! right across an upright side, and two above and two below; rows are
//! offset by half a hexagon. A topic wider than one takes a run of them
//! along its row, and a taller one the rows below too.
//!
//! A cell is a place to *start* a topic, not a container. A topic takes the
//! cells its box reaches into, and the cells it takes are outlined as one
//! shape ([`Cells::lines`]); a vacant cell is left as open board. Topics that
//! share a cell are one shape between them, since a cell is drawn once. Nothing is
//! stored: which cells are taken is worked out from where the cards are,
//! every time, as a group's members are — so the file stays Obsidian's, and
//! Obsidian sees only topics standing apart.
//!
//! A topic ([`topics`]) is a cluster semantic zoom draws, with every card a
//! link reaches from it: a chain of thought that ran long is still one
//! topic, never split between cells. A frame holds its cards' topics
//! together the same way.
//!
//! Tidying ([`Cells::tidy`]) moves whole topics into cells, never a card
//! within one. Nearby topics join first — semantic zoom's clustering, run
//! again over its topics — while they still fit the cells the larger of the
//! two takes, so a card left beside a topic goes with it rather than taking a
//! cell of its own. Then each, the largest first, goes to the free cells
//! nearest where it was, a margin inside their edge.

use std::collections::{HashMap, HashSet};

use crate::cluster;
use crate::model::{self, CanvasEdge, CanvasNode};

/// An axis-aligned world-space box, `(x, y, width, height)`.
pub type Bounds = (f32, f32, f32, f32);

/// A cell by its column and row. Odd rows are shifted half a cell right.
pub type Cell = (i32, i32);

/// A line between two world points.
pub type Line = ((f32, f32), (f32, f32));

/// How far a topic's cards keep from its cells' edges, in world units:
/// what two tidied topics stand apart by, twice over — more than semantic
/// zoom's proximity, so a tidied board's topics stay topics of their own
/// when zoomed out, and no more, whatever the cells' size: it was a share
/// of a cell, and a large one kept its topic 320 units off every side.
pub const MARGIN: f32 = 70.0;

/// The room a seat leaves past the margin, in world units: more than
/// rounding a move to whole units can take back.
const SLACK: f32 = 2.0;

/// How near two topics are for tidying to join them, as a share of a cell's
/// width.
const JOIN: f32 = 0.4;

/// A cell's width on screen, as a share of the window's, at which the cells
/// start to show as the board zooms out, and at which they're shown in full.
/// Zoomed in on one topic, a cell is wider than the window, and its lines
/// would say nothing.
const SHOW_FROM: f32 = 1.0;
const SHOWN_AT: f32 = 0.55;
/// Narrower than this on screen (px), a cell is too small to be worth drawing.
const SMALLEST: f32 = 24.0;

/// The furthest, in cells, a search looks before it settles for the best it
/// has found.
const REACH: [i32; 4] = [2, 6, 16, 48];

/// The grid: regular hexagons, standing on a point, the same everywhere.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Cells {
    /// Side to side, across the upright sides.
    pub width: f32,
    /// Point to point.
    pub height: f32,
    /// How far a topic's cards keep from its cells' edges ([`MARGIN`]).
    pub margin: f32,
}

impl Cells {
    /// Regular hexagons this wide.
    pub fn new(width: f32) -> Self {
        let width = width.max(1.0);
        Cells { width, height: width * 2.0 / 3f32.sqrt(), margin: MARGIN }
    }

    /// The same, its cards keeping `margin` from the cells' edges: for a
    /// drawing of cells at a scale of its own.
    pub fn with_margin(self, margin: f32) -> Self {
        Cells { margin, ..self }
    }

    /// From one row's middle to the next's: rows overlap by their points.
    fn pitch(&self) -> f32 {
        self.height * 0.75
    }

    /// How far a row is shifted right: half a cell on every other row.
    fn shift(&self, row: i32) -> f32 {
        if row.rem_euclid(2) == 1 { self.width / 2.0 } else { 0.0 }
    }

    /// How far a topic's cards keep from its cells' edges.
    pub fn margin(&self) -> f32 {
        self.margin
    }

    /// How far the cells are shown at a zoom, in a window this wide, 0 to 1:
    /// not at all while a cell is wider than the window, fading in as it
    /// narrows, and out again once it's too small to see.
    pub fn shown(&self, zoom: f32, window: f32) -> f32 {
        let across = self.width * zoom;
        ((SHOW_FROM - across / window.max(1.0)) / (SHOW_FROM - SHOWN_AT)).clamp(0.0, 1.0)
            * ((across - SMALLEST) / SMALLEST).clamp(0.0, 1.0)
    }

    pub fn center(&self, (col, row): Cell) -> (f32, f32) {
        ((col as f32 + 0.5) * self.width + self.shift(row), row as f32 * self.pitch() + self.height / 2.0)
    }

    /// The column in `row` whose middle is nearest `x`.
    fn column(&self, x: f32, row: i32) -> i32 {
        ((x - self.shift(row)) / self.width - 0.5).round() as i32
    }

    /// How far a point is from a cell's middle, by its shape: 1 on its edge,
    /// less inside.
    fn reach(&self, cell: Cell, (x, y): (f32, f32)) -> f32 {
        let (cx, cy) = self.center(cell);
        let (dx, dy) = ((x - cx).abs(), (y - cy).abs());
        (dx / (self.width / 2.0)).max((dy + self.height * dx / (2.0 * self.width)) / (self.height / 2.0))
    }

    /// The cell a world point is in.
    pub fn at(&self, (x, y): (f32, f32)) -> Cell {
        let guess = ((y - self.height / 2.0) / self.pitch()).round() as i32;
        let mut best = ((0, guess), f32::INFINITY);
        for row in guess - 1..=guess + 1 {
            let col = self.column(x, row);
            for col in col - 1..=col + 1 {
                let reach = self.reach((col, row), (x, y));
                if reach < best.1 {
                    best = ((col, row), reach);
                }
            }
        }
        best.0
    }

    /// Whether a box reaches into a cell, by more than touching it: its point
    /// nearest the cell's middle is inside it.
    fn reaches(&self, cell: Cell, (x, y, w, h): Bounds) -> bool {
        let (cx, cy) = self.center(cell);
        let nearest = (cx.clamp(x, x + w), cy.clamp(y, y + h));
        self.reach(cell, nearest) < 1.0 - 1e-4
    }

    /// The cells a box reaches into.
    pub fn under(&self, b: Bounds) -> Vec<Cell> {
        let (x, y, w, h) = b;
        let first = ((y - self.height) / self.pitch()).floor() as i32;
        let last = ((y + h) / self.pitch()).ceil() as i32;
        let mut cells = Vec::new();
        for row in first..=last {
            for col in self.column(x, row) - 1..=self.column(x + w, row) + 1 {
                if self.reaches((col, row), b) {
                    cells.push((col, row));
                }
            }
        }
        cells
    }

    /// The cells a topic takes, by its cards: those any card reaches into,
    /// the margin round it — so a card as near a cell's edge as that takes
    /// the next cell too, drawn and tidied alike. By the cards, not a box
    /// round them all, whose empty corners poked into the next cells through
    /// a hexagon's slanted sides while every card was well inside one.
    pub fn claim(&self, cards: &[Bounds]) -> Vec<Cell> {
        self.claim_by(cards, self.margin())
    }

    fn claim_by(&self, cards: &[Bounds], margin: f32) -> Vec<Cell> {
        let mut cells: Vec<Cell> = cards.iter().flat_map(|&card| self.under(inflate(card, margin))).collect();
        cells.sort_unstable();
        cells.dedup();
        cells
    }

    /// The cells the topics in `claimed` take, each by its cards
    /// ([`Topics::claimed`]).
    pub fn taken(&self, claimed: &[Vec<Bounds>]) -> HashSet<Cell> {
        claimed.iter().flat_map(|cards| self.claim(cards)).collect()
    }

    /// The six cells round one: the one beside it either way, and two in
    /// each of the rows above and below, shifted half a cell from its own —
    /// each across one of its sides, in the order [`Cells::corners`] goes
    /// round them: up right, right, down right, down left, left, up left.
    pub fn neighbours(&self, (col, row): Cell) -> [Cell; 6] {
        let (x, _) = self.center((col, row));
        let half = self.width / 2.0;
        [
            (self.column(x + half, row - 1), row - 1),
            (col + 1, row),
            (self.column(x + half, row + 1), row + 1),
            (self.column(x - half, row + 1), row + 1),
            (col - 1, row),
            (self.column(x - half, row - 1), row - 1),
        ]
    }

    /// A cell's six corners, clockwise from its top point.
    pub fn corners(&self, cell: Cell) -> [(f32, f32); 6] {
        let (x, y) = self.center(cell);
        let (half, quarter) = (self.width / 2.0, self.height / 4.0);
        [
            (x, y - 2.0 * quarter),
            (x + half, y - quarter),
            (x + half, y + quarter),
            (x, y + 2.0 * quarter),
            (x - half, y + quarter),
            (x - half, y - quarter),
        ]
    }

    /// Which taken cells are drawn as one: each claimed topic's cells, and
    /// those of topics that share a cell — a cell is drawn once.
    fn shapes(&self, claimed: &[Vec<Bounds>]) -> HashMap<Cell, usize> {
        let mut parent: Vec<usize> = (0..claimed.len()).collect();
        let mut owner: HashMap<Cell, usize> = HashMap::new();
        let under: Vec<Vec<Cell>> = claimed.iter().map(|cards| self.claim(cards)).collect();
        for (i, cells) in under.iter().enumerate() {
            for &cell in cells {
                match owner.get(&cell) {
                    Some(&other) => {
                        let (a, b) = (root(&mut parent, other), root(&mut parent, i));
                        parent[b] = a;
                    }
                    None => {
                        owner.insert(cell, i);
                    }
                }
            }
        }
        owner.into_iter().map(|(cell, i)| (cell, root(&mut parent, i))).collect()
    }

    /// The lines to draw in `view`: the outline of every taken shape, each
    /// side once — one between two shapes is both's — and nothing inside a
    /// shape or between two vacant cells, which are left as open board.
    /// Nothing when the view holds more cells than are worth drawing.
    pub fn lines(&self, claimed: &[Vec<Bounds>], view: Bounds) -> Vec<Line> {
        let (x, y, w, h) = view;
        let (first, last) = (((y - self.height) / self.pitch()).floor() as i32, ((y + h) / self.pitch()).ceil() as i32);
        let across = (w / self.width).ceil() as i64 + 4;
        if across * (i64::from(last - first) + 1) > 20_000 {
            return Vec::new();
        }
        let shapes = self.shapes(claimed);
        let edge = |a: Cell, b: Cell| match (shapes.get(&a), shapes.get(&b)) {
            (Some(a), Some(b)) => a != b,
            (None, None) => false,
            _ => true,
        };
        let mut lines = Vec::new();
        for row in first..=last {
            for col in self.column(x, row) - 1..=self.column(x + w, row) + 1 {
                let cell = (col, row);
                let corners = self.corners(cell);
                let neighbours = self.neighbours(cell);
                // Its three sides from its left upright to its top point and
                // down its right: every side is one cell's of these, once.
                for side in [4, 5, 0] {
                    let (from, to) = match side {
                        4 => (corners[4], corners[5]),
                        5 => (corners[5], corners[0]),
                        _ => (corners[0], corners[1]),
                    };
                    if edge(cell, neighbours[side]) {
                        lines.push((from, to));
                    }
                }
            }
        }
        lines
    }

    /// The joints of `lines`, drawn as a "Y" each: at every corner they
    /// meet at, a short arm along each of the three sides that meet there —
    /// `share` of a side long — and nothing of the rest of a side. A corner
    /// two of the lines meet at has its third arm where neither went; lines
    /// given twice count once.
    pub fn joints(&self, lines: &[Line], share: f32) -> Vec<Line> {
        let arm = self.width / 3f32.sqrt() * share;
        let key = |(x, y): (f32, f32)| ((x * 8.0).round() as i64, (y * 8.0).round() as i64);
        // Each corner, by where it is: the point, and the ways sides leave it.
        type Corner = ((f32, f32), Vec<(f32, f32)>);
        let mut corners: HashMap<(i64, i64), Corner> = HashMap::new();
        for &(a, b) in lines {
            let length = (b.0 - a.0).hypot(b.1 - a.1);
            if length <= f32::EPSILON {
                continue;
            }
            let along = ((b.0 - a.0) / length, (b.1 - a.1) / length);
            for (at, way) in [(a, along), (b, (-along.0, -along.1))] {
                let (_, ways) = corners.entry(key(at)).or_insert((at, Vec::new()));
                if !ways.iter().any(|w| (w.0 - way.0).abs() + (w.1 - way.1).abs() < 1e-3) {
                    ways.push(way);
                }
            }
        }
        let mut arms = Vec::new();
        for (_, (at, mut ways)) in corners {
            // Sides meet at a corner a third of a turn apart, so the third
            // runs opposite the other two together.
            if ways.len() == 2 {
                ways.push((-(ways[0].0 + ways[1].0), -(ways[0].1 + ways[1].1)));
            }
            for way in ways {
                arms.push((at, (at.0 + way.0 * arm, at.1 + way.1 * arm)));
            }
        }
        arms
    }

    /// The vacant cell whose middle is nearest a world point.
    pub fn nearest_vacant(&self, point: (f32, f32), taken: &HashSet<Cell>) -> Cell {
        self.nearest(point, |cell| !taken.contains(&cell)).unwrap_or_else(|| self.at(point))
    }

    /// The cell nearest `point`, middle to point, that `fits`. Looks in a
    /// widening patch of cells, and takes the best in one only once nothing
    /// outside it could be nearer.
    fn nearest(&self, point: (f32, f32), mut fits: impl FnMut(Cell) -> bool) -> Option<Cell> {
        let (col, row) = self.at(point);
        let mut best: Option<(f32, Cell)> = None;
        for reach in REACH {
            let mut candidates: Vec<(f32, Cell)> = Vec::new();
            for r in row - reach..=row + reach {
                for c in col - reach..=col + reach {
                    candidates.push((distance(self.center((c, r)), point), (c, r)));
                }
            }
            candidates.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
            if let Some(&found) = candidates.iter().find(|&&(_, cell)| fits(cell)) {
                best = Some(found);
                // A cell outside the patch is further than this, whatever is
                // in it.
                if found.0 <= (reach - 1) as f32 * self.width.min(self.pitch()) {
                    break;
                }
            }
        }
        best.map(|(_, cell)| cell)
    }

    /// Where a topic sits best among the cells, by its cards: as an offset
    /// of their middle from a cell's, and how many cells they take there.
    /// The fewest they can — one, in a cell's middle, for what fits one;
    /// across two in a row for what's wider, two on a slant for what's
    /// taller — and of the places that take that few, the one most in the
    /// middle of the cells taken.
    ///
    /// Found by trying it at points across one repeat of the pattern, not
    /// worked out by formula: a formula's idea of what fits a hexagon and the
    /// hexagons' own disagreed at the edges, and a topic drawn inside one
    /// cell was tidied onto the corner between three.
    pub fn seat(&self, cards: &[Bounds]) -> ((f32, f32), usize) {
        self.seat_in(cards, 24)
    }

    /// [`Cells::seat`], trying `steps` points each way across the pattern.
    /// A twenty-fourth has the pattern's own points — a cell's middle, the
    /// middle of a side, a corner — among those tried.
    fn seat_in(&self, cards: &[Bounds], steps: usize) -> ((f32, f32), usize) {
        let ((x, y), _) = middle_of(cards);
        let middle = self.center((0, 0));
        let mut best: Option<(usize, f32, f32, (f32, f32))> = None;
        for i in 0..steps {
            for j in 0..steps {
                let (a, b) = (i as f32 / steps as f32, j as f32 / steps as f32);
                // Across one cell and down a row, the way the pattern repeats.
                let mut offset = (a * self.width + b * self.width / 2.0, b * self.pitch());
                // Of an offset and the same one a cell to its left, the
                // nearer the middle: a tie is broken toward where it was.
                if offset.0 > self.width / 2.0 {
                    offset.0 -= self.width;
                }
                let at = (middle.0 + offset.0, middle.1 + offset.1);
                // With a little more margin than a claim's, so a seat on a
                // cell's very edge isn't taken: moved to whole units — and
                // saved, which rounds again — a card there tipped over it.
                let cells = self.claim_by(&shifted(cards, (at.0 - x, at.1 - y)), self.margin() + SLACK);
                let n = cells.len() as f32;
                let mean = cells.iter().map(|&c| self.center(c)).fold((0.0, 0.0), |m, c| (m.0 + c.0 / n, m.1 + c.1 / n));
                let off_middle = distance(at, mean);
                let from_here = offset.0.hypot(offset.1);
                let better = best.is_none_or(|(count, off, here, _)| {
                    (cells.len(), off_middle, from_here) < (count, off - 1e-3, here - 1e-3)
                });
                if better {
                    best = Some((cells.len(), off_middle, from_here, offset));
                }
            }
        }
        let (count, _, _, offset) = best.expect("tried somewhere");
        (offset, count)
    }

    /// Where tidying moves each topic, by its cards: an offset for each,
    /// whole units. `fixed` is what stays put and takes its cells first — a
    /// frame no topic carries.
    pub fn tidy(&self, topics: &[Vec<Bounds>], fixed: &[Bounds]) -> Vec<(f32, f32)> {
        let (placed, _) = self.settle(topics, fixed);
        self.offsets(topics.len(), &placed)
    }

    /// Where gathering moves each topic: tidied first, then drawn toward
    /// `center` a cell at a time — each, nearest first, to the neighbouring
    /// cell that brings it closest, while one's free — till none can come
    /// any closer. Stepping, not placing nearest first, so the board keeps
    /// its arrangement: what was on the left stays on the left, and what was
    /// in the middle in the middle, with the room between them gone.
    pub fn gather(&self, topics: &[Vec<Bounds>], fixed: &[Bounds], center: (f32, f32)) -> Vec<(f32, f32)> {
        let (mut placed, fixed_cells) = self.settle(topics, fixed);
        let claim_at = |p: &Placed, anchor: Cell| self.claim(&shifted(&p.cards, self.move_to(p, anchor)));
        let middle_at = |p: &Placed, anchor: Cell| {
            let (dx, dy) = self.move_to(p, anchor);
            (p.middle.0 + dx, p.middle.1 + dy)
        };
        // Each cell a group takes, by group.
        let mut owner: HashMap<Cell, usize> = HashMap::new();
        for (g, p) in placed.iter().enumerate() {
            if let Some(anchor) = p.anchor {
                for cell in claim_at(p, anchor) {
                    owner.insert(cell, g);
                }
            }
        }
        // Each step brings a group a cell's width nearer, or isn't taken, so
        // this ends; the bound is only a backstop.
        for _ in 0..1000 {
            let mut order: Vec<usize> = (0..placed.len()).filter(|&g| placed[g].anchor.is_some()).collect();
            order.sort_by(|&a, &b| {
                let far = |g: usize| distance(middle_at(&placed[g], placed[g].anchor.unwrap()), center);
                far(a).total_cmp(&far(b)).then(a.cmp(&b))
            });
            let mut stepped = false;
            for g in order {
                let anchor = placed[g].anchor.unwrap();
                let here = distance(middle_at(&placed[g], anchor), center);
                let free = |cells: &[Cell]| {
                    cells.iter().all(|cell| !fixed_cells.contains(cell) && owner.get(cell).is_none_or(|&o| o == g))
                };
                let best = self
                    .neighbours(anchor)
                    .into_iter()
                    .map(|next| (distance(middle_at(&placed[g], next), center), next))
                    .filter(|&(there, _)| there < here - 1.0)
                    .filter(|&(_, next)| free(&claim_at(&placed[g], next)))
                    .min_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
                if let Some((_, next)) = best {
                    owner.retain(|_, o| *o != g);
                    for cell in claim_at(&placed[g], next) {
                        owner.insert(cell, g);
                    }
                    placed[g].anchor = Some(next);
                    stepped = true;
                }
            }
            if !stepped {
                break;
            }
        }
        self.offsets(topics.len(), &placed)
    }

    /// The topics joined and seated, each in the free cell nearest where it
    /// stands — the largest first, as it has the fewest places to go — and
    /// the cells what's fixed takes.
    fn settle(&self, topics: &[Vec<Bounds>], fixed: &[Bounds]) -> (Vec<Placed>, HashSet<Cell>) {
        let fixed_cells: HashSet<Cell> = self.claim(fixed).into_iter().collect();
        let mut taken = fixed_cells.clone();
        let mut placed: Vec<Placed> = self
            .join(topics)
            .into_iter()
            .map(|(cards, members)| {
                let (middle, _) = middle_of(&cards);
                // Its seat is the same offset from every cell's middle; it's
                // the cell that's searched for.
                let (seat, _) = self.seat(&cards);
                Placed { cards, members, middle, seat, anchor: None }
            })
            .collect();
        let mut order: Vec<usize> = (0..placed.len()).collect();
        let area = |cards: &[Bounds]| {
            let (_, (w, h)) = middle_of(cards);
            w * h
        };
        order.sort_by(|&a, &b| area(&placed[b].cards).total_cmp(&area(&placed[a].cards)).then(a.cmp(&b)));
        for g in order {
            let p = &placed[g];
            // From the point that would seat it where it stands.
            let around = (p.middle.0 - p.seat.0, p.middle.1 - p.seat.1);
            let anchor = self.nearest(around, |anchor| {
                self.claim(&shifted(&p.cards, self.move_to(p, anchor))).iter().all(|cell| !taken.contains(cell))
            });
            if let Some(anchor) = anchor {
                taken.extend(self.claim(&shifted(&p.cards, self.move_to(p, anchor))));
                placed[g].anchor = Some(anchor);
            }
        }
        (placed, fixed_cells)
    }

    /// How far a group moves to be seated from `anchor`, in whole units.
    fn move_to(&self, p: &Placed, anchor: Cell) -> (f32, f32) {
        let (ax, ay) = self.center(anchor);
        ((ax + p.seat.0 - p.middle.0).round(), (ay + p.seat.1 - p.middle.1).round())
    }

    /// Each topic's offset, from where its group was seated; nothing for one
    /// that found no room.
    fn offsets(&self, topics: usize, placed: &[Placed]) -> Vec<(f32, f32)> {
        let mut offsets = vec![(0.0, 0.0); topics];
        for p in placed {
            if let Some(anchor) = p.anchor {
                let offset = self.move_to(p, anchor);
                for &m in &p.members {
                    offsets[m] = offset;
                }
            }
        }
        offsets
    }

    /// Nearby topics joined, closest first, while the two together take no
    /// more cells than the larger did alone: each group's cards and members.
    fn join(&self, topics: &[Vec<Bounds>]) -> Vec<(Vec<Bounds>, Vec<usize>)> {
        let n = topics.len();
        let mut parent: Vec<usize> = (0..n).collect();
        let mut cards: Vec<Vec<Bounds>> = topics.to_vec();
        let near = JOIN * self.width;
        let boxes: Vec<Bounds> = topics.iter().map(|cards| box_of(cards)).collect();
        let mut pairs: Vec<(f32, usize, usize)> = Vec::new();
        for i in 0..n {
            for j in i + 1..n {
                let gap = gap(boxes[i], boxes[j]);
                if gap < near {
                    pairs.push((gap, i, j));
                }
            }
        }
        pairs.sort_by(|a, b| a.0.total_cmp(&b.0).then((a.1, a.2).cmp(&(b.1, b.2))));
        // How many cells each takes, seated: tried more coarsely than a
        // seat itself, as it's asked of every pair near enough to join.
        let mut takes: HashMap<usize, usize> = HashMap::new();
        for (_, i, j) in pairs {
            let (a, b) = (root(&mut parent, i), root(&mut parent, j));
            if a == b {
                continue;
            }
            let both: Vec<Bounds> = cards[a].iter().chain(&cards[b]).copied().collect();
            let mut count = |root: usize, cards: &[Bounds]| *takes.entry(root).or_insert_with(|| self.seat_in(cards, 12).1);
            let alone = count(a, &cards[a]).max(count(b, &cards[b]));
            if self.seat_in(&both, 12).1 <= alone {
                parent[b] = a;
                cards[a] = both;
                takes.remove(&a);
            }
        }
        let mut groups: Vec<(Vec<Bounds>, Vec<usize>)> = Vec::new();
        let mut index = HashMap::new();
        for i in 0..n {
            let r = root(&mut parent, i);
            let g = *index.entry(r).or_insert_with(|| {
                groups.push((cards[r].clone(), Vec::new()));
                groups.len() - 1
            });
            groups[g].1.push(i);
        }
        groups
    }
}

/// A group of joined topics, seated: its cards and which topics they're of,
/// the middle of its cards where it stood, where it sits relative to a
/// cell's middle, and the cell it's seated from, once it has one.
struct Placed {
    cards: Vec<Bounds>,
    members: Vec<usize>,
    middle: (f32, f32),
    seat: (f32, f32),
    anchor: Option<Cell>,
}

/// A topic: cards that belong together, and the frames round them.
#[derive(Debug, Clone, PartialEq)]
pub struct Topic {
    /// Its cards' and frames' union, with semantic zoom's margin round the
    /// cards.
    pub bounds: Bounds,
    /// Node indices, frames included.
    pub members: Vec<usize>,
    /// Its members' boxes, by which it takes cells.
    pub cards: Vec<Bounds>,
}

/// The board's topics, and the frames that hold no card.
#[derive(Debug, Clone, Default)]
pub struct Topics {
    pub topics: Vec<Topic>,
    pub empty_frames: Vec<usize>,
}

impl Topics {
    /// What takes cells: each topic's cards, and each empty frame — a topic
    /// someone drew a line round, not yet written.
    pub fn claimed(&self, nodes: &[CanvasNode]) -> Vec<Vec<Bounds>> {
        self.topics
            .iter()
            .map(|t| t.cards.clone())
            .chain(self.empty_frames.iter().map(|&f| vec![node_bounds(&nodes[f])]))
            .collect()
    }
}

/// The board's topics: semantic zoom's clusters, with those a link joins
/// made one, and those a frame holds cards of made one.
pub fn topics(nodes: &[CanvasNode], edges: &[CanvasEdge]) -> Topics {
    let grouping = cluster::group(nodes, edges);
    let mut parent: Vec<usize> = (0..grouping.groups.len()).collect();
    for link in &grouping.links {
        let (a, b) = (root(&mut parent, link.from), root(&mut parent, link.to));
        parent[b] = a;
    }
    let mut group_of: HashMap<usize, usize> = HashMap::new();
    for (g, group) in grouping.groups.iter().enumerate() {
        for &m in &group.members {
            group_of.insert(m, g);
        }
    }
    let mut framed: Vec<(usize, usize)> = Vec::new();
    let mut empty_frames = Vec::new();
    for frame in (0..nodes.len()).filter(|&i| nodes[i].is_group()) {
        let groups: Vec<usize> = model::enclosed_by(nodes, frame).iter().filter_map(|i| group_of.get(i).copied()).collect();
        match groups.first() {
            Some(&first) => {
                for &other in &groups[1..] {
                    let (a, b) = (root(&mut parent, first), root(&mut parent, other));
                    parent[b] = a;
                }
                framed.push((frame, first));
            }
            None => empty_frames.push(frame),
        }
    }
    let mut topics: Vec<Topic> = Vec::new();
    let mut index: HashMap<usize, usize> = HashMap::new();
    let mut topic_of_group = Vec::with_capacity(grouping.groups.len());
    for (g, group) in grouping.groups.iter().enumerate() {
        let r = root(&mut parent, g);
        let t = *index.entry(r).or_insert_with(|| {
            topics.push(Topic { bounds: group.bounds, members: Vec::new(), cards: Vec::new() });
            topics.len() - 1
        });
        topics[t].bounds = union(topics[t].bounds, group.bounds);
        topics[t].members.extend(&group.members);
        topic_of_group.push(t);
    }
    for (frame, g) in framed {
        let t = topic_of_group[g];
        topics[t].bounds = union(topics[t].bounds, node_bounds(&nodes[frame]));
        topics[t].members.push(frame);
    }
    for topic in &mut topics {
        topic.cards = topic.members.iter().map(|&m| node_bounds(&nodes[m])).collect();
    }
    Topics { topics, empty_frames }
}

fn node_bounds(n: &CanvasNode) -> Bounds {
    (n.x, n.y, n.width, n.height)
}

fn root(parent: &mut [usize], mut i: usize) -> usize {
    while parent[i] != i {
        parent[i] = parent[parent[i]];
        i = parent[i];
    }
    i
}

/// The box round some cards, as its middle and its size.
fn middle_of(cards: &[Bounds]) -> ((f32, f32), (f32, f32)) {
    let (x, y, w, h) = box_of(cards);
    ((x + w / 2.0, y + h / 2.0), (w, h))
}

/// The box round some cards.
fn box_of(cards: &[Bounds]) -> Bounds {
    cards.iter().copied().reduce(union).unwrap_or((0.0, 0.0, 0.0, 0.0))
}

fn shifted(cards: &[Bounds], (dx, dy): (f32, f32)) -> Vec<Bounds> {
    cards.iter().map(|&(x, y, w, h)| (x + dx, y + dy, w, h)).collect()
}

fn inflate((x, y, w, h): Bounds, by: f32) -> Bounds {
    (x - by, y - by, (w + 2.0 * by).max(0.0), (h + 2.0 * by).max(0.0))
}

fn union(a: Bounds, b: Bounds) -> Bounds {
    let (x, y) = (a.0.min(b.0), a.1.min(b.1));
    (x, y, (a.0 + a.2).max(b.0 + b.2) - x, (a.1 + a.3).max(b.1 + b.3) - y)
}

/// The shortest distance between two boxes; nothing for boxes that overlap.
fn gap(a: Bounds, b: Bounds) -> f32 {
    let dx = (b.0 - (a.0 + a.2)).max(a.0 - (b.0 + b.2)).max(0.0);
    let dy = (b.1 - (a.1 + a.3)).max(a.1 - (b.1 + b.3)).max(0.0);
    dx.hypot(dy)
}

fn distance(a: (f32, f32), b: (f32, f32)) -> f32 {
    (a.0 - b.0).hypot(a.1 - b.1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grid() -> Cells {
        Cells::new(1600.0)
    }

    fn moved((x, y, w, h): Bounds, (dx, dy): (f32, f32)) -> Bounds {
        (x + dx, y + dy, w, h)
    }

    fn near(a: (f32, f32), b: (f32, f32)) -> bool {
        distance(a, b) < 0.01
    }

    #[test]
    fn every_other_row_is_shifted_half_a_cell() {
        let grid = grid();
        assert!(near(grid.center((0, 0)), (800.0, grid.height / 2.0)));
        assert!(near(grid.center((0, 1)), (1600.0, grid.height * 1.25)));
        for cell in [(0, 0), (3, -2), (-4, 5), (2, 1)] {
            assert_eq!(grid.at(grid.center(cell)), cell);
        }
    }

    #[test]
    fn the_cells_tile_the_board() {
        // Every point is in the cell `at` says, and in no other.
        let grid = grid();
        for i in 0..400 {
            let p = ((i * 137 % 5000) as f32 - 2500.0, (i * 211 % 4000) as f32 - 2000.0);
            let cell = grid.at(p);
            assert!(grid.reach(cell, p) <= 1.0 + 1e-4, "{p:?} not in {cell:?}");
            for other in grid.neighbours(cell) {
                assert!(grid.reach(other, p) >= 1.0 - 1e-4, "{p:?} in {other:?} too");
            }
        }
    }

    #[test]
    fn a_cell_has_six_neighbours_each_across_one_of_its_sides() {
        let grid = grid();
        for cell in [(0, 0), (0, 1), (-3, -1)] {
            let neighbours = grid.neighbours(cell);
            let corners = grid.corners(cell);
            for (side, n) in neighbours.into_iter().enumerate() {
                // Neighbours' middles are a cell's width apart, and share the
                // two corners of the side between them.
                assert!((distance(grid.center(cell), grid.center(n)) - grid.width).abs() < 0.01, "{cell:?} {n:?}");
                let theirs = grid.corners(n);
                for corner in [corners[side], corners[(side + 1) % 6]] {
                    assert!(theirs.iter().any(|&c| near(c, corner)), "{cell:?} side {side}: {n:?}");
                }
            }
        }
    }

    #[test]
    fn a_box_takes_the_cells_it_reaches_into() {
        let grid = grid();
        let (x, y) = grid.center((0, 0));
        assert_eq!(grid.under((x - 100.0, y - 50.0, 200.0, 100.0)), vec![(0, 0)]);
        // Over the upright side between two cells of a row.
        assert_eq!(grid.under((1500.0, y - 50.0, 200.0, 100.0)), vec![(0, 0), (1, 0)]);
        // Up into the row above, where a point of it comes down.
        let above = grid.under((x - 900.0, y - 650.0, 100.0, 100.0));
        assert!(above.contains(&(-1, -1)), "{above:?}");
    }

    #[test]
    fn only_shapes_are_outlined_each_side_once_and_none_inside() {
        let grid = grid();
        let (_, y) = grid.center((0, 0));
        let wide = (1400.0, y - 50.0, 400.0, 100.0);
        let view = (0.0, 0.0, 3200.0, 1800.0);
        let lines = grid.lines(&[vec![wide]], view);
        let between = (grid.corners((0, 0))[1], grid.corners((0, 0))[2]);
        let drawn = |lines: &[Line], line: Line| {
            lines.iter().any(|&(a, b)| (near(a, line.0) && near(b, line.1)) || (near(a, line.1) && near(b, line.0)))
        };
        assert!(!drawn(&lines, between), "the side between a shape's cells");
        assert!(drawn(&lines, (grid.corners((1, 0))[1], grid.corners((1, 0))[2])), "its outer side");
        assert!(grid.lines(&[], view).is_empty(), "between vacant cells");
        // A shape's outline is closed: six sides for each cell, less two for
        // each side its cells share.
        assert_eq!(lines.len(), 6 + 6 - 2, "{lines:?}");
        for (i, a) in lines.iter().enumerate() {
            for b in &lines[i + 1..] {
                assert!(!(near(a.0, b.0) && near(a.1, b.1)), "{a:?} twice");
            }
        }
    }

    #[test]
    fn a_joint_is_three_short_arms_a_third_of_a_turn_apart() {
        let grid = grid();
        let (x, y) = grid.center((0, 0));
        let lines = grid.lines(&[vec![(x - 100.0, y - 50.0, 200.0, 100.0)]], (0.0, 0.0, 1600.0, 1600.0));
        let arms = grid.joints(&lines, 0.2);
        // Six corners, three arms at each.
        assert_eq!(arms.len(), 18, "{arms:?}");
        let side = grid.width / 3f32.sqrt();
        for corner in grid.corners((0, 0)) {
            let at: Vec<&Line> = arms.iter().filter(|(a, _)| near(*a, corner)).collect();
            assert_eq!(at.len(), 3, "{corner:?}");
            let ways: Vec<(f32, f32)> = at.iter().map(|(a, b)| ((b.0 - a.0) / (0.2 * side), (b.1 - a.1) / (0.2 * side))).collect();
            for (i, w) in ways.iter().enumerate() {
                assert!((w.0.hypot(w.1) - 1.0).abs() < 1e-3, "an arm a fifth of a side");
                let next = ways[(i + 1) % 3];
                assert!((w.0 * next.0 + w.1 * next.1 + 0.5).abs() < 1e-3, "a third of a turn apart");
            }
        }
        // The same lines twice are the same joints.
        assert_eq!(grid.joints(&[lines.clone(), lines].concat(), 0.2).len(), 18);
    }

    #[test]
    fn topics_that_share_a_cell_are_one_shape() {
        let grid = grid();
        let (_, y) = grid.center((0, 0));
        let a = (300.0, y - 50.0, 200.0, 100.0);
        let c = (2900.0, y - 50.0, 200.0, 100.0);
        // Over both a's cell and c's.
        let b = (1500.0, y - 50.0, 200.0, 100.0);
        let shapes = grid.shapes(&[vec![a], vec![b], vec![c]]);
        assert_eq!(shapes[&(0, 0)], shapes[&(1, 0)]);
        let lone = grid.shapes(&[vec![a], vec![c]]);
        assert_ne!(lone[&(0, 0)], lone[&(1, 0)]);
    }

    #[test]
    fn the_nearest_vacant_cell_passes_over_taken_ones() {
        let grid = grid();
        let middle = grid.center((0, 0));
        let taken: HashSet<Cell> = [(0, 0)].into_iter().collect();
        assert_eq!(grid.nearest_vacant(middle, &HashSet::new()), (0, 0));
        let next = grid.nearest_vacant(middle, &taken);
        assert!(grid.neighbours((0, 0)).contains(&next), "{next:?}");
    }

    #[test]
    fn a_topic_is_seated_in_as_few_cells_as_it_fits() {
        let grid = grid();
        // In one cell's middle.
        let card = |w: f32, h: f32| [(0.0, 0.0, w, h)];
        assert_eq!(grid.seat(&card(600.0, 400.0)), ((0.0, 0.0), 1));
        // Wider than a cell: across two in a row, on the side between them.
        let (offset, count) = grid.seat(&card(2000.0, 300.0));
        assert_eq!(count, 2);
        assert!((offset.0.abs() - grid.width / 2.0).abs() < 1.0 && offset.1.abs() < 1.0, "{offset:?}");
        // Taller than a cell: across two on a slant, a cell and one below
        // it, on the side between them — a row down, half a cell over.
        let (offset, count) = grid.seat(&card(600.0, 1800.0));
        assert_eq!(count, 2, "{offset:?}");
        assert!((offset.0.abs() - grid.width / 4.0).abs() < 1.0 && (offset.1.abs() - grid.pitch() / 2.0).abs() < 1.0, "{offset:?}");
    }

    /// Wherever a topic is left in the middle of a cell it fits, tidying
    /// leaves it there; and what doesn't fit one is seated in as few as it
    /// fits, in their middle — never on a corner it needn't straddle.
    #[test]
    fn a_topic_in_the_middle_of_a_cell_it_fits_stays_there() {
        for width in [1600.0, 3200.0, 6400.0] {
            let grid = Cells::new(width);
            let (cx, cy) = grid.center((2, 2));
            for w in (1..=12).map(|k| k as f32 * width / 8.0) {
                for h in (1..=10).map(|k| k as f32 * width / 8.0) {
                    let b = (cx - w / 2.0, cy - h / 2.0, w, h);
                    let [offset] = grid.tidy(&[vec![b]], &[])[..] else { panic!() };
                    let fits = grid.claim(&[b]).len() == 1;
                    if fits {
                        assert_eq!(offset, (0.0, 0.0), "{w}x{h} at {width} fits its cell, and moved");
                    }
                    let placed = moved(b, offset);
                    assert!(grid.claim(&[placed]).len() <= grid.seat(&[b]).1, "{w}x{h} at {width}");
                    assert!(grid.claim(&[placed]).len() <= grid.claim(&[b]).len(), "{w}x{h} at {width} took more cells");
                }
            }
        }
    }

    /// A tree of cards in a cell, its box's empty corners reaching through
    /// the slanted sides — its cards well inside: one cell, and tidied in it.
    #[test]
    fn a_topic_takes_the_cells_its_cards_do_not_its_box() {
        let grid = grid();
        let (cx, cy) = grid.center((2, 2));
        // A card on the left, three it leads to stacked on the right.
        let cards = vec![
            (cx - 700.0, cy - 40.0, 300.0, 80.0),
            (cx + 200.0, cy - 450.0, 300.0, 80.0),
            (cx + 200.0, cy - 40.0, 300.0, 80.0),
            (cx + 200.0, cy + 370.0, 300.0, 80.0),
        ];
        assert!(grid.claim(&[box_of(&cards)]).len() > 1, "its box pokes out");
        assert_eq!(grid.claim(&cards), vec![(2, 2)]);
        // Tidied, it stays in its cell, centred.
        let [offset] = grid.tidy(std::slice::from_ref(&cards), &[])[..] else { panic!() };
        let tidied = shifted(&cards, offset);
        assert_eq!(grid.claim(&tidied), vec![(2, 2)]);
        assert!(distance(middle_of(&tidied).0, (cx, cy)) < 1.0, "{offset:?}");
    }

    #[test]
    fn a_card_beside_a_topic_goes_with_it() {
        let grid = grid();
        let topic = (0.0, 0.0, 700.0, 400.0);
        let stray = (800.0, 100.0, 220.0, 80.0);
        let far = (6000.0, 3000.0, 400.0, 200.0);
        let offsets = grid.tidy(&[vec![topic], vec![stray], vec![far]], &[]);
        assert_eq!(offsets[0], offsets[1], "the stray card moved with its topic");
        assert_ne!(offsets[0], offsets[2]);
    }

    #[test]
    fn a_tidied_topic_stands_in_the_middle_of_its_cell() {
        let grid = grid();
        let topic = (130.0, 170.0, 800.0, 400.0);
        let [offset] = grid.tidy(&[vec![topic]], &[])[..] else { panic!() };
        let (x, y, w, h) = moved(topic, offset);
        let cell = grid.at((x + w / 2.0, y + h / 2.0));
        assert!(distance((x + w / 2.0, y + h / 2.0), grid.center(cell)) < 1.0);
        assert_eq!(grid.under((x, y, w, h)), vec![cell]);
    }

    #[test]
    fn tidied_topics_stand_apart_and_never_share_a_cell() {
        let grid = grid();
        // Packed shoulder to shoulder, some of them over a cell's width.
        let topics: Vec<Bounds> = (0..12)
            .map(|i| {
                let i = i as f32;
                (i * 700.0 % 3000.0, (i / 4.0).floor() * 650.0, 400.0 + i * 120.0, 200.0 + i * 40.0)
            })
            .collect();
        let topics: Vec<Vec<Bounds>> = topics.into_iter().map(|b| vec![b]).collect();
        let offsets = grid.tidy(&topics, &[]);
        let groups = grid.join(&topics);
        let placed: Vec<Bounds> = groups.iter().map(|(cards, members)| moved(box_of(cards), offsets[members[0]])).collect();
        for (i, a) in placed.iter().enumerate() {
            for b in &placed[i + 1..] {
                assert!(gap(*a, *b) >= grid.margin() - 1.0, "{a:?} and {b:?} too close");
                let (ca, cb): (HashSet<Cell>, HashSet<Cell>) =
                    (grid.under(*a).into_iter().collect(), grid.under(*b).into_iter().collect());
                assert!(ca.is_disjoint(&cb), "{a:?} and {b:?} share a cell");
            }
        }
        for (_, members) in &groups {
            assert!(members.iter().all(|&m| offsets[m] == offsets[members[0]]));
        }
    }

    #[test]
    fn a_topic_wider_than_a_cell_takes_two_and_keeps_its_shape() {
        let grid = grid();
        let wide = (0.0, 0.0, 2200.0, 300.0);
        // Too far to join it.
        let small = (3000.0, 0.0, 300.0, 200.0);
        let offsets = grid.tidy(&[vec![wide], vec![small]], &[]);
        let (a, b) = (moved(wide, offsets[0]), moved(small, offsets[1]));
        let cells = grid.under(a);
        assert_eq!(cells.len(), 2, "{a:?}");
        assert_eq!(cells[0].1, cells[1].1, "along its row");
        assert!(gap(a, b) >= grid.margin(), "{a:?} {b:?}");
    }

    #[test]
    fn what_stays_put_keeps_its_cells() {
        let grid = grid();
        let frame = (0.0, 0.0, 1800.0, 900.0);
        let topic = (200.0, 200.0, 600.0, 300.0);
        let offsets = grid.tidy(&[vec![topic]], &[frame]);
        let at = moved(topic, offsets[0]);
        assert!(gap(at, frame) >= grid.margin(), "{at:?}");
    }

    /// Spread along a row with cells of room between them, gathered they
    /// stand side by side — in the order they stood.
    #[test]
    fn gathering_closes_the_gaps_and_keeps_the_order() {
        let grid = grid();
        let card = |cell: Cell| {
            let (x, y) = grid.center(cell);
            vec![(x - 200.0, y - 100.0, 400.0, 200.0)]
        };
        let topics = vec![card((0, 0)), card((4, 0)), card((9, 0)), card((5, 4))];
        let middle = grid.center((4, 2));
        let offsets = grid.gather(&topics, &[], middle);
        let cells: Vec<Cell> = topics
            .iter()
            .zip(&offsets)
            .map(|(cards, &offset)| {
                let claim = grid.claim(&shifted(cards, offset));
                assert_eq!(claim.len(), 1, "still a cell each");
                claim[0]
            })
            .collect();
        // Each beside another: no gap left.
        for (i, &a) in cells.iter().enumerate() {
            assert!(cells.iter().enumerate().any(|(j, &b)| i != j && grid.neighbours(a).contains(&b)), "{cells:?}");
        }
        // Left to right as they were along the row.
        let x = |i: usize| grid.center(cells[i]).0;
        assert!(x(0) < x(1) && x(1) < x(2), "{cells:?}");
    }

    /// Gathered toward a point, they come to it; what's fixed stays, and
    /// keeps its cells.
    #[test]
    fn gathering_comes_to_a_point_and_round_what_stays() {
        let grid = grid();
        let card = |cell: Cell| {
            let (x, y) = grid.center(cell);
            vec![(x - 200.0, y - 100.0, 400.0, 200.0)]
        };
        let target = grid.center((10, 10));
        let fixed = card((10, 10));
        let offsets = grid.gather(&[card((0, 0)), card((2, 0))], &fixed, target);
        let taken: HashSet<Cell> = grid.claim(&fixed).into_iter().collect();
        for (cards, offset) in [card((0, 0)), card((2, 0))].iter().zip(offsets) {
            let claim = grid.claim(&shifted(cards, offset));
            assert!(claim.iter().all(|c| !taken.contains(c)), "on what stays");
            assert!(claim.iter().any(|&c| grid.neighbours((10, 10)).contains(&c)), "{claim:?} not by the point");
        }
    }

    #[test]
    fn linked_cards_are_one_topic_however_far_apart() {
        use crate::fixtures::{edge, node};
        let card = |id: &str, x: f32| CanvasNode { x, y: 0.0, width: 200.0, height: 80.0, ..node(id) };
        let nodes = vec![card("a", 0.0), card("b", 5000.0), card("c", 10_000.0)];
        let topics = topics(&nodes, &[edge("a", "b")]);
        let mut members: Vec<Vec<usize>> = topics
            .topics
            .iter()
            .map(|t| {
                let mut m = t.members.clone();
                m.sort();
                m
            })
            .collect();
        members.sort();
        assert_eq!(members, vec![vec![0, 1], vec![2]]);
    }

    #[test]
    fn a_frame_holds_its_cards_topics_together_and_an_empty_one_stands_alone() {
        use crate::fixtures::node;
        let card = |id: &str, x: f32| CanvasNode { x, y: 0.0, width: 200.0, height: 80.0, ..node(id) };
        let frame = |id: &str, x: f32, w: f32| CanvasNode { kind: "group".to_owned(), x, y: -50.0, width: w, height: 200.0, ..node(id) };
        let nodes = vec![card("a", 0.0), card("b", 1000.0), frame("f", -30.0, 1300.0), frame("empty", 5000.0, 400.0)];
        let topics = topics(&nodes, &[]);
        assert_eq!(topics.topics.len(), 1);
        let mut members = topics.topics[0].members.clone();
        members.sort();
        assert_eq!(members, vec![0, 1, 2]);
        assert_eq!(topics.empty_frames, vec![3]);
    }
}

