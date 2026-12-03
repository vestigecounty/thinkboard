//! Image cards at the resolution they're shown at.
//!
//! A picture is decoded at the smallest halving of its size (full, ½, ¼ …)
//! that still covers it on screen. Decoded whole, a phone photo is 49 MB on the
//! GPU however small its card: sixteen fitted to the window, a few hundred
//! pixels across each, held 790 MB. Zoomed in on, a card is decoded again,
//! sharper, up to full size — as text bitmaps are — and draws the level it had
//! until the new one is on the GPU.
//!
//! All of it within `config.image_memory_mb` (file-only). Past it, the cards
//! smallest on screen step down first, so the one being looked at stays sharp.
//!
//! Full size is iced's own path handle: decoded on its worker, and held only
//! on the GPU. A smaller level is decoded here, off the main thread, and handed
//! over as pixels — held twice, in the handle and on the GPU, which the budget
//! counts. A level is pinned (`image::allocate`) while it's installed: that's
//! how its upload is known to have finished, and it keeps iced from dropping a
//! card it hasn't drawn this frame. A card that leaves the screen lets go of
//! its level, and is decoded again if it comes back.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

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

/// Halvings stop before a level's longer side drops under this: a card
/// smaller on screen than this is rare, and below it the level saves little.
const MIN_SIDE: u32 = 64;

const MB: usize = 1024 * 1024;

/// The image cards' pictures, and what's under way to replace them.
#[derive(Default)]
pub(super) struct Images {
    /// What each image card draws, by node id.
    pub(super) handles: HashMap<String, image::Handle>,
    /// The level each handle here was decoded at, for the cards whose handle
    /// is one of ours (not a held picture's).
    levels: HashMap<String, Level>,
    /// Each file's full size, as it's drawn (turned by its EXIF), once read;
    /// `None` for one that can't be decoded, which isn't tried again.
    sizes: HashMap<PathBuf, Option<(u32, u32)>>,
    /// Cards with a level on its way. One at a time: another is asked for
    /// once it lands, if the view has moved on meanwhile.
    fetching: HashMap<String, PathBuf>,
}

impl Images {
    /// Whether card `id` has a picture to draw, or one on its way.
    #[cfg(test)]
    pub(super) fn asked_for(&self, id: &str) -> bool {
        self.handles.contains_key(id) || self.fetching.contains_key(id)
    }

    /// The halvings card `id`'s picture is drawn at, if it has one.
    #[cfg(test)]
    pub(super) fn step_of(&self, id: &str) -> Option<u8> {
        self.levels.get(id).map(|level| level.step)
    }

    /// Whether a picture is still on its way to some card.
    #[cfg(test)]
    pub(super) fn busy(&self) -> bool {
        !self.fetching.is_empty()
    }
}

/// A card's installed level.
struct Level {
    /// Halvings of the full size: 0 is the picture itself.
    step: u8,
    /// The file it's of — a card can be pointed at another.
    path: PathBuf,
    /// Holds it on the GPU while it's installed.
    _pin: image::Allocation,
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
    /// Full size, which iced decodes from the path itself.
    Full { size: (u32, u32) },
    /// `step` halvings of `size`, as RGBA pixels `width` × `height`.
    Smaller { size: (u32, u32), step: u8, width: u32, height: u32, pixels: Vec<u8> },
    /// Not a picture this can read.
    Unreadable,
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
    /// the budget, and lets go of the ones that have left the screen. Runs
    /// with every refresh of the text bitmaps — every pan and zoom.
    pub(super) fn refresh_images(&mut self) -> Task<Message> {
        let shown = self.images_shown();
        let held = self.held_image_cards();
        let images = &mut self.images;
        // Off screen, or showing another file now: let go.
        let wanted: HashMap<&str, &Shown> = shown.iter().map(|card| (card.id.as_str(), card)).collect();
        images.levels.retain(|id, level| wanted.get(id.as_str()).is_some_and(|card| card.path == level.path));
        images.fetching.retain(|id, path| wanted.get(id.as_str()).is_some_and(|card| card.path == *path));
        images.handles.retain(|id, _| images.levels.contains_key(id) || held.contains(id));

        // The step each card would have, then the budget's say.
        let mut plan: Vec<Planned> = shown
            .iter()
            .enumerate()
            .filter_map(|(at, card)| {
                let size = (*images.sizes.get(&card.path)?)?;
                // Just off screen is nothing anyone's looking at: first to go.
                let area = if card.on_screen { card.pixels.0 * card.pixels.1 } else { 0.0 };
                Some(Planned { at, size, step: step_for(size, card.pixels), area, capped: false })
            })
            .collect();
        within_budget(&mut plan, self.config.image_memory_mb as usize * MB);
        let steps: HashMap<usize, (u8, bool)> = plan.iter().map(|planned| (planned.at, (planned.step, planned.capped))).collect();

        let epoch = self.board_epoch;
        let mut tasks = Vec::new();
        for (at, card) in shown.into_iter().enumerate() {
            if images.fetching.contains_key(&card.id) {
                continue;
            }
            let target = match (images.sizes.get(&card.path), steps.get(&at)) {
                // Read once and found wanting.
                (Some(None), _) => continue,
                (_, Some(&(step, capped))) => {
                    if images.levels.get(&card.id).is_some_and(|level| serves(level.step, step, capped)) {
                        continue;
                    }
                    Target::Step(step)
                }
                _ => Target::Covering(card.pixels.0, card.pixels.1),
            };
            images.fetching.insert(card.id.clone(), card.path.clone());
            let Shown { id, path, .. } = card;
            tasks.push(Task::perform(
                {
                    let path = path.clone();
                    async move { decode(&path, target) }
                },
                move |decoded| Message::ImageDecoded { epoch, id: id.clone(), path: path.clone(), decoded },
            ));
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

    /// The ids of the cards showing a held picture (the welcome board's),
    /// drawn as held rather than decoded: they have no file to decode.
    fn held_image_cards(&self) -> Vec<String> {
        self.nodes
            .iter()
            .filter(|node| node.file.as_ref().is_some_and(|file| self.held_images.contains_key(file)))
            .map(|node| node.id.clone())
            .collect()
    }

    /// Brings the handles into line with `self.nodes`, after they've been
    /// replaced — an undo, a change merged from disk, another vault root: a
    /// card still showing the file it was keeps its level (made from pixels,
    /// a level's handle has an id of its own, and a new one would be
    /// uploaded again), a held picture is drawn as held, and the rest go.
    /// [`Self::refresh_images`] asks for what's on screen.
    pub(super) fn sync_images(&mut self) {
        let files: HashMap<&str, PathBuf> = self
            .nodes
            .iter()
            .filter(|node| node.node_kind() == NodeKind::Image)
            .filter_map(|node| Some((node.id.as_str(), self.base_path.join(node.file.as_ref()?))))
            .collect();
        let images = &mut self.images;
        images.levels.retain(|id, level| files.get(id.as_str()) == Some(&level.path));
        images.fetching.retain(|id, path| files.get(id.as_str()) == Some(path));
        images.handles.retain(|id, _| images.levels.contains_key(id));
        for node in &self.nodes {
            if let Some(held) = node.file.as_ref().and_then(|file| self.held_images.get(file)) {
                images.handles.insert(node.id.clone(), held.handle.clone());
            }
        }
    }

    /// A decode has finished: a level smaller than full is handed to the GPU,
    /// a full one asked of iced from the path. Either is installed once it's
    /// there ([`Self::image_installed`]), so the card draws what it had until
    /// then rather than nothing.
    pub(super) fn image_decoded(&mut self, epoch: u64, id: String, path: PathBuf, decoded: Decoded) -> Task<Message> {
        if epoch != self.board_epoch {
            return Task::none();
        }
        let (handle, step) = match decoded {
            Decoded::Unreadable => {
                self.images.sizes.insert(path, None);
                self.images.fetching.remove(&id);
                return Task::none();
            }
            Decoded::Full { size } => {
                self.images.sizes.insert(path.clone(), Some(size));
                (image::Handle::from_path(&path), 0)
            }
            Decoded::Smaller { size, step, width, height, pixels } => {
                self.images.sizes.insert(path.clone(), Some(size));
                (image::Handle::from_rgba(width, height, pixels), step)
            }
        };
        // Let go of while it was decoding: off screen, or another file now.
        if self.images.fetching.get(&id) != Some(&path) {
            return Task::none();
        }
        image::allocate(handle.clone()).map(move |allocation| Message::ImageInstalled {
            epoch,
            id: id.clone(),
            path: path.clone(),
            step,
            handle: handle.clone(),
            allocation: allocation.ok(),
        })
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
            self.images.sizes.insert(path, None);
            return Task::none();
        };
        self.images.handles.insert(id.clone(), handle);
        self.images.levels.insert(id, Level { step, path, _pin: pin });
        self.cache.clear();
        // The view may have moved on while it decoded, and a size learned
        // here may change what the budget allows the rest.
        self.refresh_images()
    }
}

/// A card's place in the budget.
struct Planned {
    /// Its place among the cards shown.
    at: usize,
    size: (u32, u32),
    step: u8,
    /// Device pixels it covers on screen: the smallest step down first.
    area: f32,
    /// Stepped down below what it needs, by the budget.
    capped: bool,
}

/// `size` halved `step` times, never to nothing.
fn halved((width, height): (u32, u32), step: u8) -> (u32, u32) {
    ((width >> step).max(1), (height >> step).max(1))
}

/// The most halvings `size` can take before its longer side drops under
/// [`MIN_SIDE`].
fn max_step(size: (u32, u32)) -> u8 {
    let mut step = 0;
    while step < 16 && halved(size, step + 1).0.max(halved(size, step + 1).1) >= MIN_SIDE {
        step += 1;
    }
    step
}

/// The most halvings of `size` that still cover `pixels` on screen.
pub(super) fn step_for(size: (u32, u32), pixels: (f32, f32)) -> u8 {
    let mut step = 0;
    while step < max_step(size) {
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

/// Whether a level `have` halvings down still serves where `want` are wanted:
/// sharp enough, and no more than a step sharper than it need be — so a small
/// zoom back out doesn't decode it again. Held to the budget's step exactly,
/// where that's what decided it, or one a step sharper would stay over it.
fn serves(have: u8, want: u8, capped: bool) -> bool {
    have <= want && (have + 1 >= want) && !(capped && have < want)
}

/// Steps cards down until all of them fit in `budget` bytes: the smallest on
/// screen first, each as far as it goes before the next, so the card being
/// looked at — the largest — is the last to lose anything.
fn within_budget(plan: &mut [Planned], budget: usize) {
    let mut total: usize = plan.iter().map(|planned| cost(planned.size, planned.step)).sum();
    let mut order: Vec<usize> = (0..plan.len()).collect();
    order.sort_by(|&a, &b| plan[a].area.total_cmp(&plan[b].area));
    for at in order {
        let planned = &mut plan[at];
        while total > budget && planned.step < max_step(planned.size) {
            total -= cost(planned.size, planned.step);
            planned.step += 1;
            planned.capped = true;
            total += cost(planned.size, planned.step);
        }
        if total <= budget {
            break;
        }
    }
}

/// Decodes the picture at `path` for `target`. Full size is left to iced,
/// which decodes a path itself, so only its size is read; smaller, it's
/// decoded here, averaged down, and turned the way its EXIF says, as iced's
/// own loader turns it — or the card would turn as it reached full size.
/// Averaged down before it's turned, so only the small one is turned.
pub(super) fn decode(path: &Path, target: Target) -> Decoded {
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
    let step = match target {
        Target::Step(step) => step.min(max_step(size)),
        Target::Covering(width, height) => step_for(size, (width, height)),
    };
    if step == 0 {
        return Decoded::Full { size };
    }
    let Ok(picture) = ::image::DynamicImage::from_decoder(decoder) else {
        return Decoded::Unreadable;
    };
    let (width, height) = halved(stored, step);
    let mut small = picture.thumbnail_exact(width, height);
    small.apply_orientation(orientation);
    let small = small.into_rgba8();
    let (width, height) = small.dimensions();
    Decoded::Smaller { size, step, width, height, pixels: small.into_raw() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::CanvasNode;

    #[test]
    fn only_image_cards_on_screen_are_asked_for() {
        let file = |id: &str, file: &str| CanvasNode {
            kind: "file".to_owned(),
            text: None,
            file: Some(file.to_owned()),
            ..thinkboard_core::fixtures::node(id)
        };
        let far = CanvasNode { x: 100_000.0, ..file("far", "far.png") };
        let app = super::super::update_tests::app_with(
            vec![file("img", "sketch.png"), file("note", "Ideas.md"), file("doc", "paper.pdf"), far],
            Vec::new(),
        );
        let shown: Vec<String> = app.images_shown().into_iter().map(|card| card.id).collect();
        assert_eq!(shown, ["img"], "an image card, and only one on screen");
    }

    const PHOTO: (u32, u32) = (4032, 3024);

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
        // Tiny on screen stops at the smallest level worth having.
        let step = step_for(PHOTO, (4.0, 3.0));
        assert!(halved(PHOTO, step).0 >= MIN_SIDE && halved(PHOTO, step + 1).0 < MIN_SIDE);
        assert_eq!(step_for((40, 30), (4.0, 3.0)), 0);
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
        let planned = |at, step, area| Planned { at, size: PHOTO, step, area, capped: false };
        // One photo looked at closely, three small beside it.
        let mut plan = vec![planned(0, 3, 200.0), planned(1, 0, 9000.0), planned(2, 3, 100.0), planned(3, 3, 300.0)];
        let full = cost(PHOTO, 0);
        within_budget(&mut plan, full + 3 * cost(PHOTO, 4));
        assert_eq!(plan[1].step, 0, "the one looked at keeps full size");
        assert!(!plan[1].capped);
        assert!(plan.iter().map(|p| cost(p.size, p.step)).sum::<usize>() <= full + 3 * cost(PHOTO, 4));
        assert!(plan[2].capped && plan[2].step > 3, "the smallest stepped down");

        // Over budget with the large one alone: it steps down too.
        let mut alone = vec![planned(0, 0, 9000.0)];
        within_budget(&mut alone, full / 2);
        assert_eq!(alone[0].step, 1);
        assert!(alone[0].capped);

        // Under budget, nothing changes.
        let mut roomy = vec![planned(0, 0, 9000.0), planned(1, 3, 10.0)];
        within_budget(&mut roomy, 512 * MB);
        assert!(roomy.iter().all(|p| !p.capped));
    }

    #[test]
    fn a_photo_is_decoded_small_and_turned_as_its_exif_says() {
        // A JPEG stored 64×32, its EXIF saying to turn it a quarter: drawn
        // 32×64, at full size and smaller alike.
        let dir = std::env::temp_dir().join(format!("thinkboard-images-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("turned.jpg");
        std::fs::write(&path, jpeg_turned_a_quarter(256, 128)).unwrap();

        match decode(&path, Target::Step(0)) {
            Decoded::Full { size } => assert_eq!(size, (128, 256)),
            other => panic!("{other:?}"),
        }
        match decode(&path, Target::Covering(64.0, 128.0)) {
            Decoded::Smaller { size, step, width, height, pixels } => {
                assert_eq!(size, (128, 256));
                assert_eq!(step, 1);
                assert_eq!((width, height), (64, 128));
                assert_eq!(pixels.len(), 64 * 128 * 4);
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(decode(&dir.join("missing.jpg"), Target::Step(1)), Decoded::Unreadable));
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
