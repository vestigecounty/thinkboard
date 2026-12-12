//! User configuration, loaded once at startup from a JSON file.
//!
//! Resolution order: `--config <path>`, then the `THINKBOARD_CONFIG`
//! environment variable, then the per-OS default —
//! `~/.config/thinkboard/config.json` (macOS/Linux) or
//! `%APPDATA%\thinkboard\config.json` (Windows). When that
//! default file is missing it is created, populated with defaults, so users
//! get an editable config without copying the example by hand. An explicit
//! path that is missing falls back to defaults silently (it isn't created);
//! a malformed file warns and falls back, so a bad config never prevents
//! the app from starting. Omitted keys use their defaults, and the default
//! file is upgraded in place when new keys are added by a later version
//! (the user's existing values are kept).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The topic cell sizes the settings offer, as (key, label, width): half
/// and twice the middle one, far enough apart to tell from each other.
pub const TOPIC_CELL_SIZES: [(&str, &str, f32); 3] =
    [("small", "Small", MEDIUM_CELL / 2.0), ("medium", "Medium", MEDIUM_CELL), ("large", "Large", MEDIUM_CELL * 2.0)];
/// The middle cell size, and the default: small enough that a cluster of
/// any size takes a few cells side by side. Tidied, those sit as well as
/// one cluster alone in a cell does, and leave less empty board round them
/// than cells sized to hold a whole cluster each, which was the default
/// once, at twice this.
pub const MEDIUM_CELL: f32 = 1600.0;
/// The cluster grid as the settings offer it, one row: off, or on in one of
/// its shapes, as (key, label). The file keeps the two apart —
/// `cluster_grid` and `cluster_grid_shape` — so a grid turned off and on
/// again comes back in the shape it had.
pub const CLUSTER_GRIDS: [(&str, &str); 5] = [
    ("off", "Off"),
    (CLUSTER_GRID_SHAPES[0].0, CLUSTER_GRID_SHAPES[0].1),
    (CLUSTER_GRID_SHAPES[1].0, CLUSTER_GRID_SHAPES[1].1),
    (CLUSTER_GRID_SHAPES[2].0, CLUSTER_GRID_SHAPES[2].1),
    (CLUSTER_GRID_SHAPES[3].0, CLUSTER_GRID_SHAPES[3].1),
];
/// The cluster grid's shapes, as (key, label, shape).
pub const CLUSTER_GRID_SHAPES: [(&str, &str, thinkboard_core::cells::Shape); 4] = {
    use thinkboard_core::cells::Shape;
    [
        ("hexagons", "Hexagons", Shape::Hexagons),
        ("grid", "Grid", Shape::Squares),
        ("bricks", "Bricks", Shape::Bricks),
        ("spiral", "Spiral", Shape::Spiral),
    ]
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// The canvas to open on launch (the user's single working board). Loaded
    /// if it exists; otherwise the app prompts with a file dialog and remembers
    /// the choice here. A CLI path argument overrides it.
    pub canvas: String,
    /// The Obsidian vault to browse for boards (a folder), if one has been
    /// picked. Blank means no vault: the app still opens any canvas by dialog
    /// or drag-and-drop, it just has no list to switch between. When set it
    /// also *is* the base that a canvas's `file` paths resolve against, which
    /// beats inferring one from the canvas's own location.
    pub vault: String,
    /// The boards opened lately, latest first and the open one among them —
    /// what the palette lists above its commands with nothing typed. Kept with
    /// `canvas` rather than for the session, as the palette's recent commands
    /// are, because a relaunch shouldn't forget where you were working. The
    /// app keeps it; nobody's meant to edit it.
    pub recent_boards: Vec<String>,
    /// Whether clicking empty space on the overlay dismisses the board.
    pub dismiss_on_background_click: bool,
    /// Whether double-clicking empty space adds a card there, as Obsidian's
    /// canvas does. Opt-in, and only where a click doesn't dismiss the board —
    /// see [`Config::double_click_adds_card`].
    pub double_click_adds_card: bool,
    /// Whether the board stays up when you switch macOS Spaces. When false
    /// (default), switching Spaces auto-dismisses it (re-summon with the
    /// hotkey).
    pub persist_across_spaces: bool,
    /// Whether the overlay is transparent (desktop shows through). Default on,
    /// but a GPU/compositor that can't composite alpha (many VMs, software
    /// GLES) renders it black — set false there for an opaque themed overlay.
    ///
    /// Superseded by `overlay_backdrop`, which decides from this only when it's
    /// empty (a config from before it); kept in step with it on every change,
    /// so an older build reading the file still gets the right window.
    pub overlay_transparent: bool,
    /// What's behind the overlay: an [`OverlayBackdrop`] by name — the live
    /// desktop through a transparent board, the theme's colour, the desktop's
    /// wallpaper, or a picture of your own.
    pub overlay_backdrop: String,
    /// The picture behind the overlay when [`OverlayBackdrop::Image`] is
    /// chosen: a file path, set from Settings or from an image card's menu.
    pub overlay_image: String,
    /// How blurred the picture behind the overlay is, as a multiple of each
    /// one's own: the wallpaper heavily, since it's there for its colour and
    /// light, and a picture of your own lightly, so it's still the picture you
    /// chose. 0 shows either sharp, 2 twice as blurred. Only in this file
    /// (`settings::FILE_ONLY`).
    pub overlay_blur: f32,
    /// Run as an ordinary titled application window instead of the desktop
    /// overlay: no global summon hotkey, tray, or always-on-top click-through.
    /// The `--windowed` CLI flag forces this on regardless. Takes effect on the
    /// next launch.
    pub windowed: bool,
    /// Whether to ask GitHub, at launch and once a day, if a newer release is
    /// out, and say so on the board (`app::updates`). It sends nothing but the
    /// request. Not asked inside a Flatpak, which Flathub keeps up to date.
    pub check_for_updates: bool,
    /// The release whose notice was put away, so it isn't said again at every
    /// launch; a later one is. The app keeps it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub dismissed_update: String,
    /// macOS only: draw the menu-bar icon as a monochrome template image that
    /// tracks the menu bar's light/dark appearance, instead of the colored icon.
    /// No effect on other platforms (Windows/Linux tray icons stay colored).
    pub tray_icon_monochrome: bool,
    /// The global summon/dismiss hotkey, e.g. "Alt+F12", "Cmd+Shift+K",
    /// "Ctrl+Space", "PrintScreen". Modifiers: Cmd/Command/Super, Ctrl/Control,
    /// Alt/Option, Shift (and CmdOrCtrl). Defaults to the Pause key; a blank
    /// string disables the hotkey entirely.
    ///
    /// **Pause is a key most Macs don't have** — macOS reports it as F15, which
    /// exists on a full-size external keyboard and no laptop. It stays the
    /// default because it is the one chord nothing else claims, and on macOS
    /// [`Config::summon_gesture`] covers the gap; anyone on a laptop who wants
    /// a key rather than a swipe sets one here.
    pub summon_hotkey: String,
    /// COSMIC only: whether the summon shortcut has been added to the
    /// desktop's own (`app::summon`). It's done once: one taken out there
    /// since is the user's doing, and isn't put back. The app keeps it.
    pub cosmic_shortcut_added: bool,
    /// macOS only: summon/dismiss the overlay with a four-finger downward
    /// trackpad swipe. Ignored on other platforms, where it defaults off.
    ///
    /// **On by default on macOS, and the summon the welcome board leads with.**
    /// The hotkey default is the Pause key, which macOS reports as F15 — a key
    /// no laptop has, so on a MacBook the gesture is the only summon that works
    /// out of the box. It taps a private framework, so it runs only while
    /// enabled and is a setting away from off.
    pub summon_gesture: bool,

    // --- Zoom & pan feel ---
    /// Minimum / maximum zoom the camera clamps to.
    pub min_zoom: f32,
    pub max_zoom: f32,
    /// Zoom smoothing time constant (seconds); smaller is snappier.
    pub zoom_smoothing: f32,
    /// Mouse-wheel zoom sensitivity (fraction of current zoom per wheel line).
    pub wheel_zoom_step: f32,
    /// Trackpad pinch zoom sensitivity.
    pub pinch_zoom_step: f32,
    /// Pan coasting retention per 120 Hz tick: 0 disables inertia, higher
    /// (toward 1) coasts longer.
    pub pan_inertia: f32,
    /// One multiplier over every way of zooming — the wheel, ⌘-scroll and a
    /// trackpad pinch — which is what Settings offers. The two steps above stay
    /// for tuning one input against the other, in this file only: which of
    /// them feels slow depends on the hardware, but nobody wants to learn that
    /// there are two before they can make zooming faster.
    pub zoom_speed: f32,

    // --- Animation ---
    /// Multiplier on all animation durations: 1.0 is the tuned default, <1
    /// speeds them up, 0 makes them instant.
    pub animation_scale: f32,

    // --- Behavior ---
    /// Idle time after the last edit before autosaving (milliseconds).
    pub autosave_debounce_ms: u64,
    /// Zoom below which nearby cards collapse into semantic-zoom clusters.
    pub cluster_zoom: f32,
    /// Adding a node while zoomed out below `auto_zoom_trigger` flies the
    /// camera in to `auto_zoom_level`.
    pub auto_zoom_trigger: f32,
    pub auto_zoom_level: f32,

    // --- Appearance ---
    /// The theme to draw with, by name — one of the built-in schemes or a file
    /// in `<config dir>/themes`. Blank uses the app's own default.
    ///
    /// Takes precedence over [`Config::theme_css`], which is the older path: a
    /// stylesheet read directly, and what the vault's Obsidian theme still
    /// feeds. Naming a theme is how you opt out of that.
    pub theme: String,
    /// Absolute path to an Obsidian `theme.css` to read node colors from.
    /// Only plain color values are used; `var()`/`color-mix()`/`hsl()` keep
    /// the built-in defaults.
    pub theme_css: Option<String>,
    /// The body font family, by name — any family installed on the system, or
    /// one a theme embeds. Blank takes whatever the theme asks for, and the
    /// platform UI face if it asks for nothing.
    ///
    /// Deliberately *not* part of the theme: a theme is something you adopt
    /// whole, a font is a preference you keep across all of them. It overrides
    /// only the body family — the monospace face still comes from the theme,
    /// since code wants a font chosen for code.
    pub font: String,
    /// Overlay dim opacity over the desktop (0 = none, 1 = solid black).
    pub overlay_dim: f32,
    /// How solid a colored card is. Below 1 what's under it — the board, the
    /// cards beneath, the desktop in the overlay — shows through, which is the
    /// look colored cards have always had (0.85); an uncolored card is opaque.
    pub colored_card_opacity: f32,
    /// Whether node/cluster text may be centered. When true (default), plain or
    /// simply-emphasized text (only bold/italic) is centered, and anything with
    /// richer formatting (headings, code, links, lists) is left-aligned; when
    /// false, everything is left-aligned — the Obsidian way.
    pub center_card_text: bool,
    /// How node/cluster text is drawn. `true` pre-rasterizes it into bitmap
    /// snapshots (crisp, but large textures cost GPU bandwidth while panning);
    /// `false` draws it live as vector text every frame (always crisp, more
    /// per-frame shaping). Both render identical Markdown + highlighting.
    pub rasterize_text: bool,
    /// Whether a text node smaller than its content shows a draggable vertical
    /// scrollbar (and can be manually resized below its content). Off by default:
    /// nodes clamp to fit their text. On: manual resize can shrink a node past
    /// its text and the overflow scrolls (editing the node re-grows it to fit).
    pub card_scrollbars: bool,

    // --- Node & auto-layout sizing ---
    /// Bounds a freshly created / auto-sized text node grows within.
    pub new_card_min_width: f32,
    pub new_card_min_height: f32,
    pub max_card_width: f32,
    /// Gaps used by the "Auto-layout" command (world px).
    pub layout_rank_gap: f32,
    pub layout_card_gap: f32,

    /// When true, adding a node (port drag or AI) auto-lays-out its connected
    /// graph. Toggled from the canvas context menu; persisted here.
    pub auto_layout: bool,
    /// Auto-layout flow direction: "LR" (left-to-right) or "TD" (top-down).
    pub auto_layout_direction: String,

    /// How links are drawn between nodes — see [`LinkStyle`].
    ///
    /// Stored by name so the file stays readable and an unknown value degrades
    /// to the default rather than failing to parse.
    pub link_style: String,
    /// The shape at the end of a link that has an arrow — see [`ArrowTip`].
    /// Which ends have one is the link's own, in the board's file; the shape
    /// has nowhere to go in that format, so it's a preference of the app's.
    pub arrow_tip: String,
    /// How solid a link is drawn, coloured or not: below 1 what's under it —
    /// another link crossing it, a frame, the desktop behind the overlay —
    /// shows through. Only in this file (`settings::FILE_ONLY`).
    pub link_opacity: f32,
    /// Whether a scroll of a fraction of a line pans the board, as a
    /// trackpad's — where trackpads report lines: Windows, and X11's smooth
    /// scrolling. A mouse wheel's notch is a whole line and zooms. Off, every
    /// line scroll zooms, for a free-spinning wheel that scrolls in fractions
    /// too. No effect on macOS, whose trackpads report pixels. Only in this
    /// file (`settings::FILE_ONLY`).
    pub pan_on_fractional_scroll: bool,
    /// How the board's shapes are smoothed — links, card corners, everything
    /// but text, which is smoothed apart — by an [`Antialiasing`] name:
    /// `auto`, `off`, or `2x`, `4x`, `8x`, `16x`. Read at launch. Only in this
    /// file (`settings::FILE_ONLY`).
    pub antialiasing: String,
    /// How much memory the image cards on screen may take, in MB, each
    /// decoded at the size it's shown at (`app::images`). Past it, the ones
    /// smallest on screen are decoded smaller first. Only in this file
    /// (`settings::FILE_ONLY`).
    pub image_memory_mb: u32,
    /// When true, dragging/resizing a node snaps it to a world-space grid.
    /// Toggled from the canvas context menu; persisted here.
    pub snap_to_grid: bool,
    /// Grid spacing / snap distance in world px: a node's position rounds to the
    /// nearest multiple of this. Also the spacing of the revealed snap dots.
    pub snap_grid_size: f32,
    /// Whether the board has the cluster grid (`core::cells`): cells a
    /// cluster takes a few of, taken ones shaded while a cluster is dragged
    /// or tidied, once zoomed out, a card
    /// added from the menu in a vacant one starting in its middle, and
    /// "Tidy clusters" moving clusters into them. On unless turned off: the
    /// cluster view is ours, laid over what Obsidian has, so changing it
    /// changes nothing in the file a cluster isn't moved in.
    pub cluster_grid: bool,
    /// A grid cell's width, side to side, in world units: a regular
    /// hexagon, as tall as that over cos 30°; a square, or a brick, as tall
    /// as it's wide; a spiral's band, its cells a square's area. The form
    /// offers three sizes ([`TOPIC_CELL_SIZES`]); any other is this file's
    /// to set.
    pub cluster_cell_width: f32,
    /// The grid's cells' shape, by its key in [`CLUSTER_GRID_SHAPES`]:
    /// hexagons, a grid of squares — each cluster tidied into its cells'
    /// top-left corner — bricks, or a spiral wound out from the board's
    /// origin.
    pub cluster_grid_shape: String,

    // --- AI ---
    /// OpenAI-compatible API base URL (e.g. LM Studio's local server). The
    /// `/chat/completions` path is appended. **Empty disables AI entirely** (the
    /// "Off" provider) — no requests are made and the AI actions are hidden.
    pub ai_url: String,
    /// Model name sent to the endpoint.
    pub ai_model: String,
    /// API keys sent as an `Authorization: Bearer` header, one per endpoint —
    /// switching providers keeps each one's key instead of overwriting a single
    /// shared field. Required for hosted providers (e.g. OpenRouter); left blank
    /// for a local endpoint like LM Studio. Stored in plaintext in the config.
    ///
    /// Keyed by endpoint rather than by provider name so a custom URL keeps its
    /// own key, and — the reason it matters — so editing the URL to point
    /// somewhere else never carries the previous host's key along with it.
    #[serde(default)]
    pub ai_api_keys: BTreeMap<String, String>,
    /// The single key earlier versions stored. Read once at load and folded
    /// into `ai_api_keys` under whatever endpoint was configured at the time,
    /// then dropped — see [`Config::migrate_api_key`].
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ai_api_key: String,
    /// Hard cap on cards a single AI answer may split into (the model is asked
    /// to stay under it; extra content appends to the last card).
    pub max_ai_cards: usize,
    /// Obsidian color code ("1"–"6") a node is tinted when it triggers an AI
    /// request; "0" leaves it uncolored.
    pub ai_trigger_color: String,
    /// Obsidian color code ("1"–"6") given to AI-generated response nodes; "0"
    /// leaves them uncolored, which is the default.
    pub ai_card_color: String,
    /// Copilot-style suggestions: after adding a connected node, the AI offers
    /// a few "ghost" sibling nodes you can accept. Shelved, so nothing sets it
    /// and nothing acts on it (see `app::ghosts`); kept so a config that has it
    /// still round-trips, and so the feature can come back whole.
    pub ai_completions: bool,
    /// Whether to let a reasoning model "think" before answering. Off by
    /// default — for short node generation the reasoning tokens are wasteful.
    /// When off, requests set `chat_template_kwargs.enable_thinking = false`.
    pub ai_thinking: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            canvas: String::new(),
            vault: String::new(),
            recent_boards: Vec::new(),
            dismiss_on_background_click: true,
            double_click_adds_card: false,
            persist_across_spaces: false,
            overlay_transparent: true,
            overlay_backdrop: String::new(),
            overlay_image: String::new(),
            overlay_blur: 1.0,
            windowed: false,
            tray_icon_monochrome: false,
            check_for_updates: true,
            dismissed_update: String::new(),
            summon_hotkey: "Pause".to_owned(),
            cosmic_shortcut_added: false,
            // See the field: on a Mac the default hotkey is a key most Macs
            // haven't got, so the gesture is what makes the overlay reachable.
            summon_gesture: cfg!(target_os = "macos"),

            min_zoom: 0.1,
            max_zoom: 6.0,
            zoom_smoothing: 0.06,
            wheel_zoom_step: 0.15,
            pinch_zoom_step: 0.01,
            pan_inertia: 0.85,
            zoom_speed: 1.0,

            animation_scale: 1.0,

            autosave_debounce_ms: 400,
            cluster_zoom: 0.4,
            auto_zoom_trigger: 0.5,
            auto_zoom_level: 0.9,

            theme: String::new(),
            theme_css: None,
            font: String::new(),
            overlay_dim: 0.55,
            colored_card_opacity: 0.85,
            center_card_text: true,
            rasterize_text: true,
            card_scrollbars: false,

            new_card_min_width: 250.0,
            new_card_min_height: 60.0,
            max_card_width: 420.0,
            layout_rank_gap: 70.0,
            layout_card_gap: 40.0,

            auto_layout: false,
            auto_layout_direction: "LR".to_owned(),

            link_style: LinkStyle::default().as_str().to_owned(),
            arrow_tip: ArrowTip::default().as_str().to_owned(),
            antialiasing: "auto".to_owned(),
            image_memory_mb: 512,
            link_opacity: 0.75,
            pan_on_fractional_scroll: true,
            snap_to_grid: false,
            snap_grid_size: 20.0,
            cluster_grid: true,
            cluster_cell_width: MEDIUM_CELL,
            cluster_grid_shape: "hexagons".to_owned(),

            ai_url: String::new(), // "Off" by default — no endpoint, private

            ai_model: "google/gemma-4-26b-a4b-qat".to_owned(),
            ai_api_keys: BTreeMap::new(),
            ai_api_key: String::new(),
            max_ai_cards: 6,
            ai_trigger_color: "0".to_owned(), // uncolored
            ai_card_color: "0".to_owned(),    // uncolored
            ai_completions: false,
            ai_thinking: false,
        }
    }
}

/// The map key an endpoint's API key is filed under: the URL with surrounding
/// whitespace and any trailing slash removed, so `.../v1` and `.../v1/` are the
/// same endpoint rather than two entries with one key between them.
fn endpoint_key(url: &str) -> &str {
    url.trim().trim_end_matches('/')
}

/// How links are drawn between nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LinkStyle {
    /// One bezier between the two ports, its control points reaching out 0.4x
    /// the distance between them — so the curve scales with its span. What
    /// Obsidian draws, and what a board should look like unless asked
    /// otherwise.
    #[default]
    Obsidian,
    /// A polyline smoothed by the basis spline d3 draws Mermaid's flowcharts
    /// with: a fixed step out of the port whatever the span, a rounded turn, a
    /// near-straight run, a step in. Steadier across links that vary a lot in
    /// length; routed rather than organic.
    Mermaid,
    /// Straight runs meeting at square corners. Links leaving one port share
    /// the trunk they branch from, so a parent reads as one stem — a circuit
    /// diagram rather than a drawing.
    Square,
}

impl LinkStyle {
    /// In the order they are offered.
    pub const ALL: [LinkStyle; 3] = [LinkStyle::Obsidian, LinkStyle::Mermaid, LinkStyle::Square];

    /// What the config file holds.
    pub fn as_str(self) -> &'static str {
        match self {
            LinkStyle::Obsidian => "obsidian",
            LinkStyle::Mermaid => "mermaid",
            LinkStyle::Square => "square",
        }
    }

    /// What the settings form shows.
    pub fn label(self) -> &'static str {
        match self {
            LinkStyle::Obsidian => "Obsidian",
            LinkStyle::Mermaid => "Mermaid",
            LinkStyle::Square => "Square",
        }
    }

    /// Reads a config value, case-insensitively. Anything unrecognised is the
    /// default — a hand-edited typo shouldn't stop the board drawing.
    pub fn parse(value: &str) -> LinkStyle {
        LinkStyle::ALL
            .into_iter()
            .find(|style| style.as_str().eq_ignore_ascii_case(value.trim()))
            .unwrap_or_default()
    }

    /// The style named in a config, ready to draw with.
    pub fn of(config: &Config) -> LinkStyle {
        LinkStyle::parse(&config.link_style)
    }
}

/// The shape at the end of a link with an arrow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ArrowTip {
    /// Two strokes meeting at the point: an open chevron, as light as the
    /// link it ends.
    #[default]
    Chevron,
    /// A filled triangle, the line running into its base: heavier, and
    /// read as a diagram's — suits square links.
    Triangle,
}

impl ArrowTip {
    /// In the order they are offered.
    pub const ALL: [ArrowTip; 2] = [ArrowTip::Chevron, ArrowTip::Triangle];

    /// What the config file holds.
    pub fn as_str(self) -> &'static str {
        match self {
            ArrowTip::Chevron => "chevron",
            ArrowTip::Triangle => "triangle",
        }
    }

    /// What the settings form shows.
    pub fn label(self) -> &'static str {
        match self {
            ArrowTip::Chevron => "Chevron",
            ArrowTip::Triangle => "Triangle",
        }
    }

    /// Reads a config value, case-insensitively; anything else is the default.
    pub fn parse(value: &str) -> ArrowTip {
        ArrowTip::ALL
            .into_iter()
            .find(|tip| tip.as_str().eq_ignore_ascii_case(value.trim()))
            .unwrap_or_default()
    }

    /// The tip named in a config, ready to draw with.
    pub fn of(config: &Config) -> ArrowTip {
        ArrowTip::parse(&config.arrow_tip)
    }
}

/// How the board's shapes are smoothed: multisampling, the GPU drawing each
/// pixel's edge from several samples. Text is smoothed on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Antialiasing {
    /// 4× — but none on OpenGL. VMware's SVGA3D driver, in a Linux VM, drew
    /// it wrong: the board's cards over the settings panel, and only the last
    /// of several canvases on a page. OpenGL is what's left where there's no
    /// Vulkan — a VM, or a GPU old enough that the samples are better spared
    /// anyway — so its edges are rougher rather than wrong.
    #[default]
    Auto,
    Off,
    /// As many samples a pixel — 2, 4, 8 or 16 — or the most below it the
    /// GPU can do.
    Samples(u32),
}

impl Antialiasing {
    /// Reads a config value: `auto`, `off`, or a count, `8x` or `8`; anything
    /// else is the default.
    pub fn parse(value: &str) -> Antialiasing {
        let value = value.trim().to_ascii_lowercase();
        match value.as_str() {
            "off" | "none" | "0" | "1" | "1x" => Antialiasing::Off,
            count => count
                .trim_end_matches('x')
                .parse()
                .ok()
                .filter(|n| [2, 4, 8, 16].contains(n))
                .map_or(Antialiasing::Auto, Antialiasing::Samples),
        }
    }

    /// The setting in a config.
    pub fn of(config: &Config) -> Antialiasing {
        Antialiasing::parse(&config.antialiasing)
    }

    /// The samples a pixel to ask the GPU for, on OpenGL or not; 1 is none.
    pub fn samples(self, opengl: bool) -> u32 {
        match self {
            Antialiasing::Auto if opengl => 1,
            Antialiasing::Auto => 4,
            Antialiasing::Off => 1,
            Antialiasing::Samples(n) => n,
        }
    }
}

/// What's behind the overlay.
///
/// A transparent board is composited over every window under it, every frame,
/// and those windows count as visible, so their apps keep drawing: over a busy
/// desktop, on a ProMotion display, it drops from 120 Hz to 60. The rest cover
/// what's under it — the theme's colour in an opaque board, or a picture: in a
/// window of its own beneath a transparent board on macOS, drawn under the
/// board in its own opaque window on Linux and Windows
/// (`platform::PICTURE_IN_WINDOW`).
/// The wallpaper is any app's to read, where the windows on the desktop would
/// take Screen Recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayBackdrop {
    /// The desktop itself, live, through a see-through board.
    Transparent,
    /// The theme's background colour, in an opaque board.
    Theme,
    /// The desktop's wallpaper, blurred, under the board.
    Wallpaper,
    /// A picture of your own (`Config::overlay_image`), under the board.
    Image,
}

impl OverlayBackdrop {
    /// What this platform offers, in the order the form does — the
    /// wallpaper only where one is found: on Linux that depends on the
    /// desktop, and on Windows a solid colour names no picture.
    pub fn offered() -> Vec<OverlayBackdrop> {
        let pictures = crate::platform::SUPPORTS_BACKDROP_PICTURE;
        [OverlayBackdrop::Transparent, OverlayBackdrop::Theme, OverlayBackdrop::Wallpaper, OverlayBackdrop::Image]
            .into_iter()
            .filter(|backdrop| pictures || !backdrop.is_picture())
            .filter(|&backdrop| backdrop != OverlayBackdrop::Wallpaper || crate::platform::has_wallpaper())
            .collect()
    }

    /// What the config file holds.
    pub fn as_str(self) -> &'static str {
        match self {
            OverlayBackdrop::Transparent => "transparent",
            OverlayBackdrop::Theme => "theme",
            OverlayBackdrop::Wallpaper => "wallpaper",
            OverlayBackdrop::Image => "image",
        }
    }

    /// What the settings form shows.
    pub fn label(self) -> &'static str {
        match self {
            OverlayBackdrop::Transparent => "Transparent",
            OverlayBackdrop::Theme => "Theme color",
            OverlayBackdrop::Wallpaper => "Desktop wallpaper",
            OverlayBackdrop::Image => "Custom image",
        }
    }

    /// Whether it's a picture, under the board.
    pub fn is_picture(self) -> bool {
        matches!(self, OverlayBackdrop::Wallpaper | OverlayBackdrop::Image)
    }

    /// Whether the board's own window is see-through: it is over the desktop,
    /// and over a picture's window, which sits under it — but not where the
    /// picture is drawn in the board's own window, which it fills.
    pub fn see_through(self) -> bool {
        match self {
            OverlayBackdrop::Transparent => true,
            OverlayBackdrop::Theme => false,
            OverlayBackdrop::Wallpaper | OverlayBackdrop::Image => !crate::platform::PICTURE_IN_WINDOW,
        }
    }

    /// The backdrop a config names, as the form shows it. Empty — a config
    /// from before there was a choice — is what its transparency toggle said;
    /// a picture where there's no window for one is the live desktop.
    pub fn of(config: &Config) -> OverlayBackdrop {
        let named = OverlayBackdrop::offered()
            .into_iter()
            .find(|backdrop| backdrop.as_str().eq_ignore_ascii_case(config.overlay_backdrop.trim()));
        named.unwrap_or(if config.overlay_transparent { OverlayBackdrop::Transparent } else { OverlayBackdrop::Theme })
    }

    /// What's actually drawn: as [`OverlayBackdrop::of`], except that a custom
    /// image with no picture chosen yet is the theme's colour rather than a
    /// black window.
    pub fn shown(config: &Config) -> OverlayBackdrop {
        match OverlayBackdrop::of(config) {
            OverlayBackdrop::Image if config.overlay_image.trim().is_empty() => OverlayBackdrop::Theme,
            backdrop => backdrop,
        }
    }

    /// Writes this into `config`, the transparency toggle with it.
    pub fn set(self, config: &mut Config) {
        config.overlay_backdrop = self.as_str().to_owned();
        config.overlay_transparent = self.see_through();
    }
}

/// How many boards [`Config::recent_boards`] remembers. More than the palette
/// lists, so one since deleted or moved leaves room for the one before it.
const RECENT_BOARDS: usize = 10;

impl Config {
    /// Puts `path` first among the recent boards, and nowhere else in them.
    pub fn remember_board(&mut self, path: &Path) {
        let path = path.to_string_lossy().into_owned();
        self.recent_boards.retain(|recent| *recent != path);
        self.recent_boards.insert(0, path);
        self.recent_boards.truncate(RECENT_BOARDS);
    }

    /// A recent board was renamed: it keeps its place under the new name,
    /// rather than leaving the old one to be dropped as missing.
    pub fn rename_board(&mut self, from: &Path, to: &Path) {
        let (from, to_name) = (from.to_string_lossy(), to.to_string_lossy());
        // Whatever was remembered under the new name is gone; it's this now.
        self.recent_boards.retain(|recent| *recent != to_name);
        for recent in &mut self.recent_boards {
            if *recent == from {
                *recent = to.to_string_lossy().into_owned();
            }
        }
    }

    /// The API key for the configured endpoint, or empty when it has none.
    pub fn ai_key(&self) -> &str {
        self.ai_api_keys
            .get(endpoint_key(&self.ai_url))
            .map(String::as_str)
            .unwrap_or("")
    }

    /// Sets the API key for the configured endpoint. An empty key removes the
    /// entry rather than storing a blank one, so the config doesn't accumulate
    /// dead endpoints.
    pub fn set_ai_key(&mut self, key: &str) {
        self.set_ai_key_for(&self.ai_url.clone(), key);
    }

    /// Sets the API key for `url`, configured or not — a sign-in's, which can
    /// end after another provider has been chosen.
    pub fn set_ai_key_for(&mut self, url: &str, key: &str) {
        let endpoint = endpoint_key(url).to_owned();
        if endpoint.is_empty() {
            return; // "Off" has no endpoint to attach a key to
        }
        if key.trim().is_empty() {
            self.ai_api_keys.remove(&endpoint);
        } else {
            self.ai_api_keys.insert(endpoint, key.trim().to_owned());
        }
    }

    /// Folds a pre-per-endpoint config's single `ai_api_key` into the map,
    /// under the endpoint it would have been used with. Idempotent: once
    /// carried over, the old field is cleared and stops being serialized.
    pub(crate) fn migrate_api_key(&mut self) {
        let legacy = std::mem::take(&mut self.ai_api_key);
        let legacy = legacy.trim();
        if legacy.is_empty() {
            return;
        }
        let endpoint = endpoint_key(&self.ai_url).to_owned();
        // Don't clobber a key already set for this endpoint.
        if !endpoint.is_empty() {
            self.ai_api_keys.entry(endpoint).or_insert_with(|| legacy.to_owned());
        }
    }

    /// Whether a click on empty space puts the board away. Only the overlay can
    /// be dismissed; a window stays where it is.
    pub fn click_dismisses(&self, overlay: bool) -> bool {
        overlay && self.dismiss_on_background_click
    }

    /// Which of [`TOPIC_CELL_SIZES`] the topic cells are, by its key; empty
    /// for a width set by hand in the file.
    pub fn topic_cell_size(&self) -> &'static str {
        TOPIC_CELL_SIZES.iter().find(|&&(_, _, width)| width == self.cluster_cell_width).map_or("", |&(key, _, _)| key)
    }

    /// Which of [`CLUSTER_GRIDS`] the cluster grid is: off, or its shape.
    pub fn cluster_grid_choice(&self) -> &str {
        if self.cluster_grid { &self.cluster_grid_shape } else { "off" }
    }

    /// Sets the cluster grid to one of [`CLUSTER_GRIDS`]: off, keeping the
    /// shape it had, or on in a shape.
    pub fn set_cluster_grid(&mut self, key: &str) {
        if key == "off" {
            self.cluster_grid = false;
        } else if CLUSTER_GRID_SHAPES.iter().any(|&(shape, _, _)| shape == key) {
            self.cluster_grid = true;
            self.cluster_grid_shape = key.to_owned();
        }
    }

    /// The topic cells' shape, by its key in [`CLUSTER_GRID_SHAPES`].
    pub fn cluster_shape(&self) -> thinkboard_core::cells::Shape {
        CLUSTER_GRID_SHAPES.iter().find(|&&(key, _, _)| key == self.cluster_grid_shape).map_or_else(Default::default, |&(_, _, shape)| shape)
    }

    /// The topic cells' grid, while they're on.
    pub fn topic_grid(&self) -> Option<thinkboard_core::cells::Cells> {
        self.cluster_grid.then(|| thinkboard_core::cells::Cells::shaped(self.cluster_cell_width, self.cluster_shape()))
    }

    /// Whether a double-click on empty space adds a card.
    ///
    /// Never while a click dismisses: the dismissal fires as the *first* click
    /// is released, so the board would be gone before the second arrived, and
    /// holding every dismissal back by the double-click window to find out
    /// would make the Dashboard-style click feel late. So the two are
    /// exclusive, and the setting waits on the other one being off.
    pub fn double_click_adds_card(&self, overlay: bool) -> bool {
        self.double_click_adds_card && !self.click_dismisses(overlay)
    }

    /// Whether AI is on: an endpoint is configured. Empty `ai_url` is the "Off"
    /// provider — no AI requests are made and the AI actions stay hidden.
    pub fn ai_enabled(&self) -> bool {
        !self.ai_url.trim().is_empty()
    }

    /// A base animation duration (seconds) scaled by `animation_scale`, with a
    /// small floor so a zero scale reads as "instant" without dividing by zero.
    pub fn anim_secs(&self, base: f32) -> f32 {
        (base * self.animation_scale).max(0.001)
    }

    /// The autosave debounce as a `Duration`.
    pub fn autosave_debounce(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.autosave_debounce_ms)
    }

    /// Clamps loaded values to sane ranges (a bad file shouldn't wedge the
    /// camera or divide by zero). Returns whether anything was adjusted.
    pub(crate) fn sanitize(&mut self) -> bool {
        let before = self.clone();
        self.min_zoom = self.min_zoom.clamp(0.01, 100.0);
        self.max_zoom = self.max_zoom.max(self.min_zoom * 1.1);
        self.zoom_smoothing = self.zoom_smoothing.max(0.001);
        self.wheel_zoom_step = self.wheel_zoom_step.clamp(0.0, 2.0);
        self.pinch_zoom_step = self.pinch_zoom_step.clamp(0.0, 1.0);
        self.pan_inertia = self.pan_inertia.clamp(0.0, 0.999);
        // A floor, so the slider can't switch zooming off altogether.
        self.zoom_speed = self.zoom_speed.clamp(0.1, 4.0);
        self.animation_scale = self.animation_scale.clamp(0.0, 20.0);
        self.cluster_zoom = self.cluster_zoom.clamp(0.0, self.max_zoom);
        self.auto_zoom_trigger = self.auto_zoom_trigger.clamp(0.0, self.max_zoom);
        self.auto_zoom_level = self.auto_zoom_level.clamp(self.min_zoom, self.max_zoom);
        self.overlay_dim = self.overlay_dim.clamp(0.0, 1.0);
        // A ceiling: past it the wallpaper is one colour already, and a wider
        // blur only takes longer to prepare.
        self.overlay_blur = self.overlay_blur.clamp(0.0, 4.0);
        // A floor, so a card can't be faded out of sight by accident.
        self.colored_card_opacity = self.colored_card_opacity.clamp(0.2, 1.0);
        self.new_card_min_width = self.new_card_min_width.max(20.0);
        self.new_card_min_height = self.new_card_min_height.max(20.0);
        self.max_card_width = self.max_card_width.max(self.new_card_min_width);
        self.layout_rank_gap = self.layout_rank_gap.max(0.0);
        self.layout_card_gap = self.layout_card_gap.max(0.0);
        self.snap_grid_size = self.snap_grid_size.clamp(2.0, 500.0);
        // Room for a card at least, and few enough to draw zoomed out.
        self.cluster_cell_width = self.cluster_cell_width.clamp(400.0, 20_000.0);
        // A floor, as for coloured cards, so a link can't be hidden by accident.
        self.link_opacity = self.link_opacity.clamp(0.1, 1.0);
        // Enough for a photo on screen at a size worth looking at.
        self.image_memory_mb = self.image_memory_mb.max(32);
        if !CLUSTER_GRID_SHAPES.iter().any(|&(key, _, _)| key == self.cluster_grid_shape) {
            self.cluster_grid_shape = "hexagons".to_owned();
        }
        if self.auto_layout_direction != "LR" && self.auto_layout_direction != "TD" {
            self.auto_layout_direction = "LR".to_owned();
        }
        self.max_ai_cards = self.max_ai_cards.clamp(1, 50);
        // AI tint colors: an Obsidian preset "0"–"6" ("0" = none), else default.
        for (code, default) in [
            (&mut self.ai_trigger_color, "0"),
            (&mut self.ai_card_color, "0"),
        ] {
            if !matches!(code.as_str(), "0" | "1" | "2" | "3" | "4" | "5" | "6") {
                *code = default.to_owned();
            }
        }
        *self != before
    }
}

enum Location {
    /// A `--config` argument or `THINKBOARD_CONFIG`; used as-is, never created.
    Explicit(PathBuf),
    /// `~/.config/thinkboard/config.json`; created with defaults if missing.
    Default(PathBuf),
    /// No `HOME`; only defaults are available.
    None,
}

impl Config {
    /// Loads config from `explicit` (a `--config` argument) or the default
    /// location, creating the default file on first run.
    /// Points `theme_css` at whatever theme Obsidian is currently set to in the
    /// configured vault, returning whether that changed anything.
    ///
    /// This is the whole reason the vault setting helps here: the theme file
    /// lives at a path derived from `.obsidian/appearance.json`, so it can be
    /// found rather than hunted for, and re-found when it changes.
    ///
    /// **A hand-picked theme is never overwritten.** Only a `theme_css` that is
    /// empty, or that we resolved from this vault ourselves, is adoptable — so
    /// someone who deliberately pointed at a CSS file outside the vault keeps
    /// it, and someone who never chose one gets their vault's automatically.
    /// Clearing the theme in Obsidian clears ours too, by the same rule.
    pub fn adopt_vault_theme(&mut self) -> bool {
        let vault = self.vault.trim();
        if vault.is_empty() {
            return false;
        }
        let vault = Path::new(vault);
        let adoptable = match self.theme_css.as_deref() {
            None => true,
            Some(current) => thinkboard_core::vault::is_vault_theme(Path::new(current), vault),
        };
        if !adoptable {
            return false;
        }
        let resolved = thinkboard_core::vault::active_theme(vault)
            .map(|path| path.to_string_lossy().into_owned());
        if resolved == self.theme_css {
            return false;
        }
        self.theme_css = resolved;
        true
    }

    pub fn load(explicit: Option<&str>) -> Self {
        match resolve_location(explicit) {
            Location::Explicit(path) => match std::fs::read_to_string(&path) {
                Ok(text) => parse_or_default(&text, &path),
                Err(_) => Self::default(),
            },
            // Not from a test, which would read the developer's own settings
            // and, topping up a key, write them — see [`writable`].
            Location::Default(_) if cfg!(test) => Self::default(),
            Location::Default(path) => Self::read_or_create(&path),
            Location::None => Self::default(),
        }
    }

    /// Reads the default-location config, creating it with defaults if
    /// missing, or upgrading it in place if it lacks keys this version added
    /// (the user's existing values are preserved).
    fn read_or_create(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                let config = parse_or_default(&text, path);
                if missing_keys(&text, &config) {
                    config.write(path);
                }
                config
            }
            Err(_) => {
                let config = Self::default();
                config.write(path);
                config
            }
        }
    }

    /// Persists the config back to its resolved location (for UI toggles like
    /// auto-layout). No-op when there's no writable location.
    pub fn save(&self, explicit: Option<&str>) {
        let location = resolve_location(explicit);
        if !writable(&location) {
            return;
        }
        match location {
            Location::Explicit(path) | Location::Default(path) => self.write(&path),
            Location::None => {}
        }
    }

    /// Writes this config as pretty JSON, creating parent directories.
    /// Failures are reported but non-fatal.
    fn write(&self, path: &Path) {
        if let Some(parent) = path.parent()
            && let Err(error) = std::fs::create_dir_all(parent)
        {
            eprintln!("config: could not create {} ({error})", parent.display());
            return;
        }
        match serde_json::to_string_pretty(self) {
            Ok(json) => {
                if let Err(error) = std::fs::write(path, format!("{json}\n")) {
                    eprintln!("config: could not write {} ({error})", path.display());
                }
            }
            Err(error) => eprintln!("config: could not serialize defaults ({error})"),
        }
    }
}

fn parse_or_default(text: &str, path: &Path) -> Config {
    match serde_json::from_str::<Config>(text) {
        Ok(mut config) => {
            // Before sanitize, so folding an older config's single key into the
            // map isn't reported as a clamped value.
            config.migrate_api_key();
            if config.sanitize() {
                eprintln!("config: clamped out-of-range values in {}", path.display());
            }
            config
        }
        Err(error) => {
            eprintln!("config: ignoring {} ({error})", path.display());
            Config::default()
        }
    }
}

/// Whether the on-disk JSON object is missing any key the current config
/// has — i.e. an older config that a newer version should top up. Returns
/// false when the file can't be compared (so we never clobber it blindly).
fn missing_keys(text: &str, config: &Config) -> bool {
    let (Ok(Value::Object(on_disk)), Ok(Value::Object(full))) =
        (serde_json::from_str::<Value>(text), serde_json::to_value(config))
    else {
        return false;
    };
    full.keys().any(|key| !on_disk.contains_key(key))
}

/// Whether a resolved location may be written to.
///
/// **The default location is off-limits from a test.** `App::persist_config`
/// sits behind ordinary state transitions — opening a board, picking a vault,
/// adopting its theme, flipping a setting — so any test that drives one would
/// otherwise overwrite the developer's own `config.json` with whatever the test
/// had built, and `cargo test` would silently take their canvas, vault and API
/// keys with it. (It did. That is why this exists.)
///
/// A test that means to exercise saving passes an explicit path and still can.
fn writable(location: &Location) -> bool {
    !(cfg!(test) && matches!(location, Location::Default(_)))
}

/// Where the config is read from and written to: `explicit` (a `--config`
/// argument), `THINKBOARD_CONFIG`, or the per-OS default. `None` where there's
/// no home to put one in. What Settings offers to copy, for the settings it
/// leaves to the file.
pub fn path(explicit: Option<&str>) -> Option<PathBuf> {
    match resolve_location(explicit) {
        Location::Explicit(path) | Location::Default(path) => Some(path),
        Location::None => None,
    }
}

/// The directory the config lives in, which is also where a user's own themes
/// go. `None` where there's no home to put them in.
pub fn config_dir() -> Option<PathBuf> {
    config_base().map(|base| base.join("thinkboard"))
}

fn resolve_location(explicit: Option<&str>) -> Location {
    if let Some(path) = explicit {
        return Location::Explicit(PathBuf::from(path));
    }
    if let Some(path) = std::env::var_os("THINKBOARD_CONFIG") {
        return Location::Explicit(PathBuf::from(path));
    }
    match config_base() {
        Some(base) => Location::Default(base.join("thinkboard").join("config.json")),
        None => Location::None,
    }
}

/// The per-OS base directory for application config: `%APPDATA%` on Windows,
/// `$HOME/.config` elsewhere (unchanged on macOS/Linux).
#[cfg(windows)]
fn config_base() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(PathBuf::from)
}
#[cfg(not(windows))]
fn config_base() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn tests_can_never_write_the_real_config() {
        use super::{Location, writable};
        use std::path::PathBuf;
        // The guard that stops `cargo test` from clobbering the developer's
        // own settings. Under test the default location must be refused …
        assert!(!writable(&Location::Default(PathBuf::from("/home/x/.config/thinkboard/config.json"))));
        // … while an explicit path — which is how a test opts *in* — still works.
        assert!(writable(&Location::Explicit(PathBuf::from("/tmp/throwaway.json"))));
        // `None` isn't this function's business — it means there is nowhere to
        // write at all, which `save` handles by doing nothing.
    }

    use super::*;

    #[test]
    fn missing_config_uses_defaults() {
        let config = Config::load(Some("/nonexistent/thinkboard.json"));
        assert!(config.dismiss_on_background_click);
    }

    #[test]
    fn a_board_opened_again_moves_to_the_front_and_isnt_listed_twice() {
        let mut config = Config::default();
        for board in ["a", "b", "c", "a"] {
            config.remember_board(Path::new(board));
        }
        assert_eq!(config.recent_boards, ["a", "c", "b"]);
        for at in 0..2 * RECENT_BOARDS {
            config.remember_board(Path::new(&at.to_string()));
        }
        assert_eq!(config.recent_boards.len(), RECENT_BOARDS, "the oldest fall off");
    }

    #[test]
    fn a_renamed_board_keeps_its_place() {
        let mut config = Config::default();
        for board in ["stale", "a", "b"] {
            config.remember_board(Path::new(board));
        }
        // Renamed onto a name that was remembered once: one entry, where the
        // board renamed was.
        config.rename_board(Path::new("a"), Path::new("stale"));
        assert_eq!(config.recent_boards, ["b", "stale"]);
    }

    #[test]
    fn double_click_adds_a_card_only_where_a_click_doesnt_dismiss() {
        let mut config = Config { double_click_adds_card: true, ..Config::default() };
        // The overlay with click-to-dismiss on: the first click would already
        // have put the board away.
        assert!(!config.double_click_adds_card(true));
        // A window is never dismissed by a click, whatever the setting says.
        assert!(config.double_click_adds_card(false));
        config.dismiss_on_background_click = false;
        assert!(config.double_click_adds_card(true));
        // And it is opt-in.
        assert!(!Config::default().double_click_adds_card(false));
    }

    #[test]
    fn ai_is_off_by_default_and_a_url_enables_it() {
        let mut config = Config::default();
        assert!(config.ai_url.is_empty());
        assert!(!config.ai_enabled()); // private by default: no endpoint
        config.ai_url = "http://localhost:1234/v1".to_owned();
        assert!(config.ai_enabled());
        // Whitespace-only stays off.
        config.ai_url = "   ".to_owned();
        assert!(!config.ai_enabled());
    }

    #[test]
    fn an_api_key_is_kept_per_endpoint() {
        let mut config = Config { ai_url: "https://api.openai.com/v1".to_owned(), ..Config::default() };
        config.set_ai_key("sk-openai");
        config.ai_url = "https://api.fireworks.ai/inference/v1".to_owned();
        config.set_ai_key("fw-key");

        // Switching back finds the first key still there — the point of the
        // change: one field per provider, not one shared field.
        config.ai_url = "https://api.openai.com/v1".to_owned();
        assert_eq!(config.ai_key(), "sk-openai");
        config.ai_url = "https://api.fireworks.ai/inference/v1".to_owned();
        assert_eq!(config.ai_key(), "fw-key");
    }

    #[test]
    fn an_endpoint_with_no_key_reports_none_rather_than_anothers() {
        let mut config = Config { ai_url: "https://api.openai.com/v1".to_owned(), ..Config::default() };
        config.set_ai_key("sk-openai");

        // A URL edited to point elsewhere must not carry the old host's key.
        config.ai_url = "https://internal.example.com/v1".to_owned();
        assert_eq!(config.ai_key(), "");
    }

    #[test]
    fn a_trailing_slash_is_the_same_endpoint() {
        let mut config = Config { ai_url: "https://api.openai.com/v1".to_owned(), ..Config::default() };
        config.set_ai_key("sk-openai");
        config.ai_url = "https://api.openai.com/v1/".to_owned();
        assert_eq!(config.ai_key(), "sk-openai");
    }

    #[test]
    fn clearing_a_key_drops_its_entry() {
        let mut config = Config { ai_url: "https://api.openai.com/v1".to_owned(), ..Config::default() };
        config.set_ai_key("sk-openai");
        config.set_ai_key("   ");
        assert_eq!(config.ai_key(), "");
        assert!(config.ai_api_keys.is_empty(), "no blank entry left behind");
    }

    #[test]
    fn an_older_configs_single_key_is_carried_over() {
        // What an existing install looks like on disk.
        let text = r#"{"ai_url": "https://api.openai.com/v1", "ai_api_key": "sk-legacy"}"#;
        let mut config: Config = serde_json::from_str(text).unwrap();
        config.migrate_api_key();

        assert_eq!(config.ai_key(), "sk-legacy", "filed under the endpoint in use");
        assert!(config.ai_api_key.is_empty(), "and the old field is cleared");
        // It doesn't come back or overwrite on a second pass.
        config.set_ai_key("sk-new");
        config.migrate_api_key();
        assert_eq!(config.ai_key(), "sk-new");
    }

    #[test]
    fn a_migrated_key_is_not_written_back_to_the_old_field() {
        let text = r#"{"ai_url": "https://api.openai.com/v1", "ai_api_key": "sk-legacy"}"#;
        let mut config: Config = serde_json::from_str(text).unwrap();
        config.migrate_api_key();
        let json = serde_json::to_string(&config).unwrap();
        assert!(!json.contains("sk-legacy\",\"ai_api_key"), "no duplicate");
        assert!(json.contains("ai_api_keys"));
        // The legacy field is skipped entirely once empty.
        assert!(!json.contains("\"ai_api_key\":"), "{json}");
    }

    #[test]
    fn migrating_a_key_is_not_reported_as_a_clamped_value() {
        // `sanitize` returning true prints a warning about out-of-range values.
        // Carrying an old key over is neither out of range nor worth a warning.
        let text = r#"{"ai_url": "https://api.openai.com/v1", "ai_api_key": "sk-legacy"}"#;
        let mut config: Config = serde_json::from_str(text).unwrap();
        config.migrate_api_key();
        assert!(!config.sanitize(), "nothing to clamp in a valid config");
    }

    #[test]
    fn sanitize_clamps_out_of_range_values() {
        let mut config = Config {
            min_zoom: 5.0,
            max_zoom: 1.0, // below min: must be pushed above it
            zoom_smoothing: 0.0, // would divide by zero
            pan_inertia: 2.0, // never stops
            animation_scale: -3.0, // negative
            overlay_blur: -1.0, // sharper than sharp
            ..Config::default()
        };

        assert!(config.sanitize());
        assert!(config.max_zoom > config.min_zoom);
        assert!(config.zoom_smoothing > 0.0);
        assert!(config.pan_inertia <= 0.999);
        assert!(config.animation_scale >= 0.0);
        assert_eq!(config.overlay_blur, 0.0);
    }

    #[test]
    fn sanitize_leaves_valid_defaults_untouched() {
        let mut config = Config::default();
        assert!(!config.sanitize());
        assert_eq!(config, Config::default());
    }

    #[test]
    fn zero_animation_scale_stays_finite() {
        let mut config = Config { animation_scale: 0.0, ..Config::default() };
        config.sanitize();
        // No divide-by-zero: a zero scale still yields a tiny positive base.
        assert!(config.anim_secs(0.4) > 0.0);
    }

    #[test]
    fn partial_config_keeps_other_defaults() {
        let dir = std::env::temp_dir().join(format!("tb-config-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        std::fs::write(&path, r#"{"dismiss_on_background_click": false}"#).unwrap();

        let config = Config::load(Some(path.to_str().unwrap()));
        assert!(!config.dismiss_on_background_click);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn malformed_config_falls_back_to_defaults() {
        let dir = std::env::temp_dir().join(format!("tb-config-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        std::fs::write(&path, "{ not valid json").unwrap();

        let config = Config::load(Some(path.to_str().unwrap()));
        assert!(config.dismiss_on_background_click);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn creates_default_file_when_missing() {
        let dir = std::env::temp_dir().join(format!("tb-config-new-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        assert!(!path.exists());

        let config = Config::read_or_create(&path);
        assert!(config.dismiss_on_background_click);
        assert!(path.exists());
        // The written file re-parses.
        assert!(std::fs::read_to_string(&path)
            .unwrap()
            .contains("dismiss_on_background_click"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn upgrades_config_missing_keys_but_keeps_values() {
        let dir = std::env::temp_dir().join(format!("tb-config-up-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        std::fs::write(&path, "{}").unwrap();

        let config = Config::read_or_create(&path);
        assert!(config.dismiss_on_background_click);
        // The missing key was written back to disk.
        assert!(std::fs::read_to_string(&path)
            .unwrap()
            .contains("dismiss_on_background_click"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn complete_config_is_left_untouched() {
        let dir = std::env::temp_dir().join(format!("tb-config-keep-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        // A complete config (all keys present) must not be rewritten.
        let custom = Config { dismiss_on_background_click: false, persist_across_spaces: true, ..Config::default() };
        let original = format!("{}\n", serde_json::to_string_pretty(&custom).unwrap());
        std::fs::write(&path, &original).unwrap();

        let config = Config::read_or_create(&path);
        assert!(!config.dismiss_on_background_click);
        assert!(config.persist_across_spaces);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_trackpad_gesture_is_on_where_the_default_hotkey_is_unreachable() {
        // macOS reports the Pause key as F15, which no laptop has — so on a Mac
        // the gesture is the only summon that works out of the box. Elsewhere
        // the key exists and the gesture isn't ours to enable.
        let fresh = Config::default();
        assert_eq!(fresh.summon_gesture, cfg!(target_os = "macos"));
        assert_eq!(fresh.summon_hotkey, "Pause");
    }


    #[test]
    fn a_link_style_survives_the_round_trip_through_the_file() {
        for style in LinkStyle::ALL {
            assert_eq!(LinkStyle::parse(style.as_str()), style);
        }
    }

    #[test]
    fn a_config_from_before_the_backdrop_choice_keeps_its_transparency() {
        let mut c = Config { overlay_transparent: false, ..Config::default() };
        assert_eq!(OverlayBackdrop::of(&c), OverlayBackdrop::Theme);
        c.overlay_transparent = true;
        assert_eq!(OverlayBackdrop::of(&c), OverlayBackdrop::Transparent);
        // Chosen, the name wins, and the toggle follows it for older builds:
        // on where the window is see-through, which over a picture drawn in
        // the board's own window (Linux, Windows) it isn't.
        for backdrop in OverlayBackdrop::offered() {
            backdrop.set(&mut c);
            assert_eq!(OverlayBackdrop::of(&c), backdrop);
            let see_through = backdrop == OverlayBackdrop::Transparent
                || (backdrop.is_picture() && !crate::platform::PICTURE_IN_WINDOW);
            assert_eq!(c.overlay_transparent, see_through);
        }
    }

    #[test]
    fn a_custom_image_not_yet_chosen_is_the_theme_colour() {
        // Picking "Custom image" before there's a picture shouldn't leave a
        // black window behind the board.
        if !crate::platform::SUPPORTS_BACKDROP_PICTURE {
            return;
        }
        let mut c = Config::default();
        OverlayBackdrop::Image.set(&mut c);
        assert_eq!(OverlayBackdrop::of(&c), OverlayBackdrop::Image, "the form still says what was picked");
        assert_eq!(OverlayBackdrop::shown(&c), OverlayBackdrop::Theme);
        c.overlay_image = "/pictures/lisbon.jpg".to_owned();
        assert_eq!(OverlayBackdrop::shown(&c), OverlayBackdrop::Image);
    }

    #[test]
    fn an_unrecognised_link_style_draws_the_default_rather_than_nothing() {
        // The file is hand-editable, and a typo in it shouldn't stop the board
        // drawing — nor should a name from a later version.
        for value in ["", "  ", "curly", "Obsidian-ish", "SQUARES"] {
            assert_eq!(LinkStyle::parse(value), LinkStyle::Obsidian, "{value:?}");
        }
        // Case and stray spaces are forgiven, though.
        assert_eq!(LinkStyle::parse("  Square "), LinkStyle::Square);
        assert_eq!(LinkStyle::parse("MERMAID"), LinkStyle::Mermaid);
    }

    #[test]
    fn antialiasing_reads_auto_off_or_a_count() {
        for (value, read) in [
            ("auto", Antialiasing::Auto),
            ("", Antialiasing::Auto),
            ("wat", Antialiasing::Auto),
            ("3x", Antialiasing::Auto),
            ("Off", Antialiasing::Off),
            ("1x", Antialiasing::Off),
            ("8x", Antialiasing::Samples(8)),
            (" 2 ", Antialiasing::Samples(2)),
        ] {
            assert_eq!(Antialiasing::parse(value), read, "{value:?}");
        }
        // Auto is 4× but on OpenGL, where it's none; a count is asked for as it is.
        assert_eq!((Antialiasing::Auto.samples(false), Antialiasing::Auto.samples(true)), (4, 1));
        assert_eq!(Antialiasing::Samples(8).samples(true), 8);
        assert_eq!(Antialiasing::of(&Config::default()), Antialiasing::Auto);
    }

    #[test]
    fn an_arrow_tip_reads_as_link_styles_do() {
        assert_eq!(ArrowTip::parse(" Triangle "), ArrowTip::Triangle);
        assert_eq!(ArrowTip::parse("arrowhead"), ArrowTip::Chevron, "anything else is the default");
        // A link can't be faded out of sight by a hand edit.
        let mut config = Config { link_opacity: 0.0, ..Config::default() };
        config.sanitize();
        assert!(config.link_opacity >= 0.1);
    }

    #[test]
    fn every_style_is_offered_and_labelled_distinctly() {
        // The form matches a picked label back to a style by name, so two
        // sharing one would silently pick the first.
        let labels: Vec<&str> = LinkStyle::ALL.iter().map(|s| s.label()).collect();
        let names: Vec<&str> = LinkStyle::ALL.iter().map(|s| s.as_str()).collect();
        for set in [&labels, &names] {
            let mut sorted = set.clone();
            sorted.sort_unstable();
            sorted.dedup();
            assert_eq!(sorted.len(), set.len(), "{set:?} has a duplicate");
        }
    }

}
