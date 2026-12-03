//! Image cards at the resolution they're shown at.
//!
//! A picture is decoded at the smallest halving of its size (full, ½, ¼ …)
//! that still covers it on screen. Decoded whole, a phone photo is 49 MB on the
//! GPU however small its card: sixteen fitted to the window, a few hundred
//! pixels across each, held 790 MB. Zoomed in on, a card is decoded again,
//! sharper, up to full size — as text bitmaps are — and draws the level it had
//! until the new one is on the GPU.
//!
//! Every picture on the board also keeps a thumbnail — its smallest halving, a
//! couple of hundred pixels across — for as long as the board is open. A card
//! that leaves the screen lets go of its level and falls back to that, never to
//! nothing: without it, a zoom in and back out drew every card it had passed
//! empty until it was decoded again. A thumbnail is held only in its handle,
//! about 190 KB for a phone photo, and on the GPU only while drawn — under
//! 2 MB, iced uploads one in the frame that first draws it, so it can't blink
//! empty either. Cards not yet on screen get theirs in the background, nearest
//! first, a couple at a time.
//!
//! All of it within `config.image_memory_mb` (file-only). The thumbnails are
//! never let go; past the budget, the levels over them step down, the cards
//! smallest on screen first, so the one being looked at stays sharp.
//!
//! Full size is iced's own path handle: decoded on its worker, and held only
//! on the GPU. A smaller level is decoded here, off the main thread, and handed
//! over as pixels — held twice, in the handle and on the GPU, which the budget
//! counts. A level is pinned (`image::allocate`) while it's installed: that's
//! how its upload is known to have finished, and it keeps iced from dropping a
//! card it hasn't drawn this frame.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use iced::widget::image;
use iced::{Point, Rectangle, Task};

use super::arrange::node_world_rect;
use super::{App, Message};
use crate::canvas::board;
use crate::model::NodeKind;

/// Device pixels per logical pixel the levels are chosen for: a retina
/// display's, as text bitmaps assume (`text_raster::RASTER_DENSITY`). The app
/// doesn't track the display's own; on a 1× one a level is a step sharper than
/// it has to be.
const PIXEL_DENSITY: f32 = 2.0;

/// What a card just off screen — in `node_visible`'s margin, kept so a pan
/// shows it at once — is decoded for, as a share of its size on screen: a
/// quarter, two halvings, so it comes on soft for a moment rather than held at
/// full size while nobody looks at it. Zoomed in on one photo, its neighbours
/// at full size were 15 MB each, unseen.
const OFF_SCREEN_SHARE: f32 = 0.25;

/// A thumbnail is the most halvings whose longer side stays at least this:
/// 128–255 px. Every picture keeps one, so it's the floor of every level too —
/// a card smaller on screen than its thumbnail is drawn from it.
const THUMB_SIDE: u32 = 128;

/// Thumbnails decoded at once for cards not on screen. Each is a decode of
/// the whole file, tens of megabytes for a moment, and on screen comes first.
const BACKGROUND_THUMBS: usize = 2;

const MB: usize = 1024 * 1024;

/// The image cards' pictures, and what's under way to replace them.
#[derive(Default)]
pub(super) struct Images {
    /// What each image card draws, by node id: its level, else its
    /// picture's thumbnail, else a held picture ([`App::draw_images`]).
    pub(super) handles: HashMap<String, image::Handle>,
    /// The level over the thumbnail of each card that has one, by node id.
    levels: HashMap<String, Level>,
    /// Each picture's thumbnail, by file: kept while the board is open.
    thumbs: HashMap<PathBuf, Thumb>,
    /// Each file's full size, as it's drawn (turned by its EXIF), once read;
    /// `None` for one that can't be decoded, which isn't tried again.
    sizes: HashMap<PathBuf, Option<(u32, u32)>>,
    /// Cards with a level on its way. One at a time: another is asked for
    /// once it lands, if the view has moved on meanwhile.
    fetching: HashMap<String, PathBuf>,
    /// Files with a thumbnail on its way.
    thumbs_fetching: HashSet<PathBuf>,
    /// Whether these are still the open board's, for decodes not yet begun.
    live: Live,
}

/// Whether the board some pictures are for is still the one open. A decode
/// waiting its turn for a board since left skips its work, rather than spend
/// a whole file's decode on a result that's dropped as it lands (it's for the
/// old `board_epoch`): flipping through boards with ⌘[ queued the pictures of
/// every board passed. Let go — the board put away, or replaced — it says so.
struct Live(Arc<AtomicBool>);

impl Default for Live {
    fn default() -> Self {
        Live(Arc::new(AtomicBool::new(true)))
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

impl Images {
    /// Forgets what was on its way, for a board being put away: whatever it
    /// was is dropped as it lands (it's for that board's epoch), or skipped if
    /// it hasn't begun, and a card left marked as fetching would never be
    /// asked for again on return.
    pub(super) fn forget_in_flight(&mut self) {
        self.fetching.clear();
        self.thumbs_fetching.clear();
        self.live = Live::default();
    }

    /// Whether card `id` has a picture to draw, or one on its way.
    #[cfg(test)]
    pub(super) fn asked_for(&self, id: &str) -> bool {
        self.handles.contains_key(id) || self.fetching.contains_key(id)
    }

    /// The halvings card `id`'s level is at, if it has one over its thumbnail.
    #[cfg(test)]
    pub(super) fn step_of(&self, id: &str) -> Option<u8> {
        self.levels.get(id).map(|level| level.step)
    }

    /// Whether a picture is still on its way to some card.
    #[cfg(test)]
    pub(super) fn busy(&self) -> bool {
        !self.fetching.is_empty() || !self.thumbs_fetching.is_empty()
    }
}

/// A card's installed level.
struct Level {
    /// Halvings of the full size: 0 is the picture itself.
    step: u8,
    /// The file it's of — a card can be pointed at another.
    path: PathBuf,
    handle: image::Handle,
    /// Holds it on the GPU while it's installed.
    _pin: image::Allocation,
}

/// A picture's thumbnail: pixels in its handle, uploaded when drawn.
struct Thumb {
    handle: image::Handle,
    bytes: usize,
}

/// What a decode is asked for.
#[derive(Debug, Clone, Copy)]
pub(super) enum Target {
    /// So many halvings.
    Step(u8),
    /// The fewest pixels that cover this on screen, in device pixels: for a
    /// file whose size isn't known yet.
    Covering(f32, f32),
}

/// A decode's result.
#[derive(Debug, Clone)]
pub(crate) enum Decoded {
    /// The file's `size`, and what was asked of it: a level — `full`, for iced
    /// to decode from the path, or `level`'s pixels, or neither where the
    /// thumbnail serves — and the thumbnail, if asked for.
    Read { size: (u32, u32), full: bool, level: Option<Pixels>, thumb: Option<Pixels> },
    /// Not a picture this can read.
    Unreadable,
    /// Not decoded: for a board since left.
    Skipped,
}

/// A picture `step` halvings down, as RGBA.
#[derive(Clone)]
pub(crate) struct Pixels {
    step: u8,
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

/// Its size, not its megabytes of pixels.
impl fmt::Debug for Pixels {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Pixels {{ step: {}, {}×{} }}", self.step, self.width, self.height)
    }
}

/// One image card on screen, for a pass of [`App::refresh_images`].
struct Shown {
    id: String,
    path: PathBuf,
    /// How large it's decoded for, in device pixels: as drawn, or a share of
    /// that just off screen.
    pixels: (f32, f32),
    /// In the window, rather than just outside it.
    on_screen: bool,
}

impl App {
    /// Asks for each image card on screen at the level it's drawn at, within
    /// the budget, lets the ones that have left the screen fall back to their
    /// thumbnails, and asks for the thumbnails not yet had. Runs with every
    /// refresh of the text bitmaps — every pan and zoom.
    pub(super) fn refresh_images(&mut self) -> Task<Message> {
        let shown = self.images_shown();
        let waiting = self.thumbs_waiting();
        let images = &mut self.images;
        // Off screen, or showing another file now: back to the thumbnail.
        let wanted: HashMap<&str, &Shown> = shown.iter().map(|card| (card.id.as_str(), card)).collect();
        images.levels.retain(|id, level| wanted.get(id.as_str()).is_some_and(|card| card.path == level.path));
        images.fetching.retain(|id, path| wanted.get(id.as_str()).is_some_and(|card| card.path == *path));

        // The step each card would have, then the budget's say over what
        // the thumbnails leave.
        let mut plan: Vec<Planned> = shown
            .iter()
            .enumerate()
            .filter_map(|(at, card)| {
                let size = (*images.sizes.get(&card.path)?)?;
                // Just off screen is nothing anyone's looking at: first to go.
                let area = if card.on_screen { card.pixels.0 * card.pixels.1 } else { 0.0 };
                let floor = thumb_step(size);
                Some(Planned { at, size, step: step_for(size, card.pixels), floor, area, capped: false })
            })
            .collect();
        let thumbs: usize = images.thumbs.values().map(|thumb| thumb.bytes).sum();
        within_budget(&mut plan, (self.config.image_memory_mb as usize * MB).saturating_sub(thumbs));
        let steps: HashMap<usize, &Planned> = plan.iter().map(|planned| (planned.at, planned)).collect();

        let epoch = self.board_epoch;
        let live = &images.live.0;
        let mut tasks = Vec::new();
        for (at, card) in shown.iter().enumerate() {
            if images.fetching.contains_key(&card.id) {
                continue;
            }
            let level = match (images.sizes.get(&card.path), steps.get(&at)) {
                // Read once and found wanting.
                (Some(None), _) => continue,
                (_, Some(planned)) => {
                    let serving = images.levels.get(&card.id).is_some_and(|level| serves(level.step, planned.step, planned.capped));
                    if serving {
                        None
                    } else if planned.step >= planned.floor {
                        // The thumbnail is all it needs.
                        images.levels.remove(&card.id);
                        None
                    } else {
                        // Drawn as it is until the new one lands.
                        Some(Target::Step(planned.step))
                    }
                }
                _ => Some(Target::Covering(card.pixels.0, card.pixels.1)),
            };
            // A first decode brings the thumbnail along.
            let thumb = !images.thumbs.contains_key(&card.path) && !images.thumbs_fetching.contains(&card.path);
            if level.is_none() && !thumb {
                continue;
            }
            if level.is_some() {
                images.fetching.insert(card.id.clone(), card.path.clone());
            }
            if thumb {
                images.thumbs_fetching.insert(card.path.clone());
            }
            tasks.push(fetch(epoch, live, level.map(|_| card.id.clone()), card.path.clone(), level, thumb));
        }
        // The rest of the board's thumbnails, nearest first, a few at a time.
        for path in waiting {
            if images.thumbs_fetching.len() >= BACKGROUND_THUMBS {
                break;
            }
            if images.thumbs.contains_key(&path) || images.thumbs_fetching.contains(&path) || images.sizes.get(&path) == Some(&None) {
                continue;
            }
            images.thumbs_fetching.insert(path.clone());
            tasks.push(fetch(epoch, live, None, path, None, true));
        }
        if self.draw_images() {
            self.cache.clear();
        }
        Task::batch(tasks)
    }

    /// The image cards on screen (or near it: `node_visible`'s margin) and
    /// how large each is drawn — its card, or, while clusters show, the
    /// cluster box it stands for, which `draw_clusters` scales it to fill.
    fn images_shown(&self) -> Vec<Shown> {
        let zoom = self.camera.zoom;
        let window = Rectangle::new(Point::ORIGIN, self.camera.viewport);
        let mut shown: Vec<Shown> = self
            .nodes
            .iter()
            .filter(|node| node.node_kind() == NodeKind::Image && self.node_visible(node))
            .filter_map(|node| {
                let file = node.file.as_ref()?;
                if self.held_images.contains_key(file) {
                    return None;
                }
                let on_screen = window.intersects(&self.camera.rect_to_screen(node_world_rect(node)));
                let scale = zoom * PIXEL_DENSITY * if on_screen { 1.0 } else { OFF_SCREEN_SHARE };
                let pixels = (node.width * scale, node.height * scale);
                Some(Shown { id: node.id.clone(), path: self.base_path.join(file), pixels, on_screen })
            })
            .collect();
        if board::cluster_opacity(zoom) > 0.0 {
            for cluster in &self.clusters.list {
                let Some(card) =
                    cluster.image_id.as_ref().and_then(|id| shown.iter_mut().find(|card| &card.id == id && card.on_screen))
                else {
                    continue;
                };
                let (width, height) = (cluster.bounds.width * zoom * PIXEL_DENSITY, cluster.bounds.height * zoom * PIXEL_DENSITY);
                card.pixels = (card.pixels.0.max(width), card.pixels.1.max(height));
            }
        }
        shown
    }

    /// The board's pictures without a thumbnail, nearest the middle of the
    /// window first: the next to come on screen.
    fn thumbs_waiting(&self) -> Vec<PathBuf> {
        let middle = Point::new(self.camera.viewport.width / 2.0, self.camera.viewport.height / 2.0);
        let mut waiting: Vec<(f32, PathBuf)> = self
            .nodes
            .iter()
            .filter(|node| node.node_kind() == NodeKind::Image)
            .filter_map(|node| {
                let file = node.file.as_ref()?;
                let path = self.base_path.join(file);
                if self.held_images.contains_key(file) || self.images.thumbs.contains_key(&path) {
                    return None;
                }
                Some((self.camera.rect_to_screen(node_world_rect(node)).center().distance(middle), path))
            })
            .collect();
        waiting.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut seen = HashSet::new();
        waiting.into_iter().map(|(_, path)| path).filter(|path| seen.insert(path.clone())).collect()
    }

    /// Points each image card at what it draws: its level, else its
    /// picture's thumbnail, else — the welcome board's — a held picture.
    /// Whether any changed: the scene keeps what it drew, and has to be
    /// drawn again.
    fn draw_images(&mut self) -> bool {
        let mut handles = HashMap::new();
        for node in self.nodes.iter().filter(|node| node.node_kind() == NodeKind::Image) {
            let Some(file) = node.file.as_ref() else {
                continue;
            };
            let handle = if let Some(held) = self.held_images.get(file) {
                held.handle.clone()
            } else if let Some(level) = self.images.levels.get(&node.id) {
                level.handle.clone()
            } else if let Some(thumb) = self.images.thumbs.get(&self.base_path.join(file)) {
                thumb.handle.clone()
            } else {
                continue;
            };
            handles.insert(node.id.clone(), handle);
        }
        let changed = handles.len() != self.images.handles.len()
            || handles.iter().any(|(id, handle)| self.images.handles.get(id).map(image::Handle::id) != Some(handle.id()));
        self.images.handles = handles;
        changed
    }

    /// Brings the pictures into line with `self.nodes`, after they've been
    /// replaced — an undo, a change merged from disk, another vault root: a
    /// card still showing the file it was keeps its level (made from pixels,
    /// a level's handle has an id of its own, and a new one would be
    /// uploaded again), a file still on the board its thumbnail, a held
    /// picture is drawn as held, and the rest go. [`Self::refresh_images`]
    /// asks for what's missing.
    pub(super) fn sync_images(&mut self) {
        let files: HashMap<&str, PathBuf> = self
            .nodes
            .iter()
            .filter(|node| node.node_kind() == NodeKind::Image)
            .filter_map(|node| Some((node.id.as_str(), self.base_path.join(node.file.as_ref()?))))
            .collect();
        let in_use: HashSet<&PathBuf> = files.values().collect();
        let images = &mut self.images;
        images.levels.retain(|id, level| files.get(id.as_str()) == Some(&level.path));
        images.fetching.retain(|id, path| files.get(id.as_str()) == Some(path));
        images.thumbs.retain(|path, _| in_use.contains(path));
        if self.draw_images() {
            self.cache.clear();
        }
    }

    /// A decode has finished: a thumbnail is kept and drawn at once; a level
    /// smaller than full is handed to the GPU, a full one asked of iced from
    /// the path — either installed once it's there ([`Self::image_installed`]),
    /// so the card draws what it had until then.
    pub(super) fn image_decoded(&mut self, epoch: u64, id: Option<String>, path: PathBuf, decoded: Decoded) -> Task<Message> {
        if epoch != self.board_epoch {
            return Task::none();
        }
        // Let go of while it was decoding: off screen, or another file now.
        let id = id.filter(|id| self.images.fetching.get(id) == Some(&path));
        let Decoded::Read { size, full, level, thumb } = decoded else {
            if matches!(decoded, Decoded::Unreadable) {
                self.images.sizes.insert(path.clone(), None);
            }
            self.images.thumbs_fetching.remove(&path);
            if let Some(id) = id {
                self.images.fetching.remove(&id);
            }
            return Task::none();
        };
        self.images.sizes.insert(path.clone(), Some(size));
        if let Some(Pixels { width, height, pixels, .. }) = thumb {
            self.images.thumbs_fetching.remove(&path);
            let bytes = pixels.len();
            self.images.thumbs.insert(path.clone(), Thumb { handle: image::Handle::from_rgba(width, height, pixels), bytes });
        }
        let mut tasks = Vec::new();
        if let Some(id) = id {
            let level = if full {
                Some((image::Handle::from_path(&path), 0))
            } else {
                level.map(|Pixels { step, width, height, pixels }| (image::Handle::from_rgba(width, height, pixels), step))
            };
            match level {
                Some((handle, step)) => tasks.push(image::allocate(handle.clone()).map(move |allocation| {
                    Message::ImageInstalled {
                        epoch,
                        id: id.clone(),
                        path: path.clone(),
                        step,
                        handle: handle.clone(),
                        allocation: allocation.ok(),
                    }
                })),
                // Small enough that the thumbnail serves.
                None => {
                    self.images.fetching.remove(&id);
                }
            }
        }
        // And the next thumbnail, or what the size just learned allows.
        tasks.push(self.refresh_images());
        Task::batch(tasks)
    }

    /// A level is on the GPU: the card draws it from now on, and the one it
    /// replaces is let go.
    pub(super) fn image_installed(
        &mut self,
        epoch: u64,
        id: String,
        path: PathBuf,
        step: u8,
        handle: image::Handle,
        allocation: Option<image::Allocation>,
    ) -> Task<Message> {
        if epoch != self.board_epoch || self.images.fetching.get(&id) != Some(&path) {
            return Task::none();
        }
        self.images.fetching.remove(&id);
        let Some(pin) = allocation else {
            return Task::none();
        };
        self.images.levels.insert(id, Level { step, path, handle, _pin: pin });
        // The view may have moved on while it decoded.
        self.refresh_images()
    }
}

/// Decodes `path` off the main thread, for card `id`'s level (if any) and
/// the picture's thumbnail (if `thumb`) — if the board is still `live` when
/// its turn comes.
fn fetch(epoch: u64, live: &Arc<AtomicBool>, id: Option<String>, path: PathBuf, level: Option<Target>, thumb: bool) -> Task<Message> {
    Task::perform(
        {
            let (path, live) = (path.clone(), Arc::clone(live));
            async move { if live.load(Ordering::Relaxed) { decode(&path, level, thumb) } else { Decoded::Skipped } }
        },
        move |decoded| Message::ImageDecoded { epoch, id, path, decoded },
    )
}

/// A card's place in the budget.
struct Planned {
    /// Its place among the cards shown.
    at: usize,
    size: (u32, u32),
    step: u8,
    /// Its thumbnail's step: at or past it, the card costs nothing more.
    floor: u8,
    /// Device pixels it covers on screen: the smallest step down first.
    area: f32,
    /// Stepped down below what it needs, by the budget.
    capped: bool,
}

/// `size` halved `step` times, never to nothing.
fn halved((width, height): (u32, u32), step: u8) -> (u32, u32) {
    ((width >> step).max(1), (height >> step).max(1))
}

/// The thumbnail's step: the most halvings `size` can take with its longer
/// side still at least [`THUMB_SIDE`]. Nothing is drawn from less.
fn thumb_step(size: (u32, u32)) -> u8 {
    let mut step = 0;
    while step < 16 && halved(size, step + 1).0.max(halved(size, step + 1).1) >= THUMB_SIDE {
        step += 1;
    }
    step
}

/// The most halvings of `size` that still cover `pixels` on screen — no more
/// than the thumbnail's, which is had anyway.
pub(super) fn step_for(size: (u32, u32), pixels: (f32, f32)) -> u8 {
    let mut step = 0;
    while step < thumb_step(size) {
        let (width, height) = halved(size, step + 1);
        if (width as f32) < pixels.0 || (height as f32) < pixels.1 {
            break;
        }
        step += 1;
    }
    step
}

/// What a level costs, in bytes: on the GPU, and — for one of ours, made
/// from pixels — again in its handle.
fn cost(size: (u32, u32), step: u8) -> usize {
    let (width, height) = halved(size, step);
    let bytes = width as usize * height as usize * 4;
    if step == 0 { bytes } else { 2 * bytes }
}

/// What a planned card costs over its thumbnail: nothing at or past it.
fn cost_over_thumb(planned: &Planned) -> usize {
    if planned.step >= planned.floor { 0 } else { cost(planned.size, planned.step) }
}

/// Whether a level `have` halvings down still serves where `want` are wanted:
/// sharp enough, and no more than a step sharper than it need be — so a small
/// zoom back out doesn't decode it again. Held to the budget's step exactly,
/// where that's what decided it, or one a step sharper would stay over it.
fn serves(have: u8, want: u8, capped: bool) -> bool {
    have <= want && (have + 1 >= want) && !(capped && have < want)
}

/// Steps cards down until their levels fit in `budget` bytes: the smallest
/// on screen first, each as far as its thumbnail before the next, so the card
/// being looked at — the largest — is the last to lose anything.
fn within_budget(plan: &mut [Planned], budget: usize) {
    let mut total: usize = plan.iter().map(cost_over_thumb).sum();
    let mut order: Vec<usize> = (0..plan.len()).collect();
    order.sort_by(|&a, &b| plan[a].area.total_cmp(&plan[b].area));
    for at in order {
        let planned = &mut plan[at];
        while total > budget && planned.step < planned.floor {
            total -= cost_over_thumb(planned);
            planned.step += 1;
            planned.capped = true;
            total += cost_over_thumb(planned);
        }
        if total <= budget {
            break;
        }
    }
}

/// Decodes the picture at `path` for a `level` and its thumbnail. Full size
/// is left to iced, which decodes a path itself, so only its size is read;
/// smaller, it's decoded here, averaged down, and turned the way its EXIF
/// says, as iced's own loader turns it — or the card would turn as it reached
/// full size. Averaged down before it's turned, so only the small one is.
pub(super) fn decode(path: &Path, level: Option<Target>, thumb: bool) -> Decoded {
    use ::image::ImageDecoder as _;
    use ::image::metadata::Orientation;

    let Some(mut decoder) = ::image::ImageReader::open(path)
        .ok()
        .and_then(|reader| reader.with_guessed_format().ok())
        .and_then(|reader| reader.into_decoder().ok())
    else {
        return Decoded::Unreadable;
    };
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let stored = decoder.dimensions();
    let turned = matches!(
        orientation,
        Orientation::Rotate90 | Orientation::Rotate270 | Orientation::Rotate90FlipH | Orientation::Rotate270FlipH
    );
    let size = if turned { (stored.1, stored.0) } else { stored };
    let floor = thumb_step(size);
    let step = level.map(|target| match target {
        Target::Step(step) => step.min(floor),
        Target::Covering(width, height) => step_for(size, (width, height)),
    });
    // Full size is iced's to decode — unless it's no bigger than a
    // thumbnail, which it then is; a level at the thumbnail's step is it.
    let full = step == Some(0) && floor > 0;
    let smaller = step.filter(|&step| step > 0 && step < floor);
    if smaller.is_none() && !thumb {
        return Decoded::Read { size, full, level: None, thumb: None };
    }
    let Ok(picture) = ::image::DynamicImage::from_decoder(decoder) else {
        return Decoded::Unreadable;
    };
    let shrink = |step: u8| {
        let (width, height) = halved(stored, step);
        let mut small = picture.thumbnail_exact(width, height);
        small.apply_orientation(orientation);
        let small = small.into_rgba8();
        let (width, height) = small.dimensions();
        Pixels { step, width, height, pixels: small.into_raw() }
    };
    Decoded::Read { size, full, level: smaller.map(shrink), thumb: thumb.then(|| shrink(floor)) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::CanvasNode;

    const PHOTO: (u32, u32) = (4032, 3024);

    fn file_card(id: &str, file: &str) -> CanvasNode {
        CanvasNode { kind: "file".to_owned(), text: None, file: Some(file.to_owned()), ..thinkboard_core::fixtures::node(id) }
    }

    #[test]
    fn only_image_cards_on_screen_are_asked_for() {
        let far = CanvasNode { x: 100_000.0, ..file_card("far", "far.png") };
        let app = super::super::update_tests::app_with(
            vec![file_card("img", "sketch.png"), file_card("note", "Ideas.md"), file_card("doc", "paper.pdf"), far],
            Vec::new(),
        );
        let shown: Vec<String> = app.images_shown().into_iter().map(|card| card.id).collect();
        assert_eq!(shown, ["img"], "an image card, and only one on screen");
    }

    #[test]
    fn a_card_off_screen_falls_back_to_its_thumbnail() {
        // Zoomed in, then back out: the cards passed had let go of their
        // pictures and were drawn empty until decoded again.
        let dir = std::env::temp_dir().join(format!("thinkboard-images-thumb-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("picture.png");
        ::image::RgbImage::from_pixel(1024, 512, ::image::Rgb([90, 160, 220])).save(&path).unwrap();
        let card = CanvasNode { width: 512.0, height: 256.0, ..file_card("img", "picture.png") };
        let mut app = super::super::update_tests::app_with(vec![card], Vec::new());
        app.base_path = dir.clone();

        let _ = app.refresh_images();
        assert!(app.images.asked_for("img"));
        // What the task would bring back: the level, and the thumbnail along.
        let decoded = decode(&path, Some(Target::Covering(1024.0, 512.0)), true);
        assert!(matches!(&decoded, Decoded::Read { thumb: Some(thumb), .. } if thumb.width.max(thumb.height) < 2 * THUMB_SIDE));
        let _ = app.image_decoded(app.board_epoch, Some("img".to_owned()), path.clone(), decoded);
        assert!(app.images.handles.contains_key("img"), "drawn from its thumbnail at once");

        // Far off screen, and back: drawn from the thumbnail throughout.
        app.camera.offset.x -= 100_000.0;
        let _ = app.refresh_images();
        assert!(app.images.handles.contains_key("img"), "kept off screen");
        app.camera.offset.x += 100_000.0;
        let _ = app.refresh_images();
        assert!(app.images.handles.contains_key("img"), "drawn as it comes back");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_board_put_away_or_replaced_skips_the_decodes_it_queued() {
        let mut images = Images::default();
        let queued = Arc::clone(&images.live.0);
        images.forget_in_flight();
        assert!(!queued.load(Ordering::Relaxed), "put away: what it queued is skipped");
        assert!(images.live.0.load(Ordering::Relaxed), "and brought back, it asks afresh");
        let queued = Arc::clone(&images.live.0);
        drop(images);
        assert!(!queued.load(Ordering::Relaxed), "replaced by another board's");
    }

    #[test]
    fn a_card_gets_the_fewest_pixels_that_cover_it() {
        // Fitted among sixteen: a few hundred device pixels across.
        assert_eq!(step_for(PHOTO, (480.0, 360.0)), 3);
        assert_eq!(halved(PHOTO, 3), (504, 378));
        // Exactly a level's size is covered by it.
        assert_eq!(step_for(PHOTO, (504.0, 378.0)), 3);
        assert_eq!(step_for(PHOTO, (505.0, 378.0)), 2);
        // Filling a retina screen, it's the photo itself.
        assert_eq!(step_for(PHOTO, (3456.0, 2592.0)), 0);
        // A card stretched taller than the picture is wanted by its height.
        assert_eq!(step_for(PHOTO, (100.0, 1000.0)), 1);
        // Tiny on screen stops at the thumbnail: 252 × 189 for a phone photo.
        assert_eq!(step_for(PHOTO, (4.0, 3.0)), thumb_step(PHOTO));
        assert_eq!(halved(PHOTO, thumb_step(PHOTO)), (252, 189));
        // A picture no bigger than a thumbnail is its own.
        assert_eq!(thumb_step((200, 150)), 0);
        assert_eq!(step_for((200, 150), (4.0, 3.0)), 0);
    }

    #[test]
    fn a_level_serves_until_it_is_too_soft_or_twice_too_sharp() {
        assert!(serves(2, 2, false));
        assert!(serves(1, 2, false), "a step sharper than needed stays");
        assert!(!serves(0, 2, false), "two steps sharper is decoded smaller");
        assert!(!serves(3, 2, false), "softer than needed is decoded sharper");
        assert!(!serves(1, 2, true), "held to the budget's step");
    }

    #[test]
    fn the_budget_steps_down_the_smallest_on_screen_first() {
        let floor = thumb_step(PHOTO);
        let planned = |at, step, area| Planned { at, size: PHOTO, step, floor, area, capped: false };
        // One photo looked at closely, three small beside it.
        let mut plan = vec![planned(0, 2, 200.0), planned(1, 0, 9000.0), planned(2, 2, 100.0), planned(3, 2, 300.0)];
        let full = cost(PHOTO, 0);
        let budget = full + 2 * cost(PHOTO, 3);
        within_budget(&mut plan, budget);
        assert_eq!(plan[1].step, 0, "the one looked at keeps full size");
        assert!(!plan[1].capped);
        assert!(plan.iter().map(cost_over_thumb).sum::<usize>() <= budget);
        assert!(plan[2].capped && plan[2].step == floor, "the smallest stepped down to its thumbnail");

        // Over budget with the large one alone: it steps down too.
        let mut alone = vec![planned(0, 0, 9000.0)];
        within_budget(&mut alone, full / 2);
        assert_eq!(alone[0].step, 1);
        assert!(alone[0].capped);

        // With nothing over the thumbnails left, every card is its thumbnail.
        let mut broke = vec![planned(0, 0, 9000.0), planned(1, 2, 10.0)];
        within_budget(&mut broke, 0);
        assert!(broke.iter().all(|p| p.step == floor));

        // Under budget, nothing changes.
        let mut roomy = vec![planned(0, 0, 9000.0), planned(1, 3, 10.0)];
        within_budget(&mut roomy, 512 * MB);
        assert!(roomy.iter().all(|p| !p.capped));
    }

    #[test]
    fn a_photo_is_decoded_small_and_turned_as_its_exif_says() {
        // A JPEG stored 1024×512, its EXIF saying to turn it a quarter: drawn
        // 512×1024, at full size and smaller alike, its thumbnail too.
        let dir = std::env::temp_dir().join(format!("thinkboard-images-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("turned.jpg");
        std::fs::write(&path, jpeg_turned_a_quarter(1024, 512)).unwrap();

        match decode(&path, Some(Target::Step(0)), false) {
            Decoded::Read { size, full, level, thumb } => {
                assert_eq!(size, (512, 1024));
                assert!(full && level.is_none() && thumb.is_none(), "only read, for iced to decode");
            }
            other => panic!("{other:?}"),
        }
        match decode(&path, Some(Target::Covering(256.0, 512.0)), true) {
            Decoded::Read { size, full, level: Some(level), thumb: Some(thumb) } => {
                assert_eq!(size, (512, 1024));
                assert!(!full);
                assert_eq!((level.step, level.width, level.height), (1, 256, 512));
                assert_eq!(level.pixels.len(), 256 * 512 * 4);
                // 1024 halves to 128 on its longer side, three times.
                assert_eq!((thumb.step, thumb.width, thumb.height), (3, 64, 128));
            }
            other => panic!("{other:?}"),
        }
        // Small enough on screen that the thumbnail serves: no level.
        match decode(&path, Some(Target::Covering(10.0, 10.0)), false) {
            Decoded::Read { full, level, .. } => assert!(!full && level.is_none()),
            other => panic!("{other:?}"),
        }
        assert!(matches!(decode(&dir.join("missing.jpg"), Some(Target::Step(1)), true), Decoded::Unreadable));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A `width` × `height` JPEG whose EXIF orientation is 6: turn a quarter
    /// clockwise to draw it.
    fn jpeg_turned_a_quarter(width: u32, height: u32) -> Vec<u8> {
        let picture = ::image::RgbImage::from_fn(width, height, |x, _| ::image::Rgb([(x % 256) as u8, 80, 160]));
        let mut jpeg = Vec::new();
        ::image::codecs::jpeg::JpegEncoder::new(&mut jpeg).encode_image(&picture).unwrap();
        // An APP1 segment after SOI: "Exif\0\0", a little-endian TIFF header,
        // one IFD entry, Orientation (0x0112) = 6.
        let mut exif = b"Exif\0\0II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0".to_vec();
        let length = (exif.len() + 2) as u16;
        let mut segment = vec![0xFF, 0xE1];
        segment.extend_from_slice(&length.to_be_bytes());
        segment.append(&mut exif);
        let mut out = jpeg[..2].to_vec();
        out.extend(segment);
        out.extend_from_slice(&jpeg[2..]);
        out
    }
}
