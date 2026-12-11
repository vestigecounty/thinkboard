//! CPU rasterization of node text into bitmaps.
//!
//! Continuous zoom cannot use iced's normal text path: glyphs are cached by
//! pixel size, so every animation frame re-rasterizes all visible text.
//! Instead, when a zoom gesture starts, each text node is snapshotted once
//! into an RGBA bitmap (at the current scale, retina density) and the GPU
//! scales the bitmap during the animation — same trick browsers use for
//! pinch zoom. Crisp real text returns when the zoom settles.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use cosmic_text::{
    Align, Attrs, AttrsList, Buffer, BufferLine, Color as CosmicColor, Family, FontSystem,
    Feature, FeatureTag, FontFeatures, LineEnding, Metrics, Shaping, Style, SwashCache, Weight, Wrap,
    fontdb,
};
use iced::Color;
use iced::widget::image;

use super::markdown;
use super::md_edit;
use super::syntax::Syntax;
use crate::theme::Theme;
use thinkboard_core::embed::Embeds;

/// A card's Markdown and what its `![[…]]` embeds read as: what a card's text
/// is laid out from, and so what every cache of a layout, a measurement or a
/// bitmap has to be keyed by — the text alone would keep drawing a note as it
/// was before it changed on disk. Text with no embeds to read (a cluster's
/// title, a ghost, a test's) passes as itself, through `From<&str>`.
#[derive(Clone, Copy)]
pub struct CardText<'a> {
    pub text: &'a str,
    pub embeds: &'a Embeds,
    /// The embed being edited where it's drawn, by its number in the card
    /// (`markdown::Span::embedded`), and the height (logical px) its editor
    /// takes: laid out as room of that height beside its bar, which the
    /// editor is put over.
    pub hole: Option<(u16, f32)>,
}

static NO_EMBEDS: Embeds = Embeds::NONE;

impl<'a> CardText<'a> {
    pub fn new(text: &'a str, embeds: &'a Embeds) -> Self {
        CardText { text, embeds, hole: None }
    }
}

impl<'a> From<&'a str> for CardText<'a> {
    fn from(text: &'a str) -> Self {
        CardText::new(text, &NO_EMBEDS)
    }
}

impl<'a> From<&'a String> for CardText<'a> {
    fn from(text: &'a String) -> Self {
        text.as_str().into()
    }
}

impl CardText<'_> {
    fn spans(&self) -> Vec<markdown::Span> {
        markdown::parse_with(self.text.trim(), self.embeds)
    }

    /// What a cache keyed by the text takes beside it: what its embeds read as
    /// ([`Embeds::fingerprint`]), and the room held for one being edited.
    fn fingerprint(&self) -> u64 {
        let embeds = self.embeds.fingerprint(self.text);
        match self.hole {
            None => embeds,
            Some((embed, height)) => {
                use std::hash::{DefaultHasher, Hash, Hasher};
                let mut hasher = DefaultHasher::new();
                (embeds, embed, bucket(height)).hash(&mut hasher);
                hasher.finish()
            }
        }
    }

    /// Whether any of it may hold `marker`, in its own text or in a note it
    /// embeds: for a drawing pass that skips fetching a layout when it can't.
    pub fn may_hold(&self, marker: char) -> bool {
        self.text.contains(marker) || self.fingerprint() != 0
    }
}

/// Raster density multiplier over the logical size: 2x for retina backing
/// plus a 2x reserve, so a bitmap stays sharp while zooming in up to twice
/// the scale it was captured at.
const RASTER_DENSITY: f32 = 4.0;

/// Ceiling on the raster scale itself — the cost/quality knob.
///
/// Rasterizing is dominated by the glyph size the shaper works at
/// (`font_size * scale`), not by how many pixels the texture ends up with, so
/// bounding the scale is what bounds the cost. Bounding only the *dimensions*
/// (see [`MAX_DIMENSION`]) made resolution depend on a card's size for no good
/// reason, and backwards at that: a 250 px card was left at 8.19x while an
/// 800 px card, holding far more text, was held to 2.56x.
///
/// At scale `k` a card is pixel-exact on a 2x display up to zoom `k / 2`, and
/// keeps its full re-raster reserve up to `k / RASTER_DENSITY`. So 6.0 is sharp
/// through zoom 3 and reserved through 1.5; past that a card softens until the
/// zoom settles, and stays slightly soft at the very top of the zoom range.
const MAX_SCALE: f32 = 6.0;

/// Cap on bitmap dimensions. Unlike [`MAX_SCALE`] this is a hard constraint,
/// not a quality choice: a texture past this fragments across atlas layers and
/// can take iced several frames to allocate, leaving the node blank meanwhile.
/// It still binds before `MAX_SCALE` on large cards, which is unavoidable —
/// the same scale simply needs more texture on a bigger card.
const MAX_DIMENSION: f32 = 2048.0;

/// The tallest a text card auto-grows before its content scrolls instead.
///
/// A card's bitmap is capped at [`MAX_DIMENSION`] on its longest side, so a
/// card taller than that loses resolution in proportion: at 1024 the raster is
/// exactly retina, by 2048 it is 1:1, and past that the bitmap holds *less*
/// detail than the card is — a long card renders visibly soft. Rather than let
/// a card grow until it blurs, growth stops here and the overflow scrolls,
/// which also forces the scrollbar on regardless of the setting (see
/// `Board::scrollable`) so the rest stays reachable.
pub const MAX_AUTO_HEIGHT: f32 = MAX_DIMENSION / 2.0;

/// Floor on bitmap dimensions (longest side). Zoomed all the way out, a node's
/// on-screen size is tiny, so a zoom-proportional scale would bake a ~100 px
/// texture that's a blurry mess the instant you zoom in (before the re-raster
/// lands). Baking at least this resolution keeps the first zoom-in sharp.
const MIN_DIMENSION: f32 = 512.0;

/// Matches `canvas::Text::default()`, which uses `LineHeight::Relative(1.2)`
/// (unlike iced widgets, which default to 1.3).
pub const LINE_HEIGHT: f32 = 1.2;

// --- Card text geometry -----------------------------------------------------
//
// A text card's outer width breaks down, from the edge inward, as: `CARD_H_PAD`
// of card chrome, then `MD_PADDING` of text inset per side, then the text wrap
// column. When a card auto-sizes to its text it adds `NODE_PAD_X` / `NODE_PAD_Y`
// around the measured extent. These live here — the one module both the app
// (which sizes cards) and the board (which draws them) depend on — so the sizing
// and drawing geometry can't drift apart; a mismatch reflows or clips the text.

/// Horizontal padding (logical px per side) inset into the wrap column when
/// rendering Markdown, so left-aligned lines have a left margin. The editor
/// insets the same amount, so entering edit mode doesn't reflow.
pub(crate) const MD_PADDING: f32 = 8.0;

/// Card chrome (world px) between a card's outer width and its text wrap column.
pub(crate) const CARD_H_PAD: f32 = 12.0;

/// Horizontal and vertical padding (world px) added around a node's measured
/// text when it auto-sizes to fit.
pub(crate) const NODE_PAD_X: f32 = 24.0;
pub(crate) const NODE_PAD_Y: f32 = 20.0;

/// Smallest wrap column ever handed to the shaper, so a sliver-width card still
/// lays out a (clipped) line rather than collapsing.
const MIN_TEXT_WRAP: f32 = 20.0;

/// The wrap width to measure or draw a card's Markdown at, for a card of outer
/// `width`. This is the `wrap_width` [`measure_markdown`], [`snapshot_markdown`],
/// and [`with_markdown_layout`] expect — they inset `MD_PADDING` a side of it
/// themselves.
pub fn card_text_wrap(width: f32) -> f32 {
    (width - CARD_H_PAD).max(MIN_TEXT_WRAP)
}

/// The inner column the editor lays a card's text out in, for a card of outer
/// `width`: [`card_text_wrap`] minus the `MD_PADDING` inset each side. The editor
/// measures with [`measure_source`], which — unlike [`measure_markdown`] — does
/// not apply that inset, so it passes this column explicitly. Keeping the two in
/// lockstep is what stops a card reflowing as you enter or leave edit mode.
pub(crate) fn editor_text_wrap(width: f32) -> f32 {
    (card_text_wrap(width) - 2.0 * MD_PADDING).max(MIN_TEXT_WRAP)
}

struct Raster {
    font_system: FontSystem,
    cache: SwashCache,
}

static RASTER: Mutex<Option<Raster>> = Mutex::new(None);

/// Fonts a theme embedded (decoded to sfnt bytes), loaded into the DB on first
/// use so their named families match. Set before `warm_up`.
static EMBEDDED_FONTS: Mutex<Option<Vec<Vec<u8>>>> = Mutex::new(None);

/// Registers decoded theme fonts to load into the font database.
pub fn set_embedded_fonts(fonts: Vec<Vec<u8>>) {
    *EMBEDDED_FONTS.lock().unwrap() = Some(fonts);
    *FAMILIES.lock().unwrap() = None; // the database will gain their families
}

/// Adds theme fonts to the font database *after* it has been built — a theme
/// swapped while the app is running, rather than one read at startup.
///
/// [`set_embedded_fonts`] only works before the first [`with_raster`], since
/// that's when the database is assembled. This takes the other path and loads
/// straight into the live database, then drops the layout and measurement
/// caches: both are keyed by text and size but shaped with whatever faces were
/// resolvable at the time, so entries from before the swap would keep the old
/// typeface on screen.
pub fn add_embedded_fonts(fonts: Vec<Vec<u8>>) {
    if fonts.is_empty() {
        clear_caches(); // the family *names* may still have changed
        return;
    }
    with_raster(|raster| {
        let db = raster.font_system.db_mut();
        for data in fonts {
            db.load_font_data(data);
        }
    });
    *FAMILIES.lock().unwrap() = None; // the database just gained their families
    clear_caches();
}

/// Every font family the rasterizer can actually draw with, sorted for display.
///
/// Read from the same database the board renders through, so a family offered
/// here is one that will resolve — rather than a list from elsewhere that might
/// name faces this font system can't see. Includes whatever a theme embedded,
/// which is why the picker shows a theme's bundled typeface alongside the
/// installed ones.
///
/// Families whose name starts with `.` are left out: those are the platform's
/// private faces (`.SF NS`, `.LastResort`), which are not meant to be asked for
/// by name and mostly render as fallback if you do.
pub fn families() -> Vec<FontFamily> {
    // Cached because probing every family costs ~8 ms, and the picker is opened
    // on a keystroke. Invalidated only where the font *database* changes — not
    // by `clear_caches`, which the font preview calls on every arrow press.
    if let Some(cached) = FAMILIES.lock().unwrap().as_ref() {
        return cached.clone();
    }
    let families = with_raster(|raster| {
        // One pass over the faces for the names and, per name, the faces
        // carrying it — which give both the weight to ask for and the ids
        // [`renders_own_name`] checks the shaped glyphs against.
        let mut faces: HashMap<String, Vec<Face>> = HashMap::new();
        let db = raster.font_system.db();
        for face in db.faces() {
            if !lays_out_text(db, face.id) {
                continue;
            }
            for (name, _) in &face.families {
                if name.starts_with('.') {
                    continue;
                }
                faces.entry(name.clone()).or_default().push(Face {
                    id: face.id,
                    weight: face.weight.0,
                    upright: face.style == fontdb::Style::Normal,
                });
            }
        }
        let mut names: Vec<String> = faces.keys().cloned().collect();
        names.sort_by_key(|name| name.to_lowercase());
        names.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
        names
            .into_iter()
            .map(|name| {
                let own = faces.get(&name).map(Vec::as_slice).unwrap_or_default();
                let weight = nearest_weight(own, REGULAR);
                let ids: Vec<fontdb::ID> = own.iter().map(|face| face.id).collect();
                FontFamily {
                    legible: renders_own_name(&mut raster.font_system, &name, &ids, weight),
                    weight,
                    name,
                }
            })
            .collect::<Vec<_>>()
    });
    *FAMILIES.lock().unwrap() = Some(families.clone());
    families
}

/// The last [`families`] scan. Costly to produce and stable until a font is
/// loaded, which only a theme swap does.
static FAMILIES: Mutex<Option<Vec<FontFamily>>> = Mutex::new(None);

/// A font family the picker can offer.
#[derive(Clone)]
pub struct FontFamily {
    pub name: String,
    /// The upright weight to ask this family for — see [`family_weights`].
    pub weight: u16,
    /// Whether the family's own name is readable set in it.
    ///
    /// macOS ships dozens of faces with no Latin glyphs at all — Arabic, Thai,
    /// Devanagari, and the whole Noto script set — and their names come out as
    /// tofu boxes. A picker that draws every row in its own face therefore has
    /// half its rows unreadable, naming fonts you then can't identify.
    pub legible: bool,
}

/// What a regular and a bold nominally weigh.
const REGULAR: u16 = 400;
const BOLD: u16 = 700;

/// The weights `family` actually ships, nearest to a regular and a bold —
/// `None` if the font database has no upright face under that name.
///
/// **Asking for a weight a family hasn't got doesn't get you its nearest one,
/// it gets you a different font.** The shaper matches weight exactly and falls
/// back to the system face when nothing matches, and a surprising number of
/// families have no 400 at all: Futura's regular is 500, Arial Black's is 900,
/// Skia reports 5. Left alone, choosing one of those would silently render the
/// board in the system font instead — the same failure the synthesized faces in
/// `synth_weight_faces` exist to prevent for a theme's embedded fonts.
pub fn family_weights(family: &str) -> Option<(u16, u16)> {
    with_raster(|raster| {
        let faces: Vec<Face> = raster
            .font_system
            .db()
            .faces()
            .filter(|face| face.families.iter().any(|(name, _)| name == family))
            .map(|face| Face {
                id: face.id,
                weight: face.weight.0,
                upright: face.style == fontdb::Style::Normal,
            })
            .collect();
        (!faces.is_empty())
            .then(|| (nearest_weight(&faces, REGULAR), nearest_weight(&faces, BOLD)))
    })
}

/// One face of a family: enough to pick a weight and to recognise the face
/// again in a shaped glyph.
struct Face {
    id: fontdb::ID,
    weight: u16,
    upright: bool,
}

/// The weight among `faces` closest to `target`, preferring the heavier of two
/// equally close ones (a bold that lands between two faces should read as bold).
///
/// Upright faces only — except in a family that hasn't got one, which is not the
/// oddity it sounds: Zapfino, Apple Chancery, Brush Script and Snell Roundhand
/// are all script faces macOS marks italic throughout. Weighing those against a
/// family's roman would pick the wrong face; excluding them outright would drop
/// four perfectly pickable fonts off the list.
fn nearest_weight(faces: &[Face], target: u16) -> u16 {
    let upright = faces.iter().any(|face| face.upright);
    faces
        .iter()
        .filter(|face| face.upright || !upright)
        .map(|face| face.weight)
        .min_by_key(|&weight| (weight.abs_diff(target), u16::MAX - weight))
        .unwrap_or(target)
}

/// Whether `name` shapes to real glyphs *from its own faces*.
///
/// Two ways it doesn't. A character the face has no glyph for shapes to
/// `.notdef` — glyph 0, the tofu box. Before that, though, the shaper
/// substitutes another font that does have the character, which comes out
/// legible but in the wrong typeface — a row that quietly shows you a different
/// font than the one it names. Both are caught by the same check, since a
/// substituted glyph carries the *other* face's id.
fn renders_own_name(
    font_system: &mut FontSystem,
    name: &str,
    own: &[fontdb::ID],
    weight: u16,
) -> bool {
    const PROBE_PX: f32 = 16.0;
    let mut buffer = Buffer::new(font_system, Metrics::new(PROBE_PX, PROBE_PX));
    buffer.set_text(
        font_system,
        name,
        // At the family's own weight, or this rejects every family without a
        // 400 face — which is what it's for, not what it's testing.
        &Attrs::new().family(Family::Name(name)).weight(Weight(weight)),
        // `Basic` rather than `Advanced`: this asks which glyphs exist, not how
        // they'd be composed, and it runs once per family in the database.
        Shaping::Basic,
        None,
    );
    buffer.shape_until_scroll(font_system, false);
    buffer.layout_runs().all(|run| {
        run.glyphs
            .iter()
            .all(|glyph| glyph.glyph_id != 0 && own.contains(&glyph.font_id))
    })
}

/// Whether a face declares horizontal metrics, i.e. can say how wide its
/// glyphs are.
///
/// macOS ships one bitmap-only font — `GB18030 Bitmap` — whose `hhea` puts the
/// count at zero, and swash reads an advance from it as `(count - 1) * 4`: an
/// overflow panic in a debug build, a nonsense offset in a release one. The
/// panic happens inside the raster mutex, which poisons it and takes *all* text
/// down with it.
///
/// A font that can't say how wide its glyphs are can't lay out text at all, so
/// it's dropped from the list rather than handled downstream — and dropped
/// before anything shapes with it, since the probe in [`renders_own_name`]
/// would be the first thing to fall over.
fn lays_out_text(db: &fontdb::Database, id: fontdb::ID) -> bool {
    db.with_face_data(id, |data, face_index| {
        // In a collection, each font has its own table directory, and the
        // offsets in it are from the start of the *file* either way.
        let header = if data.get(..4) == Some(&b"ttcf"[..]) {
            let at = 12 + face_index as usize * 4;
            match data.get(at..at + 4).and_then(|b| b.try_into().ok()) {
                Some(b) => u32::from_be_bytes(b) as usize,
                None => return false,
            }
        } else {
            0
        };
        let Some(tables) = data
            .get(header + 4..header + 6)
            .map(|b| u16::from_be_bytes([b[0], b[1]]) as usize)
        else {
            return false;
        };
        (0..tables).any(|i| {
            let at = header + 12 + i * 16;
            let Some(record) = data.get(at..at + 16) else {
                return false;
            };
            if &record[0..4] != b"hhea" {
                return false;
            }
            let Ok(offset) = record[8..12].try_into().map(u32::from_be_bytes) else {
                return false;
            };
            // `numberOfHMetrics` is the last of hhea's 36 bytes.
            let at = offset as usize + 34;
            data.get(at..at + 2).is_some_and(|b| u16::from_be_bytes([b[0], b[1]]) > 0)
        })
    })
    .unwrap_or(false)
}

fn with_raster<R>(f: impl FnOnce(&mut Raster) -> R) -> R {
    // Recovered rather than propagated: what's behind this lock is caches and a
    // font database, so a thread that panicked mid-shape leaves nothing an
    // onlooker can act on wrongly — whereas taking the poison would turn one bad
    // font into an app with no text at all, permanently.
    let mut guard = RASTER.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let raster = guard.get_or_insert_with(|| {
        let mut db = cosmic_text::fontdb::Database::new();
        // The system UI faces: an upright face (regular/bold via the weight
        // axis), a real italic face (without it, italic mis-matches whatever
        // italic font is loaded), and a monospace face for code. Missing files
        // are ignored.
        for path in crate::platform::UI_FONT_FILES {
            let _ = db.load_font_file(path);
        }
        // "Via the weight axis" only once the axis has a face to be asked
        // through — see `register_variable_weights`.
        register_ui_families(&mut db);
        // Always pull in installed system fonts: they're the raster db's only
        // source of glyph fallback, so scripts the UI font lacks (CJK, emoji,
        // symbols) resolve to an installed face instead of rendering as tofu.
        // A theme's named font (e.g. "Inter") also matches from here.
        db.load_system_fonts();
        // Fonts the theme embedded (decoded elsewhere); their name tables
        // register the families the theme's `--font-*` variables reference.
        if let Some(fonts) = EMBEDDED_FONTS.lock().unwrap().take() {
            for data in fonts {
                db.load_font_data(data);
            }
        }
        Raster {
            font_system: FontSystem::new_with_locale_and_db("en-US".to_owned(), db),
            cache: SwashCache::new(),
        }
    });
    f(raster)
}

/// Weights a variable face is registered at besides its own: the CSS steps a
/// theme's `weight_bold` lands on, 700, which the editor and the settings
/// headings ask for by name — and 400, for a face whose own default isn't:
/// SF Mono's is 295, so code at a regular weight never matched it.
const VARIABLE_WEIGHTS: &[u16] = &[400, 500, 600, 700, 800];

/// Readies the platform's UI families in `db`: every variable face given its
/// weights, and the mono family made the generic `monospace`
/// (see `platform::UI_MONO_NAME`). Run on both font databases — this one and
/// iced's — so the two resolve a family to the same face.
pub fn register_ui_families(db: &mut fontdb::Database) {
    register_variable_weights(db, crate::platform::UI_FONT_NAME);
    if let Some(mono) = crate::platform::UI_MONO_NAME
        && db.faces().any(|face| face.families.iter().any(|(name, _)| name == mono))
    {
        register_variable_weights(db, mono);
        db.set_monospace_family(mono);
    }
}

/// Registers every variable face of `family` again at each weight in
/// [`VARIABLE_WEIGHTS`] its `wght` axis reaches — the same bytes under a second
/// face record, so it costs no memory.
///
/// **Without this, bold in the system font is SF Mono.** A variable font is
/// registered once, at its default weight, and the shaper matches weight
/// exactly: asked for `.SF NS` at 700 it finds no such face and falls back to
/// whichever system face has one — on macOS a monospace one. Every bold run
/// and heading on the built-in theme rendered that way, in bitmaps and in the
/// editor alike; a theme with embedded fonts was spared only because
/// `synth_weight_faces` already stamps those. cosmic-text instances a face at
/// the *requested* weight through its `wght` axis, so the alias is a real bold,
/// not a faux one — the stamped copies rely on the same thing.
///
/// Used on both font databases, through [`register_ui_families`].
pub fn register_variable_weights(db: &mut fontdb::Database, family: &str) {
    let in_family =
        |face: &fontdb::FaceInfo| face.families.iter().any(|(name, _)| name == family);
    let faces: Vec<fontdb::FaceInfo> = db.faces().filter(|face| in_family(face)).cloned().collect();
    for face in faces {
        let reached: Vec<u16> = db
            .with_face_data(face.id, |data, _| {
                VARIABLE_WEIGHTS
                    .iter()
                    .copied()
                    .filter(|&weight| crate::theme::wght_axis_reaches(data, weight))
                    .collect()
            })
            .unwrap_or_default();
        for weight in reached {
            // The system font directory holds the same file again, so a second
            // pass over the family would otherwise alias it twice.
            let taken = db.faces().any(|other| {
                in_family(other) && other.style == face.style && other.weight.0 == weight
            });
            if !taken {
                db.push_face_info(fontdb::FaceInfo { weight: fontdb::Weight(weight), ..face.clone() });
            }
        }
    }
}

/// Loads the font database up-front so the first zoom gesture doesn't pay
/// for it.
pub fn warm_up() {
    with_raster(|_| ());
}

/// How wide `text` is when set as `run` is set — the run's face, weight,
/// slant, features and size — for placing something over part of a run, as a
/// search hit is placed over its word.
///
/// Measured in the body's regular weight instead, a hit in a heading or in
/// bold landed short of its word, the gap growing with the text before it:
/// "Thin" then a highlighted "Board", the k under the fill.
pub fn run_advance(text: &str, run: &TextRun, theme: &Theme) -> f32 {
    if text.is_empty() {
        return 0.0;
    }
    let (family, features) = if run.mono {
        (theme.font_mono.map(Family::Name).unwrap_or(Family::Monospace), theme.font_features_mono)
    } else {
        (
            theme.font_text.map(Family::Name).unwrap_or(Family::Name(crate::platform::UI_FONT_NAME)),
            theme.font_features,
        )
    };
    let weight = if run.bold { theme.weight_bold } else { theme.weight_normal };
    let mut attrs = with_features(Attrs::new().family(family), features).weight(Weight(weight));
    if run.italic {
        attrs = attrs.style(Style::Italic);
    }
    if run.marker {
        attrs = tabular(attrs);
    }
    with_raster(|raster| {
        let font_system = &mut raster.font_system;
        let mut buffer = Buffer::new(font_system, Metrics::new(run.size, run.size * LINE_HEIGHT));
        buffer.set_size(font_system, None, None);
        buffer.set_text(font_system, text, &attrs, Shaping::Advanced, None);
        buffer.shape_until_scroll(font_system, false);
        buffer.layout_runs().map(|line| line.line_w).fold(0.0, f32::max)
    })
}

/// A text node rendered to a bitmap.
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub handle: image::Handle,
    /// The zoom the bitmap was requested for; when the settled camera zoom
    /// drifts too far from this, the node should re-raster.
    pub zoom: f32,
    /// The raster scale actually used (after capping). If a re-raster would
    /// land on the same scale, the snapshot is still fresh.
    pub scale: f32,
    /// GPU texture footprint in bytes (pixel_width × pixel_height × 4), for the
    /// FPS meter's VMEM readout.
    pub bytes: usize,
    /// What it's a picture of: the text it was made from (hashed), and the
    /// size it was laid out at — the wrap width comes from it. A card changed
    /// since would show it saying what it said before, or stretched over its
    /// new size, its lines still wrapped at the old width.
    made_of: (u64, f32, f32),
}

impl Snapshot {
    /// Whether this is `text` laid out at `width` × `height`.
    pub fn depicts<'a>(&self, text: impl Into<CardText<'a>>, width: f32, height: f32) -> bool {
        self.made_of == (text_hash(text.into()), width, height)
    }

    /// Whether it was laid out at `width` × `height`. A card of any other
    /// size would stretch it to fit — the cheap half of [`Snapshot::depicts`],
    /// for drawing, which has no time to hash every card's text.
    pub fn fits(&self, width: f32, height: f32) -> bool {
        (self.made_of.1, self.made_of.2) == (width, height)
    }
}

fn text_hash(text: CardText) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    text.text.hash(&mut hasher);
    text.fingerprint().hash(&mut hasher);
    hasher.finish()
}

/// The raster scale (texture px per logical px) used for a node at the
/// given zoom, after the dimension cap.
pub fn scale_for(zoom: f32, width: f32, height: f32) -> f32 {
    let longest = width.max(height);
    (zoom * RASTER_DENSITY)
        // What the resolution is actually worth (see MAX_SCALE) …
        .min(MAX_SCALE)
        // … then the hard texture bound, which still binds first on big cards.
        .min(MAX_DIMENSION / longest)
        // The floor wins over both: a tiny on-screen node still bakes enough
        // resolution to survive the first zoom-in.
        .max(MIN_DIMENSION / longest)
}

/// Measures `text` (screen px) as the node editor lays it out: wrapped at
/// `wrap_width * scale`, font `font_size * scale`, matching line height.
/// `family` is the editor's font (theme body font, else SF) so the measured
/// width matches what's drawn. Returns (max line width, total height).
pub fn measure(
    text: &str,
    wrap_width: f32,
    font_size: f32,
    scale: f32,
    family: Option<&str>,
    features: &[Feature],
) -> (f32, f32) {
    let font_px = font_size * scale;
    let line_px = font_px * LINE_HEIGHT;

    // Trailing newlines produce empty buffer lines that may not emit
    // layout runs; floor the height by the logical line count so a card
    // grows the moment Enter is pressed.
    let logical_lines = text.lines().count() + usize::from(text.ends_with('\n'));

    if text.trim().is_empty() {
        return (0.0, logical_lines.max(1) as f32 * line_px);
    }

    let family = family.map(Family::Name).unwrap_or(Family::Name(crate::platform::UI_FONT_NAME));
    with_raster(|raster| {
        let font_system = &mut raster.font_system;
        let mut buffer = Buffer::new(font_system, Metrics::new(font_px, line_px));
        buffer.set_size(font_system, Some(wrap_width * scale), None);
        buffer.set_text(
            font_system,
            text,
            &with_features(Attrs::new().family(family), features),
            Shaping::Advanced,
            None,
        );
        buffer.shape_until_scroll(font_system, false);

        let mut width: f32 = 0.0;
        let mut lines = 0usize;
        for run in buffer.layout_runs() {
            width = width.max(run.line_w);
            lines += 1;
        }
        (width, lines.max(logical_lines).max(1) as f32 * line_px)
    })
}

/// Like [`measure`], but for the *source* as the live editor styles it: the
/// inner content of bold/italic/code spans is shaped with the matching weight/
/// slant/family (see [`md_edit::emphasis_spans`]), and all of it in the theme's
/// weights and features, as the editor asks for them. Plain [`measure`] shapes
/// everything at 400, so bold content — which is wider — can wrap to more
/// lines than it predicts, leaving the fixed-height editor a line short.
/// Falls back to the same result as [`measure`] for text with no emphasis in
/// a theme whose regular is 400.
pub fn measure_source(
    text: &str,
    wrap_width: f32,
    font_size: f32,
    scale: f32,
    theme: &Theme,
) -> (f32, f32) {
    let font_px = font_size * scale;
    let line_px = font_px * LINE_HEIGHT;

    let logical_lines = text.lines().count() + usize::from(text.ends_with('\n'));
    if text.trim().is_empty() {
        return (0.0, logical_lines.max(1) as f32 * line_px);
    }

    let text_family = theme
        .font_text
        .map(Family::Name)
        .unwrap_or(Family::Name(crate::platform::UI_FONT_NAME));
    let mono_family = theme.font_mono.map(Family::Name).unwrap_or(Family::Monospace);
    // The features the editor shapes with, or this measures a narrower line
    // than it draws: the editor box hugs the measured width with a few pixels
    // of slack, so Primary's Inter — about 2% wider with its alternates on —
    // wrapped a line's last word inside the box while the card, measured at
    // one line, didn't grow for the second. iced has one set for every run
    // (`text::set_font_features`), so code is measured with the prose set
    // too: what the editor does, not what the read view does.
    let features = theme.font_features;
    // And the weights it asks for: the theme's, as iced can name them
    // (`md_edit::Palette`). Code is in the body weight, as the read view has it.
    let normal = Weight(crate::theme::live_weight(theme.weight_normal));
    let bold = Weight(crate::theme::live_weight(theme.weight_bold));

    with_raster(|raster| {
        let font_system = &mut raster.font_system;
        let mut buffer = Buffer::new(font_system, Metrics::new(font_px, line_px));
        buffer.set_size(font_system, Some(wrap_width * scale), None);
        buffer.set_wrap(font_system, Wrap::WordOrGlyph);

        let base = with_features(Attrs::new().family(text_family), features).weight(normal);
        buffer.lines.clear();
        let mut spans = Vec::new();
        for line in text.split('\n') {
            let mut attrs_list = AttrsList::new(&base);
            spans.clear();
            md_edit::emphasis_spans(line, &mut spans);
            for (range, emphasis) in &spans {
                let attrs = match emphasis {
                    md_edit::Emphasis::Bold => base.clone().weight(bold),
                    md_edit::Emphasis::Italic => base.clone().style(Style::Italic),
                    md_edit::Emphasis::Mono => base.clone().family(mono_family),
                };
                attrs_list.add_span(range.clone(), &attrs);
            }
            buffer
                .lines
                .push(BufferLine::new(line, LineEnding::Lf, attrs_list, Shaping::Advanced));
        }
        buffer.shape_until_scroll(font_system, false);

        let mut width: f32 = 0.0;
        let mut lines = 0usize;
        for run in buffer.layout_runs() {
            width = width.max(run.line_w);
            lines += 1;
        }
        (width, lines.max(logical_lines).max(1) as f32 * line_px)
    })
}

/// Measures the source for auto-sizing, taking the card wrap width (as
/// [`measure_markdown`] does) rather than the inner text column: insets
/// `MD_PADDING` a side to lay the source out where the editor will, then adds it
/// back, so the result is directly comparable to [`measure_markdown`]. Sizing a
/// card to this while editing makes it exactly the width the rendered card will
/// be, so the text doesn't reflow when the edit commits.
pub fn measure_source_card(text: &str, wrap_width: f32, font_size: f32, theme: &Theme) -> (f32, f32) {
    let inner = (wrap_width - 2.0 * MD_PADDING).max(1.0);
    let (width, height) = measure_source(text, inner, font_size, 1.0, theme);
    (width + 2.0 * MD_PADDING, height)
}

/// Measures the *rendered* Markdown (max line width, total height) at logical
/// scale, so a card can auto-fit the read view rather than the raw source.
/// Colors don't affect layout, but the theme font family does, so the same
/// theme used to render is passed in.
pub fn measure_markdown<'a>(
    text: impl Into<CardText<'a>>,
    wrap_width: f32,
    font_size: f32,
    theme: &Theme,
) -> (f32, f32) {
    let text = text.into();
    let key = (text.text.trim().to_owned(), text.fingerprint(), bucket(wrap_width), bucket(font_size));
    {
        let mut guard = MEASURE_CACHE.lock().unwrap();
        if let Some(hit) = guard.get_or_insert_with(HashMap::new).get(&key) {
            return *hit;
        }
    }
    let result = measure_markdown_uncached(text, wrap_width, font_size, theme);
    let mut guard = MEASURE_CACHE.lock().unwrap();
    let cache = guard.get_or_insert_with(HashMap::new);
    if cache.len() >= MEASURE_CACHE_CAP {
        cache.clear();
    }
    cache.insert(key, result);
    result
}

fn measure_markdown_uncached(text: CardText, wrap_width: f32, font_size: f32, theme: &Theme) -> (f32, f32) {
    let wrap_px = (wrap_width - 2.0 * MD_PADDING).max(1.0);
    let (width, height) = lay_out_markdown(text, wrap_px, Wrap::WordOrGlyph, font_size, theme);
    // Re-add the padding trimmed from the wrap so the card encloses it.
    (width + 2.0 * MD_PADDING, height)
}

/// The width of the widest word of `text` rendered as Markdown at `font_size`
/// — what a column has to be for nothing to break mid-word. Each word in its
/// own style, so a heading's word is measured at heading size.
///
/// Wrapping only between words, into a column too narrow for any, puts every
/// word on a line of its own; the widest line is the answer. Cached with the
/// other measurements, under a wrap no card has.
pub fn widest_word(text: &str, font_size: f32, theme: &Theme) -> f32 {
    const EVERY_WORD_ALONE: f32 = 0.0;
    let key = (text.trim().to_owned(), 0, bucket(EVERY_WORD_ALONE), bucket(font_size));
    if let Some(hit) = MEASURE_CACHE.lock().unwrap().get_or_insert_with(HashMap::new).get(&key) {
        return hit.0;
    }
    let (width, _) = lay_out_markdown(text.into(), 1.0, Wrap::Word, font_size, theme);
    let mut guard = MEASURE_CACHE.lock().unwrap();
    let cache = guard.get_or_insert_with(HashMap::new);
    if cache.len() >= MEASURE_CACHE_CAP {
        cache.clear();
    }
    cache.insert(key, (width, 0.0));
    width
}

/// Lays out `text` as Markdown in a `wrap_px` column and returns its widest
/// line and its height.
fn lay_out_markdown(text: CardText, wrap_px: f32, wrap: Wrap, font_size: f32, theme: &Theme) -> (f32, f32) {
    let spans = text.spans();
    if spans.is_empty() {
        return (0.0, font_size * LINE_HEIGHT);
    }
    let setting = Setting { wrap_px, wrap, font_size, scale: 1.0, centered: false, center: false, hole: text.hole };
    with_raster(|raster| {
        let laid = lay_out(&mut raster.font_system, &spans, setting, theme);
        (laid.width, laid.height)
    })
}

// --- A card's text laid out: flowing text, and tables as grids --------------
//
// Flowing text is one cosmic-text buffer, which wraps and aligns it. A table
// can't be: its cells have to line up in columns whatever their text, and
// a buffer has one wrap width and no tab stops but uniform ones. So a card is
// laid out as blocks stacked a blank line apart — each stretch of text between
// tables in a buffer of its own, each table cell in one — and the measuring,
// the bitmap and the live text all take their places from [`lay_out`], or
// they'd disagree about where a cell is. A list item can't share a buffer
// either, for the same want of a second width: its text is a buffer of its
// own, beside its bullet ([`flow_pieces`]).

/// Padding between a table cell's text and its rules, and the rules' width,
/// in logical px.
const CELL_PAD_X: f32 = 8.0;
const CELL_PAD_Y: f32 = 4.0;
const RULE_WIDTH: f32 = 1.0;

/// How a card's text is set: its column, how lines break, its body size and
/// the scale it's laid out at (1 for logical px, a bitmap's scale for a
/// snapshot), and whether flowing text is centred.
#[derive(Clone, Copy)]
struct Setting {
    /// The text column, at `scale`.
    wrap_px: f32,
    wrap: Wrap,
    /// The body font size, logical.
    font_size: f32,
    scale: f32,
    /// Whether the text being laid out is centred: the preference, for text
    /// simple enough ([`markdown::is_simple`]).
    centered: bool,
    /// The preference (`center_card_text`), which a note embedded in the text
    /// is centred by in turn, by the same rule, for its own text.
    center: bool,
    /// The embed laid out as room for its editor ([`CardText::hole`]).
    hole: Option<(u16, f32)>,
}

impl Setting {
    fn font_px(self) -> f32 {
        self.font_size * self.scale
    }
}

/// A card's Markdown laid out at one scale.
struct Laid {
    pieces: Vec<Piece>,
    /// Each task's box, drawn rather than set.
    boxes: Vec<LaidBox>,
    /// Table rules, at the layout's scale, relative to its top-left.
    rules: Vec<iced::Rectangle>,
    /// The bar down the side of each embed, likewise.
    bars: Vec<iced::Rectangle>,
    /// Each of the card's own embeds that's drawn, by its number
    /// (`Span::embedded`), and the block it fills, bar to column edge.
    embeds: Vec<(u16, iced::Rectangle)>,
    /// The widest line or table, and the height of the whole.
    width: f32,
    height: f32,
}

/// One buffer and where its top-left goes.
struct Piece {
    buffer: Buffer,
    x: f32,
    y: f32,
    /// The left edge of the block it's in, which a quote's bar stands left
    /// of: a list item's text is set in from it, and an embedded note's
    /// block from the card's.
    left: f32,
    /// A list item's bullet or number, beside its text: the line's bar is
    /// its text's to draw.
    gutter: bool,
}

/// A task's box, as laid out: square, as tall as the text is set, standing
/// on its line as Obsidian's does. At the layout's scale, from its top-left.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TaskBox {
    pub rect: iced::Rectangle,
    pub ticked: bool,
    /// The task it is (`markdown::Span::task`): none in an embedded note.
    pub task: Option<u16>,
}

/// A [`TaskBox`] as [`lay_out`] places it, with what its click target —
/// a run, as any other part of the text — is made from.
#[derive(Debug, Clone, Copy)]
struct LaidBox {
    task_box: TaskBox,
    /// The span it's drawn for (`markdown::Span::task_box`).
    span: usize,
    /// The top of its line, and the size of the text on it.
    line_top: f32,
    size: f32,
    /// The left edge of its block, as [`Piece::left`].
    left: f32,
}

impl LaidBox {
    /// Set further over and down, as a block it's in is.
    fn moved(self, dx: f32, dy: f32) -> Self {
        let rect = iced::Rectangle { x: self.task_box.rect.x + dx, y: self.task_box.rect.y + dy, ..self.task_box.rect };
        LaidBox { task_box: TaskBox { rect, ..self.task_box }, line_top: self.line_top + dy, left: self.left + dx, ..self }
    }
}

/// How far below the baseline a task's box stands, and the room after it
/// before its text, in ems — Obsidian's `top: .2em` and
/// `margin-inline-end: .6em`.
const BOX_DROP: f32 = 0.2;
const BOX_GAP: f32 = 0.6;
/// The room between a number and its task's box, past the space after the
/// number, in ems: Obsidian's stands 0.4em apart, a space about 0.25em.
const BOX_AFTER_NUMBER: f32 = 0.15;

/// The spans one block is made of: a stretch between tables and embeds, one
/// table, or one embedded note.
enum Block {
    Flow(std::ops::Range<usize>),
    Table(std::ops::Range<usize>),
    Embed(std::ops::Range<usize>),
}

/// Splits the spans in `range`, `depth` embeds deep, into blocks: runs of
/// spans in no table, each table, and each note embedded a level deeper —
/// whatever that note holds, tables and embeds of its own included, which are
/// its blocks to split.
fn blocks(spans: &[markdown::Span], range: std::ops::Range<usize>, depth: u8) -> Vec<Block> {
    #[derive(PartialEq)]
    enum Of {
        Flow,
        Table(u16),
        Embed,
    }
    let of = |i: usize| match &spans[i] {
        span if span.embed > depth => Of::Embed,
        span => span.cell.map_or(Of::Flow, |cell| Of::Table(cell.table)),
    };
    let mut blocks = Vec::new();
    let mut start = range.start;
    for i in range.start + 1..=range.end {
        if i < range.end && of(i) == of(start) {
            continue;
        }
        blocks.push(match of(start) {
            Of::Flow => Block::Flow(start..i),
            Of::Table(_) => Block::Table(start..i),
            Of::Embed => Block::Embed(start..i),
        });
        start = i;
    }
    blocks
}

/// How far an embedded note is set in from the text beside it, and how wide
/// the bar down its side is, in logical px — Obsidian's embed, a line in the
/// accent with the note beside it, a little narrower for a card's width.
pub const EMBED_INDENT: f32 = 16.0;
pub const EMBED_BAR_WIDTH: f32 = 2.0;

/// The bar down an embed's side: the accent, solid, as Obsidian draws it —
/// where a quote's is softened, so the two read apart.
pub fn embed_bar_color(theme: &Theme) -> Color {
    theme.accent
}

/// Lays `spans` out, block under block, a blank line apart.
fn lay_out(font_system: &mut FontSystem, spans: &[markdown::Span], setting: Setting, theme: &Theme) -> Laid {
    lay_out_range(font_system, spans, 0..spans.len(), 0, setting, theme)
}

/// [`lay_out`] for the spans in `range`, `depth` embeds deep. A note embedded
/// a level deeper is laid out the same way, in a column narrower by
/// [`EMBED_INDENT`], and set in by it beside its bar.
fn lay_out_range(
    font_system: &mut FontSystem,
    spans: &[markdown::Span],
    range: std::ops::Range<usize>,
    depth: u8,
    setting: Setting,
    theme: &Theme,
) -> Laid {
    let gap = setting.font_px() * LINE_HEIGHT;
    let mut laid = Laid {
        pieces: Vec::new(),
        boxes: Vec::new(),
        rules: Vec::new(),
        bars: Vec::new(),
        embeds: Vec::new(),
        width: 0.0,
        height: 0.0,
    };
    let blocks = blocks(spans, range, depth);
    let mut placed = false;
    for (i, block) in blocks.iter().enumerate() {
        let y = if placed { laid.height + gap } else { 0.0 };
        let (width, height) = match block {
            Block::Flow(range) => {
                // Beside a table or an embed, the paragraph break is the gap
                // between them — and a break with nothing else between two of
                // them is no block at all.
                let apart = |block: Option<&Block>| matches!(block, Some(Block::Table(_) | Block::Embed(_)));
                let (after, before) = (apart(i.checked_sub(1).and_then(|i| blocks.get(i))), apart(blocks.get(i + 1)));
                if (after || before) && spans[range.clone()].iter().all(|span| span.text.trim().is_empty()) {
                    continue;
                }
                let (pieces, boxes, extent) = flow_pieces(font_system, spans, range.clone(), setting, theme, after, before);
                laid.pieces.extend(pieces.into_iter().map(|piece| Piece { y: piece.y + y, ..piece }));
                laid.boxes.extend(boxes.into_iter().map(|laid| laid.moved(0.0, y)));
                extent
            }
            Block::Table(range) => lay_out_table(font_system, spans, range.clone(), setting, theme, y, &mut laid),
            Block::Embed(range) => {
                let indent = EMBED_INDENT * setting.scale;
                let which = spans[range.start].embedded;
                let height = match setting.hole {
                    // Being edited where it's drawn: room for its editor,
                    // which shows the note's source over it, beside its bar.
                    Some((hole, height)) if depth == 0 && which == Some(hole) => height * setting.scale,
                    _ => {
                        // Aligned by the same rule as any card's text, by its
                        // own: centred as the preference says when it's
                        // simple, as it would be on a card of its own.
                        let simple = spans[range.clone()].iter().find(|span| span.embed == depth + 1).is_some_and(|span| span.simple);
                        let inner = Setting {
                            wrap_px: (setting.wrap_px - indent).max(1.0),
                            centered: setting.center && simple,
                            hole: None,
                            ..setting
                        };
                        let note = lay_out_range(font_system, spans, range.clone(), depth + 1, inner, theme);
                        let shift = |r: &iced::Rectangle| iced::Rectangle { x: r.x + indent, y: r.y + y, ..*r };
                        laid.rules.extend(note.rules.iter().map(shift));
                        laid.bars.extend(note.bars.iter().map(shift));
                        laid.boxes.extend(note.boxes.iter().map(|laid| laid.moved(indent, y)));
                        laid.pieces.extend(note.pieces.into_iter().map(|piece| Piece {
                            x: piece.x + indent,
                            y: piece.y + y,
                            left: piece.left + indent,
                            ..piece
                        }));
                        laid.width = laid.width.max(note.width + indent);
                        note.height
                    }
                };
                laid.bars.push(iced::Rectangle { x: 0.0, y, width: EMBED_BAR_WIDTH * setting.scale, height });
                if depth == 0
                    && let Some(which) = which
                {
                    laid.embeds.push((which, iced::Rectangle { x: 0.0, y, width: setting.wrap_px, height }));
                }
                (0.0, height)
            }
        };
        placed = true;
        laid.width = laid.width.max(width);
        laid.height = y + height;
    }
    laid
}

/// A stretch of flowing text, as the pieces it's laid out in — from the
/// block's top-left — its tasks' boxes, and their extent.
///
/// Text in no list is one buffer, as every card's text used to be. A list
/// item's text is set in a column of its own, beside its bullet or box, so a
/// line it runs on to — wrapped, or after a newline — starts under its text
/// and not back under the bullet: a buffer has one wrap width and no hanging
/// indent. A nested item's bullet keeps the indent the parser gives it.
fn flow_pieces(
    font_system: &mut FontSystem,
    spans: &[markdown::Span],
    range: std::ops::Range<usize>,
    setting: Setting,
    theme: &Theme,
    trim_start: bool,
    trim_end: bool,
) -> (Vec<Piece>, Vec<LaidBox>, (f32, f32)) {
    let rich = flow_text(spans, range, setting, theme, trim_start, trim_end);
    let span = |attrs: &Attrs| &spans[attrs.metadata];
    if !rich.iter().any(|(_, attrs)| span(attrs).list > 0) {
        let buffer = set_flow(font_system, spans, rich, setting.wrap_px, setting, theme, setting.centered);
        let extent = buffer_extent(&buffer);
        return (vec![Piece { buffer, x: 0.0, y: 0.0, left: 0.0, gutter: false }], Vec::new(), extent);
    }

    // Where each part starts in the text as a whole, and the text's lines.
    let starts: Vec<usize> = rich.iter().scan(0, |at, (text, _)| Some(std::mem::replace(at, *at + text.len()))).collect();
    let total = starts.last().zip(rich.last()).map_or(0, |(at, (text, _))| at + text.len());
    let mut lines = Vec::new();
    let mut start = 0;
    for ((text, _), at) in rich.iter().zip(&starts) {
        for (newline, _) in text.match_indices('\n') {
            lines.push(start..at + newline);
            start = at + newline + 1;
        }
    }
    lines.push(start..total);
    let slice = |range: std::ops::Range<usize>| -> Vec<(&str, Attrs<'static>)> {
        rich.iter()
            .zip(&starts)
            .filter_map(|((text, attrs), &at)| {
                let (from, to) = (range.start.max(at), range.end.min(at + text.len()));
                (from < to).then(|| (&text[from - at..to - at], attrs.clone()))
            })
            .collect()
    };

    // Each line: blank, text in an item or in none, or an item's first line
    // — its marker shaped, and where its text starts.
    enum Line {
        Blank,
        Text(usize),
        Item {
            depth: usize,
            body: usize,
            /// Its bullet or number, the indent before it included, and how
            /// wide that is.
            lead: (f32, Buffer),
            /// A task's box, by the span it's drawn for.
            mark: Option<usize>,
            /// How many digits its number has: none for a bullet.
            digits: usize,
        },
    }
    // A task's box is drawn, the text's size, and its text starts a gap
    // after it, ticked or not. Set as □ and ☑, it was as wide as its glyph:
    // a face can have the one and not the other — Arial, Georgia and Courier
    // New have □ but not ☑, which falls back to a face five pixels wider —
    // and a ticked task's text stood right of an open one's.
    let cell = setting.font_px() * (1.0 + BOX_GAP);
    let lines: Vec<(std::ops::Range<usize>, Line)> = lines
        .into_iter()
        .map(|line| {
            let parts = slice(line.clone());
            let Some((_, first)) = parts.first() else {
                return (line, Line::Blank);
            };
            let depth = usize::from(span(first).list);
            let marker: Vec<_> = parts.iter().take_while(|(_, attrs)| span(attrs).marker).cloned().collect();
            if marker.is_empty() {
                return (line, Line::Text(depth));
            }
            let body = line.start + marker.iter().map(|(text, _)| text.len()).sum::<usize>();
            let (lead, mark): (Vec<_>, Vec<_>) = marker.into_iter().partition(|(_, attrs)| span(attrs).task_box().is_none());
            let digits = lead.iter().map(|(text, _)| text.chars().filter(char::is_ascii_digit).count()).sum();
            let lead = shape_gutter(font_system, lead, setting, theme);
            let mark = mark.first().map(|(_, attrs)| attrs.metadata);
            (line, Line::Item { depth: depth.max(1), body, lead, mark, digits })
        })
        .collect();

    // A numbered list's boxes and text stand in one column after its numbers,
    // so it lines up past 9. Its longest numbers start at its edge, and a
    // shorter one ends where the widest of those does, as Obsidian sets them.
    // They're in tabular figures (`shape_gutter`), so 1 to 9 are one width;
    // in a font without them, right-justified one and all, a 1, narrower than
    // the other digits, stood in from the 2 under it. Which list each
    // numbered item is in: one runs on at its depth until text shallower
    // than its items, or a bullet beside them.
    let mut list_of: Vec<Option<usize>> = vec![None; lines.len()];
    let mut most: Vec<usize> = Vec::new();
    let mut open: Vec<Option<usize>> = Vec::new();
    for (i, (_, line)) in lines.iter().enumerate() {
        match line {
            Line::Blank => {}
            Line::Text(depth) => open.truncate(depth + 1),
            Line::Item { depth, digits, .. } => {
                open.resize(depth + 1, None);
                if *digits == 0 {
                    open[*depth] = None;
                    continue;
                }
                let list = *open[*depth].get_or_insert_with(|| {
                    most.push(0);
                    most.len() - 1
                });
                most[list] = most[list].max(*digits);
                list_of[i] = Some(list);
            }
        }
    }
    // Where each list's longest numbers end, the furthest of them: its column.
    let mut column = vec![0.0f32; most.len()];
    for (i, (_, line)) in lines.iter().enumerate() {
        if let (Line::Item { lead, digits, .. }, Some(list)) = (line, list_of[i])
            && *digits == most[list]
        {
            column[list] = column[list].max(lead.0);
        }
    }
    let stand_in = |i: usize, digits: usize, width: f32| match list_of[i] {
        Some(list) if digits < most[list] => (column[list] - width).max(0.0),
        _ => 0.0,
    };

    // The runs of lines set at one left edge: each item's own, from the line
    // its marker starts, and each stretch of text in no list. A blank line
    // goes with the lines before it.
    struct Run {
        text: std::ops::Range<usize>,
        /// How many lines it holds: a buffer makes none of a last newline.
        lines: usize,
        /// Where its text starts.
        x: f32,
        list: bool,
        /// Its item's marker, and where each part of it stands.
        gutter: Vec<(f32, Buffer)>,
        /// Its task's box: where it stands, and the span it's drawn for.
        mark: Option<(f32, usize)>,
    }
    let mut runs: Vec<Run> = Vec::new();
    // Where the text of the last item at each depth starts; depth 0 is no
    // list.
    let mut hang = vec![0.0f32];
    // How far a level of nesting is set in: the parser's indent for one.
    let mut step: Option<f32> = None;
    for (i, (line, kind)) in lines.into_iter().enumerate() {
        match kind {
            Line::Blank => match runs.last_mut() {
                Some(run) => (run.text.end, run.lines) = (line.end, run.lines + 1),
                None => runs.push(Run { text: line, lines: 1, x: 0.0, list: false, gutter: Vec::new(), mark: None }),
            },
            Line::Text(depth) => {
                let x = hang[depth.min(hang.len() - 1)];
                hang.truncate(depth + 1);
                match runs.last_mut() {
                    Some(run) if run.x == x && run.list == (depth > 0) => (run.text.end, run.lines) = (line.end, run.lines + 1),
                    _ => runs.push(Run { text: line, lines: 1, x, list: depth > 0, gutter: Vec::new(), mark: None }),
                }
            }
            Line::Item { depth, body, lead, mark, digits } => {
                // A bullet at the list's edge, a number stood in as it's
                // short of digits; a box after it, in its list's column.
                let at = list_of[i].map_or(lead.0, |list| column[list] + mark.map_or(0.0, |_| BOX_AFTER_NUMBER * setting.font_px()));
                let natural = at + mark.map_or(0.0, |_| cell);
                // A nested item's text at least a level's indent past its
                // parent's, as Obsidian nests a list in its parent's text:
                // the parser's indent alone, from the list's edge, left a
                // bullet under a box's text — a box and its gap are wider
                // than the indent — and under a "10."'s.
                let parent = depth.checked_sub(1).and_then(|parent| hang.get(parent).copied()).filter(|_| depth > 1);
                let x = match parent {
                    Some(parent) => {
                        let step = *step.get_or_insert_with(|| shape_gutter(font_system, vec![("    ", base_attrs(theme))], setting, theme).0);
                        natural.max(parent + step)
                    }
                    None => natural,
                };
                let shift = x - natural;
                hang.resize(depth, x);
                hang.push(x);
                let gutter = vec![(stand_in(i, digits, lead.0) + shift, lead.1)];
                runs.push(Run { text: body..line.end, lines: 1, x, list: true, gutter, mark: mark.map(|span| (at + shift, span)) });
            }
        }
    }

    let mut pieces = Vec::new();
    let mut boxes = Vec::new();
    let (mut width, mut height) = (0.0f32, 0.0f32);
    let last = runs.len().saturating_sub(1);
    // Where a line of body text has its baseline, from its top: a box with
    // no text beside it stands on that.
    let mut body_baseline: Option<f32> = None;
    for (i, run) in runs.into_iter().enumerate() {
        let wrap_px = (setting.wrap_px - run.x).max(1.0);
        let buffer = set_flow(font_system, spans, slice(run.text), wrap_px, setting, theme, setting.centered && !run.list);
        // Each part of its marker on its text's baseline: the number can come
        // from another face, and the text's first line can be a size larger.
        let baseline = |buffer: &Buffer| buffer.layout_runs().next().filter(|run| !run.glyphs.is_empty()).map(|run| run.line_y);
        if let Some((at, which)) = run.mark
            && let Some(ticked) = spans[which].task_box()
        {
            let s = setting.font_px();
            let on = match baseline(&buffer) {
                Some(on) => on,
                None => *body_baseline.get_or_insert_with(|| {
                    let probe = shape_gutter(font_system, vec![("x", span_attrs(&spans[which], s, theme))], setting, theme).1;
                    baseline(&probe).unwrap_or(s)
                }),
            };
            let line_top = buffer.layout_runs().next().map_or(0.0, |line| line.line_top);
            let rect = iced::Rectangle { x: at, y: height + on + BOX_DROP * s - s, width: s, height: s };
            let task_box = TaskBox { rect, ticked, task: spans[which].task };
            boxes.push(LaidBox { task_box, span: which, line_top: height + line_top, size: s, left: 0.0 });
            width = width.max(at + s);
        }
        for (at, gutter) in run.gutter {
            let Some(own) = baseline(&gutter) else {
                continue;
            };
            let drop = baseline(&buffer).map_or(0.0, |text| text - own);
            width = width.max(at + buffer_extent(&gutter).0);
            pieces.push(Piece { buffer: gutter, x: at, y: height + drop, left: 0.0, gutter: true });
        }
        let (w, h) = buffer_extent(&buffer);
        // A blank line it ends on, which a buffer makes no line of — where one
        // buffer for all of it did, but at its very end.
        let blank = if i == last { 0 } else { run.lines.saturating_sub(buffer.lines.len()) };
        let blank = blank as f32 * setting.font_px() * LINE_HEIGHT;
        width = width.max(run.x + w);
        pieces.push(Piece { buffer, x: run.x, y: height, left: 0.0, gutter: false });
        height += h + blank;
    }
    (pieces, boxes, (width, height))
}

/// Part of a list item's marker — its bullet or number, and the indent
/// before it — laid out on a line of its own, and how wide it is: to just past its last glyph,
/// the space after it included, where what follows it started when the two
/// were set on one line. In tabular figures, a number's digits each as wide
/// as the next, as Obsidian sets them.
fn shape_gutter(font_system: &mut FontSystem, parts: Vec<(&str, Attrs<'static>)>, setting: Setting, theme: &Theme) -> (f32, Buffer) {
    let parts: Vec<_> = parts.into_iter().map(|(text, attrs)| (text, tabular(attrs))).collect();
    let font_px = setting.font_px();
    let mut buffer = Buffer::new(font_system, Metrics::new(font_px, font_px * LINE_HEIGHT));
    buffer.set_size(font_system, None, None);
    buffer.set_wrap(font_system, Wrap::None);
    buffer.set_rich_text(font_system, parts, &base_attrs(theme), Shaping::Advanced, Some(Align::Left));
    buffer.shape_until_scroll(font_system, false);
    let width = buffer.layout_runs().flat_map(|run| run.glyphs.iter()).map(|glyph| glyph.x + glyph.w).fold(0.0, f32::max);
    (width, buffer)
}

/// The spans of a stretch of flowing text, each tagged with which it is —
/// so laid-out glyphs can be traced back to their style (bold/italic/mono)
/// and a quote's lines given their bar — and trimmed of the blank lines
/// beside a table or an embed.
fn flow_text<'s>(
    spans: &'s [markdown::Span],
    range: std::ops::Range<usize>,
    setting: Setting,
    theme: &Theme,
    trim_start: bool,
    trim_end: bool,
) -> Vec<(&'s str, Attrs<'static>)> {
    let font_px = setting.font_px();
    let mut rich: Vec<(&str, Attrs)> =
        range.map(|i| (spans[i].text.as_str(), span_attrs(&spans[i], font_px, theme).metadata(i))).collect();
    if trim_start {
        let blank = rich.iter().take_while(|(text, _)| text.trim_start_matches('\n').is_empty()).count();
        rich.drain(..blank);
        if let Some((text, _)) = rich.first_mut() {
            *text = text.trim_start_matches('\n');
        }
    }
    if trim_end {
        while rich.last().is_some_and(|(text, _)| text.trim_end_matches('\n').is_empty()) {
            rich.pop();
        }
        if let Some((text, _)) = rich.last_mut() {
            *text = text.trim_end_matches('\n');
        }
    }
    rich
}

/// Flowing text set in one buffer, in a column `wrap_px` wide.
fn set_flow(
    font_system: &mut FontSystem,
    spans: &[markdown::Span],
    rich: Vec<(&str, Attrs<'static>)>,
    wrap_px: f32,
    setting: Setting,
    theme: &Theme,
    centered: bool,
) -> Buffer {
    let font_px = setting.font_px();
    let mut buffer = Buffer::new(font_system, Metrics::new(font_px, font_px * LINE_HEIGHT));
    buffer.set_size(font_system, Some(wrap_px), None);
    buffer.set_wrap(font_system, setting.wrap);
    // When centering, still left-align code blocks (they read poorly
    // centered); a list is set apart, from the left. Worked out from the text
    // as it's set, so its lines are the buffer's.
    let aligns = centered.then(|| line_alignments(rich.iter().map(|(text, attrs)| (*text, &spans[attrs.metadata]))));
    let base = if centered { Align::Center } else { Align::Left };
    buffer.set_rich_text(font_system, rich, &base_attrs(theme), Shaping::Advanced, Some(base));
    for (line, align) in buffer.lines.iter_mut().zip(aligns.into_iter().flatten()) {
        line.set_align(Some(align));
    }
    buffer.shape_until_scroll(font_system, false);
    buffer
}

/// A buffer's widest line and its height. Headings vary line height, so the
/// height is measured from the laid-out lines.
fn buffer_extent(buffer: &Buffer) -> (f32, f32) {
    buffer.layout_runs().fold((0.0f32, 0.0f32), |(width, height), run| {
        (width.max(run.line_w), height.max(run.line_top + run.line_height))
    })
}

/// Lays one table out as a grid at `y`, adding its cells and rules to `laid`;
/// returns its width and height.
///
/// A column is as wide as its widest cell when the table fits the card. When it
/// doesn't, each column keeps its widest *word* and the room left is shared in
/// proportion to how much more each wanted — the way a browser sizes an
/// automatic table — so a short column isn't squeezed to make room for a long
/// one. Only a table too wide even for that breaks words, as the card's own
/// text does.
fn lay_out_table(
    font_system: &mut FontSystem,
    spans: &[markdown::Span],
    range: std::ops::Range<usize>,
    setting: Setting,
    theme: &Theme,
    y: f32,
    laid: &mut Laid,
) -> (f32, f32) {
    use markdown::CellAlign;
    let font_px = setting.font_px();
    let line_px = font_px * LINE_HEIGHT;
    let (pad_x, pad_y, rule) = (CELL_PAD_X * setting.scale, CELL_PAD_Y * setting.scale, RULE_WIDTH * setting.scale);

    // Each cell's spans, in reading order; an empty cell has none, so the grid
    // is as big as the furthest cell.
    let mut cells: Vec<(markdown::Cell, Vec<usize>)> = Vec::new();
    for i in range {
        let Some(cell) = spans[i].cell else { continue };
        match cells.last_mut() {
            Some((last, members)) if (last.row, last.column) == (cell.row, cell.column) => members.push(i),
            _ => cells.push((cell, vec![i])),
        }
    }
    let rows = cells.iter().map(|(cell, _)| usize::from(cell.row) + 1).max().unwrap_or(0);
    let columns = cells.iter().map(|(cell, _)| usize::from(cell.column) + 1).max().unwrap_or(0);

    // Shaped once, then measured unwrapped (what a cell wants) and at its
    // widest word (the least it can have without breaking one).
    let mut shaped: Vec<(markdown::Cell, Buffer, f32, f32)> = cells
        .into_iter()
        .map(|(cell, members)| {
            let mut buffer = Buffer::new(font_system, Metrics::new(font_px, line_px));
            let rich: Vec<(&str, Attrs)> = members
                .iter()
                .map(|&i| (spans[i].text.as_str(), span_attrs(&spans[i], font_px, theme).metadata(i)))
                .collect();
            let align = match cell.align {
                CellAlign::Left => Align::Left,
                CellAlign::Center => Align::Center,
                CellAlign::Right => Align::Right,
            };
            buffer.set_rich_text(font_system, rich, &base_attrs(theme), Shaping::Advanced, Some(align));
            buffer.set_size(font_system, None, None);
            buffer.shape_until_scroll(font_system, false);
            let wants = buffer_extent(&buffer).0;
            buffer.set_wrap(font_system, Wrap::Word);
            buffer.set_size(font_system, Some(1.0), None);
            buffer.shape_until_scroll(font_system, false);
            let needs = buffer_extent(&buffer).0;
            (cell, buffer, wants, needs)
        })
        .collect();

    let mut wants = vec![2.0 * pad_x; columns];
    let mut needs = vec![2.0 * pad_x; columns];
    for (cell, _, want, need) in &shaped {
        let column = usize::from(cell.column);
        wants[column] = wants[column].max(want + 2.0 * pad_x);
        needs[column] = needs[column].max(need + 2.0 * pad_x);
    }
    let (want, need): (f32, f32) = (wants.iter().sum(), needs.iter().sum());
    let room = setting.wrap_px;
    let widths: Vec<f32> = if setting.wrap == Wrap::Word {
        // Asked for the narrowest it can be without breaking a word.
        needs
    } else if want <= room {
        wants
    } else if need >= room {
        needs.iter().map(|need_one| need_one * room / need).collect()
    } else {
        let spare = (room - need) / (want - need);
        needs.iter().zip(&wants).map(|(need_one, want_one)| need_one + (want_one - need_one) * spare).collect()
    };

    // The cells, wrapped to their columns, and each row as tall as its tallest.
    let mut heights = vec![line_px + 2.0 * pad_y; rows];
    for (cell, buffer, _, _) in &mut shaped {
        buffer.set_wrap(font_system, setting.wrap);
        buffer.set_size(font_system, Some((widths[usize::from(cell.column)] - 2.0 * pad_x).max(1.0)), None);
        buffer.shape_until_scroll(font_system, false);
        let row = usize::from(cell.row);
        heights[row] = heights[row].max(buffer_extent(buffer).1 + 2.0 * pad_y);
    }
    let lefts: Vec<f32> = widths.iter().scan(0.0, |x, w| Some(std::mem::replace(x, *x + w))).collect();
    let tops: Vec<f32> = heights.iter().scan(y, |top, h| Some(std::mem::replace(top, *top + h))).collect();
    let (width, height): (f32, f32) = (widths.iter().sum(), heights.iter().sum());
    for (cell, buffer, _, _) in shaped {
        let (column, row) = (usize::from(cell.column), usize::from(cell.row));
        let x = lefts[column] + pad_x;
        laid.pieces.push(Piece { buffer, x, y: tops[row] + pad_y, left: x, gutter: false });
    }

    // A rule along every edge of every cell, the outer ones inside the table.
    let along = |at: f32, extent: f32| (at - rule / 2.0).clamp(0.0, (extent - rule).max(0.0));
    for edge in tops.iter().map(|top| top - y).chain([height]) {
        laid.rules.push(iced::Rectangle { x: 0.0, y: y + along(edge, height), width, height: rule });
    }
    for edge in lefts.iter().copied().chain([width]) {
        laid.rules.push(iced::Rectangle { x: along(edge, width), y, width: rule, height });
    }
    (width, height)
}


/// Renders `text` as Markdown (read mode): inline bold/italic/code, links in
/// the accent color, and heading sizes. Centered within the wrapped column,
/// matching the plain-text look. Falls back to plain text for content with no
/// Markdown.
#[allow(clippy::too_many_arguments)] // one bitmap's inputs, as the other rasterizers take theirs
pub fn snapshot_markdown<'a>(
    text: impl Into<CardText<'a>>,
    width: f32,
    height: f32,
    wrap_width: f32,
    font_size: f32,
    theme: Theme,
    center: bool,
    zoom: f32,
) -> Option<Snapshot> {
    let text = text.into();
    let spans = text.spans();
    if spans.is_empty() {
        return None;
    }
    // Center only simple (plain/bold/italic) content; richer formatting reads
    // better left-aligned.
    let centered = center && markdown::is_simple(text.text);

    let k = scale_for(zoom, width, height);
    let pixel_width = (width * k).ceil().max(1.0) as u32;
    let pixel_height = (height * k).ceil().max(1.0) as u32;
    // Extra horizontal padding so left-aligned lines (lists, code) aren't
    // flush against the card edge; the centered offset applies it to both
    // sides.
    let wrap_px = ((wrap_width - 2.0 * MD_PADDING) * k).max(1.0);
    let setting = Setting { wrap_px, wrap: Wrap::WordOrGlyph, font_size, scale: k, centered, center, hole: text.hole };

    with_raster(|raster| {
        let laid = lay_out(&mut raster.font_system, &spans, setting, &theme);
        // Both center the wrap column in the card (left content is left-aligned
        // within it), so the left inset matches plain/centered nodes.
        let offset_x = (pixel_width as f32 - wrap_px) / 2.0;
        let offset_y = ((pixel_height as f32 - laid.height) / 2.0).max(0.0);

        let mut pixels = vec![0u8; (pixel_width * pixel_height * 4) as usize];
        let rule = table_rule_color(&theme);
        for r in &laid.rules {
            fill_premultiplied(&mut pixels, pixel_width, (offset_x + r.x, offset_y + r.y, r.width, r.height), rule);
        }
        let embed = embed_bar_color(&theme);
        for r in &laid.bars {
            fill_premultiplied(&mut pixels, pixel_width, (offset_x + r.x, offset_y + r.y, r.width, r.height), embed);
        }
        for piece in &laid.pieces {
            blit_buffer(
                raster,
                &piece.buffer,
                &mut pixels,
                (pixel_width, pixel_height),
                ((offset_x + piece.x) as i32, (offset_y + piece.y) as i32),
                to_cosmic(theme.text),
            );
        }
        let bar = quote_bar_color(&theme);
        for piece in laid.pieces.iter().filter(|piece| !piece.gutter) {
            for line in piece.buffer.layout_runs() {
                if line.glyphs.iter().any(|g| spans.get(g.metadata).is_some_and(|s| s.quote)) {
                    let x = offset_x + piece.left - QUOTE_BAR_INSET * k;
                    let y = offset_y + piece.y + line.line_top;
                    fill_premultiplied(
                        &mut pixels,
                        pixel_width,
                        (x, y, QUOTE_BAR_WIDTH * k, line.line_height),
                        bar,
                    );
                }
            }
        }

        Some(Snapshot {
            handle: image::Handle::from_rgba(pixel_width, pixel_height, pixels),
            zoom,
            scale: k,
            bytes: (pixel_width as usize) * (pixel_height as usize) * 4,
            made_of: (text_hash(text), width, height),
        })
    })
}

fn to_cosmic(color: Color) -> CosmicColor {
    let [r, g, b] = [color.r, color.g, color.b].map(|c| (c * 255.0) as u8);
    CosmicColor::rgba(r, g, b, 255)
}

fn from_cosmic(color: CosmicColor) -> Color {
    Color::from_rgb8(color.r(), color.g(), color.b())
}

/// A quote's bar: how far left of the text column it stands and how wide it
/// is, in logical px. In the card's margin rather than an indent, so it runs
/// unbroken down a quote's wrapped lines without the text having to make room.
pub const QUOTE_BAR_INSET: f32 = 8.0;
pub const QUOTE_BAR_WIDTH: f32 = 3.0;

/// The quote bar's colour: the accent, softened, as Obsidian draws its own.
pub fn quote_bar_color(theme: &Theme) -> Color {
    Color { a: 0.6, ..theme.accent }
}

/// A table's rules: the muted text colour, faint — a hairline that reads on a
/// card of any colour, where a border colour chosen for the board might not.
pub fn table_rule_color(theme: &Theme) -> Color {
    Color { a: 0.55, ..theme.text_muted }
}

// --- A task's box -----------------------------------------------------------
//
// Drawn, as Obsidian draws its checkbox — a box the text's size, outlined, or
// filled in the accent with a tick on it — rather than set as □ and ☑: a face
// could have the one and not the other, and the two, drawn from two faces,
// didn't match in size or weight. `flow_pieces` lays it out, and the board
// draws it from the shapes here ([`task_box_shapes`]) over the card's text —
// a bitmap's or live — never into a bitmap: a box ticked shows at once, and
// the bitmap under it is kept till the next fades in over it. Dropped for
// the change, the card's text was drawn live meanwhile, and iced places and
// hints a glyph a hair apart from our bitmaps: every tick shifted the text.

/// What a task's box is drawn in.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TaskBoxColors {
    /// An open box's outline.
    pub border: Color,
    /// A ticked box.
    pub fill: Color,
    /// The tick, on the fill.
    pub tick: Color,
    /// An open box's outline under the pointer, toward the text, as
    /// Obsidian's goes from faint to muted.
    pub hover: Color,
    /// The ring that grows round a box under the pointer: a shade over the
    /// card, as a vault's Primary theme draws its (`--checklist-shadow-hover`).
    pub ring: Color,
}

/// A task's box's colours: the stylesheet's (`Theme::checkbox`…), or else,
/// as Obsidian's own sheet has them, the accent for a ticked box, and for
/// the tick white or black, whichever stands out on it (its
/// `--text-on-accent`) — and the muted text for an open box's outline, where
/// Obsidian's is fainter. The outline and the fill are taken toward the text
/// until they stand 3:1 off the card, as a control's edge should.
pub fn task_box_colors(theme: &Theme) -> TaskBoxColors {
    use thinkboard_core::theme::{ACCENT_CONTRAST, contrast};
    let rgba = |c: Color| thinkboard_core::color::Rgba { r: c.r, g: c.g, b: c.b, a: 1.0 };
    let mix = |a: Color, b: Color, t: f32| Color {
        r: a.r + (b.r - a.r) * t,
        g: a.g + (b.g - a.g) * t,
        b: a.b + (b.b - a.b) * t,
        a: 1.0,
    };
    let readable = |base: Color| {
        (0..=10)
            .map(|step| mix(base, theme.text, step as f32 / 10.0))
            .find(|color| contrast(rgba(*color), rgba(theme.card_fill)) >= ACCENT_CONTRAST)
            .unwrap_or(theme.text)
    };
    let fill = readable(theme.checkbox.unwrap_or(theme.accent));
    let tick = theme.checkbox_tick.unwrap_or_else(|| {
        let dark = Color::from_rgb(0.08, 0.08, 0.09);
        if contrast(rgba(Color::WHITE), rgba(fill)) >= contrast(rgba(dark), rgba(fill)) { Color::WHITE } else { dark }
    });
    let border = readable(theme.checkbox_border.unwrap_or(theme.text_muted));
    let dark = thinkboard_core::theme::contrast(rgba(theme.card_fill), rgba(Color::BLACK)) < 5.0;
    TaskBoxColors {
        border,
        fill,
        tick,
        hover: mix(border, theme.text, 0.6),
        ring: Color { a: if dark { 0.3 } else { 0.07 }, ..Color::BLACK },
    }
}

/// Which of a box's colours a shape is filled in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoxInk {
    Border,
    Fill,
    Tick,
}

/// Obsidian's tick — its checkbox's mask, a path in a 12 × 8 box set 65% of
/// the box wide, 52% of the way across and down the room left — as
/// fractions of the box, the small curves at its corners cut straight.
const TICK: [(f32, f32); 11] = {
    const PATH: [(f32, f32); 11] = [
        (4.1043, 8.0368),
        (0.5247, 4.5420),
        (0.5247, 3.8425),
        (1.2478, 3.1439),
        (1.9709, 3.1439),
        (4.4664, 5.5904),
        (10.0291, 0.1442),
        (10.7522, 0.1442),
        (11.4753, 0.8438),
        (11.4753, 1.5413),
        (4.8274, 8.0368),
    ];
    // The mask is 65% of the box wide, and its image 12 × 10, the path's
    // 12 × 8 centred in it: one unit of the path is 0.65 / 12 of the box.
    const UNIT: f32 = 0.65 / 12.0;
    const LEFT: f32 = (1.0 - 0.65) * 0.52;
    const TOP: f32 = (1.0 - 0.65 * 10.0 / 12.0) * 0.52 + UNIT;
    let mut tick = [(0.0, 0.0); 11];
    let mut i = 0;
    while i < PATH.len() {
        tick[i] = (LEFT + PATH[i].0 * UNIT, TOP + PATH[i].1 * UNIT);
        i += 1;
    }
    tick
};

/// One of the shapes a task's box is drawn as: which of its colours, and
/// the outlines it fills, each a ring of points.
pub type BoxShape = (BoxInk, Vec<Vec<(f32, f32)>>);

/// A task's box as shapes to fill, in order, in the units of `rect` — a
/// screen's points, or a bitmap's pixels: each a set of outlines filled by
/// the even-odd rule, so an open box's outline is a ring. `scale` is how
/// many of those units a world unit is, which `radius` is given in and an
/// outline is a unit wide in, as Obsidian's is a pixel; `px` is the
/// thinnest an outline is drawn, or a box zoomed out loses it.
pub fn task_box_shapes(rect: iced::Rectangle, ticked: bool, radius: f32, scale: f32, px: f32) -> Vec<BoxShape> {
    let (x, y, side) = (rect.x, rect.y, rect.width);
    let radius = (radius * scale).clamp(0.0, side / 2.0);
    let outer = rounded_square(x, y, side, radius);
    if ticked {
        let tick = TICK.iter().map(|(u, v)| (x + u * side, y + v * side)).collect();
        return vec![(BoxInk::Fill, vec![outer]), (BoxInk::Tick, vec![tick])];
    }
    let line = scale.max(px).min(side / 2.0);
    let inner = rounded_square(x + line, y + line, side - 2.0 * line, (radius - line).max(0.0));
    vec![(BoxInk::Border, vec![outer, inner])]
}

/// The ring round a task's box under the pointer, `spread` out from it, as
/// a shadow spreads round a box — its corners rounded by as much more. In
/// the units of `rect`, as [`task_box_shapes`]'s.
pub fn task_box_ring(rect: iced::Rectangle, radius: f32, scale: f32, spread: f32) -> Vec<Vec<(f32, f32)>> {
    let radius = (radius * scale).clamp(0.0, rect.width / 2.0);
    let outer = rounded_square(rect.x - spread, rect.y - spread, rect.width + 2.0 * spread, radius + spread);
    vec![outer, rounded_square(rect.x, rect.y, rect.width, radius)]
}

/// The outline of a square with rounded corners, clockwise from its top
/// edge.
fn rounded_square(x: f32, y: f32, side: f32, radius: f32) -> Vec<(f32, f32)> {
    if radius <= 0.0 {
        return vec![(x, y), (x + side, y), (x + side, y + side), (x, y + side)];
    }
    // A segment for every pixel and a half of the arc, or so: smooth at any
    // size it's drawn, and four points a corner for a box a few pixels wide.
    let steps = ((radius * std::f32::consts::FRAC_PI_2 / 1.5).ceil() as usize).clamp(2, 12);
    let corners = [
        (x + side - radius, y + radius, -std::f32::consts::FRAC_PI_2),
        (x + side - radius, y + side - radius, 0.0),
        (x + radius, y + side - radius, std::f32::consts::FRAC_PI_2),
        (x + radius, y + radius, std::f32::consts::PI),
    ];
    let mut outline = Vec::with_capacity(corners.len() * (steps + 1));
    for (cx, cy, from) in corners {
        for step in 0..=steps {
            let angle = from + std::f32::consts::FRAC_PI_2 * step as f32 / steps as f32;
            outline.push((cx + radius * angle.cos(), cy + radius * angle.sin()));
        }
    }
    outline
}

/// A positioned, styled run of Markdown text for the live (non-rasterized)
/// render path. Coordinates and `size` are in *logical* (unzoomed) px relative
/// to the card's top-left; the caller scales them by the current zoom. Laying
/// out at logical scale (rather than screen scale) makes the layout cache
/// zoom-invariant — a hit every frame during pan *and* zoom. Mirrors
/// [`snapshot_markdown`]'s layout so both paths render the same wrapping,
/// alignment, sizes, and colors.
#[derive(Debug, Clone)]
pub struct TextRun {
    pub text: String,
    /// Top-left of the run within the card (logical px).
    pub x: f32,
    pub y: f32,
    /// Advance width of the run (logical px), for link hit-testing.
    pub width: f32,
    pub size: f32,
    pub color: Color,
    pub bold: bool,
    pub italic: bool,
    pub mono: bool,
    /// Where this run links to when it's part of a link, else `None`.
    pub link: Option<Link>,
    /// The task whose box this run is, which a click toggles
    /// (`markdown::Span::task`).
    pub task: Option<u16>,
    /// Part of a list item's marker — its bullet, number or box — which
    /// isn't written so in the source (`markdown::Span::marker`).
    pub marker: bool,
    /// A task's box: drawn as a shape where the run stands
    /// ([`task_box_shapes`]), not as its text, and the run its click target.
    pub task_box: bool,
    /// Inside a blockquote: its line gets a bar.
    pub quote: bool,
    /// The left edge of the block it's set in (logical px, like `x`): a
    /// quote's bar stands left of it, which in an embedded note is the
    /// note's edge rather than the card's.
    pub left: f32,
    /// How many embeds deep it is (`markdown::Span::embed`): 0 is the card's
    /// own text, which only those runs can be traced back to.
    pub embed: u8,
}

/// Where a run of card text links to.
#[derive(Debug, Clone, PartialEq)]
pub enum Link {
    /// A web address, opened in the browser.
    Url(String),
    /// A note a wikilink names, as written, found in the vault when it's
    /// followed.
    Note(String),
}

#[derive(PartialEq, Eq, Hash)]
struct LayoutKey {
    text: String,
    /// What its embeds read as ([`CardText::fingerprint`]).
    embeds: u64,
    width: i32,
    height: i32,
    wrap: i32,
    font_size: i32,
    center: bool,
}

/// Bucket a dimension to 1/4-px so values that only differ by float rounding
/// (e.g. a screen size divided back by zoom) map to the same cache entry.
fn bucket(value: f32) -> i32 {
    (value * 4.0).round() as i32
}

/// What the live path draws a card's text from: its runs, and its tables'
/// rules (logical px, relative to the card's top-left, like the runs).
#[derive(Default)]
struct Layout {
    runs: Vec<TextRun>,
    boxes: Vec<TaskBox>,
    rules: Vec<iced::Rectangle>,
    bars: Vec<iced::Rectangle>,
    embeds: Vec<(u16, iced::Rectangle)>,
}

static LAYOUT_CACHE: Mutex<Option<HashMap<LayoutKey, Layout>>> = Mutex::new(None);
const LAYOUT_CACHE_CAP: usize = 1024;

/// Memoizes [`measure_markdown`] by `(trimmed text, its embeds' fingerprint,
/// wrap, font size)` → `(w, h)`
/// — it shapes with cosmic-text, so calling it per node per frame (node
/// scrollbars) would stutter. Theme is treated as stable within a session, like
/// `LAYOUT_CACHE`.
type MeasureCache = HashMap<(String, u64, i32, i32), (f32, f32)>;
static MEASURE_CACHE: Mutex<Option<MeasureCache>> = Mutex::new(None);

/// Empties the layout and measurement caches.
///
/// Both are self-capping, so the app only calls this when the *fonts* change
/// under them ([`add_embedded_fonts`]): the keys carry text and size but not
/// the typeface those were shaped with, so a swapped theme has to invalidate
/// them wholesale or old entries keep drawing the old face.
///
/// It also exists for benchmarks, which measure the *cold* cost of a text path
/// — what a board pays the first time it lays out, and what dominates a
/// recluster (font fitting binary-searches ~22 distinct sizes per cluster, none
/// of which can hit a cache entry left by another). Measuring only the warm
/// path would report the cost of a hash lookup and call it text layout.
pub fn clear_caches() {
    *LAYOUT_CACHE.lock().unwrap() = None;
    *MEASURE_CACHE.lock().unwrap() = None;
}
const MEASURE_CACHE_CAP: usize = 2048;

static LAYOUT_HITS: AtomicU64 = AtomicU64::new(0);
static LAYOUT_MISSES: AtomicU64 = AtomicU64::new(0);
static LAYOUT_SHAPE_NS: AtomicU64 = AtomicU64::new(0);

/// Cumulative `(hits, misses, shape_nanos)` for the layout cache — the meter
/// diffs these per frame.
pub fn layout_counters() -> (u64, u64, u64) {
    (
        LAYOUT_HITS.load(Ordering::Relaxed),
        LAYOUT_MISSES.load(Ordering::Relaxed),
        LAYOUT_SHAPE_NS.load(Ordering::Relaxed),
    )
}

/// Lays `text` out as Markdown (matching [`snapshot_markdown`]) and calls `f`
/// with the positioned styled runs, caching the layout so repeat frames skip
/// the cosmic-text shaping. `f` runs while the cache is held, avoiding a clone
/// of the runs. Dimensions are logical (unzoomed); see [`TextRun`].
// Mirrors `snapshot_markdown`'s parameters by design.
#[allow(clippy::too_many_arguments)]
pub fn with_markdown_layout<'a, R>(
    text: impl Into<CardText<'a>>,
    width: f32,
    height: f32,
    wrap_width: f32,
    font_size: f32,
    theme: Theme,
    center: bool,
    f: impl FnOnce(&[TextRun]) -> R,
) -> R {
    with_layout(text.into(), width, height, wrap_width, font_size, theme, center, |layout| f(&layout.runs))
}

/// The rules of the tables in `text`, and the bars beside its embeds, laid out
/// as [`with_markdown_layout`] lays out its runs — from the same cached layout.
#[allow(clippy::too_many_arguments)]
pub fn with_markdown_rules<'a, R>(
    text: impl Into<CardText<'a>>,
    width: f32,
    height: f32,
    wrap_width: f32,
    font_size: f32,
    theme: Theme,
    center: bool,
    f: impl FnOnce(&[iced::Rectangle], &[iced::Rectangle]) -> R,
) -> R {
    with_layout(text.into(), width, height, wrap_width, font_size, theme, center, |layout| f(&layout.rules, &layout.bars))
}

/// The boxes of the tasks in `text`, laid out as [`with_markdown_layout`]
/// lays out its runs — from the same cached layout.
#[allow(clippy::too_many_arguments)]
pub fn with_markdown_boxes<'a, R>(
    text: impl Into<CardText<'a>>,
    width: f32,
    height: f32,
    wrap_width: f32,
    font_size: f32,
    theme: Theme,
    center: bool,
    f: impl FnOnce(&[TaskBox]) -> R,
) -> R {
    with_layout(text.into(), width, height, wrap_width, font_size, theme, center, |layout| f(&layout.boxes))
}

/// The card's own embeds that are drawn, each by its number
/// (`markdown::Span::embedded`) with the block it fills (logical px, from the
/// card's top-left, as [`with_markdown_layout`] places its runs): where a
/// double-click edits one, and where its editor goes.
#[allow(clippy::too_many_arguments)]
pub fn markdown_embeds<'a>(
    text: impl Into<CardText<'a>>,
    width: f32,
    height: f32,
    wrap_width: f32,
    font_size: f32,
    theme: Theme,
    center: bool,
) -> Vec<(u16, iced::Rectangle)> {
    with_layout(text.into(), width, height, wrap_width, font_size, theme, center, |layout| layout.embeds.clone())
}

#[allow(clippy::too_many_arguments)]
fn with_layout<R>(
    text: CardText,
    width: f32,
    height: f32,
    wrap_width: f32,
    font_size: f32,
    theme: Theme,
    center: bool,
    f: impl FnOnce(&Layout) -> R,
) -> R {
    let key = LayoutKey {
        text: text.text.to_owned(),
        embeds: text.fingerprint(),
        width: bucket(width),
        height: bucket(height),
        wrap: bucket(wrap_width),
        font_size: bucket(font_size),
        center,
    };

    // Fast path: a cache hit draws straight from the stored layout.
    {
        let mut guard = LAYOUT_CACHE.lock().unwrap();
        if let Some(layout) = guard.get_or_insert_with(HashMap::new).get(&key) {
            LAYOUT_HITS.fetch_add(1, Ordering::Relaxed);
            return f(layout);
        }
    }

    // Miss: shape once (locks the font system), then store and draw.
    LAYOUT_MISSES.fetch_add(1, Ordering::Relaxed);
    let started = Instant::now();
    let layout = shape_markdown_logical(text, width, height, wrap_width, font_size, theme, center);
    LAYOUT_SHAPE_NS.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);

    let mut guard = LAYOUT_CACHE.lock().unwrap();
    let cache = guard.get_or_insert_with(HashMap::new);
    if cache.len() >= LAYOUT_CACHE_CAP {
        cache.clear();
    }
    f(cache.entry(key).or_insert(layout))
}

/// Shapes the Markdown at logical scale (1 px per logical unit) into styled
/// runs and table rules. Line breaks are scale-invariant, so drawing scales
/// these by zoom.
fn shape_markdown_logical(
    text: CardText,
    width: f32,
    height: f32,
    wrap_width: f32,
    font_size: f32,
    theme: Theme,
    center: bool,
) -> Layout {
    let spans = text.spans();
    if spans.is_empty() {
        return Layout::default();
    }
    // Center only simple (plain/bold/italic) content; see `snapshot_markdown`.
    let centered = center && markdown::is_simple(text.text);
    let wrap_px = (wrap_width - 2.0 * MD_PADDING).max(1.0);
    let setting = Setting { wrap_px, wrap: Wrap::WordOrGlyph, font_size, scale: 1.0, centered, center, hole: text.hole };

    with_raster(|raster| {
        let laid = lay_out(&mut raster.font_system, &spans, setting, &theme);
        // Column centered in the card (matches `snapshot_markdown`).
        let offset_x = (width - wrap_px) / 2.0;
        let offset_y = ((height - laid.height) / 2.0).max(0.0);

        let mut runs = Vec::new();
        for piece in &laid.pieces {
            for run in piece.buffer.layout_runs() {
                let glyphs = run.glyphs;
                let mut i = 0;
                // Merge adjacent glyphs sharing a span (same style) into one run.
                while i < glyphs.len() {
                    let meta = glyphs[i].metadata;
                    let mut j = i + 1;
                    while j < glyphs.len() && glyphs[j].metadata == meta {
                        j += 1;
                    }
                    let (first, last) = (&glyphs[i], &glyphs[j - 1]);
                    if let Some(slice) = run.text.get(first.start..last.end).filter(|s| !s.is_empty()) {
                        let span = spans.get(meta);
                        runs.push(TextRun {
                            text: slice.to_owned(),
                            x: offset_x + piece.x + first.x,
                            y: offset_y + piece.y + run.line_top,
                            width: (last.x + last.w) - first.x,
                            size: first.font_size,
                            color: first.color_opt.map(from_cosmic).unwrap_or(theme.text),
                            bold: span.is_some_and(|s| s.bold || s.heading > 0),
                            italic: span.is_some_and(|s| s.italic),
                            mono: span.is_some_and(|s| s.code),
                            link: span.and_then(|s| {
                                s.url.clone().map(Link::Url).or_else(|| s.note.clone().map(Link::Note))
                            }),
                            task: span.and_then(|s| s.task),
                            marker: span.is_some_and(|s| s.marker),
                            task_box: false,
                            quote: span.is_some_and(|s| s.quote),
                            left: offset_x + piece.left,
                            embed: span.map_or(0, |s| s.embed),
                        });
                    }
                    i = j;
                }
            }
        }
        let place = |rule: &iced::Rectangle| iced::Rectangle { x: offset_x + rule.x, y: offset_y + rule.y, ..*rule };
        // A box's run, which a click on it is taken by: the line's height,
        // the box's width.
        for laid in &laid.boxes {
            let span = &spans[laid.span];
            runs.push(TextRun {
                text: span.text.clone(),
                x: offset_x + laid.task_box.rect.x,
                y: offset_y + laid.line_top,
                width: laid.task_box.rect.width,
                size: laid.size,
                color: theme.text,
                bold: false,
                italic: false,
                mono: false,
                link: None,
                task: span.task,
                marker: true,
                task_box: true,
                quote: span.quote,
                left: offset_x + laid.left,
                embed: span.embed,
            });
        }
        Layout {
            runs,
            boxes: laid.boxes.iter().map(|laid| TaskBox { rect: place(&laid.task_box.rect), ..laid.task_box }).collect(),
            rules: laid.rules.iter().map(place).collect(),
            bars: laid.bars.iter().map(place).collect(),
            embeds: laid.embeds.iter().map(|(which, block)| (*which, place(block))).collect(),
        }
    })
}

/// Per-line alignment for the rendered Markdown: code-block lines
/// left-align (centered code reads poorly); headings and paragraphs stay
/// centered. A list never comes here: it's set apart, from the left
/// ([`flow_pieces`]). One entry per `\n`-delimited line, matching the
/// buffer's lines.
fn line_alignments<'a>(parts: impl IntoIterator<Item = (&'a str, &'a markdown::Span)>) -> Vec<Align> {
    let mut aligns = Vec::new();
    let mut has_content = false;
    let mut all_code = true;

    let finish = |aligns: &mut Vec<Align>, has_content: bool, all_code: bool| {
        aligns.push(if has_content && all_code { Align::Left } else { Align::Center });
    };

    for (text, span) in parts {
        for (i, part) in text.split('\n').enumerate() {
            if i > 0 {
                finish(&mut aligns, has_content, all_code);
                (has_content, all_code) = (false, true);
            }
            if !part.is_empty() {
                has_content = true;
                all_code &= span.code;
            }
        }
    }
    finish(&mut aligns, has_content, all_code);
    aligns
}

/// Enlargement of a heading level over body text.
fn heading_scale(level: u8) -> f32 {
    match level {
        1 => 1.6,
        2 => 1.4,
        3 => 1.25,
        4 => 1.1,
        _ => 1.0,
    }
}

/// Fixed (theme-independent) code palette, tuned for dark cards. Kept separate
/// from the Markdown element colors so highlighting stays legible regardless of
/// the Obsidian theme. `Plain` returns `None` so it falls back to the theme's
/// inline-code color.
fn syntax_color(kind: Syntax) -> Option<Color> {
    let (r, g, b) = match kind {
        Syntax::Plain => return None,
        Syntax::Keyword => (0xc6, 0x78, 0xdd),
        Syntax::Type => (0xe5, 0xc0, 0x7b),
        Syntax::String => (0x98, 0xc3, 0x79),
        Syntax::Number => (0xd1, 0x9a, 0x66),
        Syntax::Comment => (0x7f, 0x84, 0x8e),
        Syntax::Function => (0x61, 0xaf, 0xef),
    };
    Some(Color::from_rgb8(r, g, b))
}

/// Base attributes for a rich-text buffer: the theme's body font (fallback SF).
fn base_attrs(theme: &Theme) -> Attrs<'static> {
    with_features(
        Attrs::new().family(theme.font_text.map(Family::Name).unwrap_or(Family::Name(crate::platform::UI_FONT_NAME))),
        theme.font_features,
    )
}

/// Asks the shaper for `features` on top of `attrs`.
///
/// A font's stylistic alternates are substitution lookups that do nothing until
/// requested by tag — Inter carries a single-storey `a` as `cv11` and shows the
/// double-storey one until asked. Themes declare the set they want in CSS; this
/// is where it reaches the shaper.
fn with_features<'a>(attrs: Attrs<'a>, features: &[Feature]) -> Attrs<'a> {
    if features.is_empty() {
        return attrs;
    }
    attrs.font_features(FontFeatures { features: features.to_vec() })
}

/// Tabular figures: every digit as wide as every other, which is how a list's
/// numbers are set — Obsidian's editor asks for them (`font-variant-numeric:
/// tabular-nums`), and a browser sets a list's markers in them unasked. A
/// font without them keeps its own figures, which `flow_pieces` lines up
/// regardless.
const TABULAR: Feature = Feature { tag: FeatureTag::new(b"tnum"), value: 1 };

/// `attrs`, in tabular figures.
fn tabular(mut attrs: Attrs<'static>) -> Attrs<'static> {
    attrs.font_features.features.push(TABULAR);
    attrs
}

/// The name iced draws a list's numbers in: `family`, in tabular figures.
/// iced's `Font` has nowhere to carry a feature, so the vendored
/// `iced_graphics` reads a run's own from its family's name, after a NUL
/// (`text::to_attributes`). Drawn in the body's name, a number was shaped
/// in proportional figures over the column laid out for tabular ones.
pub fn tabular_family(family: &'static str) -> &'static str {
    // Asked for every number on screen, every frame: looked up, not built.
    static NAMES: Mutex<Option<HashMap<&'static str, &'static str>>> = Mutex::new(None);
    let mut names = NAMES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    names.get_or_insert_with(HashMap::new).entry(family).or_insert_with(|| Box::leak(format!("{family}\0tnum").into_boxed_str()))
}

/// cosmic-text attributes for one Markdown span, colored from the theme.
fn span_attrs(span: &markdown::Span, body_px: f32, theme: &Theme) -> Attrs<'static> {
    let mut attrs = Attrs::new().family(if span.code {
        theme.font_mono.map(Family::Name).unwrap_or(Family::Monospace)
    } else {
        theme.font_text.map(Family::Name).unwrap_or(Family::Name(crate::platform::UI_FONT_NAME))
    });
    // Code has its own set: a monospace face's slashed zero and disambiguated
    // letterforms are chosen for code, and are wrong for prose (and vice versa).
    attrs = with_features(
        attrs,
        if span.code { theme.font_features_mono } else { theme.font_features },
    );
    // Body/bold use the theme's declared weights (snapped to the nearest 100),
    // which is where the synthesized faces live — so 450/750 themes render at
    // 500/800 rather than falling back to a system face.
    attrs = attrs.weight(Weight(if span.bold || span.heading > 0 {
        theme.weight_bold
    } else {
        theme.weight_normal
    }));
    if span.italic {
        attrs = attrs.style(Style::Italic);
    }
    let size = body_px * heading_scale(span.heading);
    attrs = attrs.metrics(Metrics::new(size, size * LINE_HEIGHT));

    // Color by element, most specific first (headings/links/code override the
    // body). Bold/italic default to the body color, so only stand out if the
    // theme sets them.
    let color = if span.heading > 0 {
        Some(theme.headings[(span.heading as usize - 1).min(5)])
    } else if span.link {
        Some(theme.link)
    } else if span.code {
        // Highlighted tokens use the fixed code palette; plain code keeps the
        // theme's inline-code color.
        Some(syntax_color(span.syntax).unwrap_or(theme.code))
    } else if span.muted {
        // A quote, a finished task: set back from the body.
        Some(theme.text_muted)
    } else if span.bold {
        Some(theme.bold)
    } else if span.italic {
        Some(theme.italic)
    } else {
        None
    };
    if let Some(color) = color {
        attrs = attrs.color(to_cosmic(color));
    }
    attrs
}

/// Composites a shaped buffer onto a fresh transparent RGBA bitmap at the
/// given offset, with straight-alpha src-over. `default` colors glyphs whose
/// span sets no explicit color.
/// Fills `(x, y, width, height)` of a premultiplied RGBA buffer with `color`,
/// over what's there — the bitmap's own convention (see [`blit_buffer`]).
fn fill_premultiplied(pixels: &mut [u8], width: u32, (x, y, w, h): (f32, f32, f32, f32), color: Color) {
    let height = pixels.len() as u32 / 4 / width;
    let a = color.a.clamp(0.0, 1.0);
    let src = [color.r * a, color.g * a, color.b * a, a].map(|c| c * 255.0);
    let (x0, y0) = (x.round().max(0.0) as u32, y.round().max(0.0) as u32);
    let (x1, y1) = (((x + w).round() as u32).min(width), ((y + h).round() as u32).min(height));
    for py in y0..y1 {
        for px in x0..x1 {
            let i = ((py * width + px) * 4) as usize;
            for c in 0..4 {
                pixels[i + c] = (src[c] + pixels[i + c] as f32 * (1.0 - a)).round().min(255.0) as u8;
            }
        }
    }
}

/// Draws `buffer`'s glyphs into `pixels` (`size`, premultiplied RGBA) with its
/// top-left at `offset`.
fn blit_buffer(
    raster: &mut Raster,
    buffer: &Buffer,
    pixels: &mut [u8],
    (pixel_width, pixel_height): (u32, u32),
    (offset_x, offset_y): (i32, i32),
    default: CosmicColor,
) {
    buffer.draw(
        &mut raster.font_system,
        &mut raster.cache,
        default,
        |x, y, w, h, glyph_color| {
            let alpha = glyph_color.a();
            if alpha == 0 {
                return;
            }
            for dy in 0..h as i32 {
                for dx in 0..w as i32 {
                    let px = x + dx + offset_x;
                    let py = y + dy + offset_y;
                    if px < 0 || py < 0 || px >= pixel_width as i32 || py >= pixel_height as i32 {
                        continue;
                    }
                    let i = ((py as u32 * pixel_width + px as u32) * 4) as usize;
                    let a = alpha as u32;
                    let inv = 255 - a;
                    pixels[i] = ((glyph_color.r() as u32 * a + pixels[i] as u32 * inv) / 255) as u8;
                    pixels[i + 1] =
                        ((glyph_color.g() as u32 * a + pixels[i + 1] as u32 * inv) / 255) as u8;
                    pixels[i + 2] =
                        ((glyph_color.b() as u32 * a + pixels[i + 2] as u32 * inv) / 255) as u8;
                    pixels[i + 3] = (a + pixels[i + 3] as u32 * inv / 255).min(255) as u8;
                }
            }
        },
    );
}

#[cfg(test)]
mod scale_tests {
    use super::*;

    /// Card sizes spanning what the board actually holds.
    const SMALL: (f32, f32) = (250.0, 120.0);
    const LARGE: (f32, f32) = (800.0, 600.0);

    #[test]
    fn the_scale_ceiling_bounds_every_card_a_board_can_hold() {
        // The point of capping on scale rather than dimension: however far you
        // zoom, and whatever the card's size, glyphs are never rasterized past
        // MAX_SCALE — which is what bounds the cost.
        //
        // `150.0` is the narrowest a text node can be dragged (see
        // `App::resized_text_size`), so it's the smallest card that can reach
        // this in practice.
        for (w, h) in [SMALL, LARGE, (150.0, 40.0), (2000.0, 1500.0)] {
            for zoom in [1.0, 2.0, 4.0, 6.0, 20.0] {
                let k = scale_for(zoom, w, h);
                assert!(
                    k <= MAX_SCALE + f32::EPSILON,
                    "{w}x{h} @ {zoom}x gave scale {k}, over the {MAX_SCALE} ceiling"
                );
            }
        }
    }

    #[test]
    fn the_minimum_texture_floor_outranks_the_ceiling() {
        // A card smaller than `MIN_DIMENSION / MAX_SCALE` (~85 px) can't reach
        // the floor's texture size without passing the ceiling, and the floor
        // wins — deliberately. It stays cheap regardless, because the cost is
        // glyphs rasterized, and a card that small holds almost no text.
        let k = scale_for(1.0, 60.0, 40.0);
        assert!(k > MAX_SCALE);
        assert_eq!(k, MIN_DIMENSION / 60.0);
    }

    #[test]
    fn the_texture_bound_still_holds() {
        // MAX_SCALE is a quality choice; the dimension cap is a hard limit —
        // past it a texture fragments across atlas layers and the node blanks.
        for (w, h) in [SMALL, LARGE, (2000.0, 1500.0), (4000.0, 400.0)] {
            let k = scale_for(20.0, w, h);
            let longest = w.max(h) * k;
            assert!(
                longest <= MAX_DIMENSION + 0.5,
                "{w}x{h} baked a {longest} px texture, over the {MAX_DIMENSION} limit"
            );
        }
    }

    #[test]
    fn a_tiny_on_screen_node_still_bakes_a_usable_texture() {
        // Zoomed right out, a proportional scale would bake a ~100 px mush that
        // falls apart the moment you zoom in, before the re-raster lands.
        let k = scale_for(0.05, SMALL.0, SMALL.1);
        assert!(SMALL.0.max(SMALL.1) * k >= MIN_DIMENSION - 0.5);
    }

    #[test]
    fn scale_rises_with_zoom_until_it_is_capped() {
        let k = |zoom| scale_for(zoom, SMALL.0, SMALL.1);
        assert!(k(0.5) < k(1.0), "below the cap, resolution follows zoom");
        assert_eq!(k(2.0), MAX_SCALE, "and levels off at the ceiling");
        assert_eq!(k(6.0), MAX_SCALE);
    }

    #[test]
    fn resolution_no_longer_inverts_with_card_size() {
        // The bug this cap fixes: a small card used to get 8.19x while a large
        // one — holding more text — got 2.56x at the same zoom. A large card is
        // still texture-bound below a small one, but never above the ceiling,
        // so the gap is the hard limit rather than an accident of sizing.
        let small = scale_for(4.0, SMALL.0, SMALL.1);
        let large = scale_for(4.0, LARGE.0, LARGE.1);
        assert_eq!(small, MAX_SCALE);
        assert!(large < small, "a big card is still bound by the texture limit");
        assert_eq!(large, MAX_DIMENSION / LARGE.0.max(LARGE.1));
    }
}

#[cfg(test)]
mod measure_tests {
    use super::*;

    #[test]
    fn a_glyph_is_drawn_the_same_whatever_was_drawn_before_it() {
        // swash hands each scaler the variation coordinates the last one left,
        // which the vendored cosmic-text clears. SF Pro's italic keeps `wght`
        // where the upright keeps `GRAD`, so an upright letter drawn after a
        // bold italic one came out a grade heavier: stray bold letters across
        // the settings form, after its ⓘ. Elsewhere the UI faces aren't
        // variable, and this holds trivially.
        warm_up();
        let family = Family::Name(crate::platform::UI_FONT_NAME);
        let key = |font_system: &mut FontSystem, text: &str, attrs: &Attrs| {
            let mut buffer = Buffer::new(font_system, Metrics::new(17.0, 22.0));
            buffer.set_text(font_system, text, attrs, Shaping::Advanced, None);
            buffer.shape_until_scroll(font_system, false);
            let run = buffer.layout_runs().next().expect("a run");
            run.glyphs[0].physical((0.0, 0.0), 1.0).cache_key
        };
        let (fresh, after) = with_raster(|raster| {
            let font_system = &mut raster.font_system;
            let upright = key(font_system, "b", &Attrs::new().family(family));
            let bold_italic = key(font_system, "i", &Attrs::new().family(family).style(Style::Italic).weight(Weight::BOLD));
            let mut cache = SwashCache::new();
            let fresh = SwashCache::new().get_image_uncached(font_system, upright).map(|image| image.data);
            let _ = cache.get_image_uncached(font_system, bold_italic);
            let after = cache.get_image_uncached(font_system, upright).map(|image| image.data);
            (fresh, after)
        });
        assert!(fresh.is_some(), "drawn");
        assert!(fresh == after, "the same b, alone and after a bold italic i");
    }

    #[test]
    fn a_line_right_to_left_in_an_unbounded_width_stays_where_its_drawn() {
        // As iced lays out canvas text, unbounded: a line all right to left
        // was placed from an edge at infinity (the vendored cosmic-text's
        // patch), so live text in Hebrew or Arabic drew nowhere.
        warm_up();
        for line in ["שלום עולם", "مرحبا بالعالم", "plain left to right"] {
            let xs: Vec<f32> = with_raster(|raster| {
                let font_system = &mut raster.font_system;
                let mut buffer = Buffer::new(font_system, Metrics::new(17.0, 22.0));
                buffer.set_size(font_system, Some(f32::INFINITY), None);
                buffer.set_text(font_system, line, &Attrs::new(), Shaping::Advanced, None);
                buffer.shape_until_scroll(font_system, false);
                buffer.layout_runs().flat_map(|run| run.glyphs.iter().map(|glyph| glyph.x).collect::<Vec<_>>()).collect()
            });
            assert!(!xs.is_empty(), "{line}: laid out");
            assert!(xs.iter().all(|x| x.is_finite() && (-1.0..2000.0).contains(x)), "{line}: {xs:?}");
        }
    }

    const TABLE: &str = "Plan:\n\n| Day | Morning | Evening |\n|---|---|---|\n| Fri | Land, check in | Alfama, fado |\n| Sat | Belém | Bairro Alto |\n\nAfter.";

    #[test]
    fn a_tables_cells_line_up_in_columns_and_rows() {
        warm_up();
        let theme = Theme::default();
        let wrap = card_text_wrap(420.0);
        let (runs, rules) = with_layout(TABLE.into(), 420.0, 300.0, wrap, 17.0, theme, false, |layout| {
            (layout.runs.clone(), layout.rules.clone())
        });
        let at = |text: &str| runs.iter().find(|run| run.text == text).unwrap_or_else(|| panic!("no run {text:?}"));
        // A column's cells start at one x, whatever their width; a row's at one y.
        assert_eq!(at("Day").x, at("Fri").x);
        assert_eq!(at("Morning").x, at("Land, check in").x);
        assert_eq!(at("Evening").x, at("Bairro Alto").x);
        assert!(at("Day").x < at("Morning").x && at("Morning").x < at("Evening").x);
        assert_eq!(at("Fri").y, at("Alfama, fado").y);
        assert!(at("Day").y < at("Fri").y && at("Fri").y < at("Sat").y);
        // The header is bold; the text around the table is above and below it.
        assert!(at("Day").bold && !at("Fri").bold);
        assert!(at("Plan:").y < at("Day").y && at("After.").y > at("Sat").y);
        // A rule along every edge: four between and around three rows, four
        // between and around three columns — and none wider than the column.
        assert_eq!(rules.len(), 8);
        let column = wrap - 2.0 * MD_PADDING;
        assert!(rules.iter().all(|rule| rule.width <= column + 0.5), "{rules:?}");
        // Measuring sees the table, as drawing does.
        let (_, height) = measure_markdown(TABLE, wrap, 17.0, &theme);
        assert!(height > at("After.").y - runs[0].y, "measured {height}");
    }

    const TRIP: &str = "Before we go:\n\n- [ ] Book the 28 tram tour before the morning queue starts\n- [ ] Pack the adapter\n  and the spare cable\n    - Ask Ana whether the flat has one\n- Lisbon\n\nThen Porto.";

    #[test]
    fn a_list_items_lines_after_its_first_start_under_its_text() {
        // A buffer has one wrap width and no hanging indent, so an item's
        // second line went back under its box.
        warm_up();
        let theme = Theme::default();
        let wrap = card_text_wrap(260.0);
        let runs = with_layout(TRIP.into(), 260.0, 400.0, wrap, 17.0, theme, false, |layout| layout.runs.clone());
        let at = |text: &str| {
            runs.iter()
                .find(|run| run.text.starts_with(text))
                .unwrap_or_else(|| panic!("no run {text:?} in {:?}", runs.iter().map(|run| &run.text).collect::<Vec<_>>()))
        };
        let near = |a: f32, b: f32| (a - b).abs() < 0.5;
        let boxes: Vec<&TextRun> = runs.iter().filter(|run| run.task.is_some()).collect();
        let (edge, text) = (boxes[0].x, at("Book").x);
        assert!(text > edge + 5.0, "the text is beside its box: {edge} {text}");
        assert!(near(boxes[0].y, at("Book").y), "on its line");
        // Wrapped, the first task's second line starts where its text does.
        let second = runs.iter().find(|run| run.y > at("Book").y + 1.0 && run.y < at("Pack").y - 1.0).expect("the task wraps");
        assert!(near(second.x, text), "wrapped: {} against {text}", second.x);
        // Broken by a newline, likewise, a line below.
        assert!(near(at("and the spare").x, at("Pack").x), "after a newline");
        assert!(near(at("and the spare").y - at("Pack").y, 17.0 * LINE_HEIGHT), "the next line, no gap");
        // A nested item is set in past its parent's text, and hangs under
        // its own.
        let bullets: Vec<&TextRun> = runs.iter().filter(|run| run.text.trim_start().starts_with('\u{2022}')).collect();
        assert!(bullets[0].x > edge && bullets[0].text.starts_with("    "), "{:?}", bullets[0]);
        assert!(at("Ask Ana").x > at("Pack").x + 5.0, "set in further than its parent");
        // Back at the top level, the edge; a bullet's text beside a bullet,
        // which is narrower than a box.
        assert!(near(bullets[1].x, edge) && at("Lisbon").x > edge + 5.0, "back at the top level");
        assert!(near(at("Then Porto.").x, edge) && near(at("Before we go:").x, edge), "text in no list at the edge");
        // A blank line before and after the list, as there always was.
        assert!(near(at("Book").y - at("Before we go:").y, 2.0 * 17.0 * LINE_HEIGHT), "a blank line before it");
        assert!(at("Then Porto.").y - at("Lisbon").y > 1.5 * 17.0 * LINE_HEIGHT, "and after it");
        // Measuring lays it out as drawing does.
        let (_, height) = measure_markdown(TRIP, wrap, 17.0, &theme);
        assert!(near(height, at("Then Porto.").y + 17.0 * LINE_HEIGHT - runs[0].y), "measured {height}");
    }

    #[test]
    fn a_numbered_lists_text_lines_up_past_nine() {
        // Its text stands in one column past its widest number, so "9." and
        // "10." start their text at one x; wrapped, a line starts there too.
        warm_up();
        let theme = Theme::default();
        let text = "8. Land\n9. Check in, then walk down the Avenida to the river\n10. Dinner\n\nThen\n\n1. one\n2. two";
        let wrap = card_text_wrap(260.0);
        let runs = with_layout(text.into(), 260.0, 400.0, wrap, 17.0, theme, false, |layout| layout.runs.clone());
        let at = |text: &str| {
            runs.iter()
                .find(|run| run.text.starts_with(text))
                .unwrap_or_else(|| panic!("no run {text:?} in {:?}", runs.iter().map(|run| &run.text).collect::<Vec<_>>()))
        };
        let near = |a: f32, b: f32| (a - b).abs() < 0.5;
        let column = at("Land").x;
        assert!(near(at("Check").x, column) && near(at("Dinner").x, column), "one column");
        // "8." and "9." stand in from "10.", and end where it does.
        let end = |run: &TextRun| run.x + run.width;
        assert!(near(end(at("8.")), end(at("10."))) && near(end(at("9.")), end(at("10."))));
        assert!(at("9.").x > at("10.").x + 5.0, "{} {}", at("9.").x, at("10.").x);
        assert!(at("8.").marker);
        let wrapped = runs.iter().find(|run| run.y > at("Check").y + 1.0 && run.y < at("Dinner").y - 1.0).expect("it wraps");
        assert!(near(wrapped.x, column), "wrapped under its text");
        // A list of its own, after text, has a column of its own — and a 1
        // stands where the 2 does, not in from it, and in tabular figures is
        // as wide: their full stops line up.
        assert!(at("one").x < column && near(at("one").x, at("two").x));
        let numbers: Vec<&TextRun> = runs.iter().filter(|run| run.text == "1. " || run.text == "2. ").collect();
        assert!(near(numbers[0].x, numbers[1].x), "{:?}", numbers.iter().map(|run| run.x).collect::<Vec<_>>());
        assert!(near(end(numbers[0]), end(numbers[1])), "{} {}", end(numbers[0]), end(numbers[1]));
    }

    #[test]
    fn a_lists_numbers_are_drawn_live_in_tabular_figures() {
        // iced reads a run's own features from its family's name, after a NUL.
        assert_eq!(tabular_family("Inter"), "Inter\0tnum");
        assert!(std::ptr::eq(tabular_family("Inter"), tabular_family("Inter")), "looked up, not built again");
    }

    #[test]
    fn a_tasks_box_is_drawn_the_texts_size_on_its_line() {
        // Square, as tall as the text is set, on its line, and its text a
        // gap after it — ticked or not; its run, where it stands, is what a
        // click ticks it by, and isn't drawn as text. On its line by its
        // middle: a face whose baseline sits low in the line, as Segoe UI's
        // does, has less than the fifth of a box under it that the box
        // stands below it, and the box runs a hair past the line.
        warm_up();
        let theme = Theme::default();
        let text = "- [ ] Pack the bag\n- [x] Book the flat";
        let wrap = card_text_wrap(260.0);
        let (runs, boxes) = with_layout(text.into(), 260.0, 300.0, wrap, 17.0, theme, false, |layout| (layout.runs.clone(), layout.boxes.clone()));
        let at = |text: &str| runs.iter().find(|run| run.text.starts_with(text)).unwrap_or_else(|| panic!("no run {text:?}"));
        assert_eq!(boxes.iter().map(|b| b.ticked).collect::<Vec<_>>(), [false, true]);
        let near = |a: f32, b: f32| (a - b).abs() < 0.5;
        for (task_box, words) in boxes.iter().zip([at("Pack"), at("Book")]) {
            let rect = task_box.rect;
            assert!(near(rect.width, 17.0) && near(rect.height, 17.0), "{rect:?}");
            let middle = rect.y + rect.height / 2.0;
            assert!(middle > words.y && middle < words.y + 17.0 * LINE_HEIGHT, "on its line: {rect:?} {words:?}");
            assert!(near(words.x, rect.x + 17.0 * (1.0 + BOX_GAP)), "its text a gap after it");
        }
        assert!(boxes[0].rect.y + boxes[0].rect.height < boxes[1].rect.y, "a line's box clear of the next's: {boxes:?}");
        let targets: Vec<&TextRun> = runs.iter().filter(|run| run.task_box).collect();
        assert_eq!(targets.iter().map(|run| run.task).collect::<Vec<_>>(), [Some(0), Some(1)]);
        assert!(targets.iter().zip(&boxes).all(|(run, b)| near(run.x, b.rect.x) && near(run.width, b.rect.width) && run.marker));
    }

    #[test]
    fn a_nested_items_text_stands_an_indent_past_its_parents() {
        // Whatever its parent's marker: a bullet, a box, or a number past 9,
        // each wider than the one before. From the list's edge, the parser's
        // indent left a bullet under a box's text.
        warm_up();
        let theme = Theme::default();
        let text = "- Ferry\n    - Belém\n\nThen\n\n- [ ] Tram\n    - Graça\n\nAnd\n\n9. Fado\n10. Rua\n    - Alfama";
        let wrap = card_text_wrap(300.0);
        let runs = with_layout(text.into(), 300.0, 500.0, wrap, 17.0, theme, false, |layout| layout.runs.clone());
        let at = |text: &str| runs.iter().find(|run| run.text.starts_with(text)).unwrap_or_else(|| panic!("no run {text:?}")).x;
        let steps = [at("Belém") - at("Ferry"), at("Graça") - at("Tram"), at("Alfama") - at("Rua")];
        assert!(steps.iter().all(|step| (step - steps[0]).abs() < 0.5 && *step > 5.0), "{steps:?}");
    }

    #[test]
    fn a_numbered_task_has_its_box_after_its_number() {
        warm_up();
        let theme = Theme::default();
        let text = "1. [ ] Pack the adapter, and the spare cable for the camera\n2. [x] Book";
        let wrap = card_text_wrap(260.0);
        let runs = with_layout(text.into(), 260.0, 400.0, wrap, 17.0, theme, false, |layout| layout.runs.clone());
        let at = |text: &str| runs.iter().find(|run| run.text.starts_with(text)).unwrap_or_else(|| panic!("no run {text:?}"));
        let boxes: Vec<&TextRun> = runs.iter().filter(|run| run.task.is_some()).collect();
        assert_eq!(boxes.len(), 2);
        assert!(boxes[0].x > at("1.").x + 5.0 && boxes[0].x < at("Pack").x, "number, box, text");
        let centre = |run: &TextRun| run.x + run.width / 2.0;
        assert!((centre(boxes[0]) - centre(boxes[1])).abs() < 0.5 && (at("Pack").x - at("Book").x).abs() < 0.5);
        let wrapped = runs.iter().find(|run| run.y > at("Pack").y + 1.0 && run.y < at("Book").y - 1.0).expect("it wraps");
        assert!((wrapped.x - at("Pack").x).abs() < 0.5, "wrapped under its text, past the box");
    }

    #[test]
    fn a_ticked_tasks_text_starts_where_an_open_ones_does() {
        // Arial has □ and not ☑, which falls back to a face five pixels
        // wider: each box stands centred in a cell as wide as the wider,
        // and the text after it. (Where there's no Arial, another face
        // stands in, and it holds there too.)
        warm_up();
        let theme = Theme { font_text: Some("Arial"), ..Theme::default() };
        // Text no other test lays out: the layout cache isn't keyed by face.
        let text = "- [ ] Ferry times\n- [x] Sunscreen\n\n1. [x] Tickets\n2. [ ] Ferry back";
        let wrap = card_text_wrap(260.0);
        let runs = with_layout(text.into(), 260.0, 400.0, wrap, 17.0, theme, false, |layout| layout.runs.clone());
        let at = |text: &str| runs.iter().find(|run| run.text.starts_with(text)).unwrap_or_else(|| panic!("no run {text:?}"));
        let near = |a: f32, b: f32| (a - b).abs() < 0.5;
        let centre = |run: &TextRun| run.x + run.width / 2.0;
        let boxes: Vec<&TextRun> = runs.iter().filter(|run| run.task.is_some()).collect();
        assert_eq!(boxes.len(), 4);
        assert!(near(at("Ferry times").x, at("Sunscreen").x), "{} {}", at("Ferry times").x, at("Sunscreen").x);
        assert!(near(at("Tickets").x, at("Ferry back").x), "{} {}", at("Tickets").x, at("Ferry back").x);
        assert!(near(centre(boxes[0]), centre(boxes[1])) && near(centre(boxes[2]), centre(boxes[3])), "{boxes:?}");
    }

    #[test]
    fn a_list_in_a_quote_has_its_bar_at_the_quotes_edge() {
        // Its text is set in, and the bar stands left of the block, not of
        // the item's text.
        warm_up();
        let theme = Theme::default();
        let text = "> - a quoted item long enough to run on to a second line\n> - short";
        let wrap = card_text_wrap(220.0);
        let runs = with_layout(text.into(), 220.0, 300.0, wrap, 17.0, theme, false, |layout| layout.runs.clone());
        let quoted: Vec<&TextRun> = runs.iter().filter(|run| run.quote).collect();
        let edge = quoted.iter().map(|run| run.x).fold(f32::MAX, f32::min);
        assert!(quoted.len() >= 4, "{quoted:?}");
        assert!(quoted.iter().all(|run| (run.left - edge).abs() < 0.5), "{quoted:?}");
    }

    #[test]
    fn a_table_too_wide_for_its_card_shares_the_room_out() {
        warm_up();
        let theme = Theme::default();
        let text = "| Short | A column with far more in it than the card has room for on one line |\n|---|---|\n| a | b |";
        let wrap = card_text_wrap(260.0);
        let rules = with_layout(text.into(), 260.0, 300.0, wrap, 17.0, theme, false, |layout| layout.rules.clone());
        let width = rules.iter().map(|rule| rule.x + rule.width).fold(0.0, f32::max)
            - rules.iter().map(|rule| rule.x).fold(f32::MAX, f32::min);
        assert!(width <= wrap - 2.0 * MD_PADDING + 0.5, "the table fits its card: {width}");
        // And the short column keeps its word whole rather than being squeezed.
        let runs = with_layout(text.into(), 260.0, 300.0, wrap, 17.0, theme, false, |layout| layout.runs.clone());
        assert!(runs.iter().any(|run| run.text == "Short"), "{:?}", runs.iter().map(|r| &r.text).collect::<Vec<_>>());
    }

    #[test]
    fn measure_source_accounts_for_bold_widening() {
        warm_up();
        let theme = Theme::default();
        // The only bold span (`**Ask AI**`) makes the source wider than the same
        // text shaped all-regular. `measure` shapes it regular; `measure_source`
        // must account for the bold width the editor renders — otherwise, at a
        // wrap width between the two, the source wouldn't wrap and the
        // fixed-height editor would scroll.
        let text = "Right-click a note and choose **Ask AI** to grow connected notes from your idea.";

        // Self-calibrate to this machine's font rather than a hard-coded pixel
        // threshold (fonts, and thus wrap points, differ across platforms/CI).
        // Measure each on a single line by allowing effectively unlimited width.
        let (plain_w, _) = measure(text, 100_000.0, 17.0, 1.0, theme.font_text, theme.font_features);
        let (source_w, _) = measure_source(text, 100_000.0, 17.0, 1.0, &theme);

        // A font with no wider bold face (some minimal CI fonts, or faux-bold
        // that leaves advances unchanged) can't exhibit the widening this guards.
        if source_w <= plain_w {
            return;
        }

        // Between the two single-line widths, plain still fits on one line but the
        // wider bold source must wrap — so the source measures taller.
        let wrap = (plain_w + source_w) / 2.0;
        let (_, plain_h) = measure(text, wrap, 17.0, 1.0, theme.font_text, theme.font_features);
        let (_, source_h) = measure_source(text, wrap, 17.0, 1.0, &theme);
        assert!(
            source_h > plain_h,
            "bold source should wrap taller than plain at width {wrap}: {source_h} vs {plain_h}"
        );
    }

    #[test]
    fn editing_and_commit_autosize_to_the_same_width() {
        warm_up();
        let theme = Theme::default();
        // Mirror src/app/mod.rs::autosize_node exactly: node width = measured text
        // width + NODE_PAD_X, both branches measuring at the same card wrap column.
        // The editing branch (measure_source_card) and the commit branch
        // (measure_markdown) both inset MD_PADDING a side and add it back, so a
        // plain-text card is the same width whether you're editing or reading it —
        // its text never reflows on commit.
        const MIN_W: f32 = 250.0; // config.new_card_min_width
        const MAX_W: f32 = 420.0; // config.max_card_width
        let node = |text_w: f32| (text_w + NODE_PAD_X).clamp(MIN_W, MAX_W);

        // Plain text (no markup, so the editor and read view lay out identically)
        // sized to clear the min-width clamp but stay under the cap — the band
        // where both branches are free to hug the text and so must agree.
        let text = "alpha beta gamma delta epsilon zeta eta theta";
        let w_edit = node(measure_source_card(text, card_text_wrap(MAX_W), 17.0, &theme).0);
        let w_commit = node(measure_markdown(text, card_text_wrap(MAX_W), 17.0, &theme).0);

        // Guard: only meaningful when neither side is pinned to a bound on this
        // machine's font (else a difference could be a clamp, not a real gap).
        assert!(
            w_edit > MIN_W && w_edit < MAX_W && w_commit > MIN_W && w_commit < MAX_W,
            "calibration: widths clamped (edit {w_edit:.1}, commit {w_commit:.1}); \
             pick a sample whose single-line width lands mid-band",
        );

        // Sizing the editing card to the *bare* source width (measuring at the
        // card wrap without the MD_PADDING inset dance) regresses this by
        // 2*MD_PADDING: the card would then widen mid-edit and snap on Done.
        assert!(
            (w_edit - w_commit).abs() < 1.0,
            "editing width {w_edit:.1} must equal commit width {w_commit:.1} \
             (off by {:.1})",
            w_commit - w_edit,
        );
    }

    #[test]
    fn measure_source_matches_measure_for_plain_text() {
        warm_up();
        let theme = Theme::default();
        let text = "Just a plain label with no markup at all in it here";
        assert_eq!(
            measure_source(text, 200.0, 17.0, 1.0, &theme),
            measure(text, 200.0, 17.0, 1.0, theme.font_text, theme.font_features),
        );
    }

    #[test]
    fn edit_box_height_matches_the_rendered_card() {
        warm_up();
        let theme = Theme::default();
        // The editor measures the source at the card wrap minus the inset each
        // side (the app's `EDITOR_INSET` == `MD_PADDING`); read mode
        // (`measure_markdown`) insets the same amount internally. For plain text
        // the two must lay out to the same height, or the card jumps when you
        // start editing — the bug this guards. Several widths so at least one
        // wraps to multiple lines.
        let text =
            "one two three four five six seven eight nine ten eleven twelve thirteen fourteen";
        for card_wrap in [120.0_f32, 170.0, 260.0] {
            let (_, read_h) = measure_markdown(text, card_wrap, 17.0, &theme);
            let (_, edit_h) = measure_source(text, card_wrap - 2.0 * MD_PADDING, 17.0, 1.0, &theme);
            assert!(
                (read_h - edit_h).abs() < 1.0,
                "edit box height {edit_h} must match the rendered card {read_h} at wrap {card_wrap}",
            );
        }
    }

    #[test]
    fn editing_and_reading_measure_alike_in_a_theme_whose_regular_isnt_400() {
        // Primary's regular is a 500. The editor drew it at 400 and was
        // measured at 400, so a card's text thinned and narrowed as an edit
        // began and came back as it ended. The built-in face is registered at
        // 500 (`VARIABLE_WEIGHTS`), so the two weights differ here. Text no
        // other test measures: `measure_markdown`'s cache isn't keyed by weight.
        warm_up();
        let theme = Theme { weight_normal: 500, weight_bold: 800, ..Theme::default() };
        let text = "Medium weight, measured in the editor and on the card alike";
        let editing = measure_source_card(text, 100_000.0, 17.0, &theme).0;
        let reading = measure_markdown(text, 100_000.0, 17.0, &theme).0;
        assert!((editing - reading).abs() < 0.5, "editing {editing:.1} against reading {reading:.1}");
    }

    #[test]
    fn measure_markdown_counts_the_inset_wrap_column() {
        warm_up();
        let theme = Theme::default();
        // A card's height floor (on resize) must be measured with `measure_markdown`,
        // which insets `MD_PADDING` a side like the render — plain `measure` wraps at
        // the full width and under-counts lines, leaving the card a line short. At a
        // width where the text fits literally but wraps once inset, the rendered
        // measurement must be taller.
        let text = "one two three four five six seven eight nine ten eleven twelve";
        // Single-line width on this machine's font.
        let (w, _) = measure(text, 100_000.0, 17.0, 1.0, theme.font_text, theme.font_features);
        // Fits at the literal width `w + MD_PADDING`, but wraps once inset
        // (`w + MD_PADDING - 2*MD_PADDING = w - MD_PADDING < w`).
        let arg = w + MD_PADDING;
        let (_, plain_h) = measure(text, arg, 17.0, 1.0, theme.font_text, theme.font_features);
        let (_, md_h) = measure_markdown(text, arg, 17.0, &theme);
        assert!(
            md_h > plain_h,
            "measure_markdown must count the inset (rendered) wrap: {md_h} vs {plain_h}",
        );
    }

    /// A synthetic face, for the weight arithmetic.
    fn face(weight: u16, upright: bool) -> Face {
        Face { id: fontdb::ID::dummy(), weight, upright }
    }

    #[test]
    fn a_family_is_asked_for_at_a_weight_it_actually_has() {
        // The whole point: ask Futura for a 400 and you don't get its regular,
        // you get the system font. Its lightest upright is a 500.
        let futura = [face(500, true), face(700, true), face(800, true)];
        assert_eq!(nearest_weight(&futura, REGULAR), 500);
        assert_eq!(nearest_weight(&futura, BOLD), 700);

        // Arial Black is a 900 and nothing else, so that's both.
        let black = [face(900, true)];
        assert_eq!(nearest_weight(&black, REGULAR), 900);
        assert_eq!(nearest_weight(&black, BOLD), 900);

        // Skia reports 5, which is not a standard step and still has to resolve
        // to itself rather than to a 400 that isn't there.
        assert_eq!(nearest_weight(&[face(5, true)], REGULAR), 5);
    }

    #[test]
    fn a_tie_goes_to_the_heavier_face() {
        // 300 and 500 are equally far from a 400; a bold that lands between two
        // faces should read as the bolder of them.
        assert_eq!(nearest_weight(&[face(300, true), face(500, true)], REGULAR), 500);
        assert_eq!(nearest_weight(&[face(600, true), face(800, true)], BOLD), 800);
    }

    #[test]
    fn italic_faces_only_count_where_a_family_has_nothing_else() {
        // Weighing a roman against its own italic would pick the wrong face…
        let both = [face(400, true), face(900, false)];
        assert_eq!(nearest_weight(&both, BOLD), 400, "the upright face, far as it is");

        // …but Zapfino, Apple Chancery, Brush Script and Snell Roundhand are
        // marked italic throughout, and excluding them outright would drop four
        // perfectly pickable fonts off the list.
        assert_eq!(nearest_weight(&[face(500, false)], REGULAR), 500);
    }

    /// Deliberately reads the machine's own font database, unlike the tests
    /// above it: what it checks is that the two routes *into* that database
    /// agree, which there is no synthesising. Vacuous where none are installed.
    #[test]
    fn every_offered_family_resolves_to_the_weight_it_was_listed_with() {
        // `families` and `family_weights` read the same database by different
        // routes — the picker previews through the first and the board renders
        // through the second, so a disagreement shows up as a font that looks
        // one way in the list and another once chosen.
        for family in families() {
            let weights = family_weights(&family.name);
            assert_eq!(
                weights.map(|(normal, _)| normal),
                Some(family.weight),
                "{} listed at {} but resolved elsewhere",
                family.name,
                family.weight,
            );
        }
    }

    /// The built-in theme's bold is the system font's, not SF Mono's. Like the
    /// test above it reads the machine's own database — the file it is about
    /// is the one macOS ships — and only there.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_system_font_has_a_bold_of_its_own() {
        // Registered once at 400, a 700 asked of it found no face and fell back
        // to whichever system face had one. `register_variable_weights` gives
        // its weight axis a face at each step to be asked through.
        assert_eq!(
            family_weights(crate::platform::UI_FONT_NAME),
            Some((REGULAR, BOLD)),
        );
    }

    /// A style that changes inside a word reaches the shaper. cosmic-text's
    /// ASCII fast path shaped a word in its first character's style, so the
    /// bold here vanished and inline code after a space was set in the body
    /// face — patched in `vendor/cosmic-text`. Measures with the machine's own
    /// faces, so macOS only, like the test above.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_style_inside_a_word_is_kept() {
        let theme = Theme::default();
        let width = |text: &str| measure_markdown(text, 2000.0, 16.0, &theme).0;
        assert!(width("x**bold**y") > width("xboldy") + 1.0, "the bold went missing");
        assert!(
            width("a `.canvas`") > width("a .canvas") + 5.0,
            "inline code after a space was set in the body face",
        );
    }

    /// A hit inside a bold run is placed against bold letterforms — measured
    /// in the regular weight, it fell short of its word.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_bold_run_is_measured_bold() {
        let theme = Theme::default();
        let run = |bold| TextRun {
            text: "ThinkBoard".to_owned(),
            x: 0.0,
            y: 0.0,
            width: 0.0,
            size: 24.0,
            color: theme.text,
            bold,
            italic: false,
            mono: false,
            link: None,
            task: None,
            marker: false,
            task_box: false,
            quote: false,
            left: 0.0,
            embed: 0,
        };
        assert!(run_advance("Think", &run(true), &theme) > run_advance("Think", &run(false), &theme) + 1.0);
    }

    #[test]
    fn the_themes_features_reach_the_shaper() {
        use cosmic_text::FeatureTag;
        const SINGLE_STOREY_A: &[Feature] = &[Feature { tag: FeatureTag::new(b"cv11"), value: 1 }];
        const SLASHED_ZERO: &[Feature] = &[Feature { tag: FeatureTag::new(b"zero"), value: 1 }];

        let mut theme = Theme::default();
        assert!(
            base_attrs(&theme).font_features.features.is_empty(),
            "no theme features means the font's own defaults, not a set of ours",
        );

        theme.font_features = SINGLE_STOREY_A;
        theme.font_features_mono = SLASHED_ZERO;
        assert_eq!(base_attrs(&theme).font_features.features, SINGLE_STOREY_A);

        // Prose and code ask for different sets: a monospace face's slashed
        // zero is chosen for code and wrong in a sentence.
        let span = |code| markdown::Span {
            text: "x".to_owned(),
            bold: false,
            italic: false,
            code,
            heading: 0,
            link: false,
            url: None,
            note: None,
            syntax: Syntax::Plain,
            quote: false,
            muted: false,
            cell: None,
            task: None,
            embed: 0,
            embedded: None,
            simple: false,
            list: 0,
            marker: false,
        };
        let (prose, code) = (span(false), span(true));
        assert_eq!(span_attrs(&prose, 17.0, &theme).font_features.features, SINGLE_STOREY_A);
        assert_eq!(span_attrs(&code, 17.0, &theme).font_features.features, SLASHED_ZERO);
    }

}


