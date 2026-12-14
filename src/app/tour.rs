//! An offscreen walk through the app, saved as PNGs — for looking at the UI
//! without a display, a window or a Screen Recording permission.
//!
//! It is the real `App`, driven the way a person drives it. Synthetic mouse and
//! keyboard events go through iced's `UserInterface` into the same widgets a
//! window would feed, and whatever those publish goes through `App::update`.
//! Only the runtime is ours, and only as much of it as these screens need:
//!
//! - tasks are polled until they finish, so rasterization and reclustering land
//!   exactly as they would, a frame or two later;
//! - widget operations (focusing an input) run against the tree;
//! - the raw-event handlers a subscription would see are fed from
//!   [`App::event_listeners`], the same list `subscription` maps;
//! - animations are ticked in real time until they stop.
//!
//! Frames are drawn by iced's headless wgpu renderer — the shadow shader and
//! the board's own canvas included — so a shot is what the window would show.
//!
//! ```sh
//! cargo test --locked -p thinkboard tour -- --ignored --nocapture
//! TOUR=first_run cargo test --locked -p thinkboard tour -- --ignored --nocapture
//! ```
//!
//! Shots land in `$TOUR_OUT` (default `target/tour/`), one folder per scene,
//! at 1× unless `TOUR_SCALE=2` asks for a retina frame, in the built-in theme
//! unless `TOUR_THEME` (a name) or `TOUR_THEME_CSS` (an Obsidian stylesheet)
//! says otherwise. The welcome board lists
//! whatever Obsidian vaults this machine has, as it would on a real first run.
//! Ignored by default: it needs a GPU adapter, which CI doesn't promise, and
//! it is a thing to look at rather than a thing that fails.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::LazyLock;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use iced::advanced::renderer::Headless;
use iced::futures::stream::{BoxStream, StreamExt};
use iced::keyboard::{self, Key, Modifiers, key};
use iced::{Event, Rectangle, mouse};
use iced_runtime::core::widget::Operation;
use iced_runtime::core::widget::operation::Outcome;
use iced_runtime::core::{clipboard, renderer};
use iced_runtime::user_interface::{self, UserInterface};
use iced_runtime::{Action, task};

use super::*;

/// The logical size every scene is framed at: a 14-inch laptop's default.
const VIEWPORT: Size = Size::new(1440.0, 900.0);

/// How long [`Tour::settle`] waits on a quiet app before deciding it's done.
/// Long enough for a background raster to come back, short enough that typing
/// a sentence a key at a time doesn't take a minute.
const QUIET: Duration = Duration::from_millis(60);

/// How long [`Tour::shot`] leaves iced's image worker between its two frames.
const UPLOAD_GRACE: Duration = Duration::from_millis(250);

/// The runtime a window runs tasks on — Tokio, by iced's `tokio` feature.
/// The tour polls tasks itself, but a request made with `reqwest` registers
/// with Tokio's reactor wherever it's polled, and with none entered it panics
/// on the spot.
static RUNTIME: LazyLock<iced::executor::Default> =
    LazyLock::new(|| iced::executor::Default::new().expect("a Tokio runtime"));

/// A driven app and the offscreen renderer it draws into.
struct Tour {
    app: App,
    renderer: iced::Renderer,
    cache: Option<user_interface::Cache>,
    scale: f32,
    cursor: Point,
    modifiers: Modifiers,
    window: window::Id,
    /// Tasks `update` returned that haven't finished yet.
    tasks: Vec<BoxStream<'static, Action<Message>>>,
    /// When the pending answer's dots last stepped (see [`Tour::timers`]).
    dots: Instant,
    /// When the autosave last polled.
    saves: Instant,
    out: PathBuf,
    shots: usize,
    /// The window's size: [`VIEWPORT`], unless a scene [`Tour::resize`]s it.
    viewport: Size,
    /// Touring the settings window rather than the board's — see
    /// [`Tour::settings_window`].
    settings: bool,
}

/// What the toured window shows, as `startup::daemon_view` picks it.
fn root(app: &App, settings: bool) -> iced::Element<'_, Message> {
    if settings { startup::settings_window_view(app) } else { app.view() }
}

impl Tour {
    fn new(scene: &str, mut app: App) -> Self {
        let out = std::env::var_os("TOUR_OUT")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/tour"))
            .join(scene);
        let _ = std::fs::remove_dir_all(&out);
        std::fs::create_dir_all(&out).expect("tour output directory");

        // The faces `startup::run` gives iced: the system UI faces, then
        // whatever the theme embeds (which it hands the builder, and the
        // builder loads into this same font system once a compositor exists).
        startup::load_ui_fonts();
        {
            let mut fonts = iced_graphics::text::font_system().write().expect("font system");
            for data in theme_store::resolve_base(&app.config).1 {
                fonts.load_font(data.into());
            }
        }
        let renderer = block_on(<iced::Renderer as Headless>::new(
            UI_FONT,
            iced::Pixels(16.0),
            Some("wgpu"),
        ))
        .expect("a wgpu adapter for the offscreen renderer");

        let window = window::Id::unique();
        app.main_window = Some(window);
        let scale = std::env::var("TOUR_SCALE").ok().and_then(|s| s.parse().ok()).unwrap_or(1.0);
        let mut tour = Self {
            app,
            renderer,
            cache: None,
            scale,
            cursor: Point::new(VIEWPORT.width / 2.0, VIEWPORT.height / 2.0),
            modifiers: Modifiers::empty(),
            window,
            tasks: Vec::new(),
            dots: Instant::now(),
            saves: Instant::now(),
            out,
            shots: 0,
            viewport: VIEWPORT,
            settings: false,
        };
        // The board learns its size from the first event it sees.
        tour.redraw();
        tour
    }

    // --- The runtime, as far as these scenes need one ---

    /// Runs `events` through the widget tree and the raw-event handlers,
    /// applies everything they published, and settles.
    fn feed(&mut self, events: Vec<Event>) {
        self.deliver(events);
        self.settle();
        // And a frame, as a window would draw one — though nothing is read
        // back. Drawing isn't only output: the editor highlights in its draw,
        // and a run of keystrokes with no frame between them is an editor
        // asked to catch up on several edits at once, which a person typing
        // rarely makes it do. (That is how the tour found `change_line`
        // skipping lines; it is also why a tour that never drew showed it far
        // more often than anyone would see it.)
        self.draw();
    }

    /// [`Tour::feed`] short of settling: whatever the events start is still
    /// under way when it returns.
    fn deliver(&mut self, events: Vec<Event>) {
        let cursor = mouse::Cursor::Available(self.cursor);
        let mut messages = Vec::new();
        let statuses = {
            let Self { app, renderer, cache, viewport, settings, .. } = self;
            let mut ui = UserInterface::build(root(app, *settings), *viewport, cache.take().unwrap_or_default(), renderer);
            let (_, statuses) = ui.update(&events, cursor, renderer, &mut clipboard::Null, &mut messages);
            *cache = Some(ui.into_cache());
            statuses
        };
        // A subscription sees the app as it was when the event arrived, so the
        // listeners are taken before any of the messages land.
        let listeners = self.app.event_listeners();
        for (event, status) in events.into_iter().zip(statuses) {
            // `listen_with` never passes a redraw on.
            if matches!(event, Event::Window(window::Event::RedrawRequested(_))) {
                continue;
            }
            messages.extend(listeners.iter().filter_map(|listen| listen(event.clone(), status, self.window)));
        }
        for message in messages {
            self.send(message);
        }
    }

    /// Delivers one message, as the runtime would — keeping its task.
    ///
    /// Except the two that exist only to talk to the OS — re-raising the
    /// overlay's window, and handing the keyboard back to the app that had it
    /// — which want a real window on the main thread and change no frame.
    fn send(&mut self, message: Message) {
        if matches!(message, Message::WindowShown | Message::ReleaseFocus) {
            return;
        }
        if let Some(stream) = task::into_stream(self.app.update(message)) {
            self.tasks.push(stream);
        }
    }

    /// Polls every unfinished task once; true if any of them moved.
    fn pump(&mut self) -> bool {
        let _runtime = RUNTIME.enter();
        let mut context = Context::from_waker(Waker::noop());
        let mut moved = false;
        let mut i = 0;
        while i < self.tasks.len() {
            match self.tasks[i].poll_next_unpin(&mut context) {
                Poll::Ready(Some(action)) => {
                    moved = true;
                    self.act(action);
                }
                Poll::Ready(None) => {
                    moved = true;
                    drop(self.tasks.swap_remove(i));
                }
                Poll::Pending => i += 1,
            }
        }
        moved
    }

    /// The timers `subscription` runs, as far as these scenes need them: the
    /// dots in an answer still waiting for its first word, which nothing else
    /// steps, and the autosave's poll, on the same terms as the subscription's
    /// — while there's something unsaved on a board with a file.
    fn timers(&mut self) {
        if !self.app.ai.pending.is_empty() && self.dots.elapsed() >= ai::DOTS_INTERVAL {
            self.dots = Instant::now();
            self.send(Message::AiTick);
        }
        if self.app.doc_dirty && !self.app.scratch && !self.app.disk.missing && self.saves.elapsed() >= SAVE_POLL {
            self.saves = Instant::now();
            self.send(Message::SaveTick);
        }
    }

    /// Watches the open board's file, with the watcher `subscription` runs —
    /// the OS's own change events, not a `FileChanged` sent by hand, so a
    /// write the watcher would miss is missed here too. It's a stream that
    /// never ends, so every settle after this waits out [`QUIET`].
    fn watch(&mut self) {
        let path = self.app.canvas_path.clone();
        self.tasks.push(sync::watch_file(&path).map(Action::Output).boxed());
    }

    /// Writes `text` beside the scene's shots, in `notes.txt`, and prints it —
    /// for what a shot can't show, like what's on disk.
    fn note(&self, text: &str) {
        println!("tour: {text}");
        let mut notes = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.out.join("notes.txt"))
            .expect("the scene's notes");
        let _ = writeln!(notes, "{text}");
    }

    fn act(&mut self, action: Action<Message>) {
        match action {
            Action::Output(message) => self.send(message),
            Action::Widget(operation) => self.operate(operation),
            Action::LoadFont { bytes, channel } => {
                iced_graphics::text::font_system().write().expect("font system").load_font(bytes);
                let _ = channel.send(Ok(()));
            }
            Action::Clipboard(iced_runtime::clipboard::Action::Read { channel, .. }) => {
                let _ = channel.send(None);
            }
            // An image wanted on the GPU — a cluster title, which waits on it
            // to take over from live text. The headless renderer has a GPU and
            // allocates it as a window's would.
            Action::Image(iced_runtime::image::Action::Allocate(handle, sender)) => {
                use iced_runtime::core::Renderer as _;
                self.renderer.allocate_image(&handle, move |allocation| {
                    let _ = sender.send(allocation);
                });
            }
            // Window and system requests have no window to act on. Dropping
            // one drops its reply channel, which ends the task cleanly.
            _ => {}
        }
    }

    fn operate(&mut self, operation: Box<dyn iced_runtime::core::widget::Operation>) {
        let Self { app, renderer, cache, viewport, settings, .. } = self;
        let mut ui = UserInterface::build(root(app, *settings), *viewport, cache.take().unwrap_or_default(), renderer);
        let mut current = Some(operation);
        while let Some(mut operation) = current.take() {
            ui.operate(renderer, operation.as_mut());
            if let Outcome::Chain(next) = operation.finish() {
                current = Some(next);
            }
        }
        *cache = Some(ui.into_cache());
    }

    /// Runs tasks and animations until the app goes quiet.
    fn settle(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut quiet_since = Instant::now();
        loop {
            let mut busy = self.pump();
            self.timers();
            // Not `animating`: the ghosts' countdown would be waited out, and
            // the shot taken of a board they'd just left.
            if self.app.transitioning() {
                self.send(Message::Tick(Instant::now()));
                // Every animation frame is drawn *and presented*, as
                // `window::frames` drives a window — some of what animates
                // exists to be drawn unseen, like a bitmap warming its upload
                // before it's shown, and the upload happens in the frame's
                // preparation, which offscreen only a read-back runs.
                let _ = self.render();
                std::thread::sleep(Duration::from_millis(16));
                busy = true;
            }
            // A double-click's caret waits for the editor to be laid out,
            // which building the tree does.
            if self.app.editing.as_ref().is_some_and(|e| e.pending_caret.is_some()) {
                self.operate(Box::new(Noop));
                self.send(Message::PlaceEditorCaret);
                busy = true;
            }
            if busy {
                quiet_since = Instant::now();
            } else if self.tasks.is_empty() || quiet_since.elapsed() > QUIET {
                break;
            } else {
                std::thread::sleep(Duration::from_millis(2));
            }
            if Instant::now() > deadline {
                eprintln!("tour: still busy after 15 s; shooting anyway");
                break;
            }
        }
    }

    /// Settles until `done` says so — for a reply with pauses in it longer
    /// than [`QUIET`], which [`Tour::settle`] would take for the end of it.
    fn settle_until(&mut self, done: impl Fn(&App) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        self.settle();
        while !done(&self.app) {
            if Instant::now() > deadline {
                eprintln!("tour: still waiting after 20 s; shooting anyway");
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
            self.settle();
        }
    }

    /// Lets `time` pass as a window would — tasks run, timers fire, frames are
    /// drawn — for something that arrives on its own clock, like the OS's
    /// report of a file changed.
    fn wait(&mut self, time: Duration) {
        let until = Instant::now() + time;
        while Instant::now() < until {
            self.pump();
            self.timers();
            if self.app.transitioning() {
                self.send(Message::Tick(Instant::now()));
                let _ = self.render();
            }
            std::thread::sleep(Duration::from_millis(16));
        }
    }

    /// Makes the window `size`, as dragging its corner does: the tree is laid
    /// out at the new size, and the board hears of it from its own bounds.
    fn resize(&mut self, size: Size) {
        self.viewport = size;
        self.cache = None;
        self.cursor = Point::new(size.width / 2.0, size.height / 2.0);
        self.feed(vec![Event::Window(window::Event::Resized(size))]);
        self.redraw();
    }

    /// The redraw the runtime sends before each frame.
    fn redraw(&mut self) {
        self.feed(vec![Event::Window(window::Event::RedrawRequested(Instant::now()))]);
    }

    /// Draws frames until every image card's picture has landed. A level is
    /// installed on its upload's answer, which comes in a frame, and `settle`
    /// draws none: a window, asking for a redraw when an upload lands, would
    /// have shown it by the time anyone looked.
    fn await_pictures(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while self.app.images.busy() && Instant::now() < deadline {
            let _ = self.render();
            std::thread::sleep(Duration::from_millis(16));
            self.settle();
        }
    }

    /// Saves the current frame as `NN-name.png`.
    ///
    /// Drawn twice. A bitmap over 2 MB — a large card's text — is uploaded by
    /// iced_wgpu on a worker thread and left out of the frame that asked for
    /// it; a window gets a redraw when the upload lands, and this gets one
    /// [`UPLOAD_GRACE`] later instead. What that upload answers is taken in
    /// between, as a window's redraw would: a cluster title waits on it to
    /// replace its live text.
    fn shot(&mut self, name: &str) {
        self.settle();
        self.await_pictures();
        self.redraw();
        let _ = self.render();
        std::thread::sleep(UPLOAD_GRACE);
        let _ = self.render();
        // The answer can land a moment after the frame that took it in, past
        // a single poll — and an image card's picture is installed only on
        // its answer. A window takes it whenever it comes.
        self.settle();
        self.draw();
        let (size, rgba) = self.render();
        self.shots += 1;
        let path = self.out.join(format!("{:02}-{name}.png", self.shots));
        ::image::RgbaImage::from_raw(size.width, size.height, rgba)
            .expect("a full frame")
            .save(&path)
            .expect("write the shot");
        println!("tour: {}", path.display());
    }

    /// Lays out and draws the tree, without reading it back.
    ///
    /// The tree that draws is first sent a redraw, as the runtime does every
    /// frame — iced 0.14's button learns its status from that event and keeps
    /// it on the widget rather than in the tree, so a freshly built one that
    /// hasn't seen it draws as `Disabled`: every menu item, dimmed.
    fn draw(&mut self) {
        let theme = self.theme();
        let style = startup::style(&self.app, &theme);
        let cursor = mouse::Cursor::Available(self.cursor);
        let Self { app, renderer, cache, viewport, settings, .. } = self;
        let mut ui = UserInterface::build(root(app, *settings), *viewport, cache.take().unwrap_or_default(), renderer);
        let redraw = Event::Window(window::Event::RedrawRequested(Instant::now()));
        let _ = ui.update(&[redraw], cursor, renderer, &mut clipboard::Null, &mut Vec::new());
        ui.draw(renderer, &theme, &renderer::Style { text_color: style.text_color }, cursor);
        *cache = Some(ui.into_cache());
    }

    /// The theme the toured window is drawn in, as the daemon's `theme` picks it.
    fn theme(&self) -> iced::Theme {
        if self.settings { startup::settings_theme(&self.app) } else { startup::theme(&self.app) }
    }

    /// Tours the settings window — the form as the tray opens it — rather
    /// than the board's, until the scene ends.
    fn settings_window(&mut self) {
        let _ = self.app.open_settings_form();
        self.app.settings_window = Some(window::Id::unique());
        self.settings = true;
        self.cache = None;
        self.draw();
    }

    /// Draws the tree offscreen and reads the frame back as RGBA.
    fn render(&mut self) -> (iced::Size<u32>, Vec<u8>) {
        // Whatever a redraw publishes, `shot`'s own `redraw` already delivered.
        self.draw();
        let style = startup::style(&self.app, &self.theme());
        let size = iced::Size::new(
            (self.viewport.width * self.scale).round() as u32,
            (self.viewport.height * self.scale).round() as u32,
        );
        let mut rgba = Headless::screenshot(&mut self.renderer, size, self.scale, style.background_color);
        // The overlay is see-through: what's under it is part of the picture.
        if style.background_color.a < 1.0 {
            over_a_desktop(&mut rgba, size.width, size.height);
        }
        (size, rgba)
    }

    // --- Strips: one region, frame by frame ---

    /// Starts a strip of `region` (screen coordinates), fixed for its length
    /// so its frames line up.
    fn strip(&self, name: &str, region: Rectangle) -> Strip {
        Strip { name: name.to_owned(), region, frames: Vec::new(), legend: Vec::new() }
    }

    /// Adds the frame a window would show next: rendered once, straight after
    /// the last event settled. Deliberately *not* a [`Tour::shot`] — that
    /// redraws first, and a value that only lands on the frame after this one
    /// is exactly what a strip is for catching.
    fn frame(&mut self, strip: &mut Strip, label: &str) {
        let (size, rgba) = self.render();
        let full = ::image::RgbaImage::from_raw(size.width, size.height, rgba).expect("a full frame");
        let r = strip.region;
        let (x, y) = ((r.x * self.scale).max(0.0) as u32, (r.y * self.scale).max(0.0) as u32);
        let (w, h) = (
            ((r.width * self.scale) as u32).min(size.width - x),
            ((r.height * self.scale) as u32).min(size.height - y),
        );
        let mut tile = ::image::imageops::crop_imm(&full, x, y, w, h).to_image();
        // A whole window per frame makes a sheet too big to read; halve it.
        if tile.width() > 1000 {
            let (tw, th) = (tile.width() / 2, tile.height() / 2);
            tile = ::image::imageops::resize(&tile, tw, th, ::image::imageops::FilterType::Triangle);
        }
        let n = strip.frames.len() + 1;
        stamp_number(&mut tile, n);
        strip.frames.push(tile);
        strip.legend.push(format!("{n:>3}  {label:<28} {}", self.editing_state()));
    }

    /// Frames of an animation as it plays, a frame every ~40 ms until it ends.
    /// For a transition started with [`Tour::send`] — anything that settles
    /// would play it out before the first frame.
    fn film(&mut self, strip: &mut Strip, label: &str) {
        let start = Instant::now();
        while self.app.transitioning() && start.elapsed() < Duration::from_secs(3) {
            self.pump();
            self.send(Message::Tick(Instant::now()));
            self.frame(strip, &format!("{label} +{} ms", start.elapsed().as_millis()));
            std::thread::sleep(Duration::from_millis(40));
        }
        self.settle();
        self.frame(strip, &format!("{label}: settled"));
    }

    /// Frames of whatever `going` says is under way, one every `every` — for a
    /// process with pauses in it, like an answer arriving a word at a time,
    /// which [`Tour::film`] would call finished between two words.
    fn film_while(&mut self, strip: &mut Strip, label: &str, every: Duration, going: impl Fn(&App) -> bool) {
        let start = Instant::now();
        while going(&self.app) && start.elapsed() < Duration::from_secs(10) {
            let next = Instant::now() + every;
            while Instant::now() < next {
                self.pump();
                self.timers();
                if self.app.transitioning() {
                    self.send(Message::Tick(Instant::now()));
                    let _ = self.render();
                }
                std::thread::sleep(Duration::from_millis(8));
            }
            self.frame(strip, &format!("{label} +{} ms", start.elapsed().as_millis()));
        }
        self.settle();
        self.frame(strip, &format!("{label}: settled"));
    }

    /// The numbers a strip's legend carries per frame: what the card, the
    /// editor box and the editor's own content say about the text's size.
    fn editing_state(&self) -> String {
        let Some(editing) = &self.app.editing else {
            let sizes: Vec<String> = self
                .app
                .nodes
                .iter()
                .map(|node| format!("{:.0}x{:.0}", node.width, node.height))
                .collect();
            return format!("reading   cards {}", sizes.join(" "));
        };
        let node = &self.app.nodes[editing.index];
        let text = editing.content.text();
        let cursor = editing.content.cursor().position;
        let editor = self
            .app
            .editor_box(editing.index)
            .map(|b| format!("{:.0}x{:.0}{}", b.width, b.height, if b.centered { " centred" } else { "" }))
            .unwrap_or_default();
        let tail: String = text.chars().rev().take(18).collect::<Vec<_>>().into_iter().rev().collect();
        format!(
            "editing   card {:.0}x{:.0}  editor {editor}  lines {}  caret {}:{}  …{tail:?}",
            node.width,
            node.height,
            editing.content.line_count(),
            cursor.line,
            cursor.column,
        )
    }

    /// Saves a strip as one numbered sheet, `columns` wide, with its legend
    /// beside it as text.
    fn save(&mut self, strip: Strip, columns: usize) {
        const GUTTER: u32 = 6;
        let Some(first) = strip.frames.first() else {
            return;
        };
        let (w, h) = first.dimensions();
        let rows = strip.frames.len().div_ceil(columns) as u32;
        let columns = columns.min(strip.frames.len()) as u32;
        let mut sheet = ::image::RgbaImage::from_pixel(
            columns * (w + GUTTER) + GUTTER,
            rows * (h + GUTTER) + GUTTER,
            ::image::Rgba([60, 60, 66, 255]),
        );
        for (i, frame) in strip.frames.iter().enumerate() {
            let (col, row) = (i as u32 % columns, i as u32 / columns);
            ::image::imageops::overlay(
                &mut sheet,
                frame,
                i64::from(GUTTER + col * (w + GUTTER)),
                i64::from(GUTTER + row * (h + GUTTER)),
            );
        }
        self.shots += 1;
        let base = self.out.join(format!("{:02}-{}", self.shots, strip.name));
        sheet.save(base.with_extension("png")).expect("write the sheet");
        std::fs::write(base.with_extension("txt"), strip.legend.join("\n") + "\n").expect("write the legend");
        println!("tour: {}.png (+ .txt)", base.display());
    }

    // --- What a person does ---

    fn move_to(&mut self, at: Point) {
        self.cursor = at;
        self.feed(vec![Event::Mouse(mouse::Event::CursorMoved { position: at })]);
    }

    fn press(&mut self, button: mouse::Button) {
        self.feed(vec![Event::Mouse(mouse::Event::ButtonPressed(button))]);
    }

    fn release(&mut self, button: mouse::Button) {
        self.feed(vec![Event::Mouse(mouse::Event::ButtonReleased(button))]);
    }

    fn click(&mut self, at: Point) {
        self.move_to(at);
        self.press(mouse::Button::Left);
        self.release(mouse::Button::Left);
    }

    /// A click as a hand makes one: the pointer drifts a pixel between the
    /// press and the release, which `click`, holding perfectly still, never
    /// does — and which a press on a card takes for the start of a drag.
    fn hand_click(&mut self, at: Point) {
        self.move_to(at);
        self.press(mouse::Button::Left);
        self.move_to(Point::new(at.x + 1.0, at.y + 0.5));
        self.release(mouse::Button::Left);
    }

    fn double_click(&mut self, at: Point) {
        self.click(at);
        self.click(at);
    }

    fn right_click(&mut self, at: Point) {
        self.move_to(at);
        self.press(mouse::Button::Right);
        self.release(mouse::Button::Right);
    }

    /// A left-button drag in `steps` moves, the way a hand makes one.
    fn drag(&mut self, from: Point, to: Point) {
        const STEPS: usize = 12;
        self.move_to(from);
        self.press(mouse::Button::Left);
        for step in 1..=STEPS {
            let t = step as f32 / STEPS as f32;
            self.move_to(Point::new(from.x + (to.x - from.x) * t, from.y + (to.y - from.y) * t));
        }
        self.release(mouse::Button::Left);
    }

    fn hold(&mut self, modifiers: Modifiers) {
        self.modifiers = modifiers;
        self.feed(vec![Event::Keyboard(keyboard::Event::ModifiersChanged(modifiers))]);
    }

    /// One key, pressed and released under whatever modifiers are held.
    fn key(&mut self, key: Key, text: Option<&str>) {
        let events = self.key_events(key, text);
        self.feed(events);
    }

    /// A key's press and release, as [`Tour::key`] feeds them.
    fn key_events(&self, key: Key, text: Option<&str>) -> Vec<Event> {
        let physical = key::Physical::Unidentified(key::NativeCode::Unidentified);
        vec![
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: key.clone(),
                modified_key: key.clone(),
                physical_key: physical,
                location: keyboard::Location::Standard,
                modifiers: self.modifiers,
                text: text.map(Into::into),
                repeat: false,
            }),
            Event::Keyboard(keyboard::Event::KeyReleased {
                key: key.clone(),
                modified_key: key,
                physical_key: physical,
                location: keyboard::Location::Standard,
                modifiers: self.modifiers,
            }),
        ]
    }

    fn named(&mut self, named: key::Named) {
        self.key(Key::Named(named), None);
    }

    /// A shortcut: `letter` under `modifiers`, which are let go afterwards.
    fn chord(&mut self, modifiers: Modifiers, letter: &str) {
        self.hold(modifiers);
        self.key(Key::Character(letter.into()), None);
        self.hold(Modifiers::empty());
    }

    /// A mouse wheel's notches over `at` — on the board, a zoom.
    fn wheel(&mut self, at: Point, lines: f32) {
        self.move_to(at);
        self.feed(vec![Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Lines { x: 0.0, y: lines },
        })]);
    }

    /// A trackpad's two-finger scroll over `at` — on the board, a pan; over a
    /// panel, a scroll.
    fn swipe(&mut self, at: Point, dx: f32, dy: f32) {
        self.move_to(at);
        self.feed(vec![Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Pixels { x: dx, y: dy },
        })]);
    }

    /// One two-finger swipe passing each of `steps`, `(at, dx, dy)`, a step a
    /// frame and settled only at its end: a trackpad sends a swipe's events
    /// faster than anything settles between them, and the board takes a
    /// pause in them for the swipe's end. A frame's batch is handled at one
    /// cursor, so a step that moves the cursor can't share one.
    fn swipe_through(&mut self, steps: &[(Point, f32, f32)]) {
        for &(at, dx, dy) in steps {
            self.cursor = at;
            self.deliver(vec![
                Event::Mouse(mouse::Event::CursorMoved { position: at }),
                Event::Mouse(mouse::Event::WheelScrolled { delta: mouse::ScrollDelta::Pixels { x: dx, y: dy } }),
            ]);
        }
        self.settle();
        self.draw();
    }

    /// Runs a command the way a person does: the palette, a few letters of its
    /// name, Return.
    fn palette(&mut self, query: &str) {
        self.chord(Modifiers::COMMAND | Modifiers::SHIFT, "p");
        self.type_text(query);
        self.named(key::Named::Enter);
    }

    /// Types `text` a key at a time; `\n` is Return.
    fn type_text(&mut self, text: &str) {
        for c in text.chars() {
            if c == '\n' {
                self.key(Key::Named(key::Named::Enter), Some("\n"));
            } else {
                let s = c.to_string();
                self.key(Key::Character(s.as_str().into()), Some(&s));
            }
        }
    }

    // --- Where things are ---

    /// The centre of the text `label` as it's laid out now — a menu item, a
    /// button, a panel row — found by asking the tree, the way an
    /// accessibility tool would, rather than by arithmetic over a menu that
    /// moves whenever it gains an item. The last match wins, since what's
    /// drawn last is what's on top.
    fn label(&mut self, label: &str) -> Point {
        self.label_bounds(label).center()
    }

    /// Where the text `label` is laid out now: the bounds [`Tour::label`]
    /// gives the middle of.
    fn label_bounds(&mut self, label: &str) -> Rectangle {
        struct Find<'a> {
            label: &'a str,
            found: Option<Rectangle>,
            /// How far the scrollables around the current widget are scrolled.
            /// A scrollable lays its content out unscrolled and reports the
            /// offset separately, just before visiting it — so a label in a
            /// scrolled form is found where it would be at the top.
            scrolled: Vector,
            /// The offset a scrollable just reported, for the visit after it.
            next: Vector,
        }
        impl Operation for Find<'_> {
            fn scrollable(
                &mut self,
                _id: Option<&iced::widget::Id>,
                _bounds: Rectangle,
                _content: Rectangle,
                translation: Vector,
                _state: &mut dyn iced_runtime::core::widget::operation::Scrollable,
            ) {
                self.next = translation;
            }
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                let outer = self.scrolled;
                self.scrolled += std::mem::take(&mut self.next);
                operate(self);
                self.scrolled = outer;
            }
            fn text(&mut self, _id: Option<&iced::widget::Id>, bounds: Rectangle, text: &str) {
                if text == self.label {
                    self.found = Some(bounds - self.scrolled);
                }
            }
        }
        let mut find = Find { label, found: None, scrolled: Vector::ZERO, next: Vector::ZERO };
        let Self { app, renderer, cache, viewport, settings, .. } = self;
        let mut ui = UserInterface::build(root(app, *settings), *viewport, cache.take().unwrap_or_default(), renderer);
        ui.operate(renderer, &mut find);
        *cache = Some(ui.into_cache());
        find.found.unwrap_or_else(|| panic!("nothing on screen reads {label:?}"))
    }

    /// Clicks whatever reads `label`.
    fn click_label(&mut self, label: &str) {
        let at = self.label(label);
        self.click(at);
    }

    /// Clicks whatever reads `label` and returns with what the click started
    /// still going — for filming it. A [`Tour::click`] settles, and an answer
    /// that has settled has finished arriving.
    fn start(&mut self, label: &str) {
        let at = self.label(label);
        self.move_to(at);
        self.press(mouse::Button::Left);
        self.deliver(vec![Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))]);
        self.draw();
    }

    /// The on-screen centre of node `index`.
    fn node_center(&self, index: usize) -> Point {
        let node = &self.app.nodes[index];
        self.app.camera.to_screen(Point::new(node.x + node.width / 2.0, node.y + node.height / 2.0))
    }

    /// The node whose text starts with `prefix`.
    fn find(&self, prefix: &str) -> usize {
        self.app
            .nodes
            .iter()
            .position(|node| node.text.as_deref().is_some_and(|text| text.starts_with(prefix)))
            .unwrap_or_else(|| panic!("no node starting {prefix:?}"))
    }
}

/// An operation that visits nothing: building the tree to run it is the point.
struct Noop;

impl iced_runtime::core::widget::Operation for Noop {
    fn traverse(&mut self, _operate: &mut dyn FnMut(&mut dyn iced_runtime::core::widget::Operation)) {}
}

/// Puts a translucent frame (premultiplied RGBA, as read back) over a stand-in
/// desktop — see [`desktop`].
fn over_a_desktop(rgba: &mut [u8], width: u32, height: u32) {
    let under = desktop(width, height);
    for (pixel, below) in rgba.as_chunks_mut::<4>().0.iter_mut().zip(under.as_chunks::<3>().0) {
        let clear = 255 - u16::from(pixel[3]);
        for c in 0..3 {
            pixel[c] = (u16::from(pixel[c]) + u16::from(below[c]) * clear / 255).min(255) as u8;
        }
        pixel[3] = 255;
    }
}

/// A stand-in desktop, RGB: a dusk gradient and a light document window —
/// the case a dim has to work hardest for, light text-heavy content right
/// under the board. Drawn once per size; a film composites every frame.
fn desktop(width: u32, height: u32) -> std::sync::Arc<Vec<u8>> {
    /// The last desktop drawn, and the size it was drawn at.
    type Drawn = ((u32, u32), std::sync::Arc<Vec<u8>>);
    static CACHE: std::sync::Mutex<Option<Drawn>> = std::sync::Mutex::new(None);
    let mut cache = CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((size, pixels)) = cache.as_ref()
        && *size == (width, height)
    {
        return pixels.clone();
    }
    let window = (width as f32 * 0.08, height as f32 * 0.12, width as f32 * 0.55, height as f32 * 0.7);
    let line = 22.0 * (width as f32 / VIEWPORT.width);
    let mut pixels = Vec::with_capacity((width * height * 3) as usize);
    for y in 0..height {
        for x in 0..width {
            let (fx, fy) = (x as f32, y as f32);
            let t = (fx / width as f32 + fy / height as f32) / 2.0;
            let mut rgb = [
                (58.0 + (230.0 - 58.0) * t) as u8,
                (96.0 + (120.0 - 96.0) * t) as u8,
                (140.0 + (90.0 - 140.0) * t) as u8,
            ];
            let (wx, wy) = (fx - window.0, fy - window.1);
            if wx >= 0.0 && wy >= 0.0 && wx < window.2 && wy < window.3 {
                let row = (wy / line) as u32;
                let in_line = (wy % line) / line;
                let ends = window.2 * (0.55 + 0.4 * ((row * 37 % 11) as f32 / 11.0));
                // A title bar, then lines of "text".
                rgb = if wy < line * 1.3 {
                    [226, 226, 224]
                } else if (0.36..0.64).contains(&in_line) && wx > line && wx < ends {
                    [60, 60, 66]
                } else {
                    [246, 246, 244]
                };
            }
            pixels.extend_from_slice(&rgb);
        }
    }
    let pixels = std::sync::Arc::new(pixels);
    *cache = Some(((width, height), pixels.clone()));
    pixels
}

/// One region of the screen over a run of steps — see [`Tour::strip`].
struct Strip {
    name: String,
    region: Rectangle,
    frames: Vec<::image::RgbaImage>,
    legend: Vec<String>,
}

/// Stamps `n` into a tile's top-left corner in a 3×5 pixel face, so a sheet's
/// frames can be told apart and found in its legend. Nothing in the
/// dependency tree draws text into an image, and ten digits don't need it to.
fn stamp_number(tile: &mut ::image::RgbaImage, n: usize) {
    const DIGITS: [u16; 10] = [
        0b111_101_101_101_111, 0b010_110_010_010_111, 0b111_001_111_100_111,
        0b111_001_111_001_111, 0b101_101_111_001_001, 0b111_100_111_001_111,
        0b111_100_111_101_111, 0b111_001_010_010_010, 0b111_101_111_101_111,
        0b111_101_111_001_111,
    ];
    const PX: u32 = 3;
    let digits: Vec<u16> = n.to_string().bytes().map(|b| DIGITS[usize::from(b - b'0')]).collect();
    let (width, height) = (digits.len() as u32 * 4 * PX + PX, 7 * PX);
    for y in 0..height.min(tile.height()) {
        for x in 0..width.min(tile.width()) {
            tile.put_pixel(x, y, ::image::Rgba([0, 0, 0, 255]));
        }
    }
    for (i, glyph) in digits.iter().enumerate() {
        for bit in 0..15u32 {
            if glyph & (1 << (14 - bit)) == 0 {
                continue;
            }
            let (gx, gy) = (PX + i as u32 * 4 * PX + (bit % 3) * PX, PX + (bit / 3) * PX);
            for dy in 0..PX {
                for dx in 0..PX {
                    if gx + dx < tile.width() && gy + dy < tile.height() {
                        tile.put_pixel(gx + dx, gy + dy, ::image::Rgba([255, 214, 0, 255]));
                    }
                }
            }
        }
    }
}

/// Polls a future that native wgpu resolves without ever really waiting.
fn block_on<F: std::future::Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let mut context = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return output;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// An OpenAI-compatible endpoint on a loopback port, answering from a
/// [`Script`].
///
/// The AI scenes need something to ask, and it has to be the real client that
/// asks it: the streamed `data:` lines, the `---` that splits an answer into
/// cards, the sentence a refused request turns into — those are what a person
/// sees, and a message sent straight to `update` would skip every one. Nothing
/// leaves the machine and no key is needed.
struct Provider {
    /// The base URL to configure, `/v1` included.
    url: String,
}

/// What a [`Provider`] says.
struct Script {
    /// What `GET /models` lists: id, display name, context window. A request
    /// for any other model is refused with a 404, as OpenAI refuses one.
    models: &'static [(&'static str, Option<&'static str>, Option<u64>)],
    /// Streamed answers, each under a cue: a request gets the one whose cue
    /// comes latest in its prompt, which ends with the card asked about.
    answers: &'static [(&'static str, &'static str)],
    /// Refuse every request as an unrecognised key.
    reject_key: bool,
    /// Its models read text only: a question with images in it is refused
    /// as OpenRouter refuses one, with a 404 in words.
    text_only: bool,
}

/// A local model's pause before its first word, long enough to see the board
/// waiting on it.
const FIRST_WORD: Duration = Duration::from_millis(1200);
/// Between words, about a fast local model's pace.
const NEXT_WORD: Duration = Duration::from_millis(35);
/// How long the model list takes to come back.
const LOOKUP: Duration = Duration::from_millis(700);

impl Provider {
    fn start(script: &'static Script) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port");
        let url = format!("http://{}/v1", listener.local_addr().expect("its address"));
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                std::thread::spawn(move || serve(stream, script));
            }
        });
        Self { url }
    }

    /// A URL nothing answers at — a local runtime that isn't running.
    fn absent() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port");
        format!("http://{}/v1", listener.local_addr().expect("its address"))
    }
}

/// Answers one request on `stream`, then closes it.
fn serve(mut stream: TcpStream, script: &Script) {
    let Some((head, body)) = read_request(&mut stream) else {
        return;
    };
    if script.reject_key {
        let error = "Incorrect API key provided. You can find your API key in your account settings.";
        return respond(&mut stream, "401 Unauthorized", &serde_json::json!({ "error": { "message": error, "code": "invalid_api_key" } }));
    }
    if head.split_whitespace().nth(1).is_some_and(|path| path.ends_with("/models")) {
        std::thread::sleep(LOOKUP);
        let data: Vec<serde_json::Value> = script
            .models
            .iter()
            // Priced as OpenRouter prices them (`price`), per token.
            .map(|(id, name, context)| {
                let (prompt, completion) = price(id);
                // Which read images, as OpenRouter lists what each takes in.
                let inputs = if ["claude", "gemma", "mistral-small"].iter().any(|sees| id.contains(sees)) {
                    vec!["text", "image"]
                } else {
                    vec!["text"]
                };
                serde_json::json!({
                    "id": id, "name": name, "context_length": context,
                    "pricing": { "prompt": prompt.to_string(), "completion": completion.to_string() },
                    "architecture": { "input_modalities": inputs, "output_modalities": ["text"] },
                })
            })
            .collect();
        return respond(&mut stream, "200 OK", &serde_json::json!({ "data": data }));
    }
    let request: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
    let model = request["model"].as_str().unwrap_or_default();
    if !script.models.iter().any(|(id, ..)| *id == model) {
        let error = format!("The model `{model}` does not exist or you do not have access to it.");
        return respond(&mut stream, "404 Not Found", &serde_json::json!({ "error": { "message": error, "code": "model_not_found" } }));
    }
    let content = request.pointer("/messages/1/content");
    let with_images = content.and_then(|c| c.as_array()).is_some_and(|parts| parts.iter().any(|part| part["type"] == "image_url"));
    if script.text_only && with_images {
        let error = "No endpoints found that support image input";
        return respond(&mut stream, "404 Not Found", &serde_json::json!({ "error": { "message": error, "code": 404 } }));
    }
    let prompt = content.and_then(|c| c.as_str()).unwrap_or_default();
    // Server-sent events, a word to an event; no length, so the body ends
    // where the connection does.
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
    if stream.write_all(head.as_bytes()).is_err() {
        return;
    }
    std::thread::sleep(FIRST_WORD);
    let answer = cued(script.answers, prompt);
    for word in answer.split_inclusive(' ') {
        let event = serde_json::json!({ "choices": [{ "delta": { "content": word } }] });
        if stream.write_all(format!("data: {event}\n\n").as_bytes()).is_err() {
            return;
        }
        std::thread::sleep(NEXT_WORD);
    }
    // What it used, as OpenRouter says it in a last chunk of its own: tokens
    // as words and a third, and the cost they come to at the listed price.
    let tokens = |text: &str| (text.split_whitespace().count() as f64 * 1.33).ceil() as u64;
    let (prompt_tokens, completion_tokens) = (tokens(prompt) + 120, tokens(answer));
    let (per_prompt, per_completion) = price(model);
    let cost = prompt_tokens as f64 * per_prompt + completion_tokens as f64 * per_completion;
    let usage = serde_json::json!({
        "choices": [{ "delta": { "content": "" }, "finish_reason": "stop" }],
        "usage": { "prompt_tokens": prompt_tokens, "completion_tokens": completion_tokens, "cost": cost },
    });
    let _ = stream.write_all(format!("data: {usage}\n\ndata: [DONE]\n\n").as_bytes());
}

/// What the stand-in providers charge for `model`, per token as OpenRouter
/// lists it: a `:free` one nothing, which is how the picker knows it's free,
/// and the rest about what these cost there, an answer dearer than a prompt.
fn price(model: &str) -> (f64, f64) {
    match model {
        id if id.ends_with(":free") || id == "openrouter/free" => (0.0, 0.0),
        "anthropic/claude-haiku-4.5" => (0.000_001, 0.000_005),
        "anthropic/claude-opus-4.1" => (0.000_015, 0.000_075),
        "anthropic/claude-sonnet-4.5" => (0.000_003, 0.000_015),
        "google/gemma-3-27b-it" => (0.000_000_09, 0.000_000_17),
        "meta-llama/llama-3.3-70b-instruct" => (0.000_000_13, 0.000_000_39),
        "qwen/qwen3-30b-a3b" => (0.000_000_08, 0.000_000_29),
        _ => (0.000_000_1, 0.000_000_3),
    }
}

/// The reply under whichever of `table`'s cues comes latest in `prompt`.
fn cued(table: &'static [(&'static str, &'static str)], prompt: &str) -> &'static str {
    table
        .iter()
        .filter_map(|(cue, reply)| prompt.rfind(cue).map(|at| (at, *reply)))
        .max_by_key(|(at, _)| *at)
        .map_or("", |(_, reply)| reply)
}

/// A request's head and body, read as far as its `Content-Length` says.
fn read_request(stream: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut buffer = Vec::new();
    let mut chunk = [0; 4096];
    let end = loop {
        if let Some(at) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break at + 4;
        }
        let read = stream.read(&mut chunk).ok().filter(|&n| n > 0)?;
        buffer.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&buffer[..end]).into_owned();
    let length = head
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse().ok())
        .unwrap_or(0);
    let mut body = buffer.split_off(end);
    while body.len() < length {
        let read = stream.read(&mut chunk).ok().filter(|&n| n > 0)?;
        body.extend_from_slice(&chunk[..read]);
    }
    Some((head, body))
}

fn respond(stream: &mut TcpStream, status: &str, body: &serde_json::Value) {
    let body = body.to_string();
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len(),
    );
}

/// An app with the board at `path` open, as a launch opens a configured one:
/// read from the file, saved back to it, and watched — none of which the
/// scratch board is.
fn file_launch(path: &std::path::Path) -> App {
    let document = CanvasDocument::load(path).expect("the board");
    let mut app = launch(|_| document, true, path.parent().expect("its folder").to_owned());
    app.canvas_path = path.to_owned();
    app.disk = sync::OnDisk::new(app.current_document(), path);
    app.scratch = false;
    // Where a launch on a board starts what it remembers: the board, first
    // among the recent ones and on the trail of those visited.
    app.config.remember_board(path);
    app.visits = switcher::Visits::starting_at(Some(path.to_owned()));
    app
}

/// An app as a first launch builds it — default config, the theme that config
/// resolves to, nothing written to disk — showing the board `document` makes
/// for that theme. Resolved in `App::new`'s order: the theme's fonts before
/// `use_font` reads the database.
fn first_launch(document: impl FnOnce(&ColorTheme) -> CanvasDocument) -> App {
    launch(document, true, PathBuf::from("."))
}

/// [`first_launch`] as the overlay — the app's own mode, summoned over the
/// desktop rather than opened in a window.
///
/// Marked as already set up: the first frame of a real overlay restyles its
/// window and creates the menu-bar icon, both of which want a real window on
/// the main thread, and neither of which shows in a frame.
fn overlay_launch(document: impl FnOnce(&ColorTheme) -> CanvasDocument) -> App {
    let mut app = launch(document, false, PathBuf::from("."));
    app.overlay_configured = true;
    app
}

/// An app built from a default config showing `document`, windowed or as the
/// overlay, with file nodes resolved against `base`.
fn launch(document: impl FnOnce(&ColorTheme) -> CanvasDocument, windowed: bool, base: PathBuf) -> App {
    let mut config = config::Config::default();
    // A theme of the caller's, for looking at the app as a particular user
    // has it: `TOUR_THEME` names a built-in one, `TOUR_THEME_CSS` points at an
    // Obsidian stylesheet the way a vault's does, and `TOUR_FONT` a body
    // font — Arial, say, which as Linux's and Windows' faces do has glyphs
    // the system face here hasn't, and lacks others.
    if let Ok(name) = std::env::var("TOUR_THEME") {
        config.theme = name;
    }
    if let Ok(path) = std::env::var("TOUR_THEME_CSS") {
        config.theme_css = Some(path);
    }
    if let Ok(font) = std::env::var("TOUR_FONT") {
        config.font = font;
    }
    let (mut theme, embedded_fonts) = theme_store::resolve_base(&config);
    if !embedded_fonts.is_empty() {
        text_raster::set_embedded_fonts(embedded_fonts);
    }
    theme.use_font(&config.font);
    text_raster::warm_up();
    let document = document(&theme);
    App::build(Init {
        config,
        theme,
        document,
        canvas_path: PathBuf::new(),
        base_path: base,
        scratch: true,
        hotkey_manager: None,
        registered_hotkey: None,
        windowed,
    })
}

fn empty_document(_: &ColorTheme) -> CanvasDocument {
    CanvasDocument { nodes: Vec::new(), edges: Vec::new(), extra: serde_json::Map::new() }
}

/// Panned off into empty space: a marker on the window's edge toward each
/// group of cards — the nearest named, the rest smaller and fainter — the
/// name of another while it's hovered, and a click on it that flies there.
fn offscreen() {
    let mut tour = Tour::new("offscreen", first_launch(sample_board));
    // Past the board's top-right corner — far enough at the fitted zoom the
    // board opens at that none of it is in view: groups to the left and
    // below, near and far.
    tour.send(Message::FocusWorld(Point::new(4600.0, -2000.0)));
    tour.shot("past-the-corner");
    let points = tour.app.board(tour.app.camera).marker_points();
    assert!(points.len() > 1, "a marker for more than one group");
    // The farthest's name, on hover.
    let far = *points.last().expect("markers");
    tour.move_to(far);
    tour.shot("hovering-a-far-one");
    // A sweep along the edge, across dots and the gaps between them: a chip
    // comes and goes with each dot, and the nearest group's name holds still
    // under it — hidden while any dot was hovered, it blinked with each.
    let region = Rectangle::new(Point::new(0.0, 760.0), Size::new(560.0, 140.0));
    let mut sweep = tour.strip("sweep", region);
    let start = points[0];
    for step in 0..10 {
        tour.move_to(Point::new(start.x + step as f32 * 8.0, start.y));
        tour.frame(&mut sweep, &format!("x + {}", step * 8));
    }
    tour.save(sweep, 2);
    tour.click(far);
    tour.shot("flown-there");
    // Below the board, looking up at all of it.
    tour.send(Message::FocusWorld(Point::new(900.0, 5200.0)));
    tour.shot("below");
}

/// A board with some life in it: eight topics, each a card linked to a
/// handful of its own, laid out in blocks — enough to cluster when zoomed out
/// and to have something on every side when panned.
fn sample_board(_: &ColorTheme) -> CanvasDocument {
    use thinkboard_core::fixtures::{edge, node};
    const TOPICS: &[(&str, &[&str])] = &[
        ("# Trip to Lisbon", &["Flights\n\n- TAP, Fri evening\n- back Mon night", "Stay in **Alfama**", "Pastéis de nata at Manteigaria", "Day trip to *Sintra*", "Budget: ~€900"]),
        ("# Garden", &["Tomatoes: start indoors in March", "Fix the **fence** before spring", "Compost bin", "Ask about the apple tree"]),
        ("# Reading list", &["*The Overstory*", "*Piranesi* — reread", "Designing Data-Intensive Applications", "*A Swim in a Pond in the Rain*", "Poetry: Mary Oliver"]),
        ("# Q4 plan", &["Ship the **sync** rewrite", "Hire: two engineers", "Offsite in November", "OKR: p95 latency < 200 ms", "Retire the old dashboard"]),
        ("# Home renovation", &["Kitchen: quotes from 3 builders", "Paint the hallway — *sage green*?", "Bathroom tiles", "Budget and timeline"]),
        ("# Learning Rust", &["Finish the **ownership** chapter", "Write a CLI tool", "Read about `async`", "Advent of Code in Rust"]),
        ("# Birthday party", &["Guest list (~20)", "Cake: lemon & olive oil", "Playlist", "Venue: the back garden"]),
        ("# Running", &["10k in under 50 min", "Long run on Sundays", "New shoes", "Half marathon in April?"]),
    ];
    let (mut nodes, mut edges) = (Vec::new(), Vec::new());
    for (t, (root, children)) in TOPICS.iter().enumerate() {
        let (bx, by) = ((t % 2) as f32 * 1100.0, (t / 2) as f32 * 760.0);
        let id = format!("t{t}");
        nodes.push(CanvasNode { text: Some((*root).to_owned()), x: bx, y: by + 200.0, width: 260.0, height: 80.0, ..node(&id) });
        for (c, text) in children.iter().enumerate() {
            let child = format!("t{t}c{c}");
            nodes.push(CanvasNode {
                text: Some((*text).to_owned()),
                x: bx + 420.0,
                y: by + c as f32 * 120.0,
                width: 280.0,
                height: if text.contains('\n') { 110.0 } else { 70.0 },
                ..node(&child)
            });
            edges.push(edge(&id, &child));
        }
    }
    CanvasDocument { nodes, edges, extra: serde_json::Map::new() }
}

/// A board grown as one is by hand: each topic put in an empty spot beside
/// one already there, so topics stand shoulder to shoulder with uneven gaps
/// and holes further out, and a few cards left on their own beside a topic.
/// Made up, and the same every run.
fn sprawling_board(_: &ColorTheme) -> CanvasDocument {
    use thinkboard_core::fixtures::{edge, node};
    const TOPICS: &[(&str, &[&str])] = &[
        ("# Trip to Porto", &["Flights — Thu evening", "Stay near **Ribeira**", "Port tasting at the lodges", "Day trip up the Douro", "Budget ~€700"]),
        ("# Garden", &["Seed potatoes in March", "Fix the gate", "Compost bin", "Ask about the pear tree"]),
        ("# Reading list", &["*The Overstory*", "*Piranesi*", "*Thinking in Systems*", "Poetry: Mary Oliver"]),
        ("# Q1 plan", &["Ship the importer", "Hire a designer", "Offsite in March", "Retire the old API"]),
        ("# Kitchen", &["Quotes from 3 builders", "Tiles — terracotta?", "New extractor fan"]),
        ("# Learning Spanish", &["Daily app streak", "Podcast on the commute", "Conversation class Tue", "Read *El Principito*"]),
        ("# Birthday party", &["Guest list (~20)", "Cake: lemon", "Playlist", "Back garden if dry"]),
        ("# Running", &["5k under 25 min", "Long run Sundays", "New shoes"]),
        ("# Home network", &["Mesh Wi-Fi in the attic", "Label the switch ports", "Backups to the NAS", "Guest network"]),
        ("# Novel", &["Outline act two", "The lighthouse keeper's letters", "Rename the sister", "Draft chapter 4", "Ask Jo to read 1–3"]),
        ("# Photo backup", &["Export last year from the phone", "Dedupe", "Second copy offsite"]),
        ("# Moving", &["Notice to the landlord", "Boxes", "Change of address", "Book the van", "Meter readings"]),
        ("# Board game night", &["*Wingspan*", "Snacks", "Invite the neighbors"]),
        ("# Taxes", &["Income statements", "Receipts folder", "Pension contributions", "Deadline in April"]),
        ("# Bike", &["New chain", "True the back wheel", "Lights"]),
        ("# Podcast ideas", &["Interview format?", "Episode 1: why boards", "Borrow a mic"]),
        ("# Recipes to try", &["Shakshuka", "Dal", "Focaccia", "Miso eggplant"]),
        ("# Interview prep", &["Research the team", "Stories for the usual questions", "Questions to ask", "Salary range"]),
        ("# Car", &["Inspection due in May", "Winter tires", "Wipers"]),
        ("# Statistics course", &["Bayes refresher", "Exercises, chapter 3", "Lecture on priors", "Notes into flashcards"]),
        ("# Ana & Tom's wedding", &["RSVP", "Suit", "Gift list", "Train times"]),
        ("# Side project", &["Landing page", "Waitlist form", "Pricing ideas", "Talk to 5 users", "Domain"]),
    ];
    const STRAYS: &[&str] = &[
        "Call the bank", "Buy stamps", "Weekly review on Fridays?", "Return the library books",
        "That podcast Sam mentioned", "Password manager", "Book the dentist", "Gift for Sam",
    ];
    // xorshift, seeded: the same board every run.
    let mut seed: u64 = 0x5eed_cafe;
    let mut random = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 40) as f32 / (1u64 << 24) as f32
    };
    let card = |id: String, text: String, x: f32, y: f32, w: f32, h: f32| CanvasNode {
        text: Some(text),
        x,
        y,
        width: w,
        height: h,
        ..node(&id)
    };
    type Bounds = (f32, f32, f32, f32);
    let clear = |placed: &[Bounds], (x, y, w, h): Bounds| {
        // Further apart than semantic zoom groups, so each is a topic of its own.
        placed.iter().all(|&(px, py, pw, ph)| x + w + 130.0 < px || px + pw + 130.0 < x || y + h + 130.0 < py || py + ph + 130.0 < y)
    };
    let (mut nodes, mut edges) = (Vec::new(), Vec::new());
    let mut placed: Vec<Bounds> = Vec::new();
    for (t, (title, items)) in TOPICS.iter().enumerate() {
        // Each topic laid out at the origin, in one of four shapes.
        let mut topic: Vec<CanvasNode> = Vec::new();
        let mut links: Vec<(String, String)> = Vec::new();
        let id = |i: usize| format!("t{t}n{i}");
        match t % 4 {
            // A card and what it leads to.
            0 => {
                let tall = items.len() as f32 * 100.0;
                topic.push(card(id(0), (*title).to_owned(), 0.0, tall / 2.0 - 60.0, 240.0, 80.0));
                for (i, item) in items.iter().enumerate() {
                    topic.push(card(id(i + 1), (*item).to_owned(), 340.0, i as f32 * 100.0, 260.0, 70.0));
                    links.push((id(0), id(i + 1)));
                }
            }
            // A chain.
            1 => {
                topic.push(card(id(0), (*title).to_owned(), 0.0, 0.0, 220.0, 80.0));
                for (i, item) in items.iter().enumerate() {
                    topic.push(card(id(i + 1), (*item).to_owned(), (i + 1) as f32 * 300.0, 0.0, 220.0, 80.0));
                    links.push((id(i), id(i + 1)));
                }
            }
            // One card, a list.
            2 => {
                let list: Vec<String> = items.iter().map(|item| format!("- {item}")).collect();
                let text = format!("{title}\n\n{}", list.join("\n"));
                topic.push(card(id(0), text, 0.0, 0.0, 300.0, 90.0 + items.len() as f32 * 30.0));
            }
            // Notes side by side, unlinked.
            _ => {
                topic.push(card(id(0), (*title).to_owned(), 0.0, 0.0, 260.0, 80.0));
                for (i, item) in items.iter().enumerate() {
                    let (col, row) = ((i + 1) % 2, i.div_ceil(2));
                    topic.push(card(id(i + 1), (*item).to_owned(), col as f32 * 290.0, row as f32 * 110.0, 260.0, 80.0));
                }
            }
        }
        let w = topic.iter().map(|n| n.x + n.width).fold(0.0, f32::max);
        let h = topic.iter().map(|n| n.y + n.height).fold(0.0, f32::max);
        // Beside one of the last few topics, wherever there's room.
        let mut at = (0.0, 0.0);
        if !placed.is_empty() {
            let mut gap = 140.0;
            'room: loop {
                for _ in 0..40 {
                    let recent = placed.len().saturating_sub(5);
                    let a = placed[recent + ((random() * (placed.len() - recent) as f32) as usize).min(placed.len() - recent - 1)];
                    let g = gap + random() * 220.0;
                    let candidate = match (random() * 4.0) as u32 {
                        0 => (a.0 + a.2 + g, a.1 + (random() - 0.3) * a.3),
                        1 => (a.0 + (random() - 0.3) * a.2, a.1 + a.3 + g),
                        2 => (a.0 - w - g, a.1 + (random() - 0.3) * a.3),
                        _ => (a.0 + (random() - 0.3) * a.2, a.1 - h - g),
                    };
                    if clear(&placed, (candidate.0, candidate.1, w, h)) {
                        at = candidate;
                        break 'room;
                    }
                }
                gap += 100.0;
            }
        }
        let at = (at.0.round(), at.1.round());
        placed.push((at.0, at.1, w, h));
        for mut n in topic {
            n.x += at.0;
            n.y += at.1;
            nodes.push(n);
        }
        edges.extend(links.iter().map(|(from, to)| edge(from, to)));
        // One topic in a frame.
        if t == 4 {
            let mut frame = CanvasNode { x: at.0 - 24.0, y: at.1 - 44.0, width: w + 48.0, height: h + 68.0, ..node("frame") };
            frame.kind = "group".to_owned();
            frame.text = None;
            frame.extra.insert("label".to_owned(), serde_json::Value::String("Home".to_owned()));
            nodes.push(frame);
        }
    }
    // Cards left on their own, just apart from a topic.
    for (i, text) in STRAYS.iter().enumerate() {
        let (w, h) = (220.0, 70.0);
        for _ in 0..200 {
            let a = placed[((random() * placed.len() as f32) as usize).min(placed.len() - 1)];
            let g = 135.0 + random() * 90.0;
            let candidate = if random() < 0.5 {
                (a.0 + a.2 + g, a.1 + random() * a.3)
            } else {
                (a.0 + random() * a.2, a.1 + a.3 + g)
            };
            let candidate = (candidate.0.round(), candidate.1.round(), w, h);
            if clear(&placed, candidate) {
                placed.push(candidate);
                nodes.push(card(format!("s{i}"), (*text).to_owned(), candidate.0, candidate.1, w, h));
                break;
            }
        }
    }
    CanvasDocument { nodes, edges, extra: serde_json::Map::new() }
}

/// One board with a bit of everything a theme colours: heading, bold,
/// italic, code (inline and a block), a link, a list with tasks, a quote, a
/// labelled link between cards, every card colour, and a named frame.
fn theme_sampler(_: &ColorTheme) -> CanvasDocument {
    use thinkboard_core::fixtures::{edge, node};
    let text = |id: &str, text: &str, (x, y, w, h): (f32, f32, f32, f32)| CanvasNode {
        text: Some(text.to_owned()),
        x,
        y,
        width: w,
        height: h,
        ..node(id)
    };
    let mut nodes = vec![
        text("intro", "# Theme sampler\n\nBody text with **bold**, *italic*, `inline code` and a [link](https://example.com).", (0.0, 0.0, 400.0, 170.0)),
        text("lists", "## Lists\n\n- an item\n- [ ] a task\n- [x] a done task\n\n> a quote", (520.0, -60.0, 300.0, 230.0)),
        text("code", "```rust\nfn main() {\n    println!(\"hi\");\n}\n```", (520.0, 220.0, 300.0, 130.0)),
    ];
    let names = ["Red", "Orange", "Yellow", "Green", "Cyan", "Purple"];
    for (i, name) in names.iter().enumerate() {
        nodes.push(CanvasNode {
            color: Some((i + 1).to_string()),
            ..text(&format!("c{i}"), name, (i as f32 * 140.0 - 20.0, 300.0, 120.0, 60.0))
        });
    }
    let mut frame = node("frame");
    frame.kind = "group".to_owned();
    frame.text = None;
    frame.x = -50.0;
    frame.y = 260.0;
    frame.width = 880.0;
    frame.height = 130.0;
    frame.set_label("Colors");
    nodes.insert(0, frame);
    let mut labelled = edge("intro", "lists");
    labelled.set_label("links");
    CanvasDocument { nodes, edges: vec![labelled, edge("intro", "code")], extra: serde_json::Map::new() }
}

// --- Scenes ---

/// Launch with nothing configured: the welcome board, then the first things a
/// newcomer tries on it.
fn first_run() {
    let mut tour = Tour::new("first_run", first_launch(canvas_file::scratch_document));
    tour.shot("welcome");

    let tip = tour.find("**Double-click**");
    tour.move_to(tour.node_center(tip));
    tour.shot("hover-a-tip");

    tour.right_click(Point::new(1200.0, 780.0));
    tour.shot("context-menu-empty");
    tour.named(key::Named::Escape);

    // The chord the welcome board names first.
    tour.chord(Modifiers::COMMAND, "k");
    tour.shot("command-palette");
    tour.type_text("theme");
    tour.shot("command-palette-filtered");
    tour.named(key::Named::Escape);
    tour.shot("after-palette");
}

/// A newcomer's first board: empty, then built up by hand — cards, an edit, a
/// link dragged from a port, a second link, a frame around a pair.
fn build_a_board() {
    let mut tour = Tour::new("build_a_board", first_launch(empty_document));
    tour.shot("empty-board");

    tour.chord(Modifiers::COMMAND | Modifiers::SHIFT, "p");
    tour.shot("palette-nothing-selected");
    tour.named(key::Named::Escape);

    // Where most people try first.
    tour.double_click(Point::new(560.0, 380.0));
    tour.shot("double-click-empty");

    tour.right_click(Point::new(560.0, 380.0));
    tour.shot("context-menu");
    // Whatever the menu calls it, adding a card is a `CreateNode` at the click.
    let world = tour.app.camera.to_world(Point::new(560.0, 380.0));
    tour.send(Message::CloseContextMenu);
    tour.send(Message::CreateNode { world });
    tour.shot("new-note");

    tour.type_text("# Trip to Lisbon\n\nPlan the **long weekend** in May.");
    tour.shot("typing");
    tour.named(key::Named::Escape);
    tour.shot("first-note");

    // Drag out of the card's right-hand port onto empty space.
    let first = 0;
    let node = &tour.app.nodes[first];
    let port = tour.app.camera.to_screen(Point::new(node.x + node.width, node.y + node.height / 2.0));
    tour.move_to(Point::new(port.x - 10.0, port.y));
    tour.move_to(port);
    tour.shot("hover-port");
    tour.drag(port, Point::new(port.x + 260.0, port.y - 120.0));
    tour.shot("dragged-link");
    tour.type_text("Flights\n\n- TAP, Fri evening\nback Mon night");
    tour.named(key::Named::Escape);

    tour.drag(port, Point::new(port.x + 260.0, port.y + 140.0));
    tour.type_text("Where to stay\n\nAlfama or *Príncipe Real*?");
    tour.named(key::Named::Escape);
    tour.shot("three-notes");

    tour.click(tour.node_center(1));
    tour.hold(Modifiers::COMMAND);
    tour.click(tour.node_center(2));
    tour.hold(Modifiers::empty());
    tour.shot("two-selected");
    tour.chord(Modifiers::COMMAND | Modifiers::SHIFT, "p");
    tour.shot("palette-two-selected");
    tour.named(key::Named::Escape);
    tour.right_click(tour.node_center(2));
    tour.shot("node-menu");
    tour.named(key::Named::Escape);

    tour.click(Point::new(200.0, 800.0));
    tour.shot("deselected");
}

/// The opt-in Obsidian gesture: double-click empty space for a card. A window
/// is never dismissed by a click, so here it works with the setting alone.
fn double_click_to_add() {
    let mut tour = Tour::new("double_click_to_add", first_launch(empty_document));
    tour.app.config.double_click_adds_card = true;
    tour.shot("empty-board-hint");
    tour.double_click(Point::new(720.0, 300.0));
    tour.shot("double-clicked");
    tour.type_text("Made with a double-click");
    tour.named(key::Named::Escape);
    tour.double_click(Point::new(720.0, 600.0));
    tour.type_text("And another");
    tour.named(key::Named::Escape);
    tour.shot("two-notes");

    tour.send(Message::OpenSettingsOverlay);
    tour.shot("settings");
}

/// Writing in a card, a frame per step: what the card and the editor do as
/// lines break, wrap, and outgrow the card — and what changes when editing
/// ends and starts again. Read the sheets with their `.txt` legends: the
/// numbers say which of card, editor box and content fell behind.
/// Every keystroke of a set of texts — prose, Markdown, scripts — checked
/// for a card that hasn't grown to what its editor shows: by the editor's
/// own layout (`editor_lines`), a box short of its lines, or a scroll left
/// over once they fit, both of which auto-size exists to prevent below the
/// ceiling. Typed a character at a time, Return included,
/// as a hand types, in each of a few setups; whatever's caught is written to
/// `report.txt` with a frame of it, and again a frame later. A card off the
/// window's edge is left out: it's edited, and scrolls, where it's on screen.
fn growing_lines() {
    // ← and ↑ are the arrow keys, to break a line that isn't the last.
    let mut texts: Vec<(&str, String)> = [
        ("return mid-line", "first line and more←←←←←←←←\n"),
        ("return on a line above", "one\ntwo\nthree↑\n"),
        ("plain", "Packing\nlist for the trip\n\nand then some more\nx"),
        ("list carried", "Packing list\n\n- passport\ncharger\nsocks\n\nShoes?"),
        ("numbered", "Steps\n1. book\nfly\nland\n\ndone"),
        ("tasks", "- [ ] passport\n- [x] charger\n- [ ] adapter\n\nok"),
        ("headings", "# Trip\n## Lisbon\nbody line\n### Day one\nmore\n"),
        ("quote", "> A quote\n> that goes on\n\nafter"),
        ("code", "```\nfenced code\nline two\n```\nafter"),
        ("inline", "**bold** start\n*italic* line\n`code` here\n~~gone~~\n"),
        ("table", "| a | b |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n"),
        ("wrap then break", "Remember to check whether the museum is closed on Mondays before planning\nthe route\n"),
        ("blank lines", "\n\n\nx\n\n"),
        ("trailing space", "word \nword  \nlast \n"),
        ("cjk", "東京へ行く\n京都も見たい\n北海道\n한국어 문장\n中文句子\n"),
        ("emoji", "🍕 pizza\n🚆 train\n👨‍👩‍👧 family\n🇵🇹\n"),
        ("rtl", "مرحبا بالعالم\nשלום עולם\nmixed עברית text\n"),
        ("accents", "Ünïcödé\nñandú\nØresund\nZażółć gęślą jaźń\n"),
    ]
    .into_iter()
    .map(|(name, text)| (name, text.to_owned()))
    .collect();
    // Lines of every length around where one wraps, each ended by a Return.
    let sentence = "Remember to check whether the museum is closed on Mondays before planning the route";
    texts.push(("wrap sweep", (30..sentence.len()).step_by(3).map(|n| format!("{}\n", &sentence[..n])).collect()));
    // The last: keys a few at a time between frames, as fast typing comes.
    const SETUPS: &[(&str, f32, bool, usize)] = &[
        ("zoom 1", 1.0, false, 1),
        ("snapped", 1.0, true, 1),
        ("zoom 0.55", 0.55, false, 1),
        ("zoom 1.8", 1.8, false, 1),
        ("fast typing", 1.0, false, 3),
    ];

    let mut tour = Tour::new("growing_lines", first_launch(empty_document));
    let mut report = Vec::new();
    let mut caught = 0;
    for &(setup, zoom, snap, per_frame) in SETUPS {
        tour.app.config.snap_to_grid = snap;
        let factor = zoom / tour.app.camera.zoom;
        tour.send(Message::ZoomBy { factor, cursor: Point::new(720.0, 450.0) });
        tour.settle();
        for (name, text) in &texts {
            let at = Point::new(560.0, 200.0);
            tour.right_click(at);
            tour.click(Point::new(at.x + 60.0, at.y + 19.0));
            let mut typed = String::new();
            let chars: Vec<char> = text.chars().collect();
            for keys in chars.chunks(per_frame) {
                let mut events = Vec::new();
                for &c in keys {
                    typed.push(c);
                    let (key, text) = match c {
                        '\n' => (Key::Named(key::Named::Enter), Some("\n".to_owned())),
                        '←' => (Key::Named(key::Named::ArrowLeft), None),
                        '↑' => (Key::Named(key::Named::ArrowUp), None),
                        c => (Key::Character(c.to_string().into()), Some(c.to_string())),
                    };
                    events.extend(tour.key_events(key, text.as_deref()));
                }
                tour.feed(events);
                let Some(index) = tour.app.editing.as_ref().map(|editing| editing.index) else {
                    report.push(format!("{setup} | {name}: not editing after {typed:?}"));
                    break;
                };
                // The editor's own layout: lines it holds, lines its box
                // shows, lines scrolled past. Short of its lines, or scrolled
                // though they fit, below the ceiling, is a card behind.
                let short = |(total, visible, scrolled): (f32, f32, f32)| total > visible + 0.05 || scrolled > 0.05;
                let lines = iced_graphics::text::editor::editor_lines();
                let height = tour.app.nodes[index].height;
                // A card taller than the window is edited where it's on
                // screen (`edit_rect`), and scrolls there, as it should.
                let node = &tour.app.nodes[index];
                let top = tour.app.camera.to_screen(Point::new(node.x, node.y)).y;
                let bottom = tour.app.camera.to_screen(Point::new(node.x, node.y + node.height)).y;
                let on_screen = top >= 0.0 && bottom <= tour.viewport.height;
                if short(lines) && on_screen && height < crate::text_raster::MAX_AUTO_HEIGHT - 1.0 {
                    let before = tour.editing_state();
                    caught += 1;
                    if caught <= 12 {
                        tour.shot(&format!("caught-{caught}"));
                    }
                    tour.redraw();
                    let later = iced_graphics::text::editor::editor_lines();
                    report.push(format!(
                        "{setup} | {name} | after {typed:?}: lines {lines:?}\n    {before}\n    a frame later: lines {later:?}{}  {}",
                        if short(later) { "" } else { " (caught up)" },
                        tour.editing_state()
                    ));
                }
            }
            tour.named(key::Named::Escape);
            // Put away, so the next starts on an empty board.
            tour.named(key::Named::Backspace);
        }
    }
    let summary = format!("{caught} keystrokes left a card short of its editor\n\n{}\n", report.join("\n"));
    std::fs::write(tour.out.join("report.txt"), &summary).expect("the report");
    assert_eq!(caught, 0, "{summary}");
}


fn editing() {
    let mut tour = Tour::new("editing", first_launch(empty_document));

    // A card made the way the hint says: right-click, "Add card".
    let at = Point::new(560.0, 300.0);
    tour.right_click(at);
    tour.click(Point::new(at.x + 60.0, at.y + 19.0));
    let region = Rectangle::new(Point::new(at.x - 200.0, at.y - 130.0), Size::new(400.0, 260.0));

    // Line breaks: a frame after every word and every Return.
    let mut breaks = tour.strip("line-breaks", region);
    tour.frame(&mut breaks, "new note");
    // The list is typed as it is in Obsidian: the marker once, then Return
    // carries it, and Return on the empty item ends the list.
    for step in ["Packing", " list", "\n", "\n", "- passport", "\n", "charger", "\n", "\n", "Shoes?"] {
        tour.type_text(step);
        tour.frame(&mut breaks, &format!("typed {step:?}"));
    }
    tour.named(key::Named::Backspace);
    tour.frame(&mut breaks, "backspace");
    tour.named(key::Named::Escape);
    tour.frame(&mut breaks, "esc: read view");
    std::thread::sleep(UPLOAD_GRACE);
    tour.frame(&mut breaks, "esc + 250 ms");
    tour.save(breaks, 4);

    // Back in, by double-clicking a word; a heading, then out again.
    let mut reenter = tour.strip("re-enter", region);
    let card = tour.node_center(0);
    tour.double_click(Point::new(card.x, card.y - 10.0));
    tour.frame(&mut reenter, "double-click: editing");
    tour.chord(Modifiers::COMMAND, "a");
    tour.type_text("# Trip to Lisbon\n\nA long weekend in May — flights, somewhere to stay in Alfama, and a list of tascas.");
    tour.frame(&mut reenter, "replaced with heading + wrap");
    tour.named(key::Named::Escape);
    tour.frame(&mut reenter, "esc: read view");
    let card = tour.node_center(0);
    tour.double_click(card);
    tour.frame(&mut reenter, "double-click again");
    tour.named(key::Named::Escape);
    tour.save(reenter, 2);

    // A heading, a blank line and a body with bold in it, a word at a time:
    // the styling has to hold on every line as the card widens, and the last
    // frame shows how far the card jumps when the heading renders full size.
    let at = Point::new(1000.0, 680.0);
    tour.right_click(at);
    tour.click(Point::new(at.x + 60.0, at.y + 19.0));
    let mut heading = tour.strip("heading", Rectangle::new(Point::new(at.x - 260.0, at.y - 90.0), Size::new(520.0, 180.0)));
    for key in ["# Trip to Lisbon", "\n", "\n", "Plan", " the", " **long", " weekend**", " in", " May.", " And", " June."] {
        tour.type_text(key);
        tour.frame(&mut heading, &format!("typed {key:?}"));
    }
    tour.named(key::Named::Escape);
    tour.frame(&mut heading, "esc: read view");
    tour.save(heading, 4);
    tour.click(Point::new(1300.0, 850.0));

    // A long sentence a word at a time: grow, then wrap.
    let at = Point::new(980.0, 300.0);
    tour.right_click(at);
    tour.click(Point::new(at.x + 60.0, at.y + 19.0));
    let mut wrap = tour.strip("wrapping", Rectangle::new(Point::new(at.x - 230.0, at.y - 110.0), Size::new(460.0, 220.0)));
    let sentence = "Remember to check whether the museum is closed on Mondays before planning the route";
    for (i, word) in sentence.split(' ').enumerate() {
        tour.type_text(if i == 0 { word.to_owned() } else { format!(" {word}") }.as_str());
        tour.frame(&mut wrap, &format!("+{word:?}"));
    }
    tour.named(key::Named::Escape);
    tour.frame(&mut wrap, "esc: read view");
    tour.save(wrap, 4);

    // Past the auto-size ceiling: the card stops, the editor scrolls.
    let at = Point::new(560.0, 640.0);
    tour.right_click(at);
    tour.click(Point::new(at.x + 60.0, at.y + 19.0));
    let mut tall = tour.strip("overflow", Rectangle::new(Point::new(at.x - 220.0, 0.0), Size::new(440.0, 900.0)));
    for line in 1..=60 {
        tour.type_text(&format!("Line {line} of a long note\n"));
        if line % 10 == 0 {
            tour.frame(&mut tall, &format!("{line} lines"));
        }
    }
    tour.named(key::Named::Escape);
    tour.frame(&mut tall, "esc: read view");
    tour.save(tall, 6);
    tour.shot("board");
}

/// Cards over cards: one dragged across another, then left there. A card's
/// fill has to cover the text of the one beneath it — in the same renderer
/// layer it can't, and both texts showed through each other.
fn overlapping() {
    let mut tour = Tour::new("overlapping", first_launch(canvas_file::scratch_document));
    let dragged = tour.find("**Double-click**");
    let target = tour.find("Hover a card");
    let (from, to) = (tour.node_center(dragged), tour.node_center(target));
    tour.move_to(from);
    tour.press(mouse::Button::Left);
    for step in 1..=10 {
        let t = step as f32 / 10.0;
        tour.move_to(Point::new(from.x + (to.x - from.x) * t, from.y + (to.y - from.y) * t + 8.0));
    }
    tour.shot("dragging-over");
    tour.release(mouse::Button::Left);
    tour.click(Point::new(1300.0, 860.0));
    tour.shot("left-over");
}

/// The settings panel, opened from the palette and scrolled through.
/// The summon row where the desktop keeps the shortcut (Wayland), in each
/// thing the desktop can say. The portal is Linux's, so the states are set
/// by hand: nothing here could ask it.
fn wayland_summon() {
    use super::summon::Portal;
    let mut tour = Tour::new("wayland_summon", first_launch(canvas_file::scratch_document));
    tour.app.summon_suggested = tour.app.config.summon_hotkey.clone();
    tour.chord(Modifiers::COMMAND, ",");
    for (name, portal) in [
        ("asking", Portal::Asking),
        ("bound", Portal::Bound("Ctrl+Alt+T".to_owned())),
        ("unset", Portal::Bound(String::new())),
        ("missing", Portal::Missing),
    ] {
        tour.app.summon_portal = Some(portal);
        tour.shot(name);
    }
}

fn settings() {
    let mut tour = Tour::new("settings", first_launch(canvas_file::scratch_document));
    // By its shortcut, through the board as a keypress reaches it.
    tour.chord(Modifiers::COMMAND, ",");
    tour.shot("general");
    // A changed setting is marked, and a row says what it does once it's
    // focused — here by moving its slider, as a hand would.
    tour.send(Message::Settings(settings::Msg::Slide(settings::Field::OverlayDim, 0.4)));
    tour.shot("general-changed");
    for tab in ["Appearance", "Canvas", "AI", "Advanced"] {
        tour.click_label(tab);
        tour.shot(&tab.to_lowercase());
    }
    // With a provider, the rest of the AI tab — and with "Custom" picked
    // before a URL is typed, which must still show the URL field.
    tour.click_label("AI");
    tour.send(Message::Settings(settings::Msg::PickPreset("Custom".to_owned())));
    tour.shot("ai-custom");
    tour.send(Message::Settings(settings::Msg::PickPreset(settings::PROVIDER_OFF.to_owned())));
    // The theme picker, opened from its row, over the form.
    tour.click_label("Appearance");
    tour.click_label("ThinkBoard Dark");
    tour.named(key::Named::ArrowDown);
    tour.shot("theme-over-form");
    tour.named(key::Named::Escape);
    tour.shot("theme-cancelled");
    tour.named(key::Named::Escape);

    // The same form in the window the tray opens, at the size it opens at
    // and then narrowed until its rows stack.
    tour.resize(Size::new(820.0, 760.0));
    tour.settings_window();
    tour.click_label("General");
    tour.shot("window-general");
    tour.click_label("Advanced");
    tour.shot("window-advanced");
    tour.resize(Size::new(420.0, 760.0));
    tour.click_label("Appearance");
    tour.shot("window-narrow-appearance");
}

/// Trying themes and fonts on: the pickers preview as you move, and Esc puts
/// the board back.
fn pickers() {
    let mut tour = Tour::new("pickers", first_launch(sample_board));
    tour.palette("theme");
    tour.shot("theme-picker");
    for _ in 0..3 {
        tour.named(key::Named::ArrowDown);
    }
    tour.shot("theme-previewing");
    tour.type_text("nord");
    tour.shot("theme-filtered");
    tour.named(key::Named::Escape);
    tour.shot("theme-cancelled");

    tour.palette("font");
    tour.shot("font-picker");
    tour.type_text("georgia");
    tour.shot("font-filtered");
    tour.named(key::Named::Escape);
}

/// Settings from the palette: a choice found by its name and applied, a
/// setting's choices listed with the one in force marked, and a setting set
/// in the form opened at its row.
fn palette_settings() {
    let mut tour = Tour::new("palette_settings", first_launch(sample_board));
    tour.chord(Modifiers::COMMAND | Modifiers::SHIFT, "p");
    tour.type_text("mermaid");
    tour.shot("mermaid");
    tour.named(key::Named::Enter);
    tour.shot("mermaid-applied");
    tour.chord(Modifiers::COMMAND | Modifiers::SHIFT, "p");
    tour.type_text("link");
    tour.shot("link-choices");
    tour.named(key::Named::Escape);
    tour.palette("pan inertia");
    tour.shot("opened-at-its-row");
}

/// Find on board: a query, the next hit, and the way out.
fn find() {
    let mut tour = Tour::new("find", first_launch(sample_board));
    tour.chord(Modifiers::COMMAND, "f");
    tour.shot("find-bar");
    // A word on a few cards of many: those stay, the rest dim, and the one
    // being stepped through is ringed.
    tour.type_text("trip");
    tour.shot("hits");
    tour.named(key::Named::Enter);
    tour.shot("next-hit");
    tour.type_text("zzz");
    tour.shot("no-hits");
    tour.named(key::Named::Escape);
    tour.shot("closed");
    // A click on the board puts it away too — the first click, before any
    // other the board might act on.
    tour.chord(Modifiers::COMMAND, "f");
    tour.type_text("trip");
    tour.click(Point::new(200.0, 820.0));
    assert!(tour.app.search.is_none(), "a click on empty space closes the find bar");
    tour.shot("closed-by-click");
}

/// Links: hovered, selected, its menu — and the board in each link style.
fn links() {
    let mut tour = Tour::new("links", first_launch(sample_board));
    // Close in on the first topic: its card on the left, its links fanning right.
    let root = tour.find("# Trip to Lisbon");
    let factor = 1.0 / tour.app.camera.zoom;
    tour.send(Message::ZoomBy { factor, cursor: Point::new(720.0, 450.0) });
    tour.settle();
    let to_left = Point::new(360.0, 450.0) - tour.node_center(root);
    tour.send(Message::Pan { delta: to_left, track: false });
    tour.settle();
    // The middle of the link to the third card: halfway between its ports.
    let child = tour.find("Pastéis");
    let (a, b) = (&tour.app.nodes[root], &tour.app.nodes[child]);
    let from = tour.app.camera.to_screen(Point::new(a.x + a.width, a.y + a.height / 2.0));
    let to = tour.app.camera.to_screen(Point::new(b.x, b.y + b.height / 2.0));
    let middle = Point::new((from.x + to.x) / 2.0, (from.y + to.y) / 2.0);
    tour.move_to(middle);
    tour.shot("link-hovered");
    tour.click(middle);
    tour.shot("link-selected");
    tour.right_click(middle);
    tour.shot("link-menu");
    // The menu opens at the click: colour row, label field, arrow chips.
    let width = tour.app.node_menu_width();
    let (left, top) = (middle.x + 4.0, middle.y + 4.0);
    tour.click(Point::new(left + width / 2.0, top + 64.0));
    tour.type_text("the plan\n");
    tour.shot("labelled");
    tour.right_click(middle);
    tour.click(Point::new(left + width - 32.0, top + 103.0));
    tour.shot("both-ways");
    tour.right_click(middle);
    tour.click(Point::new(left + 12.0 + 30.0 * 1.0 + 12.0, top + 18.0));
    // Off the link, or its hover highlight stands in for its colour.
    let empty = Point::new(from.x - 40.0, 860.0);
    tour.move_to(empty);
    tour.shot("coloured");
    tour.click(empty);
    for style in ["mermaid", "square"] {
        tour.app.config.link_style = style.parse().expect("a link style");
        tour.app.cache.clear();
        tour.shot(&format!("style-{style}"));
    }
    // Square links with triangle tips: the diagram look the two make together.
    tour.app.config.arrow_tip = "triangle".to_owned();
    tour.app.cache.clear();
    tour.shot("tips-triangle");
    // Hovered, on its curve: the line drawn into a big head is cut short, and
    // has to stay on the ring drawn under it all the way along.
    tour.app.config.link_style = "obsidian".to_owned();
    tour.app.cache.clear();
    tour.move_to(middle);
    tour.shot("tips-triangle-hovered");
}

/// Grouping: three cards swept up with a marquee, framed, named, moved.
fn groups() {
    let mut tour = Tour::new("groups", first_launch(sample_board));
    let factor = 0.9 / tour.app.camera.zoom;
    tour.send(Message::ZoomBy { factor, cursor: Point::new(720.0, 450.0) });
    tour.settle();
    // A marquee around the first topic's first three cards.
    let (first, third) = (&tour.app.nodes[1], &tour.app.nodes[3]);
    let top_left = tour.app.camera.to_screen(Point::new(first.x - 30.0, first.y - 30.0));
    let bottom_right = tour.app.camera.to_screen(Point::new(third.x + third.width + 30.0, third.y + third.height + 30.0));
    tour.drag(top_left, bottom_right);
    tour.shot("marquee-selected");
    tour.palette("group");
    tour.shot("group-naming");
    // Return ends a caption, as Enter saves a group's name in Obsidian.
    tour.type_text("Logistics\n");
    let frame = tour.app.nodes.len() - 1;
    assert_eq!(tour.app.nodes[frame].label(), Some("Logistics"), "one line, named");
    assert!(tour.app.editing.is_none(), "Return ended the edit");
    tour.shot("group-named");
    tour.click(Point::new(40.0, 860.0));
    tour.shot("deselected");
}

/// Copying a chain out: ⌥-click selects a card and what leads into it, the
/// palette offers the copies, and ⌥⌘C copies the chain of the card selected
/// without selecting it, sweeping it once to show what went.
fn copying_a_chain() {
    let board = |_: &ColorTheme| {
        use thinkboard_core::fixtures::{edge, node};
        let card = |id: &str, text: &str, x: f32, y: f32| CanvasNode {
            text: Some(text.to_owned()),
            x,
            y,
            width: 220.0,
            height: 70.0,
            ..node(id)
        };
        let mut issue = CanvasNode { kind: "link".to_owned(), text: None, x: -320.0, y: 0.0, width: 220.0, height: 70.0, ..node("issue") };
        issue.extra.insert("url".to_owned(), serde_json::json!("https://example.com/issues/412"));
        let mut ruled_out = edge("symptom", "skew");
        ruled_out.set_label("ruled out");
        CanvasDocument {
            nodes: vec![
                issue,
                card("symptom", "Login fails after the **token refresh**", 0.0, 0.0),
                card("skew", "Clock skew\n\nBoth servers are NTP-synced.", 320.0, 0.0),
                card("cache", "The token cache is shared between tabs", 640.0, 0.0),
                card("aside", "Release notes for 2.3", 320.0, 220.0),
            ],
            edges: vec![edge("issue", "symptom"), ruled_out, edge("skew", "cache"), edge("aside", "cache")],
            extra: serde_json::Map::new(),
        }
    };
    let mut tour = Tour::new("copying_a_chain", first_launch(board));
    tour.chord(Modifiers::COMMAND, "0");
    tour.shot("board");

    // ⌥-click the last card: it and everything leading into it.
    let cache = tour.find("The token cache");
    tour.hold(Modifiers::ALT);
    tour.click(tour.node_center(cache));
    tour.hold(Modifiers::empty());
    assert_eq!(tour.app.selected.len(), 5, "the chain, and the card beside it that leads in too");
    tour.shot("chain-selected");

    // The copies, as the palette offers them, for the card alone.
    tour.click(Point::new(40.0, 860.0));
    tour.click(tour.node_center(cache));
    assert_eq!(tour.app.selected, vec![cache]);
    tour.chord(Modifiers::COMMAND | Modifiers::SHIFT, "p");
    tour.type_text("copy");
    tour.shot("palette");
    tour.named(key::Named::Escape);

    // ⌥⌘C on the card alone copies its chain.
    tour.chord(Modifiers::COMMAND | Modifiers::ALT, "c");
    assert_eq!(tour.app.selected, vec![cache], "copied without selecting it");
    let copied = super::clipboard::read_text().expect("copied");
    assert!(copied.starts_with("- https://example.com/issues/412\n- Login fails"), "{copied}");
    assert!(copied.contains("\n- → ruled out: Clock skew\n"), "{copied}");
    // And sweeps it once, which a settled shot would be past.
    let mut strip = tour.strip("sweep", Rectangle::new(Point::ORIGIN, Size::new(1440.0, 900.0)));
    tour.send(Message::Copy { chain: true, mermaid: false });
    tour.film(&mut strip, "copied");
    tour.save(strip, 4);
}

/// A Mermaid flowchart, as an AI tool writes one, pasted onto a board: the
/// cards and links it draws, its subgraph a group around its cards.
fn pasting_a_flowchart() {
    let board = |_: &ColorTheme| CanvasDocument { nodes: Vec::new(), edges: Vec::new(), extra: serde_json::Map::new() };
    let mut tour = Tour::new("pasting_a_flowchart", first_launch(board));
    let chart = "```mermaid\n\
                 flowchart LR\n    \
                 bug[\"Login fails after the **token refresh**\"] -->|ruled out| skew{Clock skew?}\n    \
                 skew -- no --> cache\n    \
                 subgraph next [To try next]\n        \
                 cache[Shared token cache] --> tabs[\"One tab at a time<br>then two\"]\n        \
                 cache --> logs([Read the refresh logs])\n    \
                 end\n    \
                 tabs & logs ==> fix((Fix))\n    \
                 style fix fill:#44cf6e\n\
                 ```";
    *super::clipboard::system::held() = Some(super::clipboard::Clip::Text(chart.to_owned()));
    tour.move_to(Point::new(720.0, 450.0));
    tour.chord(Modifiers::COMMAND, "v");
    assert_eq!(tour.app.nodes.len(), 7, "six cards and their group");
    tour.chord(Modifiers::COMMAND, "0");
    tour.shot("pasted");
    *super::clipboard::system::held() = None;
}

/// The vault browser over a vault made for it: boards in folders, one hidden.
fn vault() {
    let root = std::env::temp_dir().join(format!("thinkboard-tour-vault-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for path in [
        "Trips/Lisbon.canvas", "Trips/Japan 2027.canvas", "Work/Q4 plan.canvas", "Work/Hiring.canvas",
        "Home/Renovation.canvas", "Reading.canvas", ".obsidian/workspace.canvas",
    ] {
        let file = root.join(path);
        std::fs::create_dir_all(file.parent().expect("a folder")).expect("vault folder");
        std::fs::write(&file, r#"{"nodes":[],"edges":[]}"#).expect("a board");
    }
    let mut tour = Tour::new("vault", first_launch(sample_board));
    tour.app.config.vault = root.display().to_string();
    tour.chord(Modifiers::COMMAND, "o");
    tour.shot("browser");
    tour.type_text("trip");
    tour.shot("filtered");
    // Two boards opened, then the palette: the one before is listed first,
    // above the commands, and a board's name finds the others.
    tour.named(key::Named::Enter);
    tour.chord(Modifiers::COMMAND, "o");
    tour.type_text("q4");
    tour.named(key::Named::Enter);
    tour.chord(Modifiers::COMMAND, "k");
    tour.shot("palette-recent");
    tour.type_text("reno");
    tour.shot("palette-found");
    tour.named(key::Named::Escape);
    tour.chord(Modifiers::COMMAND, "k");
    tour.type_text("theme");
    tour.shot("palette-no-board-matches");
    tour.named(key::Named::Escape);
    let _ = std::fs::remove_dir_all(&root);
}

/// Back and forward through the boards visited: ⌘ held brings up the strip,
/// [ moves along it, and letting ⌘ go lands on the board — where it was left.
/// A tap goes straight there, with nothing on screen.
fn switcher() {
    let root = std::env::temp_dir().join(format!("thinkboard-tour-switcher-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("a vault");
    let theme = ColorTheme::default();
    for (name, board) in [
        ("Lisbon trip", trip_board(&theme)),
        ("Everything", sample_board(&theme)),
        ("Theme sampler", theme_sampler(&theme)),
    ] {
        board.save(&root.join(format!("{name}.canvas"))).expect("a board");
    }
    let mut tour = Tour::new("switcher", file_launch(&root.join("Lisbon trip.canvas")));
    tour.app.config.vault = root.display().to_string();
    // Zoomed in on part of it, which is how it should be found again.
    tour.wheel(Point::new(400.0, 450.0), 3.0);
    tour.shot("trip-zoomed-in");
    for name in ["everything", "sampler"] {
        tour.chord(Modifiers::COMMAND, "k");
        tour.type_text(name);
        tour.named(key::Named::Enter);
    }
    tour.shot("on-the-sampler");
    // The board times the hold; the frame it asked for is the shot's.
    tour.hold(Modifiers::COMMAND);
    tour.wait(board::SHOW_SWITCHER_AFTER);
    tour.shot("held");
    tour.key(Key::Character("[".into()), None);
    tour.shot("held-back-one");
    tour.key(Key::Character("[".into()), None);
    tour.shot("held-back-two");
    tour.hold(Modifiers::empty());
    tour.shot("let-go-on-the-trip");
    tour.chord(Modifiers::COMMAND, "]");
    tour.shot("tapped-forward");
    // Small enough that not every board fits beside the others.
    tour.resize(Size::new(420.0, 700.0));
    tour.hold(Modifiers::COMMAND);
    tour.key(Key::Character("]".into()), None);
    tour.wait(board::SHOW_SWITCHER_AFTER);
    tour.shot("held-narrow");
    // A chord made after hesitating on ⌘ still does what it does, and puts
    // the strip away.
    tour.key(Key::Character("=".into()), None);
    tour.shot("zoomed-in-instead");
    tour.hold(Modifiers::empty());
    let _ = std::fs::remove_dir_all(&root);
}

/// A larger board from far out to close in, then panned off into nothing.
fn big_board() {
    let mut tour = Tour::new("big_board", first_launch(sample_board));
    tour.shot("fitted");
    // The clusters' links with triangle tips: big heads in short gaps.
    tour.app.config.arrow_tip = "triangle".to_owned();
    tour.app.cache.clear();
    tour.shot("fitted-triangle");
    tour.app.config.arrow_tip = "chevron".to_owned();
    tour.app.cache.clear();
    let center = Point::new(720.0, 450.0);
    for step in 1..=3 {
        tour.wheel(center, 3.0);
        tour.shot(&format!("zoom-in-{step}"));
    }
    for _ in 0..12 {
        tour.swipe(center, -400.0, 0.0);
    }
    tour.shot("panned-away");
}

/// The overlay, the way the app is meant to be met: summoned over the
/// desktop, dismissed with Esc and with a click on empty space, summoned again.
fn overlay() {
    let mut tour = Tour::new("overlay", overlay_launch(canvas_file::scratch_document));
    tour.shot("summoned");
    // Slowed, so a strip catches the frames in between: at full speed the
    // whole exit is over between two of them.
    tour.app.config.animation_scale = 4.0;
    let everything = Rectangle::new(Point::ORIGIN, VIEWPORT);
    let mut exit = tour.strip("dismissed-with-esc", everything);
    // What the board publishes for Esc in the overlay; sent rather than typed,
    // since a keystroke settles and would play the whole exit out unseen.
    tour.send(Message::Exit);
    tour.film(&mut exit, "esc");
    tour.save(exit, 3);
    let mut summon = tour.strip("summoned-again", everything);
    tour.send(Message::ToggleOverlay);
    tour.film(&mut summon, "summon");
    tour.save(summon, 3);
    tour.app.config.animation_scale = 1.0;
    tour.click(Point::new(1380.0, 860.0));
    tour.shot("clicked-away");
}

/// Every built-in theme on one board, each chosen the way a person chooses
/// one: the palette, the picker, its name, Return.
fn themes() {
    let mut tour = Tour::new("themes", first_launch(theme_sampler));
    let mut sheet = tour.strip("every-theme", Rectangle::new(Point::ORIGIN, VIEWPORT));
    tour.frame(&mut sheet, "built-in default");
    for name in [
        "ThinkBoard Dark", "Catppuccin Mocha", "Dracula", "Gruvbox Dark", "Monokai",
        "Nord", "One Dark", "Rosé Pine", "Solarized Dark", "Tokyo Night",
    ] {
        tour.palette("theme");
        tour.type_text(name);
        tour.named(key::Named::Enter);
        tour.frame(&mut sheet, name);
    }
    tour.save(sheet, 2);

    // A vault's own themes, every one installed, not only Obsidian's: listed
    // in a section of their own, and previewed as the highlight passes.
    let vault = std::env::temp_dir().join(format!("thinkboard-tour-vault-themes-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&vault);
    for (name, background, card, text, accent) in [
        ("Forest", "#16241c", "#1f3327", "#d8e6dc", "#7cc49a"),
        ("Plum", "#22182a", "#2f2238", "#e6dcec", "#c59ae0"),
        ("Slate", "#1c2128", "#262d36", "#dde3ea", "#79a7d8"),
    ] {
        let folder = vault.join(".obsidian/themes").join(name);
        std::fs::create_dir_all(&folder).expect("a theme's folder");
        let css = format!(
            ".theme-dark {{ --background-primary: {background}; --background-secondary: {card}; --text-normal: {text}; --interactive-accent: {accent}; }}"
        );
        std::fs::write(folder.join("theme.css"), css).expect("a theme");
    }
    std::fs::write(vault.join(".obsidian/appearance.json"), r#"{"cssTheme": "Slate"}"#).expect("Obsidian's choice");
    tour.app.config.vault = vault.to_string_lossy().into_owned();
    tour.app.config.theme.clear();
    let _ = tour.app.config.adopt_vault_theme();
    if let Some(stream) = task::into_stream(tour.app.apply_theme_css()) {
        tour.tasks.push(stream);
    }
    tour.palette("theme");
    tour.settle_until(|app| app.theme_picker.as_ref().is_some_and(|picker| picker.vault_read()));
    tour.shot("vault-themes");
    tour.named(key::Named::ArrowDown);
    tour.settle();
    tour.shot("vault-theme-previewed");
    tour.named(key::Named::Enter);
    tour.settle();
    tour.shot("vault-theme-chosen");
    let _ = std::fs::remove_dir_all(&vault);
}

/// Obsidian's embeds and wikilinks, from a vault on disk: a daily note in its
/// own folder, sized as Obsidian left it (so it scrolls); a section; a note
/// embedding a note; one that isn't there yet; plain links. Then an embed
/// typed into a new card, which grows to it once the note's read, and the
/// missing one made.
fn embeds() {
    use thinkboard_core::fixtures::node;
    let dir = std::env::temp_dir().join(format!("thinkboard-tour-embeds-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("Daily")).expect("a vault");
    let write = |path: &str, text: &str| std::fs::write(dir.join(path), text).expect("a note");
    write(
        "Daily/2026-12-10.md",
        "---\ntags: daily\n---\n# Thursday\n\n- [x] call Ana about the flat\n- [ ] book the 28 tram tour\n- [ ] pack the adapter\n\n> Pastéis at Manteigaria, not Belém — shorter queue.\n\nEvening: fado in Alfama, booked for 21:30.",
    );
    write(
        "Plans.md",
        "# Trip plans\n\n## Lisbon\n\nThree nights in **Alfama**, close to the tram.\n\n| Day | Where |\n|---|---|\n| Fri | Belém |\n| Sat | Sintra |\n\n## Porto\n\nTwo nights by the river; port tasting in Gaia.",
    );
    write("Inbox.md", "Things to sort before Friday:\n\n![[Plans#Porto]]");
    let card = |id: &str, text: &str, (x, y, w, h): (f32, f32, f32, f32)| CanvasNode {
        text: Some(text.to_owned()),
        x,
        y,
        width: w,
        height: h,
        ..node(id)
    };
    let board = CanvasDocument {
        nodes: vec![
            card("today", "**Today**\n\n![[2026-12-10]]", (0.0, 0.0, 360.0, 220.0)),
            card("lisbon", "From the plan:\n\n![[Plans#Lisbon]]", (420.0, 0.0, 360.0, 300.0)),
            card("inbox", "![[Inbox]]", (840.0, 0.0, 320.0, 220.0)),
            card("tomorrow", "![[2026-12-11]]", (840.0, 260.0, 320.0, 70.0)),
            card("links", "See [[Plans]], [[Plans#Porto|the Porto part]] and [[Packing]].", (420.0, 360.0, 360.0, 80.0)),
            CanvasNode {
                kind: "file".to_owned(),
                text: None,
                file: Some("Inbox.md".to_owned()),
                x: 840.0,
                y: 380.0,
                width: 320.0,
                height: 160.0,
                ..node("inbox-card")
            },
        ],
        edges: Vec::new(),
        extra: serde_json::Map::new(),
    };
    let path = dir.join("Trip.canvas");
    board.save(&path).expect("the board");

    let mut tour = Tour::new("embeds", file_launch(&path));
    tour.app.base_path = dir.clone();
    tour.settle_until(|app| app.embeds.notes.lookup("2026-12-10").is_some());
    tour.shot("open");

    // Scrolled, as a card shorter than its note is.
    let today = tour.find("**Today**");
    tour.swipe(tour.node_center(today), 0.0, -120.0);
    tour.shot("scrolled");

    // A wikilink followed: selected first, as any card's link is, then
    // clicked — written down rather than opened, under test.
    let links = tour.find("See [[Plans]]");
    tour.hand_click(tour.node_center(links));
    let node = tour.app.nodes[links].clone();
    let text = text_raster::CardText::new(node.text.as_deref().expect("text"), &tour.app.embeds.notes);
    let wrap = text_raster::card_text_wrap(node.width);
    let word = text_raster::with_markdown_layout(text, node.width, node.height, wrap, FONT_SIZE, tour.app.theme, tour.app.config.center_card_text, |runs| {
        let run = runs.iter().find(|run| run.link == Some(text_raster::Link::Note("Plans".to_owned()))).expect("the link");
        Point::new(node.x + run.x + run.width / 2.0, node.y + run.y + run.size / 2.0)
    });
    tour.move_to(tour.app.camera.to_screen(word));
    tour.shot("link-hovered");
    tour.hand_click(tour.app.camera.to_screen(word));
    let opened = crate::platform::OPENED.lock().expect("what was opened").clone();
    assert!(opened.iter().any(|target| target == dir.join("Plans.md").as_os_str()), "{opened:?}");

    // The plan's Lisbon section, edited where the card shows it: room held
    // for its editor, which shows the section's source, and written into
    // the plan when the edit ends.
    let lisbon = tour.find("From the plan");
    let in_embed = {
        let app = &tour.app;
        let node = &app.nodes[lisbon];
        let frame = board::text_frame(arrange::node_world_rect(node), None, 1.0);
        let wrap = text_raster::card_text_wrap(node.width);
        let blocks = text_raster::markdown_embeds(app.laid_text(node), frame.width, frame.height, wrap, FONT_SIZE, app.theme, app.config.center_card_text);
        let (_, block) = blocks.first().copied().expect("the embed");
        app.camera.to_screen(Point::new(frame.x + block.x + 60.0, frame.y + block.y + 30.0))
    };
    tour.double_click(in_embed);
    tour.chord(Modifiers::COMMAND, "a");
    tour.key(Key::Named(key::Named::ArrowDown), None);
    tour.type_text("\n\nAnd the **15** out to Belém.");
    tour.shot("editing-an-embed");
    tour.named(key::Named::Escape);
    tour.settle_until(|app| app.embeds.notes.lookup("Plans").flatten().is_some_and(|note| note.text.contains("the **15**")));
    tour.shot("embed-edited");
    assert!(std::fs::read_to_string(dir.join("Plans.md")).expect("the plan").contains("And the **15** out to Belém."));

    // A note card, edited over its body.
    let inbox = tour.app.nodes.iter().position(|n| n.id == "inbox-card").expect("the note card");
    tour.double_click(tour.node_center(inbox));
    tour.shot("editing-a-note-card");
    tour.named(key::Named::Escape);

    // A new card, an embed typed into it: a link while it's read, then the
    // note, with the card grown to it.
    tour.app.config.double_click_adds_card = true;
    tour.double_click(Point::new(300.0, 640.0));
    tour.type_text("![[Plans#Porto]]");
    tour.named(key::Named::Escape);
    // Grown past the one line its link took, to its section: a heading and
    // a line.
    tour.settle_until(|app| app.nodes.iter().any(|n| n.text.as_deref() == Some("![[Plans#Porto]]") && n.height > 80.0));
    tour.shot("typed");

    // Tomorrow's note made: the missing one fills in when it's summoned again.
    write("2026-12-11.md", "# Friday\n\nTrain to Porto at 9:05.");
    tour.send(Message::NotesChanged);
    tour.settle_until(|app| app.embeds.notes.lookup("2026-12-11").flatten().is_some());
    tour.shot("made");

    // A note from the vault, by the palette: its notes newest first, then
    // the one typed for, put on the board as a note card.
    tour.chord(Modifiers::COMMAND, "k");
    tour.type_text("add note");
    tour.named(key::Named::Enter);
    tour.settle_until(|app| app.note_picker_notes().is_some());
    tour.shot("note-picker");
    tour.type_text("plans");
    tour.shot("note-picker-searched");
    tour.named(key::Named::Enter);
    tour.settle_until(|app| app.nodes.iter().any(|n| n.file.as_deref() == Some("Plans.md")));
    tour.shot("note-added");
    let _ = std::fs::remove_dir_all(&dir);
}

/// What a card can be besides text: an image, an embedded note, an
/// attachment, a web link — from a vault made for them.
fn card_kinds() {
    let dir = std::env::temp_dir().join(format!("thinkboard-tour-kinds-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a folder for the files");
    // A picture to show: a sky, a sea, a sun.
    let image = ::image::RgbaImage::from_fn(480, 300, |x, y| {
        let (fx, fy) = (x as f32 / 480.0, y as f32 / 300.0);
        if (fx - 0.72).hypot((fy - 0.32) * 0.62) < 0.08 {
            ::image::Rgba([255, 214, 120, 255])
        } else if fy > 0.62 {
            ::image::Rgba([(30.0 + 40.0 * fy) as u8, (90.0 + 30.0 * fy) as u8, (140.0 + 20.0 * fy) as u8, 255])
        } else {
            ::image::Rgba([(250.0 - 90.0 * fy) as u8, (170.0 + 30.0 * fy) as u8, (150.0 + 90.0 * fy) as u8, 255])
        }
    });
    image.save(dir.join("Sunset.png")).expect("the picture");
    std::fs::write(dir.join("Meeting notes.md"), "# Meeting notes\n\nAgreed to ship the **sync** rewrite first.\n\n- Ana: migration plan\n- Bo: load tests\n").expect("a note");
    std::fs::write(dir.join("Quarterly report.pdf"), "%PDF-1.4\n").expect("an attachment");

    let document = |_: &ColorTheme| {
        use thinkboard_core::fixtures::node;
        let file = |id: &str, path: &str, (x, y, w, h): (f32, f32, f32, f32)| CanvasNode {
            kind: "file".to_owned(),
            text: None,
            file: Some(path.to_owned()),
            x,
            y,
            width: w,
            height: h,
            ..node(id)
        };
        let mut link = CanvasNode { kind: "link".to_owned(), text: None, x: 520.0, y: 300.0, width: 320.0, height: 90.0, ..node("link") };
        link.extra.insert("url".to_owned(), serde_json::Value::String("https://www.rust-lang.org/learn".to_owned()));
        let nodes = vec![
            file("image", "Sunset.png", (0.0, 0.0, 400.0, 250.0)),
            file("note", "Meeting notes.md", (520.0, 0.0, 320.0, 240.0)),
            file("pdf", "Quarterly report.pdf", (0.0, 320.0, 400.0, 70.0)),
            link,
            CanvasNode { text: Some("A plain **text** card, for comparison.".to_owned()), x: 0.0, y: 450.0, width: 400.0, height: 70.0, ..node("text") },
        ];
        CanvasDocument { nodes, edges: Vec::new(), extra: serde_json::Map::new() }
    };
    let mut tour = Tour::new("card_kinds", launch(document, true, dir.clone()));
    tour.shot("kinds");
    let note = tour.app.nodes.iter().position(|n| n.id == "note").expect("the note");
    tour.move_to(tour.node_center(note));
    tour.shot("note-hovered");
    let image = tour.app.nodes.iter().position(|n| n.id == "image").expect("the image");
    tour.click(tour.node_center(image));
    tour.shot("image-selected");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Pictures decoded at the size they're shown at: four large ones fitted to
/// the window, each a few halvings down; one zoomed in on until it fills the
/// window, decoded again at full size; further in, the others far off screen
/// and back to their thumbnails; and straight back out, filmed, each card
/// coming on drawn from its thumbnail, not empty. Each shot's notes say what each
/// card holds. The rings are fine enough that a level too small for its card
/// shows as mush.
fn photos() {
    let dir = std::env::temp_dir().join(format!("thinkboard-tour-photos-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a folder for the pictures");
    let tints = [[230, 120, 90], [90, 170, 220], [140, 200, 120], [220, 190, 90]];
    for (n, tint) in tints.iter().enumerate() {
        let picture = ::image::RgbImage::from_fn(2400, 1600, |x, y| {
            let ring = (((x as f32 - 1200.0).hypot(y as f32 - 800.0) / 6.0) as u32).is_multiple_of(2);
            if ring { ::image::Rgb(*tint) } else { ::image::Rgb([20, 24, 30]) }
        });
        picture.save(dir.join(format!("photo-{n}.png"))).expect("a picture");
    }
    let document = |_: &ColorTheme| {
        let card = |n: usize| CanvasNode {
            kind: "file".to_owned(),
            text: None,
            file: Some(format!("photo-{n}.png")),
            x: (n % 2) as f32 * 660.0,
            y: (n / 2) as f32 * 460.0,
            width: 600.0,
            height: 400.0,
            ..thinkboard_core::fixtures::node(&format!("photo-{n}"))
        };
        CanvasDocument { nodes: (0..4).map(card).collect(), edges: Vec::new(), extra: serde_json::Map::new() }
    };
    let mut tour = Tour::new("photos", launch(document, true, dir.clone()));
    let levels = |tour: &Tour| {
        let steps: Vec<String> = (0..4)
            .map(|n| {
                let id = format!("photo-{n}");
                match tour.app.images.step_of(&id) {
                    Some(step) => format!("{id} 1/{}", 1 << step),
                    None if tour.app.images.handles.contains_key(&id) => format!("{id} thumbnail"),
                    None => format!("{id} none"),
                }
            })
            .collect();
        format!("zoom {:.2}: {}", tour.app.camera.zoom, steps.join(", "))
    };
    tour.send(Message::FitBoard);
    tour.settle();
    tour.shot("fitted");
    tour.note(&levels(&tour));
    // Zoomed in until the first fills the window, its neighbours off it.
    let middle = Point::new(tour.viewport.width / 2.0, tour.viewport.height / 2.0);
    tour.send(Message::Pan { delta: middle - tour.node_center(0), track: false });
    tour.send(Message::EndPan);
    let factor = 1300.0 / 600.0 / tour.app.camera.zoom;
    tour.send(Message::ZoomBy { factor, cursor: middle });
    tour.settle();
    tour.shot("filling-the-window");
    tour.note(&levels(&tour));
    // Further in, the others far off screen: back to their thumbnails.
    let fitted = tour.app.camera.zoom / factor;
    tour.send(Message::ZoomBy { factor: 4.0, cursor: middle });
    tour.settle();
    tour.note(&levels(&tour));
    // And straight back out, filmed as it zooms: each card comes on drawn
    // from its thumbnail, sharpening as its level lands — never empty.
    let mut back = tour.strip("zooming-back-out", Rectangle::new(Point::ORIGIN, tour.viewport));
    tour.send(Message::ZoomBy { factor: fitted / tour.app.camera.zoom, cursor: middle });
    tour.film(&mut back, "zooming out");
    tour.save(back, 4);
    tour.settle();
    tour.shot("back-out");
    tour.note(&levels(&tour));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Tidying a board: a messy tree laid out with one command, a card dragged
/// with snap to grid on, and one resized by its corner.
/// Auto-layout of a trip whose last day has no plans yet: that day stays
/// last, across and down, rather than sorting in among the days with plans.
fn laying_out_a_trip() {
    let trip = |_: &ColorTheme| {
        use thinkboard_core::fixtures::{edge, node};
        let card = |id: &str, text: &str, x: f32, y: f32| CanvasNode {
            text: Some(text.to_owned()),
            x,
            y,
            width: 160.0,
            height: 50.0,
            ..node(id)
        };
        let mut nodes = vec![card("trip", "Lisbon trip", 0.0, 0.0)];
        let mut edges = Vec::new();
        let plans = [["Alfama", "Fado night", "Tram 28"], ["Sintra", "Pena Palace", "Cabo da Roca"], ["Belém", "Pastéis", "LX Factory"]];
        for (day, plans) in plans.iter().enumerate() {
            let id = format!("day{}", day + 1);
            // Scattered, as cards are before they're laid out.
            nodes.push(card(&id, &format!("Day {}", day + 1), 420.0 - day as f32 * 260.0, 140.0 + day as f32 * 90.0));
            edges.push(edge("trip", &id));
            for (n, plan) in plans.iter().enumerate() {
                let plan_id = format!("{id}-{n}");
                nodes.push(card(&plan_id, plan, -300.0 + (day * 3 + n) as f32 * 120.0, 420.0 + (n % 2) as f32 * 80.0));
                edges.push(edge(&id, &plan_id));
            }
        }
        nodes.push(card("day4", "Day 4", 600.0, -120.0));
        edges.push(edge("trip", "day4"));
        CanvasDocument { nodes, edges, extra: serde_json::Map::new() }
    };
    let mut tour = Tour::new("laying_out_a_trip", first_launch(trip));
    for (name, label) in [("across", "Auto-layout \u{2192}"), ("down", "\u{2193}")] {
        // Fitted first, so the marquee takes every card: one left off
        // screen by the last layout would be left out of this one.
        tour.chord(Modifiers::COMMAND, "0");
        tour.drag(Point::new(12.0, 12.0), Point::new(1428.0, 888.0));
        let day4 = tour.find("Day 4");
        tour.right_click(tour.node_center(day4));
        tour.click_label(label);
        tour.chord(Modifiers::COMMAND, "0");
        tour.shot(name);
    }
}

/// Auto-layout over a group: a marquee takes the group's cards but not its
/// frame, and the group is laid out whole, its inside as it was; then its own
/// cards, selected alone, are laid out inside it, and it grows to hold them.
fn laying_out_a_group() {
    let board = |_: &ColorTheme| {
        use thinkboard_core::fixtures::{edge, node};
        let card = |id: &str, text: &str, x: f32, y: f32| CanvasNode {
            text: Some(text.to_owned()),
            x,
            y,
            width: 160.0,
            height: 50.0,
            ..node(id)
        };
        let mut packing = CanvasNode {
            kind: "group".to_owned(),
            text: None,
            x: 300.0,
            y: 300.0,
            width: 460.0,
            height: 300.0,
            ..node("packing")
        };
        packing.set_label("Packing");
        CanvasDocument {
            nodes: vec![
                packing,
                card("porto", "Weekend in Porto", 0.0, 0.0),
                // Inside the group, scattered.
                card("passport", "Passport", 330.0, 360.0),
                card("charger", "Charger", 570.0, 420.0),
                card("jacket", "Rain jacket", 380.0, 520.0),
                card("train", "Book the train", -420.0, 520.0),
                card("hotel", "Pick a hotel", 900.0, -220.0),
                card("forecast", "Check the forecast", -160.0, 820.0),
            ],
            edges: vec![
                edge("porto", "train"),
                edge("porto", "hotel"),
                edge("porto", "passport"),
                edge("passport", "charger"),
                edge("charger", "jacket"),
                edge("jacket", "forecast"),
            ],
            extra: serde_json::Map::new(),
        }
    };
    let mut tour = Tour::new("laying_out_a_group", first_launch(board));
    tour.chord(Modifiers::COMMAND, "0");
    tour.shot("before");
    // Every card, and the group with its three, which it covers whole.
    tour.drag(Point::new(12.0, 12.0), Point::new(1428.0, 888.0));
    assert!(tour.app.selected.contains(&0), "the group the marquee covers");
    assert_eq!(tour.app.selected.len(), 8, "with every card");
    let porto = tour.find("Weekend");
    tour.right_click(tour.node_center(porto));
    tour.click_label("Auto-layout \u{2192}");
    tour.chord(Modifiers::COMMAND, "0");
    tour.shot("across");
    let frame = 0;
    for id in ["passport", "charger", "jacket"] {
        let card = tour.app.nodes.iter().position(|n| n.id == id).expect("a card in the group");
        assert!(model::centre_within(&tour.app.nodes[card], &tour.app.nodes[frame]), "{id} is still in the group");
    }

    // The second step: the group's own cards, laid out inside it — swept up
    // by a marquee drawn inside the group, below its header, which takes
    // the cards and leaves the group.
    tour.click(Point::new(40.0, 860.0));
    assert!(tour.app.selected.is_empty(), "a click on the board deselects");
    let cards = ["Passport", "Charger", "Rain jacket"].map(|text| tour.find(text));
    let group = tour.app.nodes[frame].clone();
    let camera = tour.app.camera;
    let inside = |x: f32, y: f32| camera.to_screen(Point::new(x, y));
    tour.drag(
        inside(group.x + 6.0, group.y + 40.0),
        inside(group.x + group.width - 6.0, group.y + group.height - 6.0),
    );
    let mut selected = tour.app.selected.clone();
    selected.sort_unstable();
    let mut expected = cards.to_vec();
    expected.sort_unstable();
    assert_eq!(selected, expected, "the group's three cards, not the group");
    tour.right_click(tour.node_center(cards[1]));
    tour.click_label("\u{2193}");
    tour.chord(Modifiers::COMMAND, "0");
    tour.shot("inside-down");
}

fn arranging() {
    let messy = |_: &ColorTheme| {
        use thinkboard_core::fixtures::{edge, node};
        let card = |id: &str, text: &str, x: f32, y: f32| CanvasNode {
            text: Some(text.to_owned()),
            x,
            y,
            width: 200.0,
            height: 60.0,
            ..node(id)
        };
        CanvasDocument {
            nodes: vec![
                card("a", "Launch plan", 300.0, 260.0),
                card("b", "Marketing", -120.0, 40.0),
                card("c", "Engineering", 620.0, -80.0),
                card("d", "Landing page", 80.0, 420.0),
                card("e", "Press kit", 520.0, 460.0),
                card("f", "Release build", 900.0, 220.0),
            ],
            edges: vec![edge("a", "b"), edge("a", "c"), edge("b", "d"), edge("b", "e"), edge("c", "f")],
            extra: serde_json::Map::new(),
        }
    };
    let mut tour = Tour::new("arranging", first_launch(messy));
    tour.shot("messy");
    tour.drag(Point::new(12.0, 12.0), Point::new(1428.0, 888.0));
    tour.shot("all-selected");
    tour.palette("auto-layout sel");
    tour.shot("laid-out");

    // Snap to grid, from the board's menu.
    tour.click(Point::new(12.0, 888.0));
    let at = Point::new(120.0, 120.0);
    tour.right_click(at);
    tour.click(Point::new(at.x + 60.0, at.y + 4.0 + 93.0));
    // A toggle leaves the menu up, showing its tick; Esc puts it away (a
    // click would only close it, and start no drag).
    tour.named(key::Named::Escape);
    let first = tour.find("Launch plan");
    let from = tour.node_center(first);
    tour.move_to(from);
    tour.press(mouse::Button::Left);
    for step in 1..=8 {
        tour.move_to(Point::new(from.x + step as f32 * 9.0, from.y + step as f32 * 7.0));
    }
    tour.shot("dragging-on-the-grid");
    tour.release(mouse::Button::Left);

    // A card's corner, dragged out.
    let card = &tour.app.nodes[first];
    let corner = tour.app.camera.to_screen(Point::new(card.x + card.width - 1.0, card.y + card.height - 1.0));
    tour.move_to(corner);
    tour.press(mouse::Button::Left);
    for step in 1..=6 {
        tour.move_to(Point::new(corner.x + step as f32 * 20.0, corner.y + step as f32 * 12.0));
    }
    tour.shot("resizing");
    tour.release(mouse::Button::Left);
    tour.shot("resized");
}

/// What the stand-in providers serve. None of these is the model a new config
/// names: that one is a local runtime's, and a hosted provider wouldn't have it.
const MODELS: &[(&str, Option<&str>, Option<u64>)] = &[
    ("google/gemma-3-27b-it", Some("Google: Gemma 3 27B"), Some(131_072)),
    ("meta-llama/llama-3.3-70b-instruct", Some("Meta: Llama 3.3 70B Instruct"), Some(131_072)),
    ("mistralai/mistral-small-3.2-24b-instruct", Some("Mistral: Mistral Small 3.2 24B"), Some(131_072)),
    ("qwen/qwen3-30b-a3b", Some("Qwen: Qwen3 30B A3B"), Some(40_960)),
];

/// A provider that knows about the trip board.
static TRIP: Script = Script {
    models: MODELS,
    answers: &[
        ("eat", "**Cervejaria Ramiro** — seafood, worth the queue; go early on a weekday.\n---\n**Taberna da Rua das Flores** — small plates and no bookings, so arrive by seven.\n---\n**Time Out Market** — a quick lunch, half the city's kitchens under one roof."),
        ("Sintra", "Take the train from **Rossio**: about 40 minutes, every 20 or so. Go early — by eleven the queue for *Pena Palace* is long, and the 434 bus up the hill fills fast.\n\nA full day covers Pena, the Moorish Castle and *Quinta da Regaleira*. Book Pena's tickets online the day before."),
    ],
    reject_key: false,
    text_only: false,
};

/// A provider with free models among the rest, as OpenRouter has.
static WITH_FREE: Script = Script {
    models: &[
        ("anthropic/claude-haiku-4.5", Some("Anthropic: Claude Haiku 4.5"), Some(200_000)),
        ("anthropic/claude-opus-4.1", Some("Anthropic: Claude Opus 4.1"), Some(200_000)),
        ("anthropic/claude-sonnet-4.5", Some("Anthropic: Claude Sonnet 4.5"), Some(1_000_000)),
        ("google/gemma-3-27b-it", Some("Google: Gemma 3 27B"), Some(131_072)),
        ("google/gemma-3-27b-it:free", Some("Google: Gemma 3 27B (free)"), Some(131_072)),
        ("meta-llama/llama-3.3-70b-instruct", Some("Meta: Llama 3.3 70B Instruct"), Some(131_072)),
        ("openrouter/free", Some("Free Models Router"), Some(200_000)),
        ("qwen/qwen3-30b-a3b", Some("Qwen: Qwen3 30B A3B"), Some(40_960)),
        ("qwen/qwen3-30b-a3b:free", Some("Qwen: Qwen3 30B A3B (free)"), Some(40_960)),
    ],
    answers: &[],
    reject_key: false,
    text_only: false,
};

/// A list a few panels long, as a real provider's is — OpenRouter's runs
/// to hundreds — with a run of Geminis in the middle of it.
static LONG_LIST: LazyLock<Script> = LazyLock::new(|| {
    let families = [("anthropic/claude", 12), ("google/gemini", 24), ("openai/gpt", 12), ("qwen/qwen", 12)];
    let models: Vec<(&'static str, Option<&'static str>, Option<u64>)> = families
        .iter()
        .flat_map(|&(family, count)| (1..=count).map(move |n| (&*format!("{family}-{n}").leak(), None, None)))
        .collect();
    Script { models: models.leak(), answers: &[], reject_key: false, text_only: false }
});

/// A provider whose models read text only.
static TEXT_ONLY: Script = Script {
    models: MODELS,
    answers: &[("picture", "Going by the cards alone: a long weekend in Lisbon in October.")],
    reject_key: false,
    text_only: true,
};

/// What an OpenRouter-like list holds, for the recorded demos: free models
/// and the router to them, then priced ones, some reading images (`serve`'s
/// guess by name), each with OpenRouter's kind of display name.
const CATALOG: &[(&str, Option<&str>, Option<u64>)] = &[
    ("anthropic/claude-haiku-4.5", Some("Anthropic: Claude Haiku 4.5"), Some(200_000)),
    ("anthropic/claude-opus-4.1", Some("Anthropic: Claude Opus 4.1"), Some(200_000)),
    ("anthropic/claude-sonnet-4.5", Some("Anthropic: Claude Sonnet 4.5"), Some(1_000_000)),
    ("google/gemma-3-27b-it", Some("Google: Gemma 3 27B"), Some(131_072)),
    ("google/gemma-3-27b-it:free", Some("Google: Gemma 3 27B (free)"), Some(131_072)),
    ("meta-llama/llama-3.3-70b-instruct", Some("Meta: Llama 3.3 70B Instruct"), Some(131_072)),
    ("meta-llama/llama-3.3-70b-instruct:free", Some("Meta: Llama 3.3 70B Instruct (free)"), Some(131_072)),
    ("mistralai/mistral-small-3.2-24b-instruct", Some("Mistral: Mistral Small 3.2 24B"), Some(131_072)),
    ("openrouter/free", Some("Free Models Router"), Some(200_000)),
    ("qwen/qwen3-30b-a3b", Some("Qwen: Qwen3 30B A3B"), Some(40_960)),
    ("qwen/qwen3-30b-a3b:free", Some("Qwen: Qwen3 30B A3B (free)"), Some(40_960)),
];

/// A provider that refuses the key it's given.
static REJECTING: Script = Script { models: MODELS, answers: &[], reject_key: true, text_only: false };

/// A trip being planned: the trip, and two questions about it.
fn trip_board(_: &ColorTheme) -> CanvasDocument {
    use thinkboard_core::fixtures::{edge, node};
    let card = |id: &str, text: &str, (x, y, width, height): (f32, f32, f32, f32)| CanvasNode {
        text: Some(text.to_owned()),
        x,
        y,
        width,
        height,
        ..node(id)
    };
    CanvasDocument {
        nodes: vec![
            card("trip", "# Trip to Lisbon\n\nA long weekend in **October**, two of us.", (-520.0, -60.0, 300.0, 120.0)),
            card("eat", "Where should we eat?", (-120.0, -200.0, 240.0, 60.0)),
            card("sintra", "How do we get to *Sintra*?", (-120.0, 140.0, 240.0, 60.0)),
        ],
        edges: vec![edge("trip", "eat"), edge("trip", "sintra")],
        extra: serde_json::Map::new(),
    }
}

/// Zoom 1, with the trip's card a sixth of the way in.
fn frame_trip(tour: &mut Tour) {
    let factor = 1.0 / tour.app.camera.zoom;
    tour.send(Message::ZoomBy { factor, cursor: Point::new(720.0, 450.0) });
    tour.settle();
    let trip = tour.find("# Trip to Lisbon");
    let delta = Point::new(240.0, 450.0) - tour.node_center(trip);
    tour.send(Message::Pan { delta, track: false });
    tour.settle();
}

/// Points the app at `url` with a model it serves — the way `ai_setup` gets
/// there by hand.
fn configure(tour: &mut Tour, url: &str) {
    tour.app.config.ai_url = url.to_owned();
    tour.app.config.ai_model = "qwen/qwen3-30b-a3b".to_owned();
}

/// Asks about the card `index` from its menu.
fn ask(tour: &mut Tour, index: usize) {
    tour.right_click(tour.node_center(index));
    tour.click_label("Ask AI");
}

/// Signing in to OpenRouter for a key: the hint while AI is off, the button
/// in OpenRouter's key row with no key yet, waiting on the browser, and a
/// sign-in that didn't finish — then a provider's models with the free ones
/// first. Nothing is signed into, and no browser opened: the states are set
/// as the sign-in sets them, as the portal's are in `wayland_summon`, and the
/// models come from a stand-in provider.
/// What Ask AI says beside it, provider by provider: the model a question
/// goes to. Set straight into the config, as nothing here asks
/// anything: the menu and the palette don't fetch.
fn ask_ai_label() {
    use thinkboard_core::ai::Model;
    let mut tour = Tour::new("ask_ai_label", first_launch(trip_board));
    let openrouter = thinkboard_core::sign_in::ENDPOINT;
    let listed = |id: &str, name: &str| Model { id: id.to_owned(), name: Some(name.to_owned()), free: id.ends_with(":free"), price: None, images: None };
    let cases: &[(&str, &str, &str, Option<Model>)] = &[
        ("OpenRouter, before its list", openrouter, "anthropic/claude-sonnet-4.5", None),
        ("OpenRouter, listed", openrouter, "anthropic/claude-sonnet-4.5", Some(listed("anthropic/claude-sonnet-4.5", "Anthropic: Claude Sonnet 4.5"))),
        ("OpenRouter, free", openrouter, "meta-llama/llama-3.3-70b-instruct:free", Some(listed("meta-llama/llama-3.3-70b-instruct:free", "Meta: Llama 3.3 70B Instruct (free)"))),
        ("OpenRouter, long name", openrouter, "google/nano-banana-2-lite", Some(listed("google/nano-banana-2-lite", "Google: Nano Banana 2 Lite (Gemini 3.1 Flash Lite Image)"))),
        ("OpenRouter, the free router", openrouter, thinkboard_core::ai::FREE_ROUTER, None),
        ("Ollama", "http://localhost:11434/v1", "llama3.2:latest", None),
        ("LM Studio, nothing named", "http://localhost:1234/v1", "", None),
        ("Google Gemini", "https://generativelanguage.googleapis.com/v1beta/openai", "gemini-2.5-flash", None),
        ("Anthropic", "https://api.anthropic.com/v1", "claude-sonnet-4-5", Some(listed("claude-sonnet-4-5", "Claude Sonnet 4.5"))),
        ("OpenAI", "https://api.openai.com/v1", "gpt-4o", None),
        ("Custom, this machine", "http://localhost:8080/v1", "qwen3-8b", None),
        ("Custom, far away", "https://inference.example.com:8443/v1", "acme-reasoner-large-2026-10", None),
    ];
    let eat = tour.find("Where should");
    let at = tour.node_center(eat);
    let mut menus = tour.strip("menus", Rectangle::new(Point::new(at.x - 10.0, at.y - 10.0), Size::new(300.0, 140.0)));
    for (label, url, model, kept) in cases {
        tour.app.config.ai_url = (*url).to_owned();
        tour.app.config.ai_model = (*model).to_owned();
        tour.app.ai.models = kept.clone().map(|kept| ((*url).to_owned(), vec![kept]));
        tour.right_click(at);
        tour.redraw();
        tour.frame(&mut menus, label);
        tour.named(key::Named::Escape);
    }
    tour.save(menus, 3);
    tour.hand_click(at);
    tour.chord(Modifiers::COMMAND | Modifiers::SHIFT, "p");
    tour.type_text("ask");
    tour.shot("palette");
}

/// A newer release, said in a corner of the board, and in Settings beside
/// the version. GitHub's answer is the tour's to give: asking would show
/// whatever's out.
fn updates() {
    let mut tour = Tour::new("updates", first_launch(trip_board));
    let release = thinkboard_core::update::Release {
        version: "1.0.0".to_owned(),
        url: "https://github.com/vestigecounty/thinkboard/releases/tag/v1.0.0".to_owned(),
    };
    tour.send(Message::UpdateChecked(Ok(release)));
    tour.shot("notice");
    tour.palette("settings");
    tour.wheel(Point::new(720.0, 700.0), -10.0);
    tour.shot("settings-general");
    tour.named(key::Named::Escape);
    tour.click_label("×");
    tour.shot("put-away");
}

fn sign_in() {
    let mut tour = Tour::new("sign_in", first_launch(trip_board));
    tour.palette("settings");
    tour.click_label("AI");
    tour.shot("off-hint");
    tour.send(Message::Settings(settings::Msg::PickPreset("OpenRouter".to_owned())));
    tour.shot("openrouter-no-key");
    let (_, task) = Task::<Message>::none().abortable();
    tour.app.signing = sign_in::Signing::Waiting { _stop: sign_in::Stop::new(), _task: task };
    tour.redraw();
    tour.shot("waiting");
    tour.send(Message::SignedIn(Err("The browser didn't come back within ten minutes — sign in again.".to_owned())));
    tour.shot("failed");

    let provider = Provider::start(&WITH_FREE);
    tour.send(Message::Settings(settings::Msg::PickPreset("Custom".to_owned())));
    tour.send(Message::Settings(settings::Msg::Edit(settings::Field::AiUrl, provider.url.clone())));
    tour.send(Message::Settings(settings::Msg::Commit));
    tour.click_label("Choose…");
    // As a sign-in opens it, saying so.
    if let Some(picker) = &mut tour.app.model_picker {
        picker.notice = Some("Signed in to OpenRouter. The key is saved in your account as ThinkBoard.");
    }
    tour.shot("models-fetching");
    // The light crossing the skeleton, a frame at a time — the list's
    // answer isn't taken in meanwhile, so it stays up as long as this takes.
    let panel = Rectangle::new(Point::new((tour.viewport.width - 480.0) / 2.0, 60.0), Size::new(480.0, 200.0));
    let mut light = tour.strip("skeleton-light", panel);
    for step in 0..6 {
        std::thread::sleep(Duration::from_millis(230));
        tour.frame(&mut light, &format!("{} ms", (step + 1) * 230));
    }
    tour.save(light, 2);
    tour.settle_until(|app| app.model_picker.as_ref().is_some_and(|p| !p.loading));
    tour.shot("models-free-first");
    tour.type_text("qwen");
    tour.shot("models-searched");
    for _ in 0.."qwen".len() {
        tour.named(key::Named::Backspace);
    }
    // Searched for what's free: the sections stay, warnings and all.
    tour.type_text("free");
    tour.shot("models-searched-free");
    for _ in 0.."free".len() {
        tour.named(key::Named::Backspace);
    }

    // The free router chosen: where a question goes is said beside Ask AI,
    // in the menu and the palette, and the Model row says what the picker did.
    tour.named(key::Named::Enter);
    tour.palette("settings");
    tour.click_label("AI");
    tour.shot("free-model-row");
    tour.named(key::Named::Escape);
    let eat = tour.find("Where should");
    tour.right_click(tour.node_center(eat));
    tour.shot("free-note-menu");
    tour.named(key::Named::Escape);
    tour.hand_click(tour.node_center(eat));
    tour.chord(Modifiers::COMMAND | Modifiers::SHIFT, "p");
    tour.type_text("ask");
    tour.shot("free-palette");
}

/// Asking for the first time: no provider yet, then one chosen in settings
/// and its model chosen beside it, from the provider's own list.
fn ai_setup() {
    let provider = Provider::start(&TRIP);
    let mut tour = Tour::new("ai_setup", first_launch(trip_board));
    frame_trip(&mut tour);
    let eat = tour.find("Where should");
    tour.right_click(tour.node_center(eat));
    tour.shot("no-provider-note-menu");
    tour.named(key::Named::Escape);
    tour.chord(Modifiers::COMMAND | Modifiers::SHIFT, "p");
    tour.type_text("ask");
    tour.shot("no-provider-palette");
    tour.named(key::Named::Escape);
    // The palette's own way to a provider: the picker over the board.
    tour.palette("change ai provider");
    tour.send(Message::RunningHere(vec!["LM Studio"]));
    tour.shot("provider-picker-from-palette");
    tour.named(key::Named::Escape);

    // Settings, AI, the providers in their picker, "Custom" chosen there,
    // and the URL typed in.
    tour.palette("settings");
    tour.click_label("AI");
    tour.click_label("Change…");
    // What answered here is the tour's to say: asking would show whatever
    // the developer has running.
    tour.send(Message::RunningHere(vec!["LM Studio", "Ollama"]));
    tour.shot("provider-picker");
    tour.send(Message::RunningHere(Vec::new()));
    tour.shot("provider-picker-none-running");
    tour.type_text("custom");
    tour.named(key::Named::Enter);
    tour.send(Message::Settings(settings::Msg::Edit(settings::Field::AiUrl, provider.url.clone())));
    tour.send(Message::Settings(settings::Msg::Commit));
    tour.shot("provider-chosen");

    tour.click_label("Choose…");
    tour.shot("model-picker-fetching");
    tour.settle_until(|app| app.model_picker.as_ref().is_some_and(|p| !p.loading));
    tour.shot("model-picker");
    tour.type_text("qwen");
    tour.shot("model-picker-filtered");
    tour.named(key::Named::Enter);
    tour.shot("model-chosen");
    tour.named(key::Named::Escape);
    // Opened again, on the model in use.
    tour.palette("change ai model");
    tour.shot("model-picker-on-current");
    tour.named(key::Named::Escape);
    // The Model row says what it costs.
    tour.palette("settings");
    tour.click_label("AI");
    tour.shot("model-row-priced");
    tour.named(key::Named::Escape);

    tour.right_click(tour.node_center(eat));
    tour.shot("note-menu");
    tour.click_label("Ask AI");
    tour.settle_until(|app| app.ai.streams.is_empty());
    tour.shot("answered");
}

/// An answer: the board waiting on its first word, the words arriving, and
/// the cards it splits into at each `---` — then a second question, asked
/// from the palette, answered in prose.
fn ai_answers() {
    let provider = Provider::start(&TRIP);
    let mut tour = Tour::new("ai_answers", first_launch(trip_board));
    configure(&mut tour, &provider.url);
    frame_trip(&mut tour);
    let eat = tour.find("Where should");
    let at = tour.node_center(eat);
    tour.right_click(at);
    tour.start("Ask AI");
    let region = Rectangle::new(Point::new(at.x - 140.0, at.y - 180.0), Size::new(980.0, 560.0));
    let mut strip = tour.strip("arriving", region);
    tour.film_while(&mut strip, "asked", Duration::from_millis(150), |app| !app.ai.streams.is_empty());
    tour.save(strip, 4);
    tour.shot("answered");

    let sintra = tour.find("How do we get");
    tour.click(tour.node_center(sintra));
    tour.palette("ask");
    tour.settle_until(|app| app.ai.streams.is_empty());
    tour.shot("asked-from-the-palette");
    tour.click(Point::new(1100.0, 860.0));
    tour.shot("deselected");
}

/// When asking fails: a model the provider doesn't serve (the one a new
/// config names, kept by someone who never chose), nothing listening at the
/// URL (a local runtime not started yet), no key where one is wanted, and a
/// key the provider refuses.
/// The picker opens scrolled to the model in use, here the last of sixty;
/// searched, the list goes back to the top with the highlight. The scroll
/// is the widget's, and it used to stay where it was, clamped to the end of
/// the shorter list, the highlight out of sight above it.
fn long_model_list() {
    let provider = Provider::start(&LONG_LIST);
    let mut tour = Tour::new("long_model_list", first_launch(trip_board));
    tour.app.config.ai_url = provider.url.clone();
    tour.app.config.ai_model = "qwen/qwen-12".to_owned();
    tour.palette("change ai model");
    tour.settle_until(|app| app.model_picker.as_ref().is_some_and(|p| !p.loading));
    tour.shot("on-current");
    tour.type_text("gemini");
    tour.shot("searched");
}

fn ai_errors() {
    let provider = Provider::start(&TRIP);
    let mut tour = Tour::new("ai_errors", first_launch(trip_board));
    configure(&mut tour, &provider.url);
    tour.app.config.ai_model = config::Config::default().ai_model;
    frame_trip(&mut tour);
    let eat = tour.find("Where should");
    ask(&mut tour, eat);
    tour.settle_until(|app| app.ai.streams.is_empty());
    tour.shot("model-not-served");

    configure(&mut tour, &Provider::absent());
    let sintra = tour.find("How do we get");
    ask(&mut tour, sintra);
    tour.settle_until(|app| app.ai.streams.is_empty());
    tour.shot("nothing-listening");

    // A hosted provider asked with no key, then with one it refuses.
    let rejecting = Provider::start(&REJECTING);
    configure(&mut tour, &rejecting.url);
    let trip = tour.find("# Trip to Lisbon");
    ask(&mut tour, trip);
    tour.settle_until(|app| app.ai.streams.is_empty());
    tour.shot("no-key");
    tour.app.config.set_ai_key("sk-not-a-real-key");
    ask(&mut tour, sintra);
    tour.settle_until(|app| app.ai.streams.is_empty());
    tour.shot("key-rejected");
    tour.palette("model");
    tour.settle_until(|app| app.model_picker.as_ref().is_some_and(|p| !p.loading));
    tour.shot("model-list-key-rejected");
    tour.named(key::Named::Escape);
}

/// Changes the board at `path` the way another program does — Obsidian, a
/// sync client: reads it, changes it, writes it back whole.
fn elsewhere(path: &std::path::Path, change: impl FnOnce(&mut CanvasDocument)) {
    let mut document = CanvasDocument::load(path).expect("the board");
    change(&mut document);
    document.save(path).expect("written back");
}

/// The cards in the file at `path`, by their first line.
fn on_disk(path: &std::path::Path) -> String {
    match CanvasDocument::load(path) {
        Ok(document) => document
            .nodes
            .iter()
            .map(|node| node.text.as_deref().unwrap_or_default().lines().next().unwrap_or_default().to_owned())
            .collect::<Vec<_>>()
            .join(" | "),
        Err(error) => format!("unreadable: {error}"),
    }
}

/// The board's file changed by another program while it's open — idle, with
/// a card selected, after an edit here that undo should take back, while a
/// card is being edited, renamed, and deleted. What the file holds after each
/// is in `notes.txt` beside the shots.
fn outside_changes() {
    use thinkboard_core::fixtures::{edge, node};
    let dir = std::env::temp_dir().join(format!("thinkboard-tour-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a folder for the board");
    let path = dir.join("Trip.canvas");
    trip_board(&ColorTheme::default()).save(&path).expect("the board on disk");
    let card = |id: &str, text: &str, y: f32| CanvasNode {
        text: Some(text.to_owned()),
        x: -120.0,
        y,
        width: 240.0,
        height: 60.0,
        ..node(id)
    };

    let mut tour = Tour::new("outside_changes", file_launch(&path));
    frame_trip(&mut tour);
    tour.watch();
    tour.shot("open");

    // Nothing happening here: a card added there, and a question reworded.
    elsewhere(&path, |doc| {
        doc.nodes.push(card("umbrella", "Pack an umbrella", 300.0));
        doc.edges.push(edge("trip", "umbrella"));
        if let Some(eat) = doc.nodes.iter_mut().find(|n| n.id == "eat") {
            eat.text = Some("Where should we eat on Saturday?".to_owned());
        }
    });
    tour.settle_until(|app| app.nodes.len() == 4);
    tour.shot("changed-while-idle");

    // A card selected here, and moved there.
    let sintra = tour.find("How do we get");
    tour.click(tour.node_center(sintra));
    tour.shot("selected");
    elsewhere(&path, |doc| {
        if let Some(sintra) = doc.nodes.iter_mut().find(|n| n.id == "sintra") {
            sintra.x += 160.0;
        }
    });
    tour.settle_until(|app| app.nodes.iter().any(|n| n.id == "sintra" && n.x > -100.0));
    tour.shot("changed-while-selected");

    // A card moved here and saved, then something changed there — and undo.
    let umbrella = tour.find("Pack an umbrella");
    let from = tour.node_center(umbrella);
    tour.drag(from, Point::new(from.x + 300.0, from.y));
    tour.settle_until(|app| !app.doc_dirty);
    let moved_to = tour.app.nodes[tour.find("Pack an umbrella")].x;
    elsewhere(&path, |doc| {
        if let Some(sintra) = doc.nodes.iter_mut().find(|n| n.id == "sintra") {
            sintra.text = Some("How do we get to *Sintra* and back?".to_owned());
        }
    });
    tour.settle_until(|app| app.nodes.iter().any(|n| n.text.as_deref().is_some_and(|t| t.ends_with("and back?"))));
    let state = |tour: &Tour| (tour.app.nodes.clone(), tour.app.edges.clone());
    for step in 1..=2 {
        let before = state(&tour);
        tour.chord(Modifiers::COMMAND, "z");
        tour.note(&format!("Cmd+Z #{step} after a change there (the umbrella was moved here to x={moved_to}): {}", changes(&before, &state(&tour))));
        tour.shot(&format!("undo-{step}-after-a-change-there"));
    }
    // And back, so the scene goes on from the board as it was.
    for _ in 1..=2 {
        tour.chord(Modifiers::COMMAND | Modifiers::SHIFT, "z");
    }

    // A card being edited here while one is added there.
    let eat = tour.find("Where should we eat");
    tour.double_click(tour.node_center(eat));
    // To the end of the card, which wraps onto a second line.
    tour.named(key::Named::ArrowDown);
    tour.named(key::Named::End);
    tour.type_text(" Near Alfama.");
    elsewhere(&path, |doc| {
        doc.nodes.push(card("tram", "Buy tram passes", 440.0));
        doc.edges.push(edge("trip", "tram"));
    });
    tour.note(&format!("added there while editing here — on disk: {}", on_disk(&path)));
    tour.wait(Duration::from_secs(1));
    tour.shot("changed-while-editing");
    tour.named(key::Named::Escape);
    tour.settle_until(|app| !app.doc_dirty);
    tour.wait(Duration::from_secs(1));
    tour.shot("the-edit-saved");
    tour.note(&format!("after the edit here was saved — on disk: {}", on_disk(&path)));

    // Renamed there, then a card moved here.
    let renamed = dir.join("Lisbon.canvas");
    std::fs::rename(&path, &renamed).expect("renamed");
    tour.settle_until(|app| app.canvas_path == renamed);
    // The subscription watches whatever `canvas_path` names; so does this.
    tour.watch();
    let eat = tour.find("Where should");
    let from = tour.node_center(eat);
    tour.drag(from, Point::new(from.x, from.y - 40.0));
    tour.settle_until(|app| !app.doc_dirty);
    tour.shot("moved-after-a-rename");
    let mut files: Vec<String> = std::fs::read_dir(&dir)
        .expect("the folder")
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    files.sort();
    tour.note(&format!("renamed Trip.canvas to Lisbon.canvas there, then moved a card here — the folder holds: {}", files.join(", ")));

    // Deleted there, then a card moved here: nothing is saved until it's
    // asked for.
    std::fs::remove_file(&renamed).expect("deleted");
    tour.settle_until(|app| app.disk.missing);
    let from = tour.node_center(tour.find("Where should"));
    tour.drag(from, Point::new(from.x, from.y + 40.0));
    tour.wait(Duration::from_secs(1));
    tour.shot("deleted-there");
    tour.note(&format!("deleted there, then moved a card here — Lisbon.canvas exists: {}", renamed.exists()));
    tour.click_label("Save it again");
    tour.settle_until(|app| !app.disk.missing);
    tour.shot("saved-again");
    tour.note(&format!("after \"Save it again\" — on disk: {}", on_disk(&renamed)));

    let _ = std::fs::remove_dir_all(&dir);
}

/// What changed between two states of the board, card by card.
fn changes(before: &(Vec<CanvasNode>, Vec<CanvasEdge>), after: &(Vec<CanvasNode>, Vec<CanvasEdge>)) -> String {
    let name = |node: &CanvasNode| {
        node.text
            .as_deref()
            .and_then(|text| text.lines().next())
            .or_else(|| node.extra.get("label").and_then(|label| label.as_str()))
            .or(node.file.as_deref())
            .unwrap_or(node.kind.as_str())
            .to_owned()
    };
    let mut out = Vec::new();
    for node in &after.0 {
        let Some(old) = before.0.iter().find(|old| old.id == node.id) else {
            out.push(format!("+{:?}", name(node)));
            continue;
        };
        if (old.x, old.y) != (node.x, node.y) {
            out.push(format!("moved {:?}", name(node)));
        }
        if (old.width, old.height) != (node.width, node.height) {
            out.push(format!("resized {:?}", name(node)));
        }
        if old.text != node.text {
            out.push(format!("text of {:?}", name(old)));
        }
    }
    for node in &before.0 {
        if !after.0.iter().any(|new| new.id == node.id) {
            out.push(format!("-{:?}", name(node)));
        }
    }
    match after.1.len() as i64 - before.1.len() as i64 {
        0 => {}
        links => out.push(format!("{links:+} link(s)")),
    }
    if out.is_empty() { "nothing".to_owned() } else { out.join(", ") }
}

/// Undo and the clipboard. Ordinary edits, then Cmd+Z a step at a time and
/// Shift+Cmd+Z back — what each step undid is in `notes.txt` — then cards
/// copied and pasted, and what another app left on the clipboard pasted:
/// Markdown, a long paragraph, an image.
fn undo_and_clipboard() {
    let dir = std::env::temp_dir().join(format!("thinkboard-tour-clip-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a folder for the board");
    let path = dir.join("Trip.canvas");
    trip_board(&ColorTheme::default()).save(&path).expect("the board on disk");
    let mut tour = Tour::new("undo_and_clipboard", file_launch(&path));
    frame_trip(&mut tour);
    let state = |tour: &Tour| (tour.app.nodes.clone(), tour.app.edges.clone());
    let empty = Point::new(1100.0, 820.0);

    // The edits.
    let mut done = vec![state(&tour)];
    let eat = tour.find("Where should");
    let from = tour.node_center(eat);
    tour.drag(from, Point::new(from.x + 40.0, from.y - 80.0));
    done.push(state(&tour));
    let sintra = &tour.app.nodes[tour.find("How do we get")];
    let corner = tour.app.camera.to_screen(Point::new(sintra.x + sintra.width - 1.0, sintra.y + sintra.height - 1.0));
    tour.drag(corner, Point::new(corner.x + 80.0, corner.y + 40.0));
    done.push(state(&tour));
    tour.right_click(Point::new(560.0, 790.0));
    tour.click_label("Add card");
    tour.type_text("Pack an umbrella");
    tour.named(key::Named::Escape);
    done.push(state(&tour));
    let trip = tour.find("# Trip to Lisbon");
    tour.double_click(tour.node_center(trip));
    for _ in 0..4 {
        tour.named(key::Named::ArrowDown);
    }
    tour.named(key::Named::End);
    tour.type_text(" Flights booked.");
    tour.named(key::Named::Escape);
    done.push(state(&tour));
    let sintra = tour.find("How do we get");
    tour.click(tour.node_center(sintra));
    tour.named(key::Named::Backspace);
    done.push(state(&tour));
    tour.click(tour.node_center(tour.find("# Trip to Lisbon")));
    tour.hold(Modifiers::COMMAND);
    tour.click(tour.node_center(tour.find("Where should")));
    tour.hold(Modifiers::empty());
    tour.palette("group");
    tour.type_text("Plan");
    tour.named(key::Named::Escape);
    done.push(state(&tour));
    tour.click(empty);
    tour.shot("edited");
    let names = ["moved a card", "resized a card", "added a note", "edited a note", "deleted a card", "grouped two"];
    for (i, name) in names.iter().enumerate() {
        tour.note(&format!("did {name}: {}", changes(&done[i], &done[i + 1])));
    }

    // And back, a step at a time.
    let mut strip = tour.strip("undoing", Rectangle::new(Point::ORIGIN, VIEWPORT));
    tour.frame(&mut strip, "edited");
    for step in 1..=7 {
        let before = state(&tour);
        tour.chord(Modifiers::COMMAND, "z");
        let undid = changes(&before, &state(&tour));
        tour.note(&format!("Cmd+Z #{step}: {undid}"));
        tour.frame(&mut strip, &format!("Cmd+Z #{step}"));
    }
    for step in 1..=2 {
        let before = state(&tour);
        tour.chord(Modifiers::COMMAND | Modifiers::SHIFT, "z");
        tour.note(&format!("Shift+Cmd+Z #{step}: {}", changes(&before, &state(&tour))));
        tour.frame(&mut strip, &format!("Shift+Cmd+Z #{step}"));
    }
    tour.save(strip, 4);

    // Cards copied and pasted: the two of them, and the link between.
    tour.click(tour.node_center(tour.find("# Trip to Lisbon")));
    tour.hold(Modifiers::COMMAND);
    tour.click(tour.node_center(tour.find("Where should")));
    tour.hold(Modifiers::empty());
    tour.chord(Modifiers::COMMAND, "c");
    tour.move_to(Point::new(1000.0, 700.0));
    let before = state(&tour);
    tour.chord(Modifiers::COMMAND, "v");
    tour.note(&format!("pasted copied cards: {}", changes(&before, &state(&tour))));
    tour.shot("cards-pasted");

    // What another app copied.
    let pastes: [(&str, super::clipboard::Clip, Point); 3] = [
        ("markdown", super::clipboard::Clip::Text("## Packing\n\n- passport\n- adapter\n- **sunscreen**".to_owned()), Point::new(1180.0, 160.0)),
        ("a-paragraph", super::clipboard::Clip::Text("Lisbon's trams are part of the city: the 28 climbs from Martim Moniz through Graça and Alfama to Estrela, past most of what a first visit wants to see, in old wooden cars that rattle and lean on every corner. Ride it early, before the queues, or take the 12 for a shorter loop. Validate a Viva Viagem card as you board.".to_owned()), Point::new(1180.0, 420.0)),
        ("an-image", super::clipboard::Clip::Image { width: 480, height: 320, rgba: postcard(480, 320) }, Point::new(380.0, 760.0)),
    ];
    for (name, clip, at) in pastes {
        tour.click(empty);
        *super::clipboard::system::held() = Some(clip);
        tour.move_to(at);
        let before = state(&tour);
        tour.chord(Modifiers::COMMAND, "v");
        tour.note(&format!("pasted {name}: {}", changes(&before, &state(&tour))));
        let node = tour.app.nodes.last().expect("pasted");
        let (top_left, bottom_right) = (
            tour.app.camera.to_screen(Point::new(node.x, node.y)),
            tour.app.camera.to_screen(Point::new(node.x + node.width, node.y + node.height)),
        );
        tour.note(&format!(
            "  pasted at the cursor {at:?}; landed on screen at {top_left:?}–{bottom_right:?}, {}×{} at zoom {:.2}",
            node.width, node.height, tour.app.camera.zoom,
        ));
        tour.shot(&format!("pasted-{name}"));
    }
    let pasted: Vec<String> = std::fs::read_dir(&dir)
        .expect("the folder")
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    tour.note(&format!("the board's folder holds: {}", pasted.join(", ")));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A picture to paste: a warm sky over a sea, as RGBA.
fn postcard(width: usize, height: usize) -> Vec<u8> {
    let mut rgba = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        for x in 0..width {
            let t = y as f32 / height as f32;
            let sea = t > 0.62;
            let (r, g, b) = if sea {
                (30.0 + 40.0 * t, 90.0 + 30.0 * t, 140.0 + 20.0 * (x as f32 / width as f32))
            } else {
                (250.0 - 60.0 * t, 170.0 - 90.0 * t, 90.0 + 80.0 * t)
            };
            rgba.extend_from_slice(&[r as u8, g as u8, b as u8, 255]);
        }
    }
    rgba
}

/// A guide to getting around, long enough to pass the auto-size ceiling when
/// it's pasted — with one word, *Cacilhas*, only near its end, to find.
const ARTICLE: &str = "# Getting around Lisbon

Lisbon is built on seven hills, and most of what a first visit wants to see is on the side of one. Good shoes matter more than any ticket.

## Trams

The **28** is the famous one: it climbs from Martim Moniz through Graça and Alfama to Estrela in old wooden cars that rattle and lean on every corner. Ride it early, before the queues, or take the 12 for a shorter loop through the same streets.

The 15 is the opposite: a modern articulated tram along the river to Belém, quick and dull, and the right way to reach the monastery and the tower.

## Funiculars and the lift

Three funiculars — Glória, Bica and Lavra — haul you up the steepest streets in a single car. The Santa Justa lift goes straight up from the Baixa to the Carmo ruins; the queue is longer than the ride.

## Metro

Four lines, clean and frequent. The **green** line runs from Cais do Sodré to the old town; the **red** goes to the airport in about twenty minutes, which beats any taxi at rush hour.

## Tickets

Buy a *Viva Viagem* card at any metro station and load it with zapping credit: one tap per ride, cheaper than single tickets, and it works on trams, buses, funiculars, the lift and the ferries. Validate it as you board — inspectors are common on the 28.

A 24-hour pass pays off after five rides. It doesn't cover the Sintra or Cascais trains, which have their own fares.

## Trains

Trains to Sintra leave from Rossio every twenty minutes; the ride is forty. Trains to Cascais leave from Cais do Sodré along the coast, and the right-hand seats have the sea.

## Walking

Walk downhill. Take a tram or a funicular up, then walk the long way down through the alleys, where the city is. Pavements are polished limestone and slippery when it rains.

## Ferries

The ferry from Cais do Sodré to Cacilhas takes ten minutes and costs less than a coffee. Go at sunset for the view back across the river to the whole city, then eat grilled fish by the water before the last boat home.";

/// Text an Obsidian card was left too small for — how a card drawn in
/// Obsidian holds text that later grew.
const GROWN: &str = "## Restaurants to try

**Taberna da Rua das Flores** — no bookings, so arrive at opening; the menu is a chalkboard and changes daily.

**Cervejaria Ramiro** — seafood, loud, worth the queue; finish with a steak sandwich, as everyone does.

**A Cevicheria** — the giant octopus on the ceiling is the landmark.

**Tasca do Chico** — fado after nine, tiny, bring cash.";

/// A long note in the vault, embedded on the board as a file.
const GUIDE: &str = "---
tags: [travel, lisbon]
---
# Lisbon guide

Notes gathered over two visits, for whoever goes next.

## Neighbourhoods

**Alfama** is the oldest: a maze of stairs below the castle, washing hung across the alleys, fado in the evenings. Stay here for atmosphere, not for sleep.

**Baixa** and **Chiado** are the grid rebuilt after the 1755 earthquake — shops, cafés, the big squares down to the river.

**Bairro Alto** is quiet by day and a street party by night.

**Belém** is a tram ride west: the monastery, the tower, the monument to the discoveries, and the original pastéis de nata.

## Food

Grilled sardines in June, bifanas any time, a ginjinha in a chocolate cup if you insist. Lunch is the big meal, and the *prato do dia* is the cheap way to eat well.

## Practical

Tap water is fine. Cards are taken almost everywhere, but small tascas want cash. Sundays are quiet; Mondays many museums close.";

/// Long cards: a guide pasted past the auto-size ceiling, a card Obsidian
/// left smaller than its text, a link and a line of code too long to wrap, a
/// table, and a long note from the vault — read, scrolled, searched, edited
/// and zoomed. What a shot can't show (sizes, scroll offsets) is in
/// `notes.txt`.
fn long_cards() {
    let dir = std::env::temp_dir().join(format!("thinkboard-tour-long-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a folder for the vault");
    std::fs::write(dir.join("Lisbon guide.md"), GUIDE).expect("a note in the vault");
    let document = |_: &ColorTheme| {
        use thinkboard_core::fixtures::node;
        let text = |id: &str, text: &str, (x, y, w, h): (f32, f32, f32, f32)| CanvasNode {
            text: Some(text.to_owned()),
            x,
            y,
            width: w,
            height: h,
            ..node(id)
        };
        let nodes = vec![
            text("grown", GROWN, (0.0, 0.0, 400.0, 180.0)),
            text(
                "link",
                "Booking: https://www.example-hotels.com/lisbon/alfama/rooms/deluxe-river-view?checkin=2026-10-23&checkout=2026-10-26&guests=2",
                (0.0, 240.0, 300.0, 100.0),
            ),
            text(
                "code",
                "```sh\ncurl -s \"https://api.example.com/v1/forecast?lat=38.72&lon=-9.14&days=4\" | jq '.daily[] | {date, rain: .precipitation_probability}'\n```",
                (0.0, 400.0, 360.0, 130.0),
            ),
            text(
                "table",
                "| Day | Morning | Evening |\n|---|---|---|\n| Fri | Land, check in | Alfama, fado |\n| Sat | Belém | Bairro Alto |\n| Sun | Sintra | Ferry at sunset |",
                (0.0, 590.0, 400.0, 170.0),
            ),
            CanvasNode {
                kind: "file".to_owned(),
                text: None,
                file: Some("Lisbon guide.md".to_owned()),
                x: 480.0,
                y: 0.0,
                width: 400.0,
                height: 400.0,
                ..node("guide")
            },
        ];
        CanvasDocument { nodes, edges: Vec::new(), extra: serde_json::Map::new() }
    };
    let mut tour = Tour::new("long_cards", launch(document, true, dir.clone()));
    tour.shot("board");

    // The guide, pasted onto the board from wherever it was written.
    *super::clipboard::system::held() = Some(super::clipboard::Clip::Text(ARTICLE.to_owned()));
    let beside = tour.app.camera.to_screen(Point::new(1100.0, 300.0));
    tour.move_to(beside);
    tour.chord(Modifiers::COMMAND, "v");
    let article = tour.find("# Getting around");
    let card = tour.app.nodes[article].clone();
    tour.note(&format!(
        "pasted the guide ({} chars): card {}×{}, ceiling {}",
        ARTICLE.len(), card.width, card.height, text_raster::MAX_AUTO_HEIGHT
    ));
    tour.shot("pasted");

    // Read at 1:1, from its top.
    let zoom = tour.app.camera.zoom;
    tour.send(Message::ZoomBy { factor: 1.0 / zoom, cursor: Point::new(720.0, 450.0) });
    tour.settle();
    let card = tour.app.nodes[article].clone();
    tour.send(Message::FocusWorld(Point::new(card.x + card.width / 2.0, card.y + 420.0)));
    tour.settle();
    tour.shot("article-top");

    // Scrolled the way a trackpad scrolls, over the card.
    let over = tour.node_center(article);
    let before = (tour.app.camera.offset, tour.app.node_scroll.get(&card.id).copied());
    tour.swipe(over, 0.0, -300.0);
    let after = (tour.app.camera.offset, tour.app.node_scroll.get(&card.id).copied());
    tour.note(&format!("two-finger scroll over the guide: camera {:?} → {:?}, the card's own scroll {:?} → {:?}", before.0, after.0, before.1, after.1));
    tour.shot("scrolled-over-it");
    tour.swipe(over, 0.0, 300.0);
    // As it's drawn: what's kept can run past the end, and is clamped on use.
    let scroll = |tour: &Tour| board::scroll_offset(&tour.app.config, &tour.app.theme, tour.app.laid_text(&tour.app.nodes[article]), &tour.app.node_scroll, &tour.app.nodes[article]);
    assert!(after.1.is_some_and(|scrolled| scrolled > 0.0) && after.0 == before.0, "the card scrolled, the board stayed");
    assert_eq!(scroll(&tour), 0.0, "and back");

    // A scroll stays with what it started on. Each swipe here comes after
    // longer than the pause that ends one, so it's a scroll of its own.
    let pause = Duration::from_millis(300);
    let rect = tour.app.camera.rect_to_screen(arrange::node_world_rect(&tour.app.nodes[article]));
    let beside = Point::new(rect.x + rect.width + 120.0, over.y);
    let home = tour.app.camera.offset;
    tour.wait(pause);
    tour.swipe_through(&[(beside, 0.0, -40.0), (over, 0.0, -40.0), (over, 0.0, -40.0)]);
    tour.note(&format!("a pan from beside the guide onto it: camera moved {:?}, the card's scroll {}", tour.app.camera.offset - home, scroll(&tour)));
    assert_eq!((tour.app.camera.offset - home).y, -120.0, "a pan onto the card goes on panning");
    assert_eq!(scroll(&tour), 0.0);

    // Scrolled to its end, it stops there, however far the swipe goes on —
    // each step of it counting, two in one frame's batch included.
    tour.wait(pause);
    let camera = tour.app.camera.offset;
    let step = Event::Mouse(mouse::Event::WheelScrolled { delta: mouse::ScrollDelta::Pixels { x: 0.0, y: -100.0 } });
    tour.feed(vec![step.clone(), step]);
    assert_eq!(scroll(&tour), 200.0, "both steps of a frame scroll the card");
    tour.swipe_through(&[(over, 0.0, -100_000.0), (over, 0.0, -400.0)]);
    let end = scroll(&tour);
    let guide = &tour.app.nodes[article];
    let overflow = board::content_height(guide.text.as_deref().unwrap_or(""), guide.width, &tour.app.theme) - guide.height;
    tour.note(&format!("swiped far past the guide's end: its scroll {end} of {overflow}; camera moved {:?}", tour.app.camera.offset - camera));
    assert!((end - overflow).abs() < 0.5 && tour.app.camera.offset == camera, "stops at its end");
    tour.shot("scrolled-to-its-end");

    // The next scroll the same way moves the board; back the other way
    // scrolls the card again.
    tour.wait(pause);
    tour.swipe(over, 0.0, -40.0);
    tour.note(&format!("the next swipe on: camera moved {:?}, the card's scroll {}", tour.app.camera.offset - camera, scroll(&tour)));
    assert_eq!((tour.app.camera.offset - camera).y, -40.0, "the board moves once the card's at its end");
    assert_eq!(scroll(&tour), end);
    tour.wait(pause);
    tour.swipe(over, 0.0, 40.0);
    assert!(scroll(&tour) < end, "the other way, the card scrolls");

    // ⌘ zooms whatever's under it, as it always has.
    tour.wait(pause);
    let zoom = tour.app.camera.zoom;
    tour.hold(Modifiers::COMMAND);
    tour.swipe(over, 0.0, 40.0);
    tour.hold(Modifiers::empty());
    tour.settle();
    assert!(tour.app.camera.zoom != zoom, "⌘-scroll over the card zooms the board");
    tour.send(Message::ZoomBy { factor: zoom / tour.app.camera.zoom, cursor: over });
    tour.settle();
    tour.send(Message::Pan { delta: home - tour.app.camera.offset, track: false });
    tour.send(Message::SetNodeScroll { id: card.id.clone(), offset: 0.0 });

    // By its scrollbar, which is the way the card has.
    let rect = tour.app.camera.rect_to_screen(arrange::node_world_rect(&tour.app.nodes[article]));
    let grab = Point::new(rect.x + rect.width - 6.0, rect.y.max(0.0) + 30.0);
    tour.drag(grab, Point::new(grab.x, grab.y + 500.0));
    tour.note(&format!("dragged the scrollbar down 500 px: the card's scroll is {:?}", tour.app.node_scroll.get(&card.id)));
    tour.shot("scrolled-by-its-bar");

    // A word down there, double-clicked to edit: where does the caret go, and
    // where does the editor open?
    let region = Rectangle::new(Point::new(rect.x - 20.0, 0.0), Size::new(rect.width + 40.0, 900.0));
    let mut edit = tour.strip("editing-scrolled", region);
    tour.frame(&mut edit, "scrolled, reading");
    tour.double_click(Point::new(rect.x + rect.width / 2.0, 520.0));
    tour.frame(&mut edit, "double-clicked at y=520");
    tour.type_text(" HERE");
    tour.frame(&mut edit, "typed \" HERE\"");
    tour.named(key::Named::Escape);
    tour.frame(&mut edit, "esc");
    tour.save(edit, 4);
    let text = tour.app.nodes[article].text.clone().unwrap_or_default();
    let line = text.lines().find(|line| line.contains("HERE")).unwrap_or("(nowhere)");
    tour.note(&format!("double-clicked a line 520 px down the scrolled card; typed into: {line:?}"));
    tour.chord(Modifiers::COMMAND, "z");

    // A word that's only near its end, looked for with the card back at its
    // top.
    tour.send(Message::SetNodeScroll { id: card.id.clone(), offset: 0.0 });
    tour.chord(Modifiers::COMMAND, "f");
    tour.type_text("Cacilhas");
    tour.settle();
    tour.note(&format!(
        "find \"Cacilhas\": {} hit(s); the card's scroll is {:?}",
        tour.app.search.as_ref().map_or(0, |s| s.matches.len()),
        tour.app.node_scroll.get(&card.id)
    ));
    tour.shot("found-near-the-end");
    tour.named(key::Named::Escape);

    // The card Obsidian left too small.
    let grown = tour.find("## Restaurants");
    let at = tour.app.nodes[grown].clone();
    tour.send(Message::FocusWorld(Point::new(at.x + at.width / 2.0, at.y + at.height / 2.0 + 150.0)));
    tour.settle();
    tour.shot("left-too-small");
    tour.move_to(tour.node_center(grown));
    tour.swipe(tour.node_center(grown), 0.0, -120.0);
    tour.shot("left-too-small-scrolled-over");
    tour.swipe(tour.node_center(grown), 0.0, 120.0);
    tour.double_click(tour.node_center(grown));
    tour.shot("left-too-small-editing");
    tour.named(key::Named::Escape);
    let after = &tour.app.nodes[grown];
    tour.note(&format!("the card Obsidian left at {}×{}: after an edit that changed nothing it's {}×{}", at.width, at.height, after.width, after.height));
    tour.shot("left-too-small-after-editing");

    // Too long to wrap, and a table.
    let link = tour.app.nodes.iter().position(|n| n.id == "link").expect("the link card");
    let at = tour.app.nodes[link].clone();
    tour.send(Message::FocusWorld(Point::new(at.x + 200.0, at.y + 250.0)));
    tour.settle();
    tour.shot("link-code-table");

    // The vault's note, embedded.
    let guide = tour.app.nodes.iter().position(|n| n.id == "guide").expect("the embedded note");
    let at = tour.app.nodes[guide].clone();
    tour.send(Message::FocusWorld(Point::new(at.x + at.width / 2.0, at.y + at.height / 2.0)));
    tour.settle();
    tour.shot("embedded-note");
    tour.swipe(tour.node_center(guide), 0.0, -200.0);
    tour.shot("embedded-note-scrolled-over");

    // Close up, and far away.
    let card = tour.app.nodes[article].clone();
    tour.send(Message::FocusWorld(Point::new(card.x + card.width / 2.0, card.y + 200.0)));
    tour.settle();
    tour.send(Message::ZoomBy { factor: 2.5, cursor: Point::new(720.0, 450.0) });
    tour.settle();
    std::thread::sleep(UPLOAD_GRACE);
    tour.shot("article-at-2.5x");
    tour.send(Message::ZoomBy { factor: 0.06 / tour.app.camera.zoom, cursor: Point::new(720.0, 450.0) });
    tour.settle();
    tour.shot("far-away");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A list item that runs on to a second line — wrapped, or after a newline
/// — starts it under its text, not under its bullet or box; a nested item
/// keeps its indent; and a loose list's items, a blank line apart in the
/// source, stand a blank line apart, as paragraphs do. A numbered list's
/// numbers end in one column past 9, and a numbered task has its number and
/// its box. Drawn from bitmaps, then live under the find bar, whose
/// highlight has to land on the word.
fn wrapped_lists() {
    let board = |_: &ColorTheme| {
        use thinkboard_core::fixtures::node;
        let card = |id: &str, text: &str, (x, y, width, height): (f32, f32, f32, f32)| CanvasNode {
            text: Some(text.to_owned()),
            x,
            y,
            width,
            height,
            ..node(id)
        };
        let tasks = "## Before we go\n\n- [x] Call Ana about the flat, and whether the keys can be left at the café downstairs\n- [ ] Book the 28 tram tour before the morning queue\n- [ ] Pack the adapter\n  and the spare cable\n    - [ ] Ask whether the flat has one already";
        let bullets = "## Lisbon\n\n- Three days in late March, before the jacarandas flower\n    - Alfama on the first evening, fado booked for half past nine\n        - Bring cash: the smaller houses don't take cards\n- Porto after, by the train from Santa Apolónia\n\nBack on the Thursday.";
        let numbered = "8. Land at 14:05 and take the red line from the airport to Saldanha\n\n9. Check in, then walk down the Avenida to the river\n\n10. Dinner";
        let numbered_tasks = "1. [x] Book the ryokan\n2. [ ] Rail passes, and whether the JR Pass covers the Nozomi\n3. [ ] Pocket wifi";
        let quoted = "> - Pastéis at Manteigaria, not Belém: the queue is a quarter of the length\n> - Cash for the tram\n\nAna's advice, mostly.";
        CanvasDocument {
            nodes: vec![
                card("tasks", tasks, (0.0, 0.0, 300.0, 300.0)),
                card("bullets", bullets, (340.0, 0.0, 300.0, 300.0)),
                card("numbered", numbered, (0.0, 340.0, 300.0, 210.0)),
                card("quoted", quoted, (340.0, 340.0, 300.0, 210.0)),
                card("numbered tasks", numbered_tasks, (0.0, 590.0, 300.0, 150.0)),
            ],
            edges: vec![],
            extra: serde_json::Map::new(),
        }
    };
    let mut tour = Tour::new("wrapped_lists", first_launch(board));
    tour.shot("lists");
    tour.chord(Modifiers::COMMAND, "f");
    tour.type_text("spare");
    tour.shot("found-on-a-second-line");
}

/// Ticking tasks off by their boxes: on a card not yet selected, a nested
/// one, and undo; a click on the words, two quick clicks on a box and a drag
/// that starts on one, none of which may tick anything.
fn tasks() {
    let board = |_: &ColorTheme| {
        use thinkboard_core::fixtures::node;
        let list = "## Before we go\n\n- [x] Book the ryokan\n- [ ] Rail passes\n    - [ ] JR Pass or regional?\n- [ ] Pocket wifi";
        CanvasDocument {
            nodes: vec![CanvasNode { text: Some(list.to_owned()), width: 320.0, height: 220.0, ..node("list") }],
            edges: vec![],
            extra: serde_json::Map::new(),
        }
    };
    let mut tour = Tour::new("tasks", first_launch(board));
    let text = |tour: &Tour| tour.app.nodes[0].text.clone().unwrap_or_default();
    tour.shot("start");

    // Under the pointer, a box rings, as a vault's Primary theme rings one.
    tour.move_to(task_box(&tour, 0, 3));
    tour.wait(Duration::from_millis(250));
    tour.shot("a-box-under-the-pointer");

    tour.hand_click(task_box(&tour, 0, 1));
    assert!(text(&tour).contains("- [x] Rail passes"), "the first click ticks it: {:?}", text(&tour));
    assert_eq!(tour.app.selected, [0], "and selects the card, as any click on it does");
    tour.shot("ticked-on-the-first-click");

    tour.hand_click(task_box(&tour, 0, 2));
    assert!(text(&tour).contains("    - [x] JR Pass"), "a nested box: {:?}", text(&tour));
    tour.shot("a-nested-one");
    tour.chord(Modifiers::COMMAND, "z");
    assert!(text(&tour).contains("    - [ ] JR Pass"), "one undo takes it back: {:?}", text(&tour));

    // The words beside a box are only a click on the card.
    let before = text(&tour);
    let rail = task_box(&tour, 0, 1);
    tour.click(Point::new(rail.x + 60.0, rail.y));
    assert_eq!(text(&tour), before, "a click on the words ticks nothing");

    // Two quick clicks on a box tick it and clear it, and open no editor.
    let wifi = task_box(&tour, 0, 3);
    tour.hand_click(wifi);
    tour.hand_click(wifi);
    assert_eq!(text(&tour), before, "ticked and cleared again");
    assert!(tour.app.editing.is_none(), "a double-click on a box doesn't edit the card");

    // A drag that starts on a box moves the card.
    let x = tour.app.nodes[0].x;
    let book = task_box(&tour, 0, 0);
    tour.drag(book, Point::new(book.x + 80.0, book.y + 40.0));
    assert!(tour.app.nodes[0].x > x, "the card moved");
    assert_eq!(text(&tour), before, "and nothing was ticked");
    tour.shot("dragged-by-a-box");
}

/// The middle of task `task`'s box on card `index`, found the way a click
/// finds it: the board's own hit test, swept over the card.
fn task_box(tour: &Tour, index: usize, task: u16) -> Point {
    let board = tour.app.board(tour.app.camera);
    let node = &tour.app.nodes[index];
    let from = tour.app.camera.to_screen(Point::new(node.x, node.y));
    let to = tour.app.camera.to_screen(Point::new(node.x + node.width, node.y + node.height));
    let mut hits = Vec::new();
    let mut y = from.y;
    while y < to.y {
        let mut x = from.x;
        while x < to.x {
            if board.task_at(index, Point::new(x, y)) == Some(task) {
                hits.push(Point::new(x, y));
            }
            x += 2.0;
        }
        y += 2.0;
    }
    assert!(!hits.is_empty(), "task {task}'s box is on screen");
    let n = hits.len() as f32;
    Point::new(hits.iter().map(|p| p.x).sum::<f32>() / n, hits.iter().map(|p| p.y).sum::<f32>() / n)
}

/// Keyboard only: after launch, not one click — moving from card to card,
/// editing, adding linked cards, nudging, zooming, colouring from the palette,
/// finding and acting on what was found, and the settings form. What each key
/// changed (the selection, the editor, the camera) is in `notes.txt`.
fn keyboard_only() {
    let mut tour = Tour::new("keyboard_only", first_launch(trip_board));
    frame_trip(&mut tour);
    let first_line = |node: &CanvasNode| node.text.as_deref().unwrap_or_default().lines().next().unwrap_or_default().to_owned();
    let state = move |tour: &Tour| {
        let selected: Vec<String> = tour.app.selected.iter().filter_map(|&i| tour.app.nodes.get(i)).map(first_line).collect();
        let editing = tour.app.editing.as_ref().and_then(|e| tour.app.nodes.get(e.index)).map(first_line);
        let camera = tour.app.camera;
        format!(
            "selected {selected:?}, editing {editing:?}, camera at ({:.0}, {:.0}) zoom {:.2}, {} cards, {} links",
            camera.offset.x, camera.offset.y, camera.zoom, tour.app.nodes.len(), tour.app.edges.len()
        )
    };
    let key = |tour: &mut Tour, what: &str, press: &dyn Fn(&mut Tour)| {
        let before = state(tour);
        press(tour);
        let after = state(tour);
        tour.note(&format!("{what}: {}", if before == after { format!("nothing ({after})") } else { after }));
    };
    tour.note(&format!("start: {}", state(&tour)));
    tour.shot("start");

    // From card to card.
    key(&mut tour, "→ (nothing selected yet)", &|t| t.named(key::Named::ArrowRight));
    key(&mut tour, "→", &|t| t.named(key::Named::ArrowRight));
    key(&mut tour, "↓", &|t| t.named(key::Named::ArrowDown));
    tour.shot("moved-to-sintra");

    // Editing it, and the next card beside it.
    key(&mut tour, "Enter", &|t| t.named(key::Named::Enter));
    key(&mut tour, "typed \" By train.\"", &|t| t.type_text(" By train."));
    key(&mut tour, "Esc", &|t| t.named(key::Named::Escape));
    key(&mut tour, "Tab", &|t| t.named(key::Named::Tab));
    key(&mut tour, "typed \"Book the 9:10\"", &|t| t.type_text("Book the 9:10"));
    tour.shot("a-linked-note");
    key(&mut tour, "Esc", &|t| t.named(key::Named::Escape));
    tour.shot("after-the-linked-note");

    // Moving it, and taking that back.
    key(&mut tour, "⌥→ ×3", &|t| {
        t.hold(Modifiers::ALT);
        for _ in 0..3 {
            t.named(key::Named::ArrowRight);
        }
        t.hold(Modifiers::empty());
    });
    key(&mut tour, "⌘Z", &|t| t.chord(Modifiers::COMMAND, "z"));

    // Colouring from the palette.
    key(&mut tour, "⌘⇧P \"color green\"", &|t| t.palette("color green"));
    tour.shot("coloured");

    // Zooming.
    key(&mut tour, "⌘−", &|t| t.chord(Modifiers::COMMAND, "-"));
    key(&mut tour, "⌘=", &|t| t.chord(Modifiers::COMMAND, "="));
    key(&mut tour, "⌘0", &|t| t.chord(Modifiers::COMMAND, "0"));
    tour.shot("fitted");

    // Finding a card and acting on it.
    key(&mut tour, "⌘F \"eat\"", &|t| {
        t.chord(Modifiers::COMMAND, "f");
        t.type_text("eat");
    });
    key(&mut tour, "Esc (closes the find bar)", &|t| t.named(key::Named::Escape));
    key(&mut tour, "Enter", &|t| t.named(key::Named::Enter));
    tour.shot("editing-what-was-found");
    key(&mut tour, "Esc", &|t| t.named(key::Named::Escape));

    // The settings form.
    tour.palette("settings");
    tour.named(key::Named::Tab);
    tour.shot("settings-first-field");
    tour.named(key::Named::Tab);
    tour.shot("settings-second-field");
    tour.named(key::Named::Escape);
    tour.shot("end");
}

/// Small windows: the board in a window made smaller and smaller — a small
/// laptop's, a short one, a tall narrow one beside another app, and narrower
/// still — with each of the things that float over it: the palette, the
/// settings, the find bar, a card's menu near the edge, a picker and the
/// editor. One sheet per size; the welcome board at the narrowest last.
fn small_windows() {
    const SIZES: [(f32, f32); 4] = [(1024.0, 640.0), (720.0, 480.0), (480.0, 720.0), (360.0, 600.0)];
    let mut tour = Tour::new("small_windows", first_launch(sample_board));
    for (width, height) in SIZES {
        let size = Size::new(width, height);
        tour.resize(size);
        tour.settle();
        let mut sheet = tour.strip(&format!("{}x{}", width as u32, height as u32), Rectangle::new(Point::ORIGIN, size));
        tour.frame(&mut sheet, "board");
        tour.chord(Modifiers::COMMAND | Modifiers::SHIFT, "p");
        tour.frame(&mut sheet, "palette");
        tour.named(key::Named::Escape);
        tour.palette("settings");
        tour.frame(&mut sheet, "settings");
        tour.named(key::Named::Escape);
        tour.chord(Modifiers::COMMAND, "f");
        tour.type_text("trip");
        tour.frame(&mut sheet, "find");
        tour.named(key::Named::Escape);
        // The card nearest the right edge, whose menu has least room.
        let rightmost = (0..tour.app.nodes.len())
            .filter(|&i| {
                let at = tour.node_center(i);
                at.x > 0.0 && at.x < width && at.y > 0.0 && at.y < height
            })
            .max_by(|&a, &b| tour.node_center(a).x.total_cmp(&tour.node_center(b).x));
        if let Some(card) = rightmost {
            tour.right_click(tour.node_center(card));
            tour.frame(&mut sheet, "card menu");
            tour.named(key::Named::Escape);
        }
        tour.palette("theme");
        tour.frame(&mut sheet, "theme picker");
        tour.named(key::Named::Escape);
        if let Some(card) = rightmost {
            tour.send(Message::SelectNode(Some(card)));
            tour.named(key::Named::Enter);
            tour.frame(&mut sheet, "editing");
            tour.named(key::Named::Escape);
        }
        tour.save(sheet, 4);
        tour.note(&format!(
            "{}x{}: zoom {:.2} after the resize; {} of {} cards on screen",
            width as u32,
            height as u32,
            tour.app.camera.zoom,
            (0..tour.app.nodes.len()).filter(|&i| {
                let at = tour.node_center(i);
                at.x > 0.0 && at.x < width && at.y > 0.0 && at.y < height
            }).count(),
            tour.app.nodes.len(),
        ));
    }

    let mut tour = Tour::new("small_windows_welcome", first_launch(canvas_file::scratch_document));
    tour.resize(Size::new(360.0, 600.0));
    tour.settle();
    tour.shot("welcome-360x600");
}

/// A board from a file, driven by a script — what something drawn to look
/// like the app (the promo site's demo) is checked against, and replays.
/// Skipped unless `TOUR_CANVAS` names the `.canvas` and `TOUR_SCRIPT` the
/// script: a step a line, `#` starting a comment line. A place is a world
/// point (`x,y`), or a card by id — its middle, or with `:side` its port.
///
/// - `overlay` — the app as the overlay, over a desktop, rather than in a
///   window (it's launched that way, wherever the line is); `summon`,
///   `dismiss` — its hotkey and Esc.
/// - `size WxH` — the window; `look x,y zoom` — the world point at its centre
///   and the zoom; `fit` — framed as ⌘0 frames it. `shot NAME` — a PNG.
/// - `config KEY VALUE` — a setting, as the config file has it, VALUE in
///   JSON: `config cluster_grid true`.
/// - `clear` — an empty board, the file's cards kept back to `plop`;
///   `plop ID` — the file's card lands, with its links to what's there.
/// - `answer FILE` — AI set up to answer every question with FILE's text
///   (`---` between cards), FILE beside the script; `models ID` — from a
///   provider listing an OpenRouter-like catalog (`CATALOG`), with prices,
///   starting on model ID, answering with the last `answer`'s text.
/// - `record` — record every frame from here (see [`Recording`]);
///   `save NAME` — write them beside the shots as `NAME.json`.
/// - `wait SECS`; `settle` — until whatever is under way has finished.
/// - `point PLACE [SECS]` — the pointer glides there; `click`, `dblclick`,
///   `rightclick` — at the pointer; `drag PLACE… [SECS]` — press, glide
///   through each place, release; `pick LABEL` — glide to what reads LABEL, and click it;
///   `swatch N` — the open card menu's Nth swatch (0 the default), likewise.
/// - `type TEXT` — a key at a time, at a person's pace (`\n` is Return);
///   `key NAME` — `escape`, `enter`, `tab`, `up`, `down` or a character
///   (`[`); `chord MODS KEY` — a shortcut,
///   `cmd 0`. `pan DX,DY [SECS]` — the board panned that far, as by two
///   fingers; `zoom FACTOR [SECS]` — pinched, about the pointer.
/// - `hold MODS`, `release` — modifiers held down over the steps between, as
///   ⌘ is held to bring up the board strip, a `key` pressed under them.
/// - `board FILE` — the board to open, beside the script, instead of
///   `TOUR_CANVAS` (read before launch, wherever the line is).
/// - `open FILE` — another board, beside the script, opened as the palette
///   or the vault browser opens one: on the trail of boards visited, left
///   where it was looked at, for ⌘[ and ⌘] to go back to.
/// - `name ID` — the card made last is called ID from here on.
///
/// Nothing is written back: the board is opened as a scratch one, with its
/// folder for the images and notes on it. Everything runs in real time, a
/// frame at a time, so what's recorded moves as the app moves.
fn canvas() {
    let (Some(path), Some(script)) = (std::env::var_os("TOUR_CANVAS"), std::env::var_os("TOUR_SCRIPT")) else {
        return;
    };
    let script = PathBuf::from(script);
    // Files a script names are beside it.
    let beside = script.parent().expect("its folder").to_owned();
    let script = std::fs::read_to_string(&script).expect("the script");
    // A script can name a board of its own, read before launch as `overlay` is.
    let path = script
        .lines()
        .find_map(|line| line.trim().strip_prefix("board "))
        .map_or_else(|| PathBuf::from(path), |board| beside.join(board.trim()));
    let file = CanvasDocument::load(&path).expect("the board");
    let document = file.clone();
    // The overlay or a window is decided at launch, as the app decides it.
    let overlay = script.lines().any(|line| line.trim() == "overlay");
    let mut app = launch(|_| document, !overlay, path.parent().expect("its folder").to_owned());
    // As `overlay_launch` marks it: set up, its window restyled and its
    // menu-bar icon made, which want a real window and show in no frame.
    app.overlay_configured = overlay;
    app.canvas_path = path.clone();
    let mut tour = Tour::new("canvas", app);
    let mut rec = Recording::default();
    // The last `answer`'s text, which `models` answers with too.
    let mut answer_text: Option<&'static str> = None;

    for (number, line) in script.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (step, rest) = line.split_once(' ').map_or((line, ""), |(step, rest)| (step, rest.trim()));
        let args: Vec<&str> = rest.split_whitespace().collect();
        let secs = |at: usize, default: f32| args.get(at).map_or(default, |s| s.parse().expect("seconds"));
        match step {
            "size" => {
                let (width, height) = rest.split_once('x').expect("WxH");
                tour.resize(Size::new(width.parse().expect("a width"), height.parse().expect("a height")));
            }
            "look" => {
                let (x, y) = rest.split_whitespace().next().and_then(|at| at.split_once(',')).expect("x,y zoom");
                let zoom: f32 = secs(1, 1.0);
                let center = Point::new(tour.viewport.width / 2.0, tour.viewport.height / 2.0);
                tour.send(Message::ZoomBy { factor: zoom / tour.app.camera.zoom, cursor: center });
                tour.settle();
                let delta = center - tour.app.camera.to_screen(Point::new(x.parse().expect("x"), y.parse().expect("y")));
                tour.send(Message::Pan { delta, track: false });
                tour.settle();
            }
            "fit" => {
                tour.send(Message::FitBoard);
                tour.settle();
            }
            "config" => {
                let (key, value) = rest.split_once(' ').expect("KEY VALUE");
                let mut config = serde_json::to_value(&tour.app.config).expect("the config as JSON");
                config[key] = serde_json::from_str(value.trim()).expect("a JSON value");
                tour.app.config = serde_json::from_value(config).expect("a config");
                tour.app.config.sanitize();
                tour.app.cache.clear();
            }
            "shot" => tour.shot(rest),
            // Read before launch; see above.
            "overlay" | "board" => {}
            // The overlay's hotkey, and Esc: `toggle_overlay` and `begin_exit`,
            // each animating in or out over the frames that follow.
            "summon" => tour.send(Message::ToggleOverlay),
            "dismiss" => tour.send(Message::Exit),
            "clear" => {
                tour.app.nodes.clear();
                tour.app.edges.clear();
                tour.app.selected.clear();
                tour.app.cache.clear();
                tour.redraw();
            }
            "plop" => {
                let node = file.nodes.iter().find(|node| node.id == rest).unwrap_or_else(|| panic!("no card {rest:?} in the file")).clone();
                let app = &mut tour.app;
                let notes = app.load_notes(std::slice::from_ref(&node));
                app.notes.extend(notes);
                app.nodes.push(node);
                app.sync_images();
                app.spawning.insert(app.nodes.len() - 1, Instant::now());
                let here: std::collections::HashSet<&str> = app.nodes.iter().map(|node| node.id.as_str()).collect();
                let links: Vec<CanvasEdge> = file
                    .edges
                    .iter()
                    .filter(|edge| (edge.from_node == rest || edge.to_node == rest) && here.contains(edge.from_node.as_str()) && here.contains(edge.to_node.as_str()))
                    .cloned()
                    .collect();
                app.edges.extend(links);
                app.cache.clear();
                // A picture, decoded at the size it's shown at, as a paste's is.
                if let Some(stream) = task::into_stream(tour.app.refresh_snapshots()) {
                    tour.tasks.push(stream);
                }
                rec.frame(&mut tour);
            }
            "answer" => {
                let answer: &'static str = Box::leak(std::fs::read_to_string(beside.join(rest)).expect("the answer").into_boxed_str());
                answer_text = Some(answer);
                // A provider serves a script that lives as long as the process;
                // this one is read at run time, so it's leaked to.
                let script: &'static Script = Box::leak(Box::new(Script {
                    models: &[("qwen/qwen3-30b-a3b", None, None)],
                    answers: Box::leak(vec![("", answer)].into_boxed_slice()),
                    reject_key: false,
                    text_only: false,
                }));
                configure(&mut tour, &Provider::start(script).url);
            }
            // OpenRouter's kind of list to choose from — free models, a router
            // to them, priced ones, some reading images — answering with the
            // last `answer`'s text; `models ID` starts on that model.
            "models" => {
                let answer = answer_text.unwrap_or("");
                let script: &'static Script = Box::leak(Box::new(Script {
                    models: CATALOG,
                    answers: Box::leak(vec![("", answer)].into_boxed_slice()),
                    reject_key: false,
                    text_only: false,
                }));
                tour.app.config.ai_url = Provider::start(script).url;
                tour.app.config.ai_model = rest.trim().to_owned();
            }
            "record" => rec.start(),
            "save" => rec.save(&tour, rest),
            "wait" => rec.wait(&mut tour, secs(0, 1.0)),
            "settle" => {
                while !tour.app.ai.streams.is_empty() || tour.app.transitioning() {
                    rec.frame(&mut tour);
                }
                rec.wait(&mut tour, 0.1);
            }
            "point" => {
                let to = place(&tour, args[0]);
                rec.glide(&mut tour, to, secs(1, 0.6));
            }
            "drag" => {
                // Out of a port, it's a link being drawn; off every card, a
                // marquee: said so in the recording, since the board's
                // gestures aren't app state.
                rec.connecting = card_at_port(&tour);
                let world = tour.app.camera.to_world(tour.cursor);
                let on_card = tour.app.nodes.iter().any(|node| arrange::node_world_rect(node).contains(world));
                rec.marquee = (rec.connecting.is_none() && !on_card).then_some(tour.cursor);
                rec.button(&mut tour, mouse::Button::Left, true);
                // Through each place in turn, the time shared by distance; a
                // bare number last is how long it all takes.
                let (places, secs) = match args.last().and_then(|last| last.parse::<f32>().ok()) {
                    Some(secs) => (&args[..args.len() - 1], secs),
                    None => (&args[..], 0.7),
                };
                let mut from = tour.cursor;
                let stops: Vec<Point> = places.iter().map(|at| place(&tour, at)).collect();
                let total: f32 = stops.iter().fold((0.0, from), |(sum, at), &to| (sum + at.distance(to), to)).0;
                for to in stops {
                    let share = if total > 0.0 { from.distance(to) / total } else { 1.0 };
                    rec.glide(&mut tour, to, secs * share);
                    from = to;
                }
                rec.button(&mut tour, mouse::Button::Left, false);
                rec.connecting = None;
                rec.marquee = None;
                rec.wait(&mut tour, 0.05);
            }
            "click" | "rightclick" => {
                let button = if step == "click" { mouse::Button::Left } else { mouse::Button::Right };
                rec.button(&mut tour, button, true);
                rec.button(&mut tour, button, false);
                rec.wait(&mut tour, 0.05);
            }
            "dblclick" => {
                for _ in 0..2 {
                    rec.button(&mut tour, mouse::Button::Left, true);
                    rec.button(&mut tour, mouse::Button::Left, false);
                    rec.frame(&mut tour);
                }
            }
            "pick" => {
                let to = tour.label(rest);
                rec.glide(&mut tour, Point::new(to.x - 10.0, to.y), 0.45);
                rec.wait(&mut tour, 0.25);
                rec.button(&mut tour, mouse::Button::Left, true);
                rec.button(&mut tour, mouse::Button::Left, false);
            }
            "swatch" => {
                // Where `App::color_row` puts it, found from Delete, the row
                // at the menu's foot — the menu is moved in from the window's
                // edges, so where it was opened isn't where it is. A swatch
                // has no text to find. A row's text starts where the swatches
                // do, 16 px into the panel; the swatch row's middle is 42.1 px
                // above the first row's (half a 30.2 px row, a 1 px rule with
                // 4 px either side, half the 36 px swatch row), and each row
                // between — Ask AI — adds a row, a rule and its gaps.
                let row = tour.label_bounds("Delete");
                let between = if tour.app.config.ai_enabled() { 1.0 } else { 0.0 };
                let n: f32 = rest.parse().expect("a swatch number");
                let to = Point::new(row.x + n * 30.0 + 12.0, row.center_y() - 42.1 - between * 39.2);
                rec.glide(&mut tour, to, 0.45);
                rec.wait(&mut tour, 0.25);
                rec.button(&mut tour, mouse::Button::Left, true);
                rec.button(&mut tour, mouse::Button::Left, false);
            }
            "zoom" => {
                // A pinch: the board zoomed by FACTOR about the pointer over
                // SECS, a little a frame, the app's own easing following it.
                let factor: f32 = args[0].parse().expect("a factor");
                rec.zoom(&mut tour, factor, secs(1, 1.2));
            }
            "pan" => {
                // A two-finger pan, eased: by (dx, dy) screen px over SECS.
                let (dx, dy) = args[0].split_once(',').expect("dx,dy");
                let by = Vector::new(dx.parse().expect("dx"), dy.parse().expect("dy"));
                rec.pan(&mut tour, by, secs(1, 0.8));
            }
            "chord" => {
                // `cmd 0`, `cmd shift p`: the modifiers held, the key pressed.
                let (key, held) = args.split_last().expect("a key");
                rec.chord(&mut tour, modifiers(held), key);
            }
            "hold" => rec.hold(&mut tour, modifiers(&args)),
            "release" => rec.hold(&mut tour, Modifiers::empty()),
            "open" => {
                tour.send(Message::OpenListedBoard(beside.join(rest)));
                tour.settle();
            }
            "type" => {
                let text = rest.replace("\\n", "\n");
                rec.type_text(&mut tour, &text);
            }
            "key" => {
                let key = match rest {
                    "escape" => Key::Named(key::Named::Escape),
                    "enter" => Key::Named(key::Named::Enter),
                    "tab" => Key::Named(key::Named::Tab),
                    "down" => Key::Named(key::Named::ArrowDown),
                    "up" => Key::Named(key::Named::ArrowUp),
                    _ if rest.chars().count() == 1 => Key::Character(rest.into()),
                    _ => panic!("no such key {rest:?}"),
                };
                // Under modifiers held, it's a shortcut, and said so.
                if !tour.modifiers.is_empty() {
                    rec.keys = Some(written(tour.modifiers, rest));
                }
                rec.key(&mut tour, key, None);
                rec.wait(&mut tour, 0.1);
            }
            "name" => {
                let app = &mut tour.app;
                let node = app.nodes.last_mut().expect("a card made");
                let old = std::mem::replace(&mut node.id, rest.to_owned());
                for edge in &mut app.edges {
                    for end in [&mut edge.from_node, &mut edge.to_node] {
                        if *end == old {
                            *end = rest.to_owned();
                        }
                    }
                }
                rec.rename(&old, rest);
            }
            _ => panic!("line {}: no such step {step:?}", number + 1),
        }
    }
}

/// A script's modifiers, `cmd shift`, as held.
fn modifiers(names: &[&str]) -> Modifiers {
    names.iter().fold(Modifiers::empty(), |held, name| {
        held | match *name {
            "cmd" => Modifiers::COMMAND,
            "shift" => Modifiers::SHIFT,
            "alt" => Modifiers::ALT,
            _ => panic!("no such modifier {name:?}"),
        }
    })
}

/// A shortcut as the app writes its keys: `⌘0`, `⇧⌘P` — `key` after the
/// modifiers, or none.
fn written(modifiers: Modifiers, key: &str) -> String {
    let mut written = String::new();
    for (held, glyph) in [(Modifiers::CTRL, "⌃"), (Modifiers::ALT, "⌥"), (Modifiers::SHIFT, "⇧"), (Modifiers::COMMAND, "⌘")] {
        if modifiers.contains(held) {
            written.push_str(glyph);
        }
    }
    written.push_str(&key.to_uppercase());
    written
}

/// Where a script's place is on screen: a world point `x,y`, or a card by id
/// — its middle, or with `:side` the port on that side.
fn place(tour: &Tour, place: &str) -> Point {
    if let Some((x, y)) = place.split_once(',')
        && let (Ok(x), Ok(y)) = (x.parse(), y.parse())
    {
        return tour.app.camera.to_screen(Point::new(x, y));
    }
    let (id, side) = place.split_once(':').map_or((place, None), |(id, side)| (id, Some(side)));
    let node = tour.app.nodes.iter().find(|node| node.id == id).unwrap_or_else(|| panic!("no card {id:?}"));
    let rect = tour.app.camera.rect_to_screen(arrange::node_world_rect(node));
    match side {
        Some("left") => Point::new(rect.x, rect.center_y()),
        Some("right") => Point::new(rect.x + rect.width, rect.center_y()),
        Some("top") => Point::new(rect.center_x(), rect.y),
        Some("bottom") => Point::new(rect.center_x(), rect.y + rect.height),
        Some(side) => panic!("no side {side:?}"),
        None => rect.center(),
    }
}

/// The card and side whose port the pointer is on, if it's on one.
fn card_at_port(tour: &Tour) -> Option<(String, &'static str)> {
    tour.app.nodes.iter().find_map(|node| {
        let rect = tour.app.camera.rect_to_screen(arrange::node_world_rect(node));
        let ports = [
            ("left", Point::new(rect.x, rect.center_y())),
            ("right", Point::new(rect.x + rect.width, rect.center_y())),
            ("top", Point::new(rect.center_x(), rect.y)),
            ("bottom", Point::new(rect.center_x(), rect.y + rect.height)),
        ];
        ports.into_iter().find(|(_, at)| at.distance(tour.cursor) < 2.0).map(|(side, _)| (node.id.clone(), side))
    })
}

/// A scene played a frame at a time and, from `record` on, written down: each
/// frame's time, the window, how far the overlay is summoned, the pointer, the
/// camera, every card's place, size and text, the links, which cards are
/// springing into place, the shimmer over what a question read, what's
/// selected, the clusters zooming out shows, the open panel, the board strip
/// and the theme on the board, which board it is, the card being edited — its
/// text, its caret and the editor's box — and the open menu; and what the
/// board's own gestures don't leave in the app's state, which the scene knows
/// instead: a button or a shortcut pressed, keys held, a link being drawn out
/// of a port, a marquee being dragged. What a
/// gesture *does* is the app's to decide — where a card lands, how it grows,
/// when an answer's cards restack — so a replay of it elsewhere is taken from
/// here rather than worked out again.
#[derive(Default)]
struct Recording {
    started: Option<Instant>,
    frames: Vec<serde_json::Value>,
    /// The button pressed since the last frame, for the frame to say so.
    pressed: Option<&'static str>,
    /// The shortcut pressed since the last frame, as its keys are written.
    keys: Option<String>,
    connecting: Option<(String, &'static str)>,
    /// Where a marquee being dragged began; the pointer is its other corner.
    marquee: Option<Point>,
}

/// How long a frame is: a 60 Hz display's.
const FRAME: Duration = Duration::from_millis(16);

impl Recording {
    fn start(&mut self) {
        self.started = Some(Instant::now());
        self.frames.clear();
    }

    /// One frame: the runtime's work for it — tasks, timers, animation ticks,
    /// a caret waiting on layout — a draw (the editor highlights in its draw),
    /// and, recording, a note of it all. Then the rest of the frame passes.
    fn frame(&mut self, tour: &mut Tour) {
        let began = Instant::now();
        tour.pump();
        tour.timers();
        if tour.app.transitioning() {
            tour.send(Message::Tick(Instant::now()));
        }
        if tour.app.editing.as_ref().is_some_and(|e| e.pending_caret.is_some()) {
            tour.operate(Box::new(Noop));
            tour.send(Message::PlaceEditorCaret);
        }
        // The redraw a window sends each frame, and what it says: the board
        // times ⌘ held by itself on these, and says when it's been long
        // enough. `draw` sends one too, but only for the buttons' sake.
        tour.deliver(vec![Event::Window(window::Event::RedrawRequested(Instant::now()))]);
        tour.draw();
        if let Some(started) = self.started {
            let frame = self.note(tour, started.elapsed().as_secs_f32());
            self.frames.push(frame);
        }
        std::thread::sleep(FRAME.saturating_sub(began.elapsed()));
    }

    fn wait(&mut self, tour: &mut Tour, secs: f32) {
        let until = Instant::now() + Duration::from_secs_f32(secs);
        while Instant::now() < until {
            self.frame(tour);
        }
    }

    /// The pointer moved to `to` over `secs`, easing in and out, a move a frame.
    fn glide(&mut self, tour: &mut Tour, to: Point, secs: f32) {
        let from = tour.cursor;
        let frames = (secs / FRAME.as_secs_f32()).round().max(1.0) as usize;
        for i in 1..=frames {
            let t = i as f32 / frames as f32;
            let e = if t < 0.5 { 4.0 * t * t * t } else { 1.0 - (-2.0 * t + 2.0).powi(3) / 2.0 };
            let at = Point::new(from.x + (to.x - from.x) * e, from.y + (to.y - from.y) * e);
            tour.cursor = at;
            tour.deliver(vec![Event::Mouse(mouse::Event::CursorMoved { position: at })]);
            self.frame(tour);
        }
    }

    fn button(&mut self, tour: &mut Tour, button: mouse::Button, down: bool) {
        if down {
            self.pressed = Some(if button == mouse::Button::Right { "right" } else { "left" });
        }
        let event = if down { mouse::Event::ButtonPressed(button) } else { mouse::Event::ButtonReleased(button) };
        tour.deliver(vec![Event::Mouse(event)]);
        tour.draw();
    }

    /// One key, delivered without settling — a settle would play whatever's
    /// moving to its end between two frames — and drawn.
    fn key(&mut self, tour: &mut Tour, key: Key, text: Option<&str>) {
        let physical = key::Physical::Unidentified(key::NativeCode::Unidentified);
        let modifiers = tour.modifiers;
        tour.deliver(vec![
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: key.clone(),
                modified_key: key.clone(),
                physical_key: physical,
                location: keyboard::Location::Standard,
                modifiers,
                text: text.map(Into::into),
                repeat: false,
            }),
            Event::Keyboard(keyboard::Event::KeyReleased {
                key: key.clone(),
                modified_key: key,
                physical_key: physical,
                location: keyboard::Location::Standard,
                modifiers,
            }),
        ]);
        tour.draw();
    }

    /// The board panned by `by` (screen px) over `secs`, eased, a part a frame.
    fn pan(&mut self, tour: &mut Tour, by: Vector, secs: f32) {
        let frames = (secs / FRAME.as_secs_f32()).round().max(1.0) as usize;
        let ease = |t: f32| if t < 0.5 { 4.0 * t * t * t } else { 1.0 - (-2.0 * t + 2.0).powi(3) / 2.0 };
        for i in 1..=frames {
            let step = ease(i as f32 / frames as f32) - ease((i - 1) as f32 / frames as f32);
            tour.send(Message::Pan { delta: by * step, track: false });
            self.frame(tour);
        }
    }

    /// The board zoomed by `factor` about the pointer over `secs`: an equal
    /// share a frame, as a pinch reports it.
    fn zoom(&mut self, tour: &mut Tour, factor: f32, secs: f32) {
        let frames = (secs / FRAME.as_secs_f32()).round().max(1.0) as usize;
        let step = factor.powf(1.0 / frames as f32);
        for _ in 0..frames {
            tour.send(Message::ZoomBy { factor: step, cursor: tour.cursor });
            self.frame(tour);
        }
    }

    /// A shortcut: `modifiers` held and `key` pressed, delivered without
    /// settling; the frame says which keys, written as the app writes them.
    fn chord(&mut self, tour: &mut Tour, modifiers: Modifiers, key: &str) {
        self.keys = Some(written(modifiers, key));
        tour.modifiers = modifiers;
        tour.deliver(vec![Event::Keyboard(keyboard::Event::ModifiersChanged(modifiers))]);
        self.key(tour, Key::Character(key.into()), None);
        tour.modifiers = Modifiers::empty();
        tour.deliver(vec![Event::Keyboard(keyboard::Event::ModifiersChanged(Modifiers::empty()))]);
        self.frame(tour);
    }

    /// `modifiers` held down from here — or, empty, let go — with the frames
    /// going on meanwhile: ⌘ held by itself long enough brings up the board
    /// strip, and its release lands on the board it highlights.
    fn hold(&mut self, tour: &mut Tour, modifiers: Modifiers) {
        tour.modifiers = modifiers;
        tour.deliver(vec![Event::Keyboard(keyboard::Event::ModifiersChanged(modifiers))]);
        self.frame(tour);
    }

    /// `text` typed a key at a time at a person's pace: a little longer after
    /// a space, longer after a line, never quite even.
    fn type_text(&mut self, tour: &mut Tour, text: &str) {
        let mut seed: u32 = 7;
        for c in text.chars() {
            if c == '\n' {
                self.key(tour, Key::Named(key::Named::Enter), Some("\n"));
            } else {
                let s = c.to_string();
                self.key(tour, Key::Character(s.as_str().into()), Some(&s));
            }
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            let jitter = (seed >> 16) % 40;
            let pause = match c {
                '\n' => 170,
                ' ' => 60,
                _ => 30,
            } + jitter * 3 / 4;
            self.wait(tour, pause as f32 / 1000.0);
        }
    }

    /// What one frame shows, as JSON.
    fn note(&mut self, tour: &Tour, t: f32) -> serde_json::Value {
        let app = &tour.app;
        let world = app.camera.to_world(Point::new(tour.viewport.width / 2.0, tour.viewport.height / 2.0));
        let end = |end: crate::model::EdgeEnd| if end == crate::model::EdgeEnd::Arrow { "arrow" } else { "none" };
        let nodes: Vec<serde_json::Value> = app
            .nodes
            .iter()
            .enumerate()
            .map(|(index, node)| {
                serde_json::json!({
                    "id": node.id,
                    "type": node.kind,
                    "x": node.x,
                    "y": node.y,
                    "width": node.width,
                    "height": node.height,
                    "text": node.text,
                    "file": node.file,
                    "url": node.url(),
                    "color": node.color,
                    "spawn": app.spawning.get(&index).map(|since| since.elapsed().as_secs_f32()),
                })
            })
            .collect();
        let edges: Vec<serde_json::Value> = app
            .edges
            .iter()
            .map(|edge| {
                serde_json::json!({
                    "id": edge.id,
                    "fromNode": edge.from_node,
                    "fromSide": edge.from_side,
                    "toNode": edge.to_node,
                    "toSide": edge.to_side,
                    "fromEnd": end(edge.from_end()),
                    "toEnd": end(edge.to_end()),
                    "color": edge.extra.get("color"),
                })
            })
            .collect();
        let flows: Vec<serde_json::Value> = app
            .ai
            .flows
            .iter()
            .map(|flow| {
                serde_json::json!({
                    "nodes": flow.nodes,
                    "edges": flow.edges,
                    "target": flow.target,
                    "age": flow.since.elapsed().as_secs_f32(),
                })
            })
            .collect();
        let selected: Vec<&str> = app.selected.iter().filter_map(|&i| app.nodes.get(i)).map(|node| node.id.as_str()).collect();
        let clusters: Vec<serde_json::Value> = app
            .clusters
            .list
            .iter()
            .map(|cluster| {
                let b = cluster.bounds;
                serde_json::json!({
                    "bounds": [b.x, b.y, b.width, b.height],
                    "text": cluster.text,
                    "fontSize": cluster.font_size,
                    "image": cluster.image_id,
                })
            })
            .collect();
        let cluster_links: Vec<[usize; 2]> = app.clusters.links.iter().map(|link| [link.from, link.to]).collect();
        // The cluster grid's taken cells, shape by shape, each as its outline
        // round them — unpadded, in world units; the page pads and rounds
        // them at its zoom, as `Board::draw_cells` does — while they show,
        // and how far: the flash a tidy, a gather or a new size or shape
        // puts them up for (`App::cells_shown`). Not a dragged cluster's,
        // which is the board's own to fade.
        let cells_shown = app.cells_shown(Instant::now());
        let cells: Vec<Vec<[f32; 2]>> = app
            .config
            .topic_grid()
            .filter(|_| cells_shown > 0.0)
            .map(|grid| {
                // As the board draws them: from its clusters.
                let groups = app.clusters.list.iter().map(|c| ((c.bounds.x, c.bounds.y, c.bounds.width, c.bounds.height), c.members.as_slice()));
                let claimed = thinkboard_core::cells::topics_of(&app.nodes, groups, &app.clusters.links).claimed(&app.nodes);
                grid.regions(&claimed)
                    .iter()
                    .flat_map(|region| grid.outline(region, 0.0))
                    .map(|outline| outline.into_iter().map(|(x, y)| [x, y]).collect())
                    .collect()
            })
            .unwrap_or_default();
        let editing = app.editing.as_ref().and_then(|editing| {
            let node = app.nodes.get(editing.index)?;
            let editor = app.editor_box(editing.index)?;
            let caret = editing.content.cursor().position;
            Some(serde_json::json!({
                "id": node.id,
                "text": editing.content.text(),
                "caret": [caret.line, caret.column],
                "box": [editor.origin.x, editor.origin.y, editor.width, editor.height],
                "centered": editor.centered,
            }))
        });
        // The open panel, as its view draws it — the palette's or the theme
        // picker's rows, from the very functions the views call.
        let rgba = |c: iced::Color| [c.r, c.g, c.b, c.a];
        let row = |row: &picker::Row| {
            serde_json::json!({
                "title": row.title,
                "matched": row.matched.iter().map(|range| [range.start, range.end]).collect::<Vec<_>>(),
                "detail": row.detail,
                "detailTint": row.detail_tint.map(rgba),
                "gauge": row.gauge.map(|(mark, lit, color)| serde_json::json!([mark, lit, rgba(color)])),
                "flag": row.flag.map(|_| "picture"),
                "keys": row.keys,
                "enabled": row.enabled,
            })
        };
        let panel = if let Some(state) = &app.command_palette {
            let (rows, headers) = command::rows(app, state);
            Some(serde_json::json!({
                "kind": "command",
                "query": state.query,
                "selected": state.selected,
                "offset": state.offset,
                "rows": rows.iter().map(row).collect::<Vec<_>>(),
                "headers": headers.iter().map(|header| serde_json::json!([header.heads, header.label])).collect::<Vec<_>>(),
            }))
        } else if let Some(picker) = &app.model_picker {
            let (rows, headers) = app.model_rows(picker);
            Some(serde_json::json!({
                "kind": "model",
                "query": picker.state.query,
                "selected": picker.state.selected,
                "offset": picker.state.offset,
                "rows": rows.iter().map(row).collect::<Vec<_>>(),
                "headers": headers
                    .iter()
                    .map(|header| {
                        serde_json::json!([
                            header.heads,
                            header.label,
                            header.tint.map(rgba),
                            header.warning.as_ref().map(|(words, color)| serde_json::json!([words, rgba(*color)])),
                        ])
                    })
                    .collect::<Vec<_>>(),
            }))
        } else {
            app.theme_picker.as_ref().map(|picker| {
                serde_json::json!({
                    "kind": "theme",
                    "query": picker.state.query,
                    "selected": picker.state.selected,
                    "offset": picker.state.offset,
                    "rows": app.theme_rows(picker).iter().map(row).collect::<Vec<_>>(),
                    "headers": [],
                })
            })
        };
        // The theme on the board: the one previewed, while the picker's open.
        let theme = match &app.theme_picker {
            Some(_) => app.highlighted_theme_name().unwrap_or_default(),
            None => app.config.theme.clone(),
        };
        let menu = app.context_menu.as_ref().map(|menu| {
            let kind = match menu.kind {
                ContextMenuKind::Canvas { .. } => "canvas",
                ContextMenuKind::Node => "card",
                ContextMenuKind::Link => "link",
            };
            // What it holds, off the conditions its view builds from: a
            // card's menu varies with the selection, the board's toggles say
            // whether they're on.
            let items = match menu.kind {
                ContextMenuKind::Canvas { .. } => serde_json::json!({
                    "autoLayout": app.config.auto_layout,
                    "snap": app.config.snap_to_grid,
                    // The cluster grid's rows, when it offers them: whether
                    // they're the selected clusters'.
                    "clusters": app.cluster_menu_rows(),
                }),
                _ => serde_json::json!({
                    "ai": app.config.ai_enabled(),
                    "askAi": app.config.ai_enabled().then(|| app.ask_ai_menu_words()),
                    "group": app.groupable_selection(),
                    "background": app.selected_image_file().is_some(),
                    "layout": app.selected.len() > 1,
                    "count": app.selected.len(),
                }),
            };
            serde_json::json!({ "kind": kind, "x": menu.screen.x, "y": menu.screen.y, "items": items })
        });
        // The board strip, from what its view draws: the boards it shows,
        // each outlined as it is there — cards as `[x, y, width, height,
        // colour, frame]`, links as their two ends — and which is lit.
        let strip = app.strip_boards().map(|(boards, highlight)| {
            let boards: Vec<serde_json::Value> = boards
                .iter()
                .map(|board| {
                    let cards: Vec<serde_json::Value> = board
                        .outline
                        .cards
                        .iter()
                        .map(|shape| {
                            let r = shape.rect;
                            let color = shape.color.map(|c| [c.r, c.g, c.b, c.a]);
                            serde_json::json!([r.x, r.y, r.width, r.height, color, shape.frame])
                        })
                        .collect();
                    let links: Vec<[f32; 4]> = board.outline.links.iter().map(|(a, b)| [a.x, a.y, b.x, b.y]).collect();
                    serde_json::json!({ "name": board.name, "lit": board.index == highlight, "cards": cards, "links": links })
                })
                .collect();
            serde_json::json!({ "boards": boards })
        });
        // What answers just finished cost, under their last cards, as solid
        // as the board draws them this frame.
        let fade = app.config.anim_secs(board::SPENT_FADE);
        let spent: Vec<serde_json::Value> = app
            .ai
            .spent
            .iter()
            .map(|spent| (spent, spent.alpha(fade)))
            .filter(|(_, alpha)| *alpha > 0.0)
            .map(|(spent, alpha)| serde_json::json!({ "node": spent.node, "words": spent.words, "alpha": alpha }))
            .collect();
        serde_json::json!({
            "t": t,
            "viewport": [tour.viewport.width, tour.viewport.height],
            "spent": spent,
            "overlay": app.overlay,
            "reveal": app.reveal,
            "pointer": [tour.cursor.x, tour.cursor.y],
            "pressed": self.pressed.take(),
            "keys": self.keys.take(),
            "held": (!tour.modifiers.is_empty()).then(|| written(tour.modifiers, "")),
            "board": app.canvas_path.file_stem().map(|stem| stem.to_string_lossy()),
            "strip": strip,
            "camera": [world.x, world.y, app.camera.zoom],
            "nodes": nodes,
            "edges": edges,
            "flows": flows,
            "selected": selected,
            "clusters": clusters,
            "clusterLinks": cluster_links,
            "cells": cells,
            "cellsShown": cells_shown,
            "editing": editing,
            "menu": menu,
            "panel": panel,
            "theme": theme,
            "connecting": self.connecting.as_ref().map(|(id, side)| serde_json::json!({ "from": id, "side": side })),
            "marquee": self.marquee.map(|start| [start.x, start.y]),
        })
    }

    /// A card's id changed: every frame so far says the new one, so a replay
    /// sees one card throughout rather than one leaving as another arrives.
    fn rename(&mut self, old: &str, new: &str) {
        fn walk(value: &mut serde_json::Value, old: &str, new: &str) {
            match value {
                serde_json::Value::String(s) if s == old => *s = new.to_owned(),
                serde_json::Value::Array(items) => items.iter_mut().for_each(|item| walk(item, old, new)),
                serde_json::Value::Object(fields) => fields.values_mut().for_each(|field| walk(field, old, new)),
                _ => {}
            }
        }
        for frame in &mut self.frames {
            walk(frame, old, new);
        }
    }

    fn save(&mut self, tour: &Tour, name: &str) {
        let path = tour.out.join(format!("{name}.json"));
        std::fs::write(&path, serde_json::to_string(&self.frames).expect("frames as JSON")).expect("write the recording");
        println!("tour: {} ({} frames)", path.display(), self.frames.len());
        self.started = None;
    }
}

/// Topic cells (`core::cells`), a prototype: a board grown by hand, its vacant
/// cells shown zoomed out, one hovered, a topic started there with a
/// double-click, the topics tidied into cells, and one started from the
/// palette. The board is written beside the shots too, as a file to try it
/// on (`sprawling.canvas`).
fn topic_cells() {
    let mut tour = Tour::new("topic_cells", first_launch(sprawling_board));
    let json = sprawling_board(&tour.app.theme).to_canvas_json().expect("the board as a file");
    std::fs::write(tour.out.join("sprawling.canvas"), json).expect("the board's file");
    // The grid is on by default, and its cells hidden till they're wanted.
    assert!(tour.app.config.cluster_grid, "the cluster grid on by default");
    tour.shot("sprawling");
    // The vacant cell nearest the middle of the view, right-clicked off its
    // middle.
    let grid = tour.app.config.topic_grid().expect("topic cells on");
    let claimed = thinkboard_core::cells::topics(&tour.app.nodes, &tour.app.edges).claimed(&tour.app.nodes);
    let middle = tour.app.camera.to_world(Point::ORIGIN + tour.app.camera.center());
    let (x, y) = grid.center(grid.nearest_vacant((middle.x, middle.y), &grid.taken(&claimed)));
    tour.right_click(tour.app.camera.to_screen(Point::new(x + 400.0, y - 200.0)));
    tour.shot("the-menu-in-a-vacant-cell");
    tour.click_label("Add card");
    tour.type_text("# Topic cells\n\nStarted in the middle of its cell");
    tour.named(key::Named::Escape);
    tour.chord(Modifiers::COMMAND, "0");
    tour.shot("a-topic-started");
    // A topic dragged: the cells' borders show while it's held.
    let grip = tour.app.camera.to_screen(tour.app.clusters.list.first().expect("a topic").bounds.center());
    tour.move_to(grip);
    tour.press(mouse::Button::Left);
    tour.move_to(grip + Vector::new(60.0, 30.0));
    tour.move_to(grip + Vector::new(160.0, 90.0));
    tour.shot("a-topic-dragged");
    tour.release(mouse::Button::Left);
    tour.shot("a-topic-dropped");
    // A marquee over the clusters selects them whole, ringed.
    tour.move_to(Point::new(20.0, 20.0));
    tour.press(mouse::Button::Left);
    tour.move_to(Point::new(300.0, 200.0));
    tour.move_to(Point::new(760.0, 470.0));
    tour.shot("a-marquee-over-clusters");
    tour.release(mouse::Button::Left);
    tour.shot("clusters-selected");
    // One of them dragged takes the rest.
    let selected: std::collections::HashSet<usize> = tour.app.selected.iter().copied().collect();
    let grip = tour
        .app
        .clusters
        .list
        .iter()
        .find(|c| !c.members.is_empty() && c.members.iter().all(|m| selected.contains(m)))
        .map(|c| tour.app.camera.to_screen(c.bounds.center()))
        .expect("a selected cluster");
    tour.move_to(grip);
    tour.press(mouse::Button::Left);
    tour.move_to(grip + Vector::new(40.0, 40.0));
    tour.move_to(grip + Vector::new(120.0, 90.0));
    tour.shot("selected-clusters-dragged");
    tour.release(mouse::Button::Left);
    // Tidied, the selected ones only.
    tour.right_click(Point::new(60.0, 860.0));
    tour.shot("the-menu-with-a-selection");
    tour.click_label("Tidy selected clusters");
    tour.redraw();
    tour.wait(Duration::from_millis(2500));
    tour.shot("selected-clusters-tidied");
    // And gathered, all of them, toward a point right-clicked.
    tour.named(key::Named::Escape);
    tour.send(Message::SelectNode(None));
    tour.chord(Modifiers::COMMAND, "0");
    tour.right_click(Point::new(720.0, 450.0));
    tour.shot("the-menu-to-gather");
    tour.click_label("Gather clusters");
    tour.redraw();
    tour.wait(Duration::from_millis(2500));
    tour.chord(Modifiers::COMMAND, "0");
    tour.shot("gathered");
    // Tidied, all of them: the cells fade in, hold through the tidy, and
    // fade out.
    let mut flash = tour.strip("tidy-flash", Rectangle::new(Point::ORIGIN, VIEWPORT));
    let start = Instant::now();
    tour.send(Message::TidyTopics);
    for at in [200u64, 700, 1300, 2000, 2600, 3200] {
        std::thread::sleep((start + Duration::from_millis(at)).saturating_duration_since(Instant::now()));
        // A frame's draw is its redraw; `redraw` settles, which would wait
        // the flash out.
        tour.pump();
        tour.send(Message::Tick(Instant::now()));
        tour.frame(&mut flash, &format!("+{at} ms"));
    }
    tour.save(flash, 3);
    tour.settle();
    tour.chord(Modifiers::COMMAND, "0");
    tour.shot("tidied");
    // A right-click on a cluster is the board's menu, with the cluster
    // selected — never the menu of a card it stands for, though one lies
    // right under the pointer.
    let (members, card) = {
        let cluster = tour.app.clusters.list.first().expect("a cluster");
        let card = &tour.app.nodes[cluster.members[0]];
        (cluster.members.clone(), Point::new(card.x + card.width / 2.0, card.y + card.height / 2.0))
    };
    tour.right_click(tour.app.camera.to_screen(card));
    let menu = tour.app.context_menu.as_ref().map(|menu| &menu.kind);
    assert!(matches!(menu, Some(ContextMenuKind::Canvas { .. })), "a cluster right-clicked opens the board's menu");
    assert!(members.iter().all(|m| tour.app.selected.contains(m)), "with the cluster selected");
    tour.shot("the-menu-on-a-cluster");
    tour.named(key::Named::Escape);
    tour.send(Message::SelectNode(None));
    tour.chord(Modifiers::COMMAND, "0");
    // Closer, where the cards are drawn rather than their topics.
    tour.app.camera.zoom_around(Point::new(720.0, 300.0), 0.5);
    tour.app.cache.clear();
    tour.shot("tidied-closer");
    tour.chord(Modifiers::COMMAND, "0");
    // Undone, the board as it was, a step each for the tidy and the drag.
    tour.chord(Modifiers::COMMAND, "z");
    tour.chord(Modifiers::COMMAND, "z");
    tour.shot("tidying-undone");
    // The setting's sketch: clusters as they were left, then tidied — at
    // each cell size, since the sketch tidies at the size chosen.
    tour.send(Message::OpenSettingsAt(settings::Field::TopicCells));
    tour.shot("the-setting");
    tour.wait(Duration::from_millis(2600));
    tour.shot("the-setting-tidied");
    tour.click_label("Large");
    tour.wait(Duration::from_millis(2600));
    tour.shot("the-setting-large");
    tour.click_label("Small");
    tour.wait(Duration::from_millis(2600));
    tour.shot("the-setting-small");
    // Another row selected: the sketch holds still, tidied.
    tour.click_label("Layout direction");
    tour.shot("the-setting-unselected");
    tour.click_label("Large");
    tour.click_label("Layout direction");
    tour.shot("the-setting-large-still");
    // Back to the middle size, over the board fitted to the view: the cells
    // show a moment at their new size, and go.
    tour.named(key::Named::Escape);
    tour.chord(Modifiers::COMMAND, "0");
    tour.send(Message::OpenSettingsAt(settings::Field::TopicCellSize));
    tour.wait(Duration::from_millis(300));
    let at = tour.label("Medium");
    tour.move_to(at);
    tour.press(mouse::Button::Left);
    tour.deliver(vec![Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))]);
    tour.wait(Duration::from_millis(800));
    let mut shown = tour.strip("a-new-size-shown", Rectangle::new(Point::ORIGIN, VIEWPORT));
    tour.frame(&mut shown, "held");
    tour.save(shown, 1);
    tour.settle();
    tour.shot("a-new-size-gone");
    tour.named(key::Named::Escape);
    // Tidied, and the board's cells with the clusters as the tidy holds
    // them, zoomed out; zoomed in past them, none.
    tour.palette("tidy clusters");
    tour.chord(Modifiers::COMMAND, "0");
    tour.wheel(Point::new(720.0, 450.0), 2.0);
    tour.shot("cells-with-the-clusters");
    let on = tour.app.camera.to_screen(tour.app.clusters.list.first().expect("a cluster").bounds.center());
    tour.app.camera.zoom_around(on, 0.6);
    tour.app.cache.clear();
    tour.shot("no-cells-among-the-cards");
    // Each of the other shapes: the setting's sketch, tidied, and the board
    // tidied in it, the cells held up by the tidy.
    for (key, _, _) in crate::config::CLUSTER_GRID_SHAPES.into_iter().skip(1) {
        tour.send(Message::OpenSettingsAt(settings::Field::TopicCells));
        tour.send(Message::Settings(settings::Msg::Pick(settings::Field::TopicCells, key.to_owned())));
        tour.settle();
        tour.click_label("Layout direction");
        tour.shot(&format!("the-setting-{key}"));
        tour.named(key::Named::Escape);
        tour.chord(Modifiers::COMMAND, "0");
        tour.settle();
        tour.send(Message::TidyTopics);
        tour.wait(Duration::from_millis(900));
        let mut held = tour.strip(&format!("tidied-{key}"), Rectangle::new(Point::ORIGIN, VIEWPORT));
        tour.frame(&mut held, key);
        tour.save(held, 1);
        tour.settle();
    }
}

/// The Layout & grid section's sketch, in each of its states: a card added
/// to a few linked ones, and with auto-layout, laid out again — across, then
/// down, on the snap grid's dots at two spacings — and held still once
/// another section's row is selected.
fn layout_sketch() {
    let mut tour = Tour::new("layout_sketch", first_launch(canvas_file::scratch_document));
    tour.send(Message::OpenSettingsAt(settings::Field::SnapToGrid));
    tour.settle();
    // From the sketch, beside the section's title, to its last row.
    let title = tour.label_bounds("Layout & grid");
    let top = title.y - 12.0;
    let last = tour.label_bounds("Auto-layout when adding a linked card");
    let bottom = last.y + last.height + 16.0;
    let left = title.x - 16.0;
    let region = Rectangle::new(Point::new(left, top), Size::new(600.0, bottom - top));
    let set = |tour: &mut Tour, field: settings::Field, on: bool| {
        tour.send(Message::Settings(settings::Msg::Toggle(field, on)));
    };
    let states: [(&str, bool, &str, Option<f32>); 5] = [
        ("off", false, "LR", None),
        ("across", true, "LR", None),
        ("down", true, "TD", None),
        ("snapped", false, "LR", Some(20.0)),
        ("snapped-coarse", true, "TD", Some(60.0)),
    ];
    for (name, auto, dir, snap) in states {
        set(&mut tour, settings::Field::AutoLayout, auto);
        tour.send(Message::Settings(settings::Msg::Pick(settings::Field::AutoLayoutDirection, dir.to_owned())));
        set(&mut tour, settings::Field::SnapToGrid, snap.is_some());
        if let Some(size) = snap {
            tour.send(Message::Settings(settings::Msg::Edit(settings::Field::SnapGridSize, size.to_string())));
            tour.send(Message::Settings(settings::Msg::Commit));
        }
        // Another row, to stop it; then its own, to play it from the start.
        tour.click_label("Zoom speed");
        tour.click_label("Snap to grid");
        let mut strip = tour.strip(name, region);
        for (label, ms) in [("start", 150), ("added", 900), ("moving", 600), ("laid-out", 1200)] {
            tour.wait(Duration::from_millis(ms));
            tour.redraw();
            tour.frame(&mut strip, label);
        }
        tour.save(strip, 1);
    }
    tour.click_label("Zoom speed");
    tour.shot("held");
}

const SCENES: &[(&str, fn())] = &[
    ("first_run", first_run),
    ("build_a_board", build_a_board),
    ("double_click_to_add", double_click_to_add),
    ("editing", editing),
    ("tasks", tasks),
    ("wrapped_lists", wrapped_lists),
    ("overlapping", overlapping),
    ("settings", settings),
    ("wayland_summon", wayland_summon),
    ("sign_in", sign_in),
    ("updates", updates),
    ("ask_ai_label", ask_ai_label),
    ("pickers", pickers),
    ("palette_settings", palette_settings),
    ("find", find),
    ("links", links),
    ("groups", groups),
    ("copying_a_chain", copying_a_chain),
    ("pasting_a_flowchart", pasting_a_flowchart),
    ("vault", vault),
    ("switcher", switcher),
    ("big_board", big_board),
    ("overlay", overlay),
    ("themes", themes),
    ("card_kinds", card_kinds),
    ("photos", photos),
    ("arranging", arranging),
    ("topic_cells", topic_cells),
    ("layout_sketch", layout_sketch),
    ("laying_out_a_trip", laying_out_a_trip),
    ("laying_out_a_group", laying_out_a_group),
    ("ai_setup", ai_setup),
    ("ai_answers", ai_answers),
    ("ai_errors", ai_errors),
    ("long_model_list", long_model_list),
    ("outside_changes", outside_changes),
    ("undo_and_clipboard", undo_and_clipboard),
    ("long_cards", long_cards),
    ("keyboard_only", keyboard_only),
    ("offscreen", offscreen),
    ("small_windows", small_windows),
    ("canvas", canvas),
    ("embeds", embeds),
];

/// Not a scene — nothing drawn, so no GPU: the real client, asking a model
/// that reads text only about cards with an image among them.
#[test]
fn a_model_that_reads_text_only_is_asked_again_without_the_images() {
    use thinkboard_core::ai::Event;
    let provider = Provider::start(&TEXT_ONLY);
    let _runtime = RUNTIME.enter();
    let image = vec!["data:image/png;base64,iVBORw0KGgo=".to_owned()];
    let (url, model) = (provider.url.clone(), MODELS[0].0.to_owned());
    let mut events = Box::pin(thinkboard_core::ai::stream(url, model, String::new(), "What's in the picture?".to_owned(), image, 4, false));
    let mut context = Context::from_waker(Waker::noop());
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut seen = Vec::new();
    loop {
        match events.poll_next_unpin(&mut context) {
            Poll::Ready(Some(event)) => seen.push(event),
            Poll::Ready(None) => break,
            Poll::Pending => {
                assert!(Instant::now() < deadline, "no end to it: {seen:?}");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
    // Said before the answer, which then comes as it would have.
    assert_eq!(seen.first(), Some(&Event::ImagesLeftOut), "{seen:?}");
    let answer: String = seen.iter().filter_map(|event| if let Event::Delta(text) = event { Some(text.as_str()) } else { None }).collect();
    assert_eq!(answer, "Going by the cards alone: a long weekend in Lisbon in October.");
    assert_eq!(seen.last(), Some(&Event::Done));
}

/// Scenes run only when named in `TOUR`: checks too long to sit in every
/// run — `growing_lines` types for two minutes.
const ON_REQUEST: &[(&str, fn())] = &[("growing_lines", growing_lines)];

#[test]
#[ignore = "renders to PNGs for a person to look at; needs a GPU adapter"]
fn tour() {
    let only = std::env::var("TOUR").ok();
    let named = |name: &str| only.as_deref().is_some_and(|only| only.split(',').any(|o| o == name));
    for (name, scene) in SCENES {
        if only.is_none() || named(name) {
            scene();
        }
    }
    for (name, scene) in ON_REQUEST {
        if named(name) {
            scene();
        }
    }
}
