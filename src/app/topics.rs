//! Topic cells (`core::cells`, `config.cluster_grid`): a card added from the
//! board's menu in a vacant cell starts in its middle, and "Tidy clusters"
//! moves the board's topics into cells. The board draws them
//! (`canvas::board::cells`). A prototype.

use std::collections::HashSet;
use std::time::Instant;

use iced::Point;
use thinkboard_core::cells::{self, Cells};

use super::arrange::LayoutAnim;
use super::{App, LAYOUT_ANIM};

/// How long the tidy holds the cells' borders up past its own animation,
/// in seconds; the board fades them in and out (`canvas::board::cells`).
const FLASH_HELD: f32 = 1.0;

impl App {
    /// The cells, while they're on, with the cells the board's topics take.
    fn cells_taken(&self) -> Option<(Cells, HashSet<cells::Cell>)> {
        let grid = self.config.topic_grid()?;
        let claimed = cells::topics(&self.nodes, &self.edges).claimed(&self.nodes);
        Some((grid, grid.taken(&claimed)))
    }

    /// Where a card added at `world` from the board's menu goes: the middle
    /// of the cell, when it's vacant and the cells are showing. Zoomed in
    /// past them, inside one cell, its middle can be off screen.
    pub(super) fn topic_spot(&self, world: Point) -> Point {
        let Some((grid, taken)) = self.cells_taken() else {
            return world;
        };
        let cell = grid.at((world.x, world.y));
        if grid.shown(self.camera.zoom, self.camera.viewport.width) <= 0.0 || taken.contains(&cell) {
            return world;
        }
        let (x, y) = grid.center(cell);
        Point::new(x, y)
    }

    /// Whether the tidy is holding the cells' borders up at `now`: through
    /// its animation and a moment past — held a while even with animations
    /// off, as a flash that's over before it's drawn says nothing.
    pub(super) fn cells_flash_held(&self, now: Instant) -> bool {
        self.cells_flash.is_some_and(|since| {
            now.saturating_duration_since(since).as_secs_f32() < self.config.anim_secs(LAYOUT_ANIM).max(0.2) + FLASH_HELD
        })
    }

    /// Moves the board's topics into cells, each whole — its frames with it
    /// — easing there as an auto-layout does, as one undo step, the cells'
    /// borders flashed meanwhile. A frame with no cards in it stays, and
    /// keeps its cells. `selected` tidies only the topics the selection is
    /// in: the rest stay where they are, and keep their cells.
    pub(super) fn tidy_topics(&mut self, selected: bool) {
        self.arrange_topics(selected, None);
    }

    /// Tidies the topics, then draws them together toward `at` — or, given
    /// no point, toward the middle of those being gathered — closing the
    /// room between them (`Cells::gather`). `selected` as for tidying.
    pub(super) fn gather_topics(&mut self, selected: bool, at: Option<Point>) {
        self.arrange_topics(selected, Some(at));
    }

    /// Tidying, and gathering toward a point when `gather` gives one (or
    /// gives none, for the middle).
    fn arrange_topics(&mut self, selected: bool, gather: Option<Option<Point>>) {
        let Some(grid) = self.config.topic_grid() else {
            return;
        };
        self.cells_flash = Some(Instant::now());
        let topics = cells::topics(&self.nodes, &self.edges);
        let chosen: HashSet<usize> = self.selected.iter().copied().collect();
        let (moving, staying): (Vec<&cells::Topic>, Vec<&cells::Topic>) = topics
            .topics
            .iter()
            .partition(|t| !selected || t.members.iter().any(|m| chosen.contains(m)));
        if moving.is_empty() {
            return;
        }
        let cards: Vec<Vec<cells::Bounds>> = moving.iter().map(|t| t.cards.clone()).collect();
        let fixed: Vec<cells::Bounds> = topics
            .empty_frames
            .iter()
            .map(|&f| (self.nodes[f].x, self.nodes[f].y, self.nodes[f].width, self.nodes[f].height))
            .chain(staying.iter().flat_map(|t| t.cards.iter().copied()))
            .collect();
        let offsets = match gather {
            None => grid.tidy(&cards, &fixed),
            Some(at) => {
                // The middle of what's being gathered, each topic counting
                // once, however many cards it has.
                let middle = at.map(|p| (p.x, p.y)).unwrap_or_else(|| {
                    let middles: Vec<(f32, f32)> = moving
                        .iter()
                        .map(|t| (t.bounds.0 + t.bounds.2 / 2.0, t.bounds.1 + t.bounds.3 / 2.0))
                        .collect();
                    let n = middles.len() as f32;
                    middles.iter().fold((0.0, 0.0), |m, p| (m.0 + p.0 / n, m.1 + p.1 / n))
                });
                grid.gather(&cards, &fixed, middle)
            }
        };
        let mut moves = Vec::new();
        let mut offset_of = std::collections::HashMap::new();
        for (topic, &(dx, dy)) in moving.iter().zip(&offsets) {
            if (dx, dy) == (0.0, 0.0) {
                continue;
            }
            for &node in &topic.members {
                let n = &self.nodes[node];
                moves.push((node, (n.x, n.y), (n.x + dx, n.y + dy)));
                offset_of.insert(node, (dx, dy));
            }
        }
        if moves.is_empty() {
            return;
        }
        // Semantic zoom's clusters each lie inside one topic, so each goes
        // as its cards do.
        let clusters = self
            .clusters
            .list
            .iter()
            .enumerate()
            .filter_map(|(i, cluster)| {
                let (dx, dy) = *offset_of.get(cluster.members.first()?)?;
                let (x, y) = (cluster.bounds.x, cluster.bounds.y);
                Some((i, (x, y), (x + dx, y + dy)))
            })
            .collect();
        self.push_undo();
        self.layout_anim = Some(LayoutAnim { started: Instant::now(), moves, clusters });
        self.mark_dirty();
        self.cache.clear();
    }
}
