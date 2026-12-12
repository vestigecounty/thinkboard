//! Topic cells: large cells laid over the board, each the room for one
//! topic — a stretch of cards that belong together.
//!
//! The cells are one of four shapes ([`Shape`]). Hexagons stand on a point,
//! so each has a neighbour to its left and right across an upright side, and
//! two above and two below; rows are offset by half a hexagon. A topic wider
//! than one takes a run of them along its row, and a taller one the rows
//! below too. Squares stand in rows and columns; bricks are squares with
//! their rows offset by half, as hexagons' are. And a spiral winds a band out
//! from the board's origin, cut into cells ([`spiral`]).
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
//! cell of its own. Then each over cells of its own is centred in them — or
//! in a grid's, put in their top-left corner — a margin inside their edge,
//! the nearest way; and those that crowd the same cells go, the largest
//! first, to the free cells nearest where they were, as few as each takes.
//! Gathering ([`Cells::gather`]) seats each in as few cells as it takes,
//! and closes the room between them.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};

use crate::cluster;
use crate::model::{self, CanvasEdge, CanvasNode};

mod spiral;

use spiral::Spiral;

/// An axis-aligned world-space box, `(x, y, width, height)`.
pub type Bounds = (f32, f32, f32, f32);

/// A cell by its column and row. Odd rows are shifted half a cell right,
/// for hexagons and bricks. Along a spiral, its number from the middle, and
/// a row of 0.
pub type Cell = (i32, i32);

/// A cell's corner by a key that's the same from every cell that has it —
/// whole numbers, so a corner three cells share is the same corner from all
/// three, however it rounds in world units ([`Cells::outline`]).
type Corner = (i64, i64);

/// What shape the cells are, and how they're laid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Shape {
    /// Regular hexagons standing on a point, each row offset by half.
    #[default]
    Hexagons,
    /// Squares in rows and columns.
    Squares,
    /// Squares with each row offset by half, as bricks are laid.
    Bricks,
    /// A band wound out from the board's origin, a cell wide each turn, cut
    /// into cells of a square's area round a middle cell.
    Spiral,
}

/// How far a topic's cards keep from its cells' edges, in world units:
/// what two tidied topics stand apart by, twice over — more than semantic
/// zoom's proximity, so a tidied board's topics stay topics of their own
/// when zoomed out, and no more, whatever the cells' size: it was a share
/// of a cell, and a large one kept its topic 320 units off every side.
pub const MARGIN: f32 = 70.0;

/// The room a seat leaves past the margin, as a share of it: on the board,
/// 2 units, more than rounding a move to whole units can take back; at a
/// sketch's scale, in proportion, or it was whole pixels of a small cell.
const SLACK: f32 = 2.0 / MARGIN;

/// How near two topics are for tidying to join them, as a share of a cell's
/// width.
const JOIN: f32 = 0.4;

/// Narrower than this on screen (px), a cell is too small to be worth drawing.
const SMALLEST: f32 = 24.0;


/// The furthest, in cells, a search looks before it settles for the best it
/// has found.
const REACH: [i32; 4] = [2, 6, 16, 48];

/// The most cells a search along a spiral looks at: as many as a square
/// patch at the widest [`REACH`].
const SPIRAL_REACH: usize = 97 * 97;

/// A cell along a spiral to seat a topic in when asking how many cells it
/// takes: three turns out, where the cells are about as square as they get.
const SPIRAL_SEAT: Cell = (40, 0);

/// The grid: cells of one shape and size, laid the same everywhere — along a
/// spiral, the same size everywhere.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Cells {
    /// Side to side: across a hexagon's upright sides, a square's width, a
    /// spiral's band.
    pub width: f32,
    /// Top to bottom: a hexagon's point to point.
    pub height: f32,
    /// How far a topic's cards keep from its cells' edges ([`MARGIN`]).
    pub margin: f32,
    pub shape: Shape,
}

impl Cells {
    /// Regular hexagons this wide.
    pub fn new(width: f32) -> Self {
        Self::shaped(width, Shape::Hexagons)
    }

    /// Cells of `shape`, this wide.
    pub fn shaped(width: f32, shape: Shape) -> Self {
        let width = width.max(1.0);
        let height = if shape == Shape::Hexagons { width * 2.0 / 3f32.sqrt() } else { width };
        Cells { width, height, margin: MARGIN, shape }
    }

    /// The same, its cards keeping `margin` from the cells' edges: for a
    /// drawing of cells at a scale of its own.
    pub fn with_margin(self, margin: f32) -> Self {
        Cells { margin, ..self }
    }

    /// From one row's middle to the next's: hexagons' rows overlap by their
    /// points.
    fn pitch(&self) -> f32 {
        if self.shape == Shape::Hexagons { self.height * 0.75 } else { self.height }
    }

    /// How far a row is shifted right: half a cell on every other row, for
    /// hexagons and bricks.
    fn shift(&self, row: i32) -> f32 {
        match self.shape {
            Shape::Hexagons | Shape::Bricks if row.rem_euclid(2) == 1 => self.width / 2.0,
            _ => 0.0,
        }
    }

    fn spiral(&self) -> Option<Spiral> {
        (self.shape == Shape::Spiral).then(|| Spiral::new(self.width))
    }

    /// How far the cells can be made out at a zoom, 0 to 1: fading out once
    /// they're too small on screen to see.
    pub fn legible(&self, zoom: f32) -> f32 {
        ((self.width * zoom - SMALLEST) / SMALLEST).clamp(0.0, 1.0)
    }

    /// How far a topic's cards keep from its cells' edges.
    pub fn margin(&self) -> f32 {
        self.margin
    }

    pub fn center(&self, (col, row): Cell) -> (f32, f32) {
        if let Some(spiral) = self.spiral() {
            return spiral.center((col, row));
        }
        ((col as f32 + 0.5) * self.width + self.shift(row), row as f32 * self.pitch() + self.height / 2.0)
    }

    /// The column in `row` whose middle is nearest `x`.
    fn column(&self, x: f32, row: i32) -> i32 {
        ((x - self.shift(row)) / self.width - 0.5).round() as i32
    }

    /// How far a point is from a cell's middle, by its shape: 1 on its edge,
    /// less inside. Hexagons, squares and bricks, which are the same shape
    /// round every middle.
    fn reach(&self, cell: Cell, (x, y): (f32, f32)) -> f32 {
        let (cx, cy) = self.center(cell);
        let (dx, dy) = ((x - cx).abs(), (y - cy).abs());
        let across = dx / (self.width / 2.0);
        match self.shape {
            Shape::Hexagons => across.max((dy + self.height * dx / (2.0 * self.width)) / (self.height / 2.0)),
            _ => across.max(dy / (self.height / 2.0)),
        }
    }

    /// The cell a world point is in.
    pub fn at(&self, (x, y): (f32, f32)) -> Cell {
        if let Some(spiral) = self.spiral() {
            return spiral.at((x, y));
        }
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
        if let Some(spiral) = self.spiral() {
            return spiral.under(b);
        }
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

    /// The cells a topic takes, by its boxes ([`Topic::boxes`]): those any
    /// box reaches into, the margin round it — so a box as near a cell's edge
    /// as that takes the next cell too, drawn and tidied alike.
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

    /// The cells across a side from one. A hexagon's or a brick's six: the
    /// one beside it either way, and two in each of the rows above and below,
    /// shifted half a cell from its own — each across one of its sides, in
    /// the order [`Cells::corners`] goes round them: up right, right, down
    /// right, down left, left, up left. A square's four, up, right, down and
    /// left. Along a spiral, as many as it has ([`spiral`]).
    pub fn neighbours(&self, (col, row): Cell) -> Vec<Cell> {
        if let Some(spiral) = self.spiral() {
            return spiral.neighbours((col, row));
        }
        if self.shape == Shape::Squares {
            return vec![(col, row - 1), (col + 1, row), (col, row + 1), (col - 1, row)];
        }
        let (x, _) = self.center((col, row));
        let half = self.width / 2.0;
        vec![
            (self.column(x + half, row - 1), row - 1),
            (col + 1, row),
            (self.column(x + half, row + 1), row + 1),
            (self.column(x - half, row + 1), row + 1),
            (col - 1, row),
            (self.column(x - half, row - 1), row - 1),
        ]
    }

    /// A cell's corners, clockwise on screen: a hexagon's six from its top
    /// point, a brick's from the middle of its top, where the two above it
    /// meet, and a square's four from its top left.
    pub fn corners(&self, cell: Cell) -> Vec<(f32, f32)> {
        self.polygon(cell).into_iter().map(|(_, at)| at).collect()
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

    /// The taken cells, shape by shape: each topic's cells, and those of
    /// topics sharing a cell together, a cell being drawn once.
    pub fn regions(&self, claimed: &[Vec<Bounds>]) -> Vec<Vec<Cell>> {
        let mut by_shape: HashMap<usize, Vec<Cell>> = HashMap::new();
        for (cell, shape) in self.shapes(claimed) {
            by_shape.entry(shape).or_default().push(cell);
        }
        let mut regions: Vec<Vec<Cell>> = by_shape
            .into_values()
            .map(|mut cells| {
                cells.sort_unstable();
                cells
            })
            .collect();
        regions.sort();
        regions
    }

    /// A region's outline, `padding` in from its edge all round: a loop of
    /// points round each piece of it and each hole in it, clockwise, so the
    /// region is on its right. Its cells' room and the room between them,
    /// one shape.
    pub fn outline(&self, region: &[Cell], padding: f32) -> Vec<Vec<(f32, f32)>> {
        let cells: HashSet<Cell> = region.iter().copied().collect();
        // Every side of every cell, run clockwise round it; a side two of the
        // region's cells share is run once each way, and is inside it. Traced
        // by its corners' keys, not their places: worked out in world units
        // from each cell's own middle, the same corner came out a hair apart
        // from one cell to the next, now and then across a rounding, and the
        // trace stopped short there — the shape closed by a straight line.
        let mut sides: HashSet<(Corner, Corner)> = HashSet::new();
        let mut place: HashMap<Corner, (f32, f32)> = HashMap::new();
        for &cell in &cells {
            let corners = self.polygon(cell);
            for i in 0..corners.len() {
                let (a, b) = (corners[i].0, corners[(i + 1) % corners.len()].0);
                place.insert(a, corners[i].1);
                if !sides.remove(&(b, a)) {
                    sides.insert((a, b));
                }
            }
        }
        let mut next: HashMap<Corner, Vec<Corner>> = HashMap::new();
        for &(a, b) in &sides {
            next.entry(a).or_default().push(b);
        }
        // Squares can meet at a corner only: two sides leave it, and a loop
        // comes back through it. Each loop is started where only one side
        // leaves, and at a corner two do, takes the one turning furthest
        // right — round the cell it came along, so two cells that only touch
        // are two loops.
        let mut starts: Vec<Corner> = next.keys().copied().collect();
        starts.sort_unstable_by_key(|corner| (next[corner].len(), *corner));
        let mut loops = Vec::new();
        for start in starts {
            while next.get(&start).is_some_and(|ways| !ways.is_empty()) {
                let mut points = vec![place[&start]];
                let (mut from, mut at) = (start, start);
                loop {
                    let ways = next.get_mut(&at).expect("a side leaves every corner reached");
                    let turn = |to: &Corner| {
                        let (p, c, q) = (place[&from], place[&at], place[to]);
                        let (d, e) = ((c.0 - p.0, c.1 - p.1), (q.0 - c.0, q.1 - c.1));
                        (d.0 * e.1 - d.1 * e.0).atan2(d.0 * e.0 + d.1 * e.1)
                    };
                    let way = if ways.len() == 1 {
                        0
                    } else {
                        (0..ways.len()).max_by(|&i, &j| turn(&ways[i]).total_cmp(&turn(&ways[j]))).expect("ways")
                    };
                    let to = ways.swap_remove(way);
                    (from, at) = (at, to);
                    if at == start {
                        break;
                    }
                    points.push(place[&at]);
                }
                loops.push(pad(&straightened(points, self.width * 1e-4), padding));
            }
        }
        loops
    }

    /// A cell's corners, each by its key and its place, clockwise on screen
    /// — the cell on the right of each side. Hexagons' and bricks' keys are
    /// on the lattice their corners sit on — half a cell across, and a
    /// quarter of a hexagon or a whole brick down — squares' on theirs.
    fn polygon(&self, (col, row): Cell) -> Vec<(Corner, (f32, f32))> {
        let (col, row) = (i64::from(col), i64::from(row));
        let (keys, scale): (Vec<Corner>, (f32, f32)) = match self.shape {
            Shape::Spiral => return Spiral::new(self.width).polygon((col as i32, row as i32)),
            Shape::Hexagons => {
                let (x, y) = (2 * col + 1 + row.rem_euclid(2), 3 * row + 2);
                let keys = vec![(x, y - 2), (x + 1, y - 1), (x + 1, y + 1), (x, y + 2), (x - 1, y + 1), (x - 1, y - 1)];
                (keys, (self.width / 2.0, self.height / 4.0))
            }
            Shape::Bricks => {
                let x = 2 * col + 1 + row.rem_euclid(2);
                let keys = vec![(x, row), (x + 1, row), (x + 1, row + 1), (x, row + 1), (x - 1, row + 1), (x - 1, row)];
                (keys, (self.width / 2.0, self.height))
            }
            Shape::Squares => {
                let keys = vec![(col, row), (col + 1, row), (col + 1, row + 1), (col, row + 1)];
                (keys, (self.width, self.height))
            }
        };
        keys.into_iter().map(|(x, y)| ((x, y), (x as f32 * scale.0, y as f32 * scale.1))).collect()
    }

    /// The vacant cell whose middle is nearest a world point.
    pub fn nearest_vacant(&self, point: (f32, f32), taken: &HashSet<Cell>) -> Cell {
        self.nearest(point, |cell| !taken.contains(&cell)).unwrap_or_else(|| self.at(point))
    }

    /// The cell nearest `point`, middle to point, that `fits`. Looks in a
    /// widening patch of cells, and takes the best in one only once nothing
    /// outside it could be nearer.
    fn nearest(&self, point: (f32, f32), mut fits: impl FnMut(Cell) -> bool) -> Option<Cell> {
        if self.shape == Shape::Spiral {
            return self.nearest_along(point, fits);
        }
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

    /// [`Cells::nearest`] along a spiral, whose cells have no rows to look
    /// across: out from the point's own cell, cell by cell, the nearest of
    /// those found next to the ones looked at first.
    fn nearest_along(&self, point: (f32, f32), mut fits: impl FnMut(Cell) -> bool) -> Option<Cell> {
        let start = self.at(point);
        // Distances are never less than nothing, so their bits sort as they do.
        let key = |cell: Cell| Reverse((distance(self.center(cell), point).to_bits(), cell));
        let mut queue = BinaryHeap::from([key(start)]);
        let mut seen: HashSet<Cell> = HashSet::from([start]);
        for _ in 0..SPIRAL_REACH {
            let Reverse((_, cell)) = queue.pop()?;
            if fits(cell) {
                return Some(cell);
            }
            for next in self.neighbours(cell) {
                if seen.insert(next) {
                    queue.push(key(next));
                }
            }
        }
        None
    }

    /// Where a topic sits best among the cells, by its cards: as an offset
    /// of their middle from a cell's, and how many cells they take there.
    /// The fewest they can — one, in a cell's middle, for what fits one;
    /// across two in a row for what's wider, two on a slant for what's
    /// taller — and of the places that take that few, the one most in the
    /// middle of the cells taken. A grid's squares seat it in their top-left
    /// corner instead, a margin in from both sides: lined up with a corner,
    /// it takes as few as it can too, and clusters in a grid line up as a
    /// page's do.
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
        // A spiral's cells aren't one shape laid again and again: a topic
        // sits in the middle of one, and takes what it takes there.
        if self.shape == Shape::Spiral {
            let (cx, cy) = self.center(SPIRAL_SEAT);
            return ((0.0, 0.0), self.claim(&shifted(cards, (cx - x, cy - y))).len());
        }
        if self.shape == Shape::Squares {
            // Its box's corner the margin in from its cell's, and a little
            // more, as a seat on a cell's very edge is: moved to whole
            // units, a card there tipped over it. Half a unit at least,
            // which is what that can take back — at a sketch's scale, more
            // than its share of the margin.
            let (_, (w, h)) = middle_of(cards);
            let inset = self.margin() + (self.margin() * SLACK).max(0.5);
            let offset = (inset + w / 2.0 - self.width / 2.0, inset + h / 2.0 - self.height / 2.0);
            let (cx, cy) = self.center((0, 0));
            return (offset, self.claim(&shifted(cards, (cx + offset.0 - x, cy + offset.1 - y))).len());
        }
        let middle = self.center((0, 0));
        let mut best: Option<(usize, f32, f32, (f32, f32))> = None;
        for i in 0..steps {
            for j in 0..steps {
                let (a, b) = (i as f32 / steps as f32, j as f32 / steps as f32);
                // Across one cell and down a row, the way the pattern repeats.
                let mut offset = (a * self.width + b * self.shift(1), b * self.pitch());
                // Of an offset and the same one a cell to its left, the
                // nearer the middle: a tie is broken toward where it was.
                if offset.0 > self.width / 2.0 {
                    offset.0 -= self.width;
                }
                let at = (middle.0 + offset.0, middle.1 + offset.1);
                // With a little more margin than a claim's, so a seat on a
                // cell's very edge isn't taken: moved to whole units — and
                // saved, which rounds again — a card there tipped over it.
                let cells = self.claim_by(&shifted(cards, (at.0 - x, at.1 - y)), self.margin() * (1.0 + SLACK));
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
    ///
    /// A topic over cells no other topic is over, nor anything fixed, stays
    /// among them: where it was put is what it's meant to be near, and a
    /// tidy only centres it in them, the nearest way ([`Cells::in_place`]).
    /// Seated wherever it took fewest cells, a topic moved a whole cell to
    /// save one, and seated in as few of its own, half a cell. Topics that
    /// crowd the same cells are seated apart round those, each in as few as
    /// it takes.
    pub fn tidy(&self, topics: &[Vec<Bounds>], fixed: &[Bounds]) -> Vec<(f32, f32)> {
        let (placed, _) = self.settle(topics, fixed, true);
        self.offsets(topics.len(), &placed)
    }

    /// Where gathering moves each topic: tidied first, then drawn toward
    /// `center` a cell at a time — each, nearest first, to the neighbouring
    /// cell that brings it closest, while one's free — till none can come
    /// any closer. Stepping, not placing nearest first, so the board keeps
    /// its arrangement: what was on the left stays on the left, and what was
    /// in the middle in the middle, with the room between them gone.
    pub fn gather(&self, topics: &[Vec<Bounds>], fixed: &[Bounds], center: (f32, f32)) -> Vec<(f32, f32)> {
        // Seated in as few cells as each takes anywhere, not kept where it
        // was: gathering is for closing the room between them.
        let (mut placed, fixed_cells) = self.settle(topics, fixed, false);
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
    /// the cells what's fixed takes. With `keep`, one over cells nothing
    /// else is over is settled among them instead, before the rest
    /// ([`Cells::in_place`]).
    fn settle(&self, topics: &[Vec<Bounds>], fixed: &[Bounds], keep: bool) -> (Vec<Placed>, HashSet<Cell>) {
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
                Placed { cards, members, middle, seat, anchor: None, kept: None }
            })
            .collect();
        let mut order: Vec<usize> = (0..placed.len()).collect();
        let area = |cards: &[Bounds]| {
            let (_, (w, h)) = middle_of(cards);
            w * h
        };
        order.sort_by(|&a, &b| area(&placed[b].cards).total_cmp(&area(&placed[a].cards)).then(a.cmp(&b)));
        // Kept, first: each over cells no other is over, nor anything fixed,
        // centred in them. Where they crowd the same cells, they're what the
        // tidy is for, and are seated apart round those kept, as few cells
        // each as they take: kept in place, the first of a crowd took the
        // cells it was over, more than its fewest, and pushed the rest off
        // more than a cell.
        if keep {
            let mut over: HashMap<Cell, usize> = HashMap::new();
            let here: Vec<Vec<Cell>> = placed.iter().map(|p| self.claim(&p.cards)).collect();
            for cell in here.iter().flatten() {
                *over.entry(*cell).or_default() += 1;
            }
            for &g in &order {
                if here[g].iter().any(|c| over[c] > 1 || fixed_cells.contains(c)) {
                    continue;
                }
                if let Some(shift) = self.in_place(&placed[g], &taken) {
                    taken.extend(self.claim(&shifted(&placed[g].cards, shift)));
                    placed[g].kept = Some(shift);
                }
            }
        }
        for g in order {
            let p = &placed[g];
            if p.kept.is_some() {
                continue;
            }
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

    /// Where a group settles among the cells it's over, none of them taken:
    /// how far it moves, in whole units. Of the places it could go — centred
    /// on any of those cells, or between any few of them, or in its seat
    /// from any of them, or left where it is (a grid's: in a cell's top-left
    /// corner) — those taking none but cells it's over already, and none
    /// taken; of those, the nearest that's in the middle of the cells it
    /// takes there, or failing one, the most in their middle, then the
    /// nearest. How many cells it takes isn't asked: put across two, it's
    /// centred on the two, not moved half a cell to take one — what it was
    /// put by is where it's meant to be. Nothing when what it's over is
    /// taken, so that it has to go somewhere else.
    fn in_place(&self, p: &Placed, taken: &HashSet<Cell>) -> Option<(f32, f32)> {
        let here = self.claim(&p.cards);
        let over: HashSet<Cell> = here.iter().copied().collect();
        let mut best: Option<(bool, f32, f32, (f32, f32))> = None;
        let mut consider = |at: (f32, f32)| {
            let shift = ((at.0 - p.middle.0).round(), (at.1 - p.middle.1).round());
            let cells = self.claim(&shifted(&p.cards, shift));
            if cells.is_empty() || !cells.iter().all(|c| over.contains(c) && !taken.contains(c)) {
                return;
            }
            // A grid seats in a corner, not a middle. Measured from where it's
            // aimed, not where whole units put it: a place centred on its
            // cells then ties with another exactly, and the nearer wins —
            // rounded, a few tenths of a unit chose between them, and a
            // topic went to the far one of the cells it was over.
            let off_middle = if self.shape == Shape::Squares {
                0.0
            } else {
                let n = cells.len() as f32;
                let mean = cells.iter().map(|&c| self.center(c)).fold((0.0, 0.0), |m, c| (m.0 + c.0 / n, m.1 + c.1 / n));
                distance(at, mean)
            };
            let moved = shift.0.hypot(shift.1);
            // In the middle of its cells, as near as a rounding — and then
            // nearer; or more in their middle, then nearer. Spelled out, as
            // a tuple's `<` against tolerances taken off the best never got
            // as far as nearer, and the first of a tie won.
            let centred = off_middle <= 0.5;
            let better = best.is_none_or(|(was_centred, off, far, _)| match (centred, was_centred) {
                (true, false) => true,
                (false, true) => false,
                (true, true) => moved < far,
                (false, false) if (off_middle - off).abs() > 0.5 => off_middle < off,
                (false, false) => moved < far,
            });
            if better {
                best = Some((centred, off_middle, moved, shift));
            }
        };
        if self.shape == Shape::Squares {
            for &cell in &here {
                let (x, y) = self.center(cell);
                consider((x + p.seat.0, y + p.seat.1));
            }
        } else {
            consider(p.middle);
            // Its seat — where it takes fewest cells, in their middle — from
            // each cell it's over and those round them, where that keeps to
            // them: a tall topic's is on a slant, the middle of no few of
            // its cells.
            let mut anchors: Vec<Cell> = here.iter().flat_map(|&c| std::iter::once(c).chain(self.neighbours(c))).collect();
            anchors.sort_unstable();
            anchors.dedup();
            for anchor in anchors {
                let (x, y) = self.center(anchor);
                consider((x + p.seat.0, y + p.seat.1));
            }
            // The middle of each few of its cells; past eight, of each one
            // and of all of them, which a topic that large has to choose
            // from all the same.
            let subsets: Vec<Vec<Cell>> = if here.len() <= 8 {
                (1..1u32 << here.len()).map(|mask| here.iter().enumerate().filter(|(i, _)| mask >> i & 1 == 1).map(|(_, &c)| c).collect()).collect()
            } else {
                here.iter().map(|&c| vec![c]).chain(std::iter::once(here.clone())).collect()
            };
            for cells in subsets {
                let n = cells.len() as f32;
                consider(cells.iter().map(|&c| self.center(c)).fold((0.0, 0.0), |m, c| (m.0 + c.0 / n, m.1 + c.1 / n)));
            }
        }
        best.map(|(_, _, _, shift)| shift)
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
            if let Some(offset) = p.kept.or_else(|| p.anchor.map(|anchor| self.move_to(p, anchor))) {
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
/// cell's middle, and the cell it's seated from, once it has one — or, kept
/// among the cells it was over, how far it moves there.
struct Placed {
    cards: Vec<Bounds>,
    members: Vec<usize>,
    middle: (f32, f32),
    seat: (f32, f32),
    anchor: Option<Cell>,
    kept: Option<(f32, f32)>,
}

/// A topic: cards that belong together, and the frames round them.
#[derive(Debug, Clone, PartialEq)]
pub struct Topic {
    /// Its cards' and frames' union, with semantic zoom's margin round the
    /// cards.
    pub bounds: Bounds,
    /// Node indices, frames included.
    pub members: Vec<usize>,
    /// What it takes cells by: each of its clusters' boxes as the cluster
    /// view draws them — its cards' union, with semantic zoom's margin — and
    /// each of its frames. The cells only show at the cluster view, where
    /// the box is what's there: taken by its cards instead, a cluster whose
    /// box reached past them, into a cell none of them did, was left half on
    /// open board, and a tidy could seat another cluster there. A box, not
    /// the topic's whole union, so clusters a link joins, far apart, don't
    /// take the board between them.
    pub boxes: Vec<Bounds>,
    /// The clusters it's made of, semantic zoom's, each as its cards.
    pub clusters: Vec<Vec<usize>>,
}

impl Topic {
    /// Whether `selected` holds one of its clusters whole — as selecting a
    /// cluster at the cluster view selects it, and rings it. A card alone
    /// isn't its cluster, unless it's all of it.
    pub fn chosen(&self, selected: &HashSet<usize>) -> bool {
        self.clusters.iter().any(|cluster| !cluster.is_empty() && cluster.iter().all(|m| selected.contains(m)))
    }
}

/// The board's topics, and the frames that hold no card.
#[derive(Debug, Clone, Default)]
pub struct Topics {
    pub topics: Vec<Topic>,
    pub empty_frames: Vec<usize>,
}

impl Topics {
    /// What takes cells: each topic's boxes, and each empty frame — a topic
    /// someone drew a line round, not yet written.
    pub fn claimed(&self, nodes: &[CanvasNode]) -> Vec<Vec<Bounds>> {
        self.topics
            .iter()
            .map(|t| t.boxes.clone())
            .chain(self.empty_frames.iter().map(|&f| vec![node_bounds(&nodes[f])]))
            .collect()
    }
}

/// The board's topics: semantic zoom's clusters, with those a link joins
/// made one, and those a frame holds cards of made one.
pub fn topics(nodes: &[CanvasNode], edges: &[CanvasEdge]) -> Topics {
    let grouping = cluster::group(nodes, edges);
    topics_of(nodes, grouping.groups.iter().map(|group| (group.bounds, group.members.as_slice())), &grouping.links)
}

/// The board's topics from semantic zoom's clusters grouped already — each
/// as its bounds and its cards, and the links between them — as [`topics`]
/// makes them from grouping the board afresh. Grouping is nearly all that
/// drawing the cells costs, and they're drawn on every frame of a pan or a
/// zoom at the clusters' zoom: grouped each time, 1.3 ms at 800 cards and
/// 5.6 at 2000, of 1.5 and 6.0 in all. So the board draws them from the
/// clusters it has, for 0.24 and 0.56 (release, Apple silicon). Those can
/// trail an edit by a background pass, and a card they name that's gone
/// since is passed over.
pub fn topics_of<'a>(
    nodes: &[CanvasNode],
    groups: impl IntoIterator<Item = (Bounds, &'a [usize])>,
    links: &[cluster::Link],
) -> Topics {
    let groups: Vec<(Bounds, Vec<usize>)> = groups
        .into_iter()
        .map(|(bounds, members)| (bounds, members.iter().copied().filter(|&m| m < nodes.len()).collect()))
        .collect();
    let mut parent: Vec<usize> = (0..groups.len()).collect();
    for link in links.iter().filter(|link| link.from < groups.len() && link.to < groups.len()) {
        let (a, b) = (root(&mut parent, link.from), root(&mut parent, link.to));
        parent[b] = a;
    }
    let mut group_of: HashMap<usize, usize> = HashMap::new();
    for (g, (_, members)) in groups.iter().enumerate() {
        for &m in members {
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
    let mut topic_of_group = Vec::with_capacity(groups.len());
    for (g, (bounds, members)) in groups.into_iter().enumerate() {
        let r = root(&mut parent, g);
        let t = *index.entry(r).or_insert_with(|| {
            topics.push(Topic { bounds, members: Vec::new(), boxes: Vec::new(), clusters: Vec::new() });
            topics.len() - 1
        });
        topics[t].bounds = union(topics[t].bounds, bounds);
        topics[t].members.extend(&members);
        topics[t].clusters.push(members);
        topic_of_group.push(t);
    }
    for (frame, g) in framed {
        let t = topic_of_group[g];
        topics[t].bounds = union(topics[t].bounds, node_bounds(&nodes[frame]));
        topics[t].members.push(frame);
    }
    // Each cluster's box from where its cards are now, as semantic zoom
    // draws it: the clusters handed in can trail a move by a background pass.
    for topic in &mut topics {
        let clusters = topic.clusters.iter().filter(|members| !members.is_empty()).map(|members| {
            let (x, y, w, h) = box_of(&members.iter().map(|&m| node_bounds(&nodes[m])).collect::<Vec<_>>());
            inflate((x, y, w, h), cluster::MARGIN)
        });
        let frames = topic.members.iter().filter(|&&m| nodes[m].is_group()).map(|&m| node_bounds(&nodes[m]));
        topic.boxes = clusters.chain(frames).collect();
    }
    Topics { topics, empty_frames }
}

/// A loop of corners without those that turn no corner — a brick's top,
/// where the two above it meet, is one straight side — nor those on top of
/// the corner before: a spiral's corners can come within a rounding.
fn straightened(points: Vec<(f32, f32)>, close: f32) -> Vec<(f32, f32)> {
    let mut points = points;
    points.dedup_by(|b, a| distance(*a, *b) <= close);
    while points.len() > 3 && distance(points[0], points[points.len() - 1]) <= close {
        points.pop();
    }
    let n = points.len();
    if n <= 3 {
        return points;
    }
    (0..n)
        .filter(|&i| {
            let (p, c, q) = (points[(i + n - 1) % n], points[i], points[(i + 1) % n]);
            let (d, e) = ((c.0 - p.0, c.1 - p.1), (q.0 - c.0, q.1 - c.1));
            let cross = d.0 * e.1 - d.1 * e.0;
            cross.abs() > 1e-6 * d.0.hypot(d.1) * e.0.hypot(e.1) || d.0 * e.0 + d.1 * e.1 < 0.0
        })
        .map(|i| points[i])
        .collect()
}

/// A loop moved `padding` in, to its right: each corner in along both its
/// sides.
fn pad(points: &[(f32, f32)], padding: f32) -> Vec<(f32, f32)> {
    let n = points.len();
    let inward = |a: (f32, f32), b: (f32, f32)| {
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let length = dx.hypot(dy).max(f32::EPSILON);
        (-dy / length, dx / length)
    };
    (0..n)
        .map(|i| {
            let (p, c, q) = (points[(i + n - 1) % n], points[i], points[(i + 1) % n]);
            let (a, b) = (inward(p, c), inward(c, q));
            let scale = padding / (1.0 + a.0 * b.0 + a.1 * b.1).max(0.1);
            (c.0 + (a.0 + b.0) * scale, c.1 + (a.1 + b.1) * scale)
        })
        .collect()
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
    fn a_cells_outline_is_its_hexagon_padded_in() {
        let grid = grid();
        let outline = grid.outline(&[(1, 1)], 40.0);
        assert_eq!(outline.len(), 1);
        assert_eq!(outline[0].len(), 6);
        let middle = grid.center((1, 1));
        // A corner padded in by 40 along both sides sits 40 / cos 30° nearer.
        let corner = grid.height / 2.0;
        for &p in &outline[0] {
            assert!((distance(p, middle) - (corner - 40.0 / (3f32.sqrt() / 2.0))).abs() < 0.5, "{p:?}");
        }
    }

    #[test]
    fn cells_side_by_side_are_one_outline_and_a_ring_has_a_hole() {
        let grid = grid();
        // Two in a row: ten corners, the two where they meet turned inward.
        let pair = grid.outline(&[(0, 0), (1, 0)], 20.0);
        assert_eq!(pair.len(), 1);
        assert_eq!(pair[0].len(), 10, "{pair:?}");
        let ring: Vec<Cell> = grid.neighbours((0, 0)).to_vec();
        assert_eq!(grid.outline(&ring, 20.0).len(), 2);
        let regions = grid.regions(&[vec![(1400.0, grid.center((0, 0)).1, 400.0, 100.0)], vec![(9000.0, 500.0, 100.0, 100.0)]]);
        assert_eq!(regions.len(), 2);
        assert!(regions.contains(&vec![(0, 0), (1, 0)]), "{regions:?}");
    }

    /// However the cells lie, and wherever on the board, every side of a
    /// region's edge is traced, the trace closing on itself. Traced in world
    /// units, eleven in nine hundred of these stopped short.
    #[test]
    fn every_regions_outline_closes() {
        let mut seed: u64 = 0x1234_5678;
        let mut random = move |n: i32| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as i32
        };
        for width in [800.0, 1600.0, 3200.0] {
            let grid = Cells::new(width);
            for _ in 0..300 {
                let mut cells: Vec<Cell> = vec![(random(4000) - 2000, random(4000) - 2000)];
                for _ in 0..random(8) {
                    let base = cells[random(cells.len() as i32) as usize];
                    cells.push(grid.neighbours(base)[random(6) as usize]);
                }
                cells.sort();
                cells.dedup();
                let set: HashSet<Cell> = cells.iter().copied().collect();
                let sides: usize =
                    cells.iter().map(|&c| grid.neighbours(c).iter().filter(|n| !set.contains(n)).count()).sum();
                let traced: usize = grid.outline(&cells, 0.0).iter().map(|l| l.len()).sum();
                assert_eq!(traced, sides, "{cells:?} at {width}");
            }
        }
    }

    const SHAPES: [Shape; 4] = [Shape::Hexagons, Shape::Squares, Shape::Bricks, Shape::Spiral];

    /// Some cells of a grid to check: a patch round the origin, and along a
    /// spiral its first few turns and some further out.
    fn some_cells(grid: &Cells) -> Vec<Cell> {
        if grid.shape == Shape::Spiral {
            (0..120).chain(400..440).map(|n| (n, 0)).collect()
        } else {
            (-4..4).flat_map(|col| (-4..4).map(move |row| (col, row))).collect()
        }
    }

    /// Whether a point is inside a loop of corners, or on its edge.
    fn inside(corners: &[(f32, f32)], (x, y): (f32, f32), slack: f32) -> bool {
        let n = corners.len();
        let on_edge = (0..n).any(|i| {
            let (a, b) = (corners[i], corners[(i + 1) % n]);
            let (dx, dy) = (b.0 - a.0, b.1 - a.1);
            let t = (((x - a.0) * dx + (y - a.1) * dy) / (dx * dx + dy * dy).max(f32::EPSILON)).clamp(0.0, 1.0);
            distance((x, y), (a.0 + dx * t, a.1 + dy * t)) <= slack
        });
        let mut crossings = 0;
        for i in 0..n {
            let (a, b) = (corners[i], corners[(i + 1) % n]);
            if (a.1 > y) != (b.1 > y) && x < a.0 + (y - a.1) / (b.1 - a.1) * (b.0 - a.0) {
                crossings += 1;
            }
        }
        on_edge || crossings % 2 == 1
    }

    /// Every cell of every shape runs clockwise, and each of its sides is a
    /// neighbour's too, the other way round, by the same corners' keys —
    /// which is what lets an outline be traced through them.
    #[test]
    fn every_shapes_cells_share_their_sides_by_their_corners() {
        for shape in SHAPES {
            let grid = Cells::shaped(1600.0, shape);
            for cell in some_cells(&grid) {
                let corners = grid.polygon(cell);
                let places: Vec<(f32, f32)> = corners.iter().map(|&(_, at)| at).collect();
                assert!(spiral::area(&places) > 0.0, "{shape:?} {cell:?} runs anticlockwise");
                let neighbours = grid.neighbours(cell);
                for i in 0..corners.len() {
                    let (a, b) = (corners[i].0, corners[(i + 1) % corners.len()].0);
                    let across: Vec<Cell> = neighbours
                        .iter()
                        .copied()
                        .filter(|&n| {
                            let theirs = grid.polygon(n);
                            (0..theirs.len()).any(|j| theirs[j].0 == b && theirs[(j + 1) % theirs.len()].0 == a)
                        })
                        .collect();
                    assert_eq!(across.len(), 1, "{shape:?} {cell:?}, side {i}: {across:?}");
                }
            }
        }
    }

    /// Every point is in the cell `at` says, and in no neighbour of it —
    /// along a spiral, as near as its corners follow the curve: a sixth of
    /// a cell's piece of it sags a few units inside.
    #[test]
    fn every_shape_tiles_the_board() {
        for shape in SHAPES {
            let grid = Cells::shaped(1600.0, shape);
            let slack = if shape == Shape::Spiral { 16.0 } else { 0.5 };
            for i in 0..600 {
                let p = ((i * 137 % 9000) as f32 - 4500.0, (i * 211 % 8000) as f32 - 4000.0);
                let cell = grid.at(p);
                assert!(inside(&grid.corners(cell), p, slack), "{shape:?}: {p:?} not in {cell:?}");
                // Inside none of the others, but where it's on their edge.
                for other in grid.neighbours(cell) {
                    let corners = grid.corners(other);
                    let near_edge = (0..corners.len()).any(|j| {
                        let (a, b) = (corners[j], corners[(j + 1) % corners.len()]);
                        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
                        let t = (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
                        distance(p, (a.0 + dx * t, a.1 + dy * t)) <= slack
                    });
                    assert!(near_edge || !inside(&corners, p, 0.0), "{shape:?}: {p:?} in {other:?} too");
                }
                assert_eq!(grid.at(grid.center(cell)), cell, "{shape:?}: {cell:?}'s middle is in it");
            }
        }
    }

    /// A spiral's cells are a square cell's area, and its middle what's
    /// inside the band's first turn, about two.
    #[test]
    fn a_spirals_cells_are_a_squares_area() {
        use std::f64::consts::PI;
        let grid = Cells::shaped(1000.0, Shape::Spiral);
        let area = |cell: Cell| spiral::area(&grid.corners(cell)) / 1e6;
        let start = spiral::START;
        let middle = (((start + 2.0 * PI).powi(3) - start.powi(3)) / (24.0 * PI * PI)) as f32;
        assert!((area((0, 0)) - middle).abs() < 0.02, "{} for {middle}", area((0, 0)));
        for n in [1, 2, 5, 40, 400] {
            assert!((area((n, 0)) - 1.0).abs() < 0.02, "cell {n}: {}", area((n, 0)));
        }
    }

    /// However the cells lie, of whatever shape, a region's outline covers
    /// its cells and nothing else: its loops' areas, holes taken away, are
    /// its cells'. Two squares meeting at a corner only are two loops.
    #[test]
    fn every_shapes_outline_covers_its_cells() {
        let mut seed: u64 = 0x9e37_79b9;
        let mut random = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        for shape in SHAPES {
            let grid = Cells::shaped(1600.0, shape);
            let pool = some_cells(&grid);
            for _ in 0..150 {
                let mut cells: Vec<Cell> = vec![pool[random(pool.len())]];
                for _ in 0..random(10) {
                    let base = cells[random(cells.len())];
                    let neighbours = grid.neighbours(base);
                    cells.push(neighbours[random(neighbours.len())]);
                }
                cells.sort();
                cells.dedup();
                let want: f32 = cells.iter().map(|&c| spiral::area(&grid.corners(c))).sum();
                let traced: f32 = grid.outline(&cells, 0.0).iter().map(|l| spiral::area(l)).sum();
                assert!((traced - want).abs() < want * 1e-3, "{shape:?} {cells:?}: {traced} for {want}");
            }
        }
        let squares = Cells::shaped(1600.0, Shape::Squares);
        assert_eq!(squares.outline(&[(0, 0), (1, 1)], 10.0).len(), 2, "two squares on a corner");
        let bricks = Cells::shaped(1600.0, Shape::Bricks);
        assert_eq!(bricks.outline(&[(0, 0)], 10.0)[0].len(), 4, "a brick is four straight sides");
    }

    /// Tidied, on every shape, topics stand apart in cells of their own, and
    /// one in the middle of a cell it fits stays there.
    #[test]
    fn every_shape_tidies() {
        for shape in SHAPES {
            let grid = Cells::shaped(1600.0, shape);
            let topics: Vec<Vec<Bounds>> = (0..10)
                .map(|i| {
                    let i = i as f32;
                    vec![(i * 900.0 % 4000.0 - 2000.0, (i / 3.0).floor() * 700.0 - 1000.0, 300.0 + i * 60.0, 150.0 + i * 30.0)]
                })
                .collect();
            let offsets = grid.tidy(&topics, &[]);
            let groups = grid.join(&topics);
            let placed: Vec<Vec<Bounds>> =
                groups.iter().map(|(cards, members)| shifted(cards, offsets[members[0]])).collect();
            for (i, a) in placed.iter().enumerate() {
                for b in &placed[i + 1..] {
                    assert!(gap(box_of(a), box_of(b)) >= grid.margin() - 1.0, "{shape:?}: {a:?} and {b:?} too close");
                    let (ca, cb): (HashSet<Cell>, HashSet<Cell>) =
                        (grid.claim(a).into_iter().collect(), grid.claim(b).into_iter().collect());
                    assert!(ca.is_disjoint(&cb), "{shape:?}: {a:?} and {b:?} share a cell");
                }
            }
            let cell = grid.at((5000.0, 5000.0));
            let (cx, cy) = grid.center(cell);
            let small = (cx - 150.0, cy - 80.0, 300.0, 160.0);
            let [offset] = grid.tidy(&[vec![small]], &[])[..] else { panic!() };
            if shape == Shape::Squares {
                // To its own cell's top-left corner.
                let (x, y, _, _) = moved(small, offset);
                let inset = grid.margin() + 2.0;
                let corner = (cx - grid.width / 2.0 + inset, cy - grid.height / 2.0 + inset);
                assert!(distance((x, y), corner) < 1.0, "{offset:?}");
                assert_eq!(grid.claim(&[moved(small, offset)]), vec![cell]);
            } else {
                assert_eq!(offset, (0.0, 0.0), "{shape:?}: a topic in its cell's middle moved");
            }
        }
    }

    /// In a grid, a topic wider and taller than a square is seated in its
    /// cells' top-left corner too, in as few as it fits: two by two.
    #[test]
    fn a_grid_seats_a_topic_in_its_cells_top_left() {
        let grid = Cells::shaped(1600.0, Shape::Squares);
        let big = (5100.0, 5300.0, 2000.0, 1700.0);
        let [offset] = grid.tidy(&[vec![big]], &[])[..] else { panic!() };
        let (x, y, w, h) = moved(big, offset);
        let inset = grid.margin() + 2.0;
        let corner = grid.at((x, y));
        let (cx, cy) = grid.center(corner);
        assert!(distance((x, y), (cx - 800.0 + inset, cy - 800.0 + inset)) < 1.0, "{:?}", (x, y));
        assert_eq!(grid.claim(&[(x, y, w, h)]).len(), 4);
    }

    /// Wherever a topic is left by hand, on every shape, a tidy settles it
    /// among the cells it's over — never a whole cell off to save one — in
    /// no more of them than it was.
    #[test]
    fn a_tidy_keeps_a_topic_among_the_cells_it_is_over() {
        let mut seed: u64 = 99;
        let mut random = move |n: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % u64::from(n)) as f32
        };
        for shape in SHAPES {
            let grid = Cells::shaped(1600.0, shape);
            for _ in 0..200 {
                let b = (random(20_000) - 10_000.0, random(20_000) - 10_000.0, 100.0 + random(3500), 60.0 + random(2500));
                let [offset] = grid.tidy(&[vec![b]], &[])[..] else { panic!() };
                let (before, after) = (grid.claim(&[b]), grid.claim(&[moved(b, offset)]));
                assert!(after.iter().all(|c| before.contains(c)), "{shape:?} {b:?}: {before:?} to {after:?}");
                assert!(after.len() <= before.len());
            }
        }
        // Left across the side between two cells, it fits either alone,
        // and is centred on the side between them — a step away — not moved
        // half a cell into one of them to take one fewer.
        let grid = grid();
        let (cx, cy) = grid.center((0, 0));
        let b = (cx - 1000.0, cy - 150.0, 600.0, 300.0);
        assert_eq!(grid.claim(&[b]), vec![(-1, 0), (0, 0)]);
        let [offset] = grid.tidy(&[vec![b]], &[])[..] else { panic!() };
        assert_eq!(offset, (-100.0, 0.0));
        assert_eq!(grid.claim(&[moved(b, offset)]), vec![(-1, 0), (0, 0)]);
        // Mostly in one cell, poking over the side, it's centred in that
        // cell, the nearer place.
        let b = (cx - 950.0, cy - 150.0, 1200.0, 300.0);
        assert_eq!(grid.claim(&[b]), vec![(-1, 0), (0, 0)]);
        let [offset] = grid.tidy(&[vec![b]], &[])[..] else { panic!() };
        assert_eq!(grid.claim(&[moved(b, offset)]), vec![(0, 0)], "{offset:?}");
    }

    /// A topic over cells of its own stays centred in them, and two that
    /// crowd the same cells are seated apart — round it, not on its cells.
    #[test]
    fn a_tidy_keeps_what_has_cells_of_its_own_and_parts_a_crowd() {
        let grid = grid();
        let (cx, cy) = grid.center((0, 0));
        // Across the side between (-1, 0) and (0, 0), alone.
        let alone = (cx - 1000.0, cy - 150.0, 600.0, 300.0);
        // Two a row down, each in the other's way — too large together to
        // share a cell, so not joined.
        let (dx, dy) = grid.center((0, 1));
        let crowd = [(dx - 700.0, dy - 400.0, 1000.0, 400.0), (dx - 300.0, dy + 50.0, 1000.0, 400.0)];
        assert_eq!(grid.join(&[vec![crowd[0]], vec![crowd[1]]]).len(), 2, "not joined");
        let topics = vec![vec![alone], vec![crowd[0]], vec![crowd[1]]];
        let offsets = grid.tidy(&topics, &[]);
        assert_eq!(offsets[0], (-100.0, 0.0), "centred on its two cells");
        let own: HashSet<Cell> = grid.claim(&[moved(alone, offsets[0])]).into_iter().collect();
        let (a, b) = (grid.claim(&[moved(crowd[0], offsets[1])]), grid.claim(&[moved(crowd[1], offsets[2])]));
        assert!(a.iter().chain(&b).all(|c| !own.contains(c)), "on its cells: {a:?} {b:?}");
        assert!(a.iter().all(|c| !b.contains(c)), "the crowd shares a cell: {a:?} {b:?}");
    }

    /// Gathered, on every shape, topics come to stand beside one another.
    #[test]
    fn every_shape_gathers() {
        for shape in SHAPES {
            let grid = Cells::shaped(1600.0, shape);
            let card = |(x, y): (f32, f32)| {
                let (cx, cy) = grid.center(grid.at((x, y)));
                vec![(cx - 150.0, cy - 80.0, 300.0, 160.0)]
            };
            let topics = vec![card((-9000.0, 0.0)), card((0.0, 9000.0)), card((8000.0, -6000.0))];
            let offsets = grid.gather(&topics, &[], (0.0, 0.0));
            let cells: Vec<Cell> = topics
                .iter()
                .zip(&offsets)
                .map(|(cards, &offset)| {
                    let claim = grid.claim(&shifted(cards, offset));
                    assert_eq!(claim.len(), 1, "{shape:?}: still a cell each");
                    claim[0]
                })
                .collect();
            for (i, &a) in cells.iter().enumerate() {
                let beside = cells.iter().enumerate().any(|(j, &b)| i != j && grid.neighbours(a).contains(&b));
                assert!(beside, "{shape:?}: {cells:?}");
            }
        }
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
    /// leaves it there; and what doesn't fit one is centred in the cells
    /// it's over, in no more of them — never moved onto a corner it needn't
    /// straddle.
    #[test]
    fn a_topic_in_the_middle_of_a_cell_it_fits_stays_there() {
        for width in [800.0, 1600.0, 3200.0] {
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
                    let cells = grid.claim(&[placed]);
                    assert!(cells.len() <= grid.claim(&[b]).len(), "{w}x{h} at {width} took more cells");
                    let n = cells.len() as f32;
                    let mean = cells.iter().map(|&c| grid.center(c)).fold((0.0, 0.0), |m, c| (m.0 + c.0 / n, m.1 + c.1 / n));
                    let (x, y, w2, h2) = placed;
                    assert!(distance((x + w2 / 2.0, y + h2 / 2.0), mean) < 1.0, "{w}x{h} at {width}: off its cells' middle");
                }
            }
        }
    }

    /// What the cluster view draws is what takes cells: every cell a
    /// cluster's box reaches into is its topic's — cards well inside one
    /// hexagon, their box's empty corner reaching through a slanted side,
    /// take the cell beyond too, as the box is drawn there.
    #[test]
    fn a_topic_takes_the_cells_its_clusters_boxes_do() {
        use crate::fixtures::node;
        let grid = grid();
        let (cx, cy) = grid.center((2, 2));
        let card = |id: &str, x: f32, y: f32| CanvasNode { x, y, width: 300.0, height: 80.0, ..node(id) };
        // One cluster: a row along the middle, a column up from its right
        // end, a card's gap apart — the box's top left empty.
        let nodes = vec![
            card("a", cx - 700.0, cy - 40.0),
            card("b", cx - 300.0, cy - 40.0),
            card("c", cx + 100.0, cy - 40.0),
            card("d", cx + 100.0, cy - 220.0),
            card("e", cx + 100.0, cy - 400.0),
        ];
        let edges = [];
        assert_eq!(cluster::group(&nodes, &edges).groups.len(), 1, "one cluster");
        let cards: Vec<Bounds> = nodes.iter().map(node_bounds).collect();
        assert_eq!(grid.claim(&cards), vec![(2, 2)], "its cards are well inside one cell");
        let topics = topics(&nodes, &edges);
        let taken: HashSet<Cell> = topics.claimed(&nodes).iter().flat_map(|boxes| grid.claim(boxes)).collect();
        for group in &cluster::group(&nodes, &edges).groups {
            for cell in grid.under(group.bounds) {
                assert!(taken.contains(&cell), "{cell:?} is under a cluster's box, and not taken");
            }
        }
        assert!(taken.len() > 1, "its box reaches past the cell its cards are in: {taken:?}");
    }

    /// On every shape, whatever the clusters, no cell a cluster's box
    /// reaches into is left out of its topic's.
    #[test]
    fn every_shape_takes_every_cell_under_a_clusters_box() {
        use crate::fixtures::node;
        let mut seed: u64 = 7;
        let mut random = move |n: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % u64::from(n)) as f32
        };
        let mut nodes = Vec::new();
        for c in 0..120 {
            let (cx, cy) = (random(40_000) - 20_000.0, random(30_000) - 15_000.0);
            for i in 0..1 + random(6) as usize {
                let (x, y) = (cx + random(1500), cy + random(1000));
                nodes.push(CanvasNode { x, y, width: 150.0 + random(250), height: 60.0 + random(80), ..node(&format!("{c}-{i}")) });
            }
        }
        let groups = cluster::group(&nodes, &[]).groups;
        let topics = topics(&nodes, &[]);
        for shape in SHAPES {
            let grid = Cells::shaped(1600.0, shape);
            let taken: HashSet<Cell> = topics.claimed(&nodes).iter().flat_map(|boxes| grid.claim(boxes)).collect();
            for group in &groups {
                for cell in grid.under(group.bounds) {
                    assert!(taken.contains(&cell), "{shape:?}: {cell:?} is under {:?}, and not taken", group.bounds);
                }
            }
        }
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

    /// Left mostly in one cell, a topic that fits it is centred there.
    #[test]
    fn a_tidied_topic_stands_in_the_middle_of_its_cell() {
        let grid = grid();
        let (cx, cy) = grid.center((1, 1));
        let topic = (cx - 250.0, cy - 300.0, 800.0, 400.0);
        let [offset] = grid.tidy(&[vec![topic]], &[])[..] else { panic!() };
        let (x, y, w, h) = moved(topic, offset);
        assert!(distance((x + w / 2.0, y + h / 2.0), (cx, cy)) < 1.0, "{offset:?}");
        assert_eq!(grid.claim(&[(x, y, w, h)]), vec![(1, 1)]);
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

    /// Gathered, a topic wider than a cell is seated in as few as it takes:
    /// two along a row, keeping its shape.
    #[test]
    fn a_topic_wider_than_a_cell_takes_two_and_keeps_its_shape() {
        let grid = grid();
        let wide = (0.0, 0.0, 2200.0, 300.0);
        // Too far to join it.
        let small = (3000.0, 0.0, 300.0, 200.0);
        let offsets = grid.gather(&[vec![wide], vec![small]], &[], (1600.0, 0.0));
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
