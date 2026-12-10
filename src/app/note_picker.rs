//! "Add note from vault…": the vault's notes in the picker's shell, and the
//! one picked put on the board as a note card — the way Obsidian's own canvas
//! brings a note in. ThinkBoard makes no notes of its own and opens none on
//! its own, so a note card is how one is on the board, read and edited there.
//!
//! The vault browser's bargain: the last walk is listed at once, a fresh one
//! runs behind it and swaps in when it lands, and nothing watches the vault.
//! The walk is the embeds' (`embed::NoteIndex`), which keeps when each note
//! changed: with nothing typed the list is newest first, so today's daily
//! note is its first row.

use std::path::PathBuf;
use std::sync::Arc;

use iced::{Element, Point, Task};
use thinkboard_core::embed::{self, NoteIndex};

use super::picker::{self, Panel, Row, Shell};
use super::{App, Message};

/// The panel, and the vault's notes as last walked.
#[derive(Default)]
pub(super) struct NotePicker {
    /// Open, with what's typed and the highlight.
    pub(super) state: Option<picker::State>,
    /// The notes of the vault at the path beside them, as last walked.
    notes: Option<(PathBuf, Arc<NoteIndex>)>,
    /// A walk is under way.
    scanning: bool,
}

/// Keyboard nav while the picker is open. Enter is the input's `on_submit`.
pub(crate) fn key_event(
    event: iced::Event,
    _status: iced::event::Status,
    _window: iced::window::Id,
) -> Option<Message> {
    picker::panel_key(&event, Panel::Notes)
}

impl App {
    /// The vault a note is added from: the board's own, or on the welcome
    /// board — which has none — the one configured.
    pub(super) fn notes_vault(&self) -> Option<PathBuf> {
        if self.scratch { self.vault_path() } else { Some(self.base_path.clone()) }
    }

    /// Opens the picker over the last walk of the vault, and walks it again
    /// behind it.
    pub(super) fn open_note_picker(&mut self) -> Task<Message> {
        let Some(root) = self.notes_vault() else {
            return Task::none();
        };
        let opened = self.open_panel(Panel::Notes);
        self.note_picker.state = Some(picker::State::default());
        // Another vault's notes aren't this one's.
        if self.note_picker.notes.as_ref().is_some_and(|(walked, _)| *walked != root) {
            self.note_picker.notes = None;
        }
        self.note_picker.scanning = true;
        let walk = Task::perform(
            async move {
                let notes = Arc::new(NoteIndex::scan(&root));
                (root, notes)
            },
            |(root, notes)| Message::NotesWalked(root, notes),
        );
        Task::batch([opened, walk])
    }

    /// A walk landed. The highlight goes back to the top, as the vault
    /// browser's does: it indexed the old list.
    pub(super) fn notes_walked(&mut self, root: PathBuf, notes: Arc<NoteIndex>) -> Task<Message> {
        self.note_picker.scanning = false;
        if self.notes_vault().as_ref() != Some(&root) {
            return Task::none();
        }
        self.note_picker.notes = Some((root, notes));
        match &mut self.note_picker.state {
            Some(state) => state.reset(Panel::Notes.list_id()),
            None => Task::none(),
        }
    }

    /// The vault's notes as last walked, and where.
    #[cfg(test)]
    pub(super) fn note_picker_notes(&self) -> Option<&(PathBuf, Arc<NoteIndex>)> {
        self.note_picker.notes.as_ref()
    }

    /// The notes matching what's typed, best first, as indices into the walk.
    pub(super) fn note_matches(&self, query: &str) -> Vec<usize> {
        self.note_picker.notes.as_ref().map_or_else(Vec::new, |(_, notes)| notes.rank(query))
    }

    /// Adds the highlighted note (Enter).
    pub(super) fn add_selected_note(&mut self) -> Task<Message> {
        let picked = self.note_picker.state.as_ref().and_then(|state| {
            let index = *self.note_matches(&state.query).get(state.selected)?;
            let (root, notes) = self.note_picker.notes.as_ref()?;
            Some(root.join(notes.path(index)))
        });
        match picked {
            Some(path) => self.add_vault_note(path),
            None => Task::none(),
        }
    }

    /// Puts the note at `path` on the board as a note card, in the middle of
    /// the view, selected — as pasting the file from a file manager does,
    /// which is what makes it (`paste_files`): one undo step, placed where
    /// it's free.
    pub(super) fn add_vault_note(&mut self, path: PathBuf) -> Task<Message> {
        self.note_picker.state = None;
        let center = self.camera.to_world(Point::ORIGIN + self.camera.center());
        self.paste_files(&[path], center)
    }

    /// The picker panel.
    pub(super) fn note_picker_view<'a>(&'a self, state: &'a picker::State) -> Element<'a, Message> {
        let rows: Vec<Row<'a>> = match &self.note_picker.notes {
            Some((root, notes)) => notes
                .rank(&state.query)
                .into_iter()
                .map(|index| {
                    let name = embed::note_name(notes.path(index));
                    Row {
                        matched: thinkboard_core::fuzzy::matched(&state.query, name),
                        title: name.to_owned().into(),
                        // Where it lives, so two notes of one name are told apart.
                        detail: notes.folder(index).to_owned().into(),
                        detail_tint: None,
                        gauge: None,
                        flag: None,
                        keys: Vec::new(),
                        enabled: true,
                        font: None,
                        glyph: None,
                        press: Message::AddVaultNote(root.join(notes.path(index))),
                    }
                })
                .collect(),
            None => Vec::new(),
        };

        let empty = match &self.note_picker.notes {
            None if self.note_picker.scanning => "Searching the vault…",
            Some((_, notes)) if !notes.is_empty() => "No matching note",
            _ => "No notes in this vault",
        };

        picker::view(
            self,
            state,
            Shell {
                panel: Panel::Notes,
                placeholder: "Add note from vault…",
                glyph: super::chrome::Glyph::Magnifier,
                on_submit: Message::AddSelectedNote,
                verb: "Add",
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
