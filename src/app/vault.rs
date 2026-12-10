//! The vault browser: a quick switcher over every `.canvas` file in the
//! configured Obsidian vault, sharing the command palette's panel
//! ([`super::picker`]) and its keyboard handling.
//!
//! A vault is a **scope, not a mode**. It says where to look for boards and
//! which folder a canvas's `file` paths resolve against — it doesn't replace
//! opening a canvas from anywhere else, which still works by dialog or by
//! dropping one on the window.
//!
//! The walk itself is off the UI thread: a vault can hold thousands of files,
//! and the panel has to appear on the keystroke that asked for it. So the last
//! scan is kept on the `App` and shown immediately, with a fresh one running
//! behind it that swaps in when it lands. Nothing watches the vault — the
//! external-change watch is deliberately one file (see `sync`), and walking a
//! whole vault on a timer would undo that.

use std::path::PathBuf;

use iced::{Element, Task};

use super::picker::{self, Panel, Row, Shell};
use super::{App, Message};
use crate::canvas::text_raster;
use thinkboard_core::vault;

/// Keyboard nav while the browser is open. Enter is the input's `on_submit`.
pub(crate) fn key_event(
    event: iced::Event,
    _status: iced::event::Status,
    _window: iced::window::Id,
) -> Option<Message> {
    picker::panel_key(&event, Panel::Vault)
}

impl App {
    /// Whether a vault has been configured — what "Switch canvas" and Cmd+O
    /// gate on, since without one there's nothing to list.
    pub(super) fn has_vault(&self) -> bool {
        !self.config.vault.trim().is_empty()
    }

    /// The configured vault root, if there is one.
    pub(super) fn vault_path(&self) -> Option<PathBuf> {
        self.has_vault().then(|| PathBuf::from(self.config.vault.trim()))
    }

    /// Cmd/Ctrl+O and the "Switch canvas" command: the browser when there's a
    /// vault to browse, the ordinary open dialog when there isn't — so the
    /// single-canvas flow is untouched for anyone who never sets one.
    pub(super) fn switch_canvas(&mut self) -> Task<Message> {
        if self.has_vault() {
            self.open_vault_browser()
        } else {
            Task::done(Message::CanvasAction("open_board".to_owned()))
        }
    }

    /// Opens the browser over whatever the last scan found, and starts a fresh
    /// one. Showing the cached list first is what makes reopening instant; the
    /// rescan is what keeps it honest when boards were added or renamed.
    pub(super) fn open_vault_browser(&mut self) -> Task<Message> {
        let Some(root) = self.vault_path() else {
            return Task::none();
        };
        let opened = self.open_panel(Panel::Vault);
        self.vault_browser = Some(picker::State::default());

        Task::batch([opened, self.rescan_vault(root)])
    }

    /// Walks the vault off the UI thread, resolving to [`Message::VaultScanned`]
    /// — the same shape as the rasterizer's and the reclusterer's background
    /// work, which is CPU-bound in a `Task::perform` too.
    ///
    /// The command palette asks for one as well, since typing in it finds
    /// boards: the browser's bargain, the last scan at once and a fresh one
    /// behind it.
    pub(super) fn rescan_vault(&mut self, root: PathBuf) -> Task<Message> {
        self.vault_scanning = true;
        Task::perform(
            async move { vault::scan(&root) },
            |scan| Message::VaultScanned(scan.entries, scan.truncated),
        )
    }

    /// Adopts a finished scan. The highlight is reset rather than carried over:
    /// it indexed the old list, and the row under it may now be a different
    /// board entirely. So is the palette's while a search is typed, whose
    /// boards came from the old list; with nothing typed it lists only the
    /// recent ones, which no scan changes.
    pub(super) fn vault_scanned(&mut self, entries: Vec<vault::CanvasEntry>, truncated: bool) -> Task<Message> {
        if truncated {
            eprintln!(
                "vault: stopped after {} boards — the list is partial (is {} really the vault?)",
                vault::MAX_ENTRIES,
                self.config.vault
            );
        }
        self.vault_canvases = entries;
        self.vault_scanning = false;
        let mut tops = Vec::new();
        if let Some(state) = &mut self.vault_browser {
            tops.push(state.reset(Panel::Vault.list_id()));
        }
        if let Some(state) = &mut self.command_palette
            && !state.query.trim().is_empty()
        {
            tops.push(state.reset(Panel::Command.list_id()));
        }
        Task::batch(tops)
    }

    /// The canvases matching what's been typed, best first.
    pub(super) fn vault_matches(&self, query: &str) -> Vec<usize> {
        vault::rank(&self.vault_canvases, query)
    }

    /// The canvas the highlight is on, resolved through the current ranking.
    /// `None` when the browser is closed or nothing matches what's typed.
    pub(super) fn selected_canvas(&self) -> Option<PathBuf> {
        let state = self.vault_browser.as_ref()?;
        let index = *self.vault_matches(&state.query).get(state.selected)?;
        Some(self.vault_canvases.get(index)?.path.clone())
    }

    /// Opens the highlighted canvas (Enter).
    pub(super) fn open_selected_canvas(&mut self) -> Task<Message> {
        match self.selected_canvas() {
            Some(path) => self.open_listed_board(path),
            None => Task::none(),
        }
    }

    /// Opens a board picked from a list — the browser's or the palette's —
    /// closing whichever listed it.
    pub(super) fn open_listed_board(&mut self, path: PathBuf) -> Task<Message> {
        self.vault_browser = None;
        self.command_palette = None;
        self.open_canvas(path)
    }

    /// Asks for the vault folder. Like the board dialogs, the always-on-top
    /// overlay is dismissed first (it would cover the native dialog) and the
    /// picker opens once it's hidden.
    pub(super) fn choose_vault(&mut self) -> Task<Message> {
        self.command_palette = None;
        self.vault_browser = None;
        if self.overlay {
            return self.hide_window().chain(Task::done(Message::OpenVaultDialog));
        }
        self.vault_dialog()
    }

    /// The folder picker itself. Mirrors `choose_board`'s per-OS handling:
    /// blocking on mac/Windows, the async portal on Linux (whose zbus backend
    /// needs iced's tokio runtime).
    pub(super) fn vault_dialog(&mut self) -> Task<Message> {
        #[cfg(not(target_os = "linux"))]
        {
            let picked = rfd::FileDialog::new()
                .set_title("Choose your Obsidian vault")
                .pick_folder();
            Task::done(Message::VaultChosen(picked))
        }
        #[cfg(target_os = "linux")]
        {
            Task::perform(
                async {
                    rfd::AsyncFileDialog::new()
                        .set_title("Choose your Obsidian vault")
                        .pick_folder()
                        .await
                        .map(|handle| handle.path().to_path_buf())
                },
                Message::VaultChosen,
            )
        }
    }

    /// A vault folder was picked (or the dialog was cancelled). Storing it
    /// drops the cached canvas list, which belonged to the old vault.
    pub(super) fn vault_chosen(&mut self, path: Option<PathBuf>) -> Task<Message> {
        let Some(path) = path else {
            // Cancelled: re-summon the overlay we hid for the dialog.
            return self.resummon_after_dialog(Task::none());
        };
        let theme = self.adopt_vault(path);
        // Summon the board back *before* opening the browser: the browser
        // focuses its input, and on Linux the re-summon builds a whole new
        // window (hiding there means closing), so focusing first would aim at
        // one that's on its way out.
        Task::batch([
            theme,
            self.resummon_after_dialog(Task::none())
                .chain(Task::done(Message::OpenVaultBrowser)),
        ])
    }

    /// Points the app at `path` as its vault: remembers it, re-resolves what
    /// hangs off it, and takes its Obsidian theme.
    ///
    /// Shared by the folder dialog and the welcome board's per-vault buttons.
    /// The dialog path has an overlay to bring back afterwards, which is the
    /// only thing that differs between them.
    pub(super) fn adopt_vault(&mut self, path: PathBuf) -> Task<Message> {
        self.config.vault = path.to_string_lossy().into_owned();
        self.persist_config();
        self.vault_canvases.clear();
        self.settings_drafts
            .insert(super::settings::Field::Vault, self.config.vault.clone());
        // An explicit vault outranks the root inferred from the open canvas, so
        // re-resolve it — the board's images may have been unresolvable until
        // now (a vault copied without its `.obsidian` folder).
        self.rebase_on_vault();
        self.adopt_vault_theme()
    }

    /// Adopts the vault's active Obsidian theme, if it has one and the current
    /// choice is ours to replace, and applies it without a restart.
    pub(super) fn adopt_vault_theme(&mut self) -> Task<Message> {
        if !self.config.adopt_vault_theme() {
            return Task::none();
        }
        self.persist_config();
        self.settings_drafts.insert(
            super::settings::Field::ThemeCss,
            self.config.theme_css.clone().unwrap_or_default(),
        );
        self.apply_theme_css()
    }

    /// Rebuilds the live theme from `config.theme_css` and redraws everything
    /// that baked the old colours in.
    ///
    /// Colours and font *names* take effect immediately. Fonts the theme
    /// embeds as base64 WOFF2 have to reach two separate font systems: the
    /// rasterizer's database, which [`text_raster::add_embedded_fonts`] loads
    /// into directly, and iced's, which takes them as a task. Until both land,
    /// text falls back to the system face rather than showing nothing.
    pub(super) fn apply_theme_css(&mut self) -> Task<Message> {
        // A named theme wins, exactly as it does at startup — `resolve_base` is
        // shared with it, so switching one live and relaunching can't disagree.
        let (mut theme, fonts) = super::theme_store::resolve_base(&self.config);
        theme.use_font(&self.config.font);
        self.adopt_theme(theme, fonts)
    }

    /// Installs a theme and redraws everything that baked the old colours in.
    ///
    /// `fonts` are faces the theme embeds, which only a stylesheet has; they
    /// reach two font systems, the rasterizer's directly and iced's as a task.
    /// Until both land, text falls back to the system face rather than
    /// showing nothing.
    fn adopt_theme(&mut self, theme: crate::theme::Theme, fonts: Vec<Vec<u8>>) -> Task<Message> {
        let loads: Vec<Task<Message>> = fonts
            .iter()
            .map(|data| iced::font::load(data.clone()).discard())
            .collect();
        text_raster::add_embedded_fonts(fonts);

        self.install_theme(theme);
        // Every bitmap on the board has the old colours baked into it, and the
        // cluster labels with them.
        self.drop_text_bitmaps();
        Task::batch(
            loads
                .into_iter()
                .chain([self.refresh_snapshots(), self.schedule_recluster()]),
        )
    }

    /// Re-resolves the open board's base path now that the vault changed, and
    /// reloads the images and notes that hang off it.
    fn rebase_on_vault(&mut self) {
        if self.scratch {
            return; // the scratch board has no file, so no vault-relative paths
        }
        let document = self.current_document();
        let base = super::canvas_file::vault_root(
            &self.canvas_path,
            &document,
            self.vault_path().as_deref(),
        );
        if base == self.base_path {
            return;
        }
        self.base_path = base;
        // Cloned once to release the borrow on `self` that the two loads hold.
        let nodes = self.nodes.clone();
        self.sync_images();
        self.notes = self.load_notes(&nodes);
        self.embeds_for_new_board(false);
        self.cache.clear();
    }

    /// The browser panel.
    pub(super) fn vault_browser_view<'a>(&'a self, state: &'a picker::State) -> Element<'a, Message> {
        let rows: Vec<Row<'a>> = self
            .vault_matches(&state.query)
            .into_iter()
            .filter_map(|index| self.vault_canvases.get(index))
            .map(|entry| Row {
                matched: thinkboard_core::fuzzy::matched(&state.query, entry.name()),
                title: entry.name().into(),
                // Where it lives, so two boards with the same name are
                // distinguishable — and the board that's already open says so.
                detail: if entry.path == self.canvas_path {
                    "open".into()
                } else {
                    entry.folder().into()
                },
                detail_tint: None,
                gauge: None,
                flag: None,
                keys: Vec::new(),
                enabled: true,
                font: None,
                glyph: None,
                press: Message::OpenListedBoard(entry.path.clone()),
            })
            .collect();

        let empty = if self.vault_scanning {
            "Searching the vault…"
        } else if self.vault_canvases.is_empty() {
            "No boards in this vault"
        } else {
            "No matching board"
        };

        picker::view(
            self,
            state,
            Shell {
                panel: Panel::Vault,
                placeholder: "Switch board…",
                glyph: super::chrome::Glyph::Magnifier,
                on_submit: Message::OpenSelectedCanvas,
                verb: "Open",
                loading: None,
                notice: None,
                empty: empty.into(),
                headers: Vec::new(),
                anchor: None,
            },
            rows,
        )
    }
}
