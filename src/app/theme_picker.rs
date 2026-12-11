//! Choosing a theme, with the board under it changing as you scroll.
//!
//! Shares the command palette's panel ([`super::picker`]). What's particular
//! here is the **preview**: moving the highlight applies the theme
//! immediately, so a theme is chosen by seeing it rather than by reading its
//! name, and dismissing puts back the one you had.
//!
//! Preview has to be cheap enough to run on every keypress, and a full theme
//! change isn't — it drops every bitmap and reclusters, which is tens of
//! milliseconds on a large board. The trick is that dropping the bitmaps is the
//! *cheap* half: a card with no bitmap draws its Markdown live, in whatever
//! colours the theme now says. So a preview recolours and invalidates, and the
//! rasterizing is left until a theme is actually chosen.
//!
//! **The vault's themes are listed too** — every one installed in its
//! `.obsidian/themes`, in a section of their own — not only the one Obsidian
//! has on, which the board follows when no theme is named. A vault theme is a
//! stylesheet, often with its fonts embedded, which is too much to read on an
//! arrow press: they're read off the main thread as the panel opens
//! (`Message::VaultThemesRead`), and a theme's fonts reach the font systems
//! the first time it's previewed, once.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use iced::{Element, Task};

use super::picker::{self, Header, Panel, Row, Shell};
use super::theme_store::{self, VAULT_PREFIX};
use super::{App, Message};
use crate::theme::Theme;
use thinkboard_core::theme::ThemeFile;

/// The vault's themes as read, by name (`vault:…`): the theme each
/// stylesheet makes, and the faces it embeds.
pub(crate) type VaultThemes = Vec<(String, Theme, Vec<Vec<u8>>)>;

/// The open picker: the query and highlight, the themes as of opening, and
/// what to put back if it's dismissed.
pub(crate) struct ThemePicker {
    pub state: picker::State,
    /// Read once when the panel opens, with a nameless entry first for
    /// [`no_theme_label`]. Re-reading the directory on every keystroke would put
    /// disk access behind the arrow keys, and a theme appearing mid-scroll would
    /// move the highlight under the user.
    themes: Vec<ThemeFile>,
    /// What naming no theme gives you: the Obsidian stylesheet if one is
    /// configured, else the built-in palette. Resolved when the panel opens, so
    /// the first row can preview like any other.
    unnamed: Theme,
    /// The theme in use before the panel opened, restored on Esc.
    before: Theme,
    /// Its name, for restoring the config and for marking the row.
    before_name: String,
    /// Opened from the settings form's Theme row, and drawn over the form —
    /// see [`App::open_theme_picker_over_settings`].
    pub over_settings: bool,
    /// How many of `themes`, after the nameless first, are the vault's.
    from_vault: usize,
    /// The vault's theme Obsidian has on, by its folder's name.
    obsidians: Option<String>,
    /// The vault's themes, once read.
    read: HashMap<String, (Theme, Vec<Vec<u8>>)>,
    /// The vault themes whose fonts have been loaded, so a preview loads them
    /// once rather than on every pass of the highlight.
    fonts_loaded: HashSet<String>,
}

/// Keyboard nav while the picker is open. Enter is the input's `on_submit`.
pub(crate) fn key_event(
    event: iced::Event,
    _status: iced::event::Status,
    _window: iced::window::Id,
) -> Option<Message> {
    picker::panel_key(&event, Panel::Theme)
}

impl ThemePicker {
    /// Whether the vault's themes have been read, for a shot to wait on.
    #[cfg(test)]
    pub(crate) fn vault_read(&self) -> bool {
        self.from_vault == 0 || !self.read.is_empty()
    }
}

impl App {
    pub(super) fn open_theme_picker(&mut self) -> Task<Message> {
        let opened = self.open_panel(Panel::Theme);

        // The way back to the stylesheet. A named theme wins over
        // `config.theme_css`, so without this row a vault's Obsidian theme
        // becomes unreachable the moment you try one of ours on.
        let mut themes = vec![ThemeFile { name: String::new(), ..ThemeFile::default() }];
        // The vault's own, each a stylesheet in its `.obsidian/themes`.
        let vault = self.vault_path();
        let installed = vault.as_deref().map(thinkboard_core::vault::installed_themes).unwrap_or_default();
        let obsidians = vault.as_deref().and_then(thinkboard_core::vault::active_theme).and_then(|css| {
            css.parent().and_then(|folder| folder.file_name()).map(|name| name.to_string_lossy().into_owned())
        });
        let from_vault = installed.len();
        themes.extend(installed.iter().map(|(name, _)| ThemeFile { name: format!("{VAULT_PREFIX}{name}"), ..ThemeFile::default() }));
        themes.extend(super::theme_store::all());
        // Open on the theme in use, so the first arrow press is a step from
        // where you are rather than a jump to the top of the list.
        let before_name = self.config.theme.trim().to_owned();
        let selected = themes.iter().position(|t| t.name == before_name).unwrap_or(0);

        let mut unnamed = self.config.clone();
        unnamed.theme.clear();
        let (mut unnamed, _) = super::theme_store::resolve_base(&unnamed);
        unnamed.use_font(&self.config.font);

        self.theme_picker = Some(ThemePicker {
            state: picker::State { selected, ..picker::State::default() },
            themes,
            unnamed,
            before: self.theme,
            before_name,
            over_settings: false,
            from_vault,
            obsidians,
            read: HashMap::new(),
            fonts_loaded: HashSet::new(),
        });
        // The vault's stylesheets, read off the main thread.
        let read = Task::perform(
            async move {
                installed
                    .into_iter()
                    .filter_map(|(name, css)| {
                        let css = std::fs::read_to_string(css).ok()?;
                        let (theme, fonts) = theme_store::from_stylesheet(&css);
                        Some((format!("{VAULT_PREFIX}{name}"), theme, fonts))
                    })
                    .collect::<VaultThemes>()
            },
            Message::VaultThemesRead,
        );
        // Scroll the list to wherever the current theme sits.
        Task::batch([opened, read, self.preview_highlighted()])
    }

    /// The vault's themes, read: kept for previewing, and the highlight
    /// previewed now if it's on one of them, which it couldn't be before.
    pub(super) fn vault_themes_read(&mut self, themes: VaultThemes) -> Task<Message> {
        let Some(picker) = &mut self.theme_picker else {
            return Task::none();
        };
        picker.read = themes.into_iter().map(|(name, theme, fonts)| (name, (theme, fonts))).collect();
        match self.highlighted_theme_name() {
            Some(name) if theme_store::vault_theme(&name).is_some() => self.preview_highlighted(),
            _ => Task::none(),
        }
    }

    /// The section headers, with nothing typed and the vault's themes to
    /// list: the vault's — the row that follows Obsidian, then its themes —
    /// and ours. Typed into, one ranked list, as the palette's is.
    pub(super) fn theme_headers(&self) -> Vec<(usize, &'static str)> {
        match &self.theme_picker {
            Some(picker) if picker.from_vault > 0 && picker.state.query.trim().is_empty() => {
                vec![(0, "In the vault"), (1 + picker.from_vault, "ThinkBoard")]
            }
            _ => Vec::new(),
        }
    }

    /// The picker over the settings form, from its Theme row's "Change…" —
    /// drawn wherever the form is, as the model picker is. The form is drawn
    /// in the theme too, so it previews along with the board.
    pub(super) fn open_theme_picker_over_settings(&mut self) -> Task<Message> {
        let opened = self.open_theme_picker();
        if let Some(picker) = &mut self.theme_picker {
            picker.over_settings = true;
        }
        opened
    }

    /// What a row says. The nameless first entry is named for what choosing it
    /// *does*, which depends on whether there's a stylesheet behind it: with one
    /// configured — which is what a vault sets up — clearing the name hands the
    /// board back to Obsidian's own theme.
    ///
    /// Following the vault's theme, it says which that is now — what choosing
    /// it gives you today, beside the same theme listed by name, which stays
    /// when Obsidian's changes.
    fn theme_label<'a>(&'a self, theme: &'a ThemeFile) -> Cow<'a, str> {
        if !theme.name.is_empty() {
            return theme_store::display_name(&theme.name).into();
        }
        match self.config.theme_css.as_deref().map(str::trim) {
            Some(css) if !css.is_empty() => {
                let vault = self.vault_path();
                let followed = vault
                    .as_deref()
                    .filter(|vault| thinkboard_core::vault::is_vault_theme(std::path::Path::new(css), vault))
                    .and_then(|_| std::path::Path::new(css).parent()?.file_name())
                    .map(|name| name.to_string_lossy());
                match followed {
                    Some(name) => format!("Obsidian's theme ({name})").into(),
                    None => "Obsidian theme".into(),
                }
            }
            _ => "Built-in default".into(),
        }
    }

    /// The themes matching what's been typed, best first.
    pub(super) fn theme_matches(&self, query: &str) -> Vec<usize> {
        let Some(picker) = &self.theme_picker else {
            return Vec::new();
        };
        // The author is matched but never shown — a hidden term like the
        // palette's keywords, so "schoonover" finds Solarized without the name
        // being cluttered by it.
        thinkboard_core::fuzzy::rank(&picker.themes, |theme| {
            thinkboard_core::fuzzy::score_alias(query, &self.theme_label(theme), theme.author.as_deref())
        })
    }

    /// The name of the theme the highlight is on, without holding a borrow on
    /// the picker — which is what lets the caller go on to mutate it.
    pub(super) fn highlighted_theme_name(&self) -> Option<String> {
        self.highlighted_theme().map(|t| t.name.clone())
    }

    /// The theme the highlight is on.
    fn highlighted_theme(&self) -> Option<&ThemeFile> {
        let picker = self.theme_picker.as_ref()?;
        let index = *self.theme_matches(&picker.state.query).get(picker.state.selected)?;
        picker.themes.get(index)
    }

    /// Shows the highlighted theme on the board, without rebuilding anything.
    ///
    /// Colours land at once; the bitmaps they'd be baked into are simply
    /// dropped, which makes every card fall back to drawing its Markdown live.
    /// That's what keeps this fast enough to run on each arrow press.
    pub(super) fn preview_highlighted(&mut self) -> Task<Message> {
        let Some(file) = self.highlighted_theme() else {
            return Task::none();
        };
        let name = file.name.clone();
        let mut loads = Task::none();
        let theme = if name.is_empty() {
            self.theme_picker.as_ref().map(|p| p.unnamed).unwrap_or_default()
        } else if theme_store::vault_theme(&name).is_some() {
            // Not read yet: shown when it is (`vault_themes_read`).
            let Some(picker) = &mut self.theme_picker else {
                return Task::none();
            };
            let Some((theme, fonts)) = picker.read.get(&name).cloned() else {
                return Task::none();
            };
            // Its faces, to both font systems, the first time it's shown:
            // until then a theme's own font falls back to the system's.
            if picker.fonts_loaded.insert(name) && !fonts.is_empty() {
                loads = Task::batch(fonts.iter().map(|data| iced::font::load(data.clone()).discard()));
                crate::canvas::text_raster::add_embedded_fonts(fonts);
            }
            let mut theme = theme;
            theme.use_font(&self.config.font);
            theme
        } else {
            let mut theme = Theme::default();
            theme.apply_resolved(&file.resolve());
            theme.use_font(&self.config.font);
            theme
        };
        self.install_theme(theme);
        // A theme carries typography as well as colour — a family, its weights,
        // its OpenType features — and the shaping caches are keyed by none of
        // those, so a stale entry would measure the previous theme's text.
        self.drop_text_bitmaps();
        loads
    }

    /// Keeps the previewed theme: writes it to the config and rebuilds the
    /// bitmaps the preview was doing without.
    pub(super) fn commit_theme(&mut self) -> Task<Message> {
        let Some(name) = self.highlighted_theme_name() else {
            return Task::none();
        };
        self.theme_picker = None;
        self.config.theme = name;
        self.persist_config();
        self.settings_drafts
            .insert(super::settings::Field::Theme, self.config.theme.clone());
        self.apply_theme_css()
    }

    /// A clicked row: move the highlight onto it, then keep it.
    pub(super) fn pick_theme(&mut self, name: &str) -> Task<Message> {
        if let Some(picker) = &mut self.theme_picker {
            picker.state.query.clear();
            picker.state.selected =
                picker.themes.iter().position(|t| t.name == name).unwrap_or(0);
        }
        self.commit_theme()
    }

    /// Dismisses the picker and puts back the theme that was in use.
    pub(super) fn cancel_theme_picker(&mut self) -> Task<Message> {
        let Some(picker) = self.theme_picker.take() else {
            return Task::none();
        };
        self.config.theme = picker.before_name;
        self.install_theme(picker.before);
        // The preview left the board drawing live text, measured under the
        // theme it was previewing.
        self.drop_text_bitmaps();
        Task::batch([self.refresh_snapshots(), self.schedule_recluster()])
    }

    /// The picker's rows, as the query has them: what [`App::theme_picker_view`]
    /// draws, and what the tour records of it.
    pub(super) fn theme_rows<'a>(&'a self, picker: &'a ThemePicker) -> Vec<Row<'a>> {
        self.theme_matches(&picker.state.query)
            .into_iter()
            .filter_map(|index| picker.themes.get(index))
            .map(|theme| (theme, self.theme_label(theme)))
            .map(|(theme, title)| Row {
                matched: thinkboard_core::fuzzy::matched(&picker.state.query, &title),
                // Which one you're on, the way the vault browser marks the open
                // canvas. *Not* the author: attribution belongs in the file, and
                // no editor puts it in front of you every time you pick a theme.
                // Of the vault's, the one Obsidian has on says so.
                detail: if theme.name == picker.before_name {
                    "current".into()
                } else if theme_store::vault_theme(&theme.name).is_some() && picker.obsidians.as_deref() == Some(theme_store::display_name(&theme.name)) {
                    "Obsidian's".into()
                } else {
                    "".into()
                },
                title,
                detail_tint: None,
                gauge: None,
                flag: None,
                keys: Vec::new(),
                enabled: true,
                font: None,
                glyph: None,
                press: Message::PickTheme(theme.name.clone()),
            })
            .collect()
    }

    pub(super) fn theme_picker_view<'a>(&'a self, picker: &'a ThemePicker) -> Element<'a, Message> {
        let rows = self.theme_rows(picker);
        picker::view(
            self,
            &picker.state,
            Shell {
                panel: Panel::Theme,
                placeholder: "Theme…",
                glyph: super::chrome::Glyph::Magnifier,
                on_submit: Message::CommitTheme,
                verb: "Choose",
                loading: None,
                notice: None,
                empty: "No matching theme".into(),
                headers: self
                    .theme_headers()
                    .into_iter()
                    .map(|(heads, label)| Header { heads, label: label.into(), tint: None, warning: None })
                    .collect(),
                anchor: None,
            },
            rows,
        )
    }
}
