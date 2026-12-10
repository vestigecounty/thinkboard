//! Obsidian embeds on the board: reading the notes the cards' `![[…]]` name,
//! keeping them current, and following a `[[link]]` to its note. What a
//! target names, and how an embed parses, is `thinkboard_core::embed`'s.
//!
//! **Read ahead, in the background, into one table for the board**
//! ([`Embeds`]), which everything that lays a card out takes beside its text
//! (`text_raster::CardText`) — so a note changed is a new key to every cache
//! rather than a stale bitmap, and drawing never reads a file. Until a read
//! lands an embed is drawn as its link, not as missing.
//!
//! **Kept current without watching the vault.** The files a board shows —
//! its embeds' notes and its note cards' — are watched, just those
//! (`sync::watch_notes`); and the vault is walked again, off the main thread,
//! whenever the board's embeds may have changed and on every summon, so a
//! daily note made since the board opened is found where it was missing.

use std::collections::HashSet;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use iced::Task;
use thinkboard_core::embed::{self, Embeds, NoteIndex};

use super::arrange::node_world_rect;
use super::edit::EditTarget;
use super::{App, FONT_SIZE, Message};
use crate::canvas::{board, text_raster};
use crate::text_raster::CardText;

/// The board's embeds: what they read as, and the reading of them.
#[derive(Default)]
pub(super) struct Embedded {
    /// What the board's embeds read as, which every text card is drawn with.
    pub(super) notes: Embeds,
    /// The vault's notes as last walked, for following a link without
    /// walking it again.
    index: Option<Arc<NoteIndex>>,
    /// Something may have changed what the board embeds: read them again at
    /// the end of this update (`App::update`).
    wanted: bool,
    /// A read is under way; one asked for meanwhile waits for it to land.
    loading: bool,
    /// Cards whose embeds an edit changed, by id, to grow to their notes once
    /// those are read. The edit sized the card while it still drew a link:
    /// without this, a card given a `![[note]]` stayed a line tall and
    /// scrolled.
    grow: HashSet<String>,
}

/// A note being edited on the board — a note card's, or one embedded in a
/// card, edited where it's drawn: which file, and where in it the editor's
/// text goes. The whole body, after the front matter, which the edit leaves
/// as it was; or for an embed of `note#Heading`, that section.
///
/// **Written, not recorded:** a note is a file of its own, outside the board's
/// undo, so it's saved as the board is — once typing pauses, and when the
/// edit ends — and undone in the editor while it's open.
pub(super) struct NoteEdit {
    pub(super) path: PathBuf,
    /// The file as last read or written here.
    base: String,
    /// Where the editor's text is in `base`.
    range: Range<usize>,
    /// The heading of the section edited, which finds it again in a file
    /// changed elsewhere; `None` for the whole body.
    heading: Option<String>,
    /// Typed into since it was last written.
    pub(super) dirty: bool,
    pub(super) edited: Instant,
    /// For an embed edited where it's drawn, the room (world px) its editor
    /// takes in the card (`App::size_hole`).
    pub(super) room: f32,
}

impl NoteEdit {
    /// Opens the note at `path` for editing — its body, or the section under
    /// `heading` — with the text the editor starts on. `None` for a note that
    /// can't be read, or a section it doesn't have.
    pub(super) fn open(path: PathBuf, heading: Option<&str>) -> Option<(Self, String)> {
        let base = std::fs::read_to_string(&path).ok()?;
        let mut note =
            NoteEdit { path, base, range: 0..0, heading: heading.map(str::to_owned), dirty: false, edited: Instant::now(), room: 0.0 };
        note.range = note.locate()?;
        let text = note.base[note.range.clone()].to_owned();
        Some((note, text))
    }

    /// Where the part edited is in the file as last read: the body, less the
    /// blank lines it ends on, which an edit leaves alone; or the section.
    fn locate(&self) -> Option<Range<usize>> {
        let start = embed::front_matter_len(&self.base);
        let body = &self.base[start..];
        let within = match &self.heading {
            Some(heading) => embed::section_range(body, heading)?,
            None => 0..body.trim_end().len(),
        };
        Some(start + within.start..start + within.end)
    }

    /// Writes `text` into the note, unless that's what it says already. A
    /// file changed elsewhere since it was read or written here has `text` put
    /// where its part now is, so a change there to the rest of the note is
    /// kept — and to the same part, ours wins, as it does for a card. A
    /// section that's gone from it goes on its end, rather than be lost. A
    /// note that's gone isn't made again.
    pub(super) fn save(&mut self, text: &str) -> std::io::Result<()> {
        let current = std::fs::read_to_string(&self.path)?;
        if current != self.base {
            self.base = current;
            self.range = self.locate().unwrap_or(self.base.len()..self.base.len());
        }
        // A section that had to go on the end, set apart from what's there.
        let apart = if self.range.start == self.base.len() && !self.base.trim_end().is_empty() { "\n\n" } else { "" };
        let written = format!("{}{apart}{text}{}", &self.base[..self.range.start], &self.base[self.range.end..]);
        if written != self.base {
            thinkboard_core::model::write_whole(&self.path, written.as_bytes())?;
        }
        let start = self.range.start + apart.len();
        self.range = start..start + text.len();
        // A section is found again by its heading as it's now written.
        if self.heading.is_some()
            && let Some(heading) = text.lines().next().filter(|line| line.starts_with('#'))
        {
            self.heading = Some(heading.trim_start_matches('#').trim().to_owned());
        }
        self.base = written;
        self.dirty = false;
        Ok(())
    }

    /// The note's file changed: what the editor should show now, when that's
    /// something else — changed elsewhere, with nothing typed here since it
    /// was written. Typed into, ours will be written over it.
    pub(super) fn reread(&mut self) -> Option<String> {
        let current = std::fs::read_to_string(&self.path).ok()?;
        if current == self.base || self.dirty {
            return None;
        }
        self.base = current;
        self.range = self.locate()?;
        Some(self.base[self.range.clone()].to_owned())
    }
}

impl Embedded {
    /// Grows the card `id` to its notes once they're next read, as for a card
    /// whose embeds an edit changed: one that showed all of a note it embeds
    /// before the note was edited on it shows all of it still.
    pub(super) fn grow_when_read(&mut self, id: &str) {
        self.grow.insert(id.to_owned());
    }
}

impl App {
    /// Asks for the board's embedded notes to be read again, by the end of the
    /// update under way.
    pub(super) fn want_embeds(&mut self) {
        self.embeds.wanted = true;
    }

    /// After an edit to card `index`, whose text was `before`: if it changed
    /// which notes the card embeds, they're read, and the card grows to show
    /// them once they are.
    pub(super) fn embeds_edited(&mut self, index: usize, before: Option<&str>) {
        let Some(node) = self.nodes.get(index) else {
            return;
        };
        let after = node.text.as_deref().unwrap_or_default();
        let before = before.unwrap_or_default();
        if !before.contains("![[") && !after.contains("![[") {
            return;
        }
        if embed::targets(before) != embed::targets(after) {
            self.embeds.grow.insert(node.id.clone());
            self.want_embeds();
        }
    }

    /// Starts reading the board's embedded notes, if they're wanted: one read
    /// at a time, of the vault as it is now, for this board only.
    pub(super) fn load_embeds(&mut self) -> Task<Message> {
        if !self.embeds.wanted || self.embeds.loading {
            return Task::none();
        }
        self.embeds.wanted = false;
        // A note card's note embeds as a text card does.
        let texts: Vec<String> = self
            .nodes
            .iter()
            .filter(|node| node.is_text())
            .filter_map(|node| node.text.clone())
            .chain(self.notes.values().cloned())
            .filter(|text| text.contains("![["))
            .collect();
        // The welcome board has no vault to read them from: its embeds stay
        // links.
        if self.scratch || texts.is_empty() {
            // And with nothing embedding anything, what was read is for cards
            // that have gone.
            self.install_embeds(Embeds::NONE);
            return Task::none();
        }
        self.embeds.loading = true;
        let root = self.base_path.clone();
        let from = self.links_from();
        let epoch = self.board_epoch;
        Task::perform(
            async move {
                let index = NoteIndex::scan(&root);
                let read = |path: &str| super::canvas_file::read_note(&root.join(path));
                let embeds = embed::load(texts.iter().map(String::as_str), &index, &from, read);
                (Arc::new(index), embeds)
            },
            move |(index, embeds)| Message::EmbedsLoaded { epoch, index, embeds },
        )
    }

    /// A read landed. For a board since left it's dropped — the board here has
    /// asked for its own, which starts now this one's out of the way.
    pub(super) fn embeds_loaded(&mut self, epoch: u64, index: Arc<NoteIndex>, embeds: Embeds) -> Task<Message> {
        self.embeds.loading = false;
        if epoch != self.board_epoch {
            return Task::none();
        }
        self.embeds.index = Some(index);
        self.install_embeds(embeds);
        // Cards given a new embed in an edit, grown to it as their text would
        // have been: by auto-size, which only grows. And saved so.
        for id in std::mem::take(&mut self.embeds.grow) {
            if let Some(index) = self.nodes.iter().position(|node| node.id == id) {
                let before = (self.nodes[index].width, self.nodes[index].height);
                self.autosize_node(index, true);
                // Only grown: auto-size fits the height to the text, and a
                // card left taller than its notes was left so.
                let node = &mut self.nodes[index];
                node.height = node.height.max(before.1);
                if (node.width, node.height) != before {
                    self.mark_dirty();
                }
            }
        }
        self.refresh_snapshots()
    }

    /// Puts `embeds` on the board, unless they're what it has: the cards that
    /// embed anything draw live until they're baked again.
    fn install_embeds(&mut self, embeds: Embeds) {
        if embeds.same_as(&self.embeds.notes) {
            return;
        }
        self.embeds.notes = embeds;
        let embedding: Vec<usize> = self
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, node)| node.text.as_deref().is_some_and(|text| text.contains("![[")))
            .map(|(index, _)| index)
            .collect();
        for index in embedding {
            self.rasters.invalidate(index);
        }
        self.cache.clear();
    }

    /// A note the board shows changed on disk, or one it's missing appeared:
    /// the note cards are read again, and the embeds.
    pub(super) fn notes_changed(&mut self) {
        self.notes = self.load_notes(&self.nodes);
        // The note being edited, changed elsewhere before anything was typed
        // here: the editor shows it as it now is, as `follow_edited_card`
        // does for a card. Typed into, ours is written over it.
        if let Some(editing) = self.editing.as_mut()
            && let Some(text) = editing.note.as_mut().and_then(NoteEdit::reread)
        {
            let cursor = editing.content.cursor();
            editing.content = iced::widget::text_editor::Content::with_text(&text);
            editing.content.move_to(iced::widget::text_editor::Cursor { selection: None, ..cursor });
            self.size_hole();
        }
        self.cache.clear();
        self.want_embeds();
    }

    /// Another board, or the same one from another vault: the embeds read for
    /// the last are kept until this one's land when it's in the same vault —
    /// the same notes, mostly, and better than every embed blinking to its
    /// link — and dropped when it isn't.
    pub(super) fn embeds_for_new_board(&mut self, same_vault: bool) {
        if !same_vault {
            self.embeds = Embedded::default();
        }
        self.embeds.grow.clear();
        self.want_embeds();
    }

    /// Follows a wikilink to the note it names: in Obsidian, for a vault
    /// Obsidian knows, or else in whatever opens a Markdown file here. Found
    /// as the board's last walk found it, or by a walk now when there's been
    /// none — off the main thread either way, since a walk is one. A note
    /// that isn't there opens nothing.
    pub(super) fn open_note(&self, target: String) -> Task<Message> {
        if self.scratch {
            return Task::none();
        }
        let root = self.base_path.clone();
        let from = self.links_from();
        let index = self.embeds.index.clone();
        Task::perform(
            async move {
                let index = index.unwrap_or_else(|| Arc::new(NoteIndex::scan(&root)));
                let Some(note) = embed::resolve(&index, &from, &target).map(|path| root.join(path)) else {
                    return;
                };
                if thinkboard_core::obsidian::knows(&thinkboard_core::obsidian::vaults(), &note) {
                    crate::platform::open_found(thinkboard_core::obsidian::open_uri(&note));
                } else {
                    crate::platform::open_found(&note);
                }
            },
            |()| (),
        )
        .discard()
    }

    /// The files whose changes the board shows: each note card's, and each
    /// note embedded — and, for an embed not found, where a note of its name
    /// would be made at the vault's root, as Obsidian makes a daily note
    /// unless told otherwise. Sorted, since it's what the watch is keyed by.
    pub(super) fn watched_notes(&self) -> Vec<PathBuf> {
        if self.scratch {
            return Vec::new();
        }
        let root = &self.base_path;
        let mut files: Vec<PathBuf> = self
            .nodes
            .iter()
            .filter(|node| node.node_kind() == crate::model::NodeKind::Note)
            .filter_map(|node| node.file.as_deref())
            // Obsidian's links often leave off the `.md`, as `load_notes` allows.
            .flat_map(|file| [root.join(file), root.join(format!("{file}.md"))])
            .chain(self.embeds.notes.notes().map(|note| root.join(&note.path)))
            .chain(self.embeds.notes.missing().map(|key| root.join(format!("{key}.md"))))
            .collect();
        files.sort();
        files.dedup();
        files
    }

    /// What card `node`'s text is laid out from, as the board has it
    /// (`Board::laid_text`): its own, with what its embeds read as, and room
    /// for one being edited in it. A note card's is its note.
    pub(super) fn laid_text<'t>(&'t self, node: &'t crate::model::CanvasNode) -> CardText<'t> {
        if node.node_kind() == crate::model::NodeKind::Note {
            return CardText::new(self.notes.get(&node.id).map_or("", String::as_str), &self.embeds.notes);
        }
        let hole = self
            .hole()
            .filter(|(index, ..)| self.nodes.get(*index).is_some_and(|edited| edited.id == node.id))
            .map(|(_, embed, room)| (embed, room));
        CardText { hole, ..CardText::new(node.text.as_deref().unwrap_or("(no content)"), &self.embeds.notes) }
    }

    /// The file a note card shows, found as `load_notes` finds it.
    pub(super) fn note_card_path(&self, node: &crate::model::CanvasNode) -> Option<PathBuf> {
        let path = self.base_path.join(node.file.as_deref()?);
        if path.is_file() {
            return Some(path);
        }
        let note = path.with_extension("md");
        note.is_file().then_some(note)
    }

    /// The embed of card `index` drawn under the world point `at`, if there's
    /// one: its number in the card (`markdown::Span::embedded`), the note it
    /// shows, and the section it's of. Found in the card's layout as it's
    /// drawn, as a double-click's caret is.
    pub(super) fn embed_at(&self, index: usize, at: iced::Point) -> Option<(u16, PathBuf, Option<String>)> {
        let node = self.nodes.get(index)?;
        let text = node.text.as_deref()?;
        let laid = CardText::new(text, &self.embeds.notes);
        let scroll = board::scrolls(&self.config, &self.theme, laid, node)
            .then(|| board::scroll_offset(&self.config, &self.theme, laid, &self.node_scroll, node));
        let frame = board::text_frame(node_world_rect(node), scroll, 1.0);
        let wrap = text_raster::card_text_wrap(node.width);
        let blocks = text_raster::markdown_embeds(laid, frame.width, frame.height, wrap, FONT_SIZE, self.theme, self.config.center_card_text);
        let local = iced::Point::new(at.x - frame.x, at.y - frame.y);
        let (which, _) = blocks.into_iter().find(|(_, block)| block.contains(local))?;
        // Numbered as the parser numbers them, in the text it parses.
        let (target, _) = embed::occurrences(text.trim()).into_iter().nth(usize::from(which))?;
        let note = self.embeds.notes.lookup(&target)??;
        let heading = embed::split(&target).1.map(str::to_owned);
        Some((which, self.base_path.join(&note.path), heading))
    }

    /// The embed being edited where it's drawn: its card, its number there,
    /// and the room (world px) its editor takes.
    pub(super) fn hole(&self) -> Option<(usize, u16, f32)> {
        let editing = self.editing.as_ref()?;
        let EditTarget::Note { embed: Some(embed) } = editing.target else {
            return None;
        };
        Some((editing.index, embed, editing.note.as_ref()?.room))
    }

    /// Sizes the room for an embed's editor to its text: as tall as the note's
    /// source is, set at the embed's column — up to the card's own text area,
    /// past which the editor scrolls itself, as a long card's does.
    pub(super) fn size_hole(&mut self) {
        let Some(editing) = self.editing.as_mut() else {
            return;
        };
        let Some(node) = self.nodes.get(editing.index) else {
            return;
        };
        let (EditTarget::Note { embed: Some(_) }, Some(note)) = (editing.target, editing.note.as_mut()) else {
            return;
        };
        let wrap = (text_raster::editor_text_wrap(node.width) - text_raster::EMBED_INDENT).max(1.0);
        let (_, height) = text_raster::measure_source(&editing.content.text(), wrap, FONT_SIZE, 1.0, &self.theme);
        let line = FONT_SIZE * text_raster::LINE_HEIGHT;
        let room = (node.height - text_raster::NODE_PAD_Y).max(line);
        note.room = (height + 2.0).clamp(line, room);
    }

    /// Scrolls the card being edited in an embed as little as keeps all of
    /// the embed's editor in it: the editor is put over its room, and part of
    /// it off the card would be drawn over the board around.
    pub(super) fn keep_hole_in_view(&mut self) {
        let Some((index, embed, room)) = self.hole() else {
            return;
        };
        let node = &self.nodes[index];
        let laid = CardText { hole: Some((embed, room)), ..CardText::new(node.text.as_deref().unwrap_or_default(), &self.embeds.notes) };
        if !board::scrolls(&self.config, &self.theme, laid, node) {
            return;
        }
        // Laid out from the top, as a card that scrolls is.
        let frame = board::text_frame(node_world_rect(node), Some(0.0), 1.0);
        let wrap = text_raster::card_text_wrap(node.width);
        let blocks = text_raster::markdown_embeds(laid, frame.width, frame.height, wrap, FONT_SIZE, self.theme, self.config.center_card_text);
        let Some((_, block)) = blocks.into_iter().find(|(which, _)| *which == embed) else {
            return;
        };
        let shown = node.height - text_raster::NODE_PAD_Y;
        let now = self.node_scroll.get(&node.id).copied().unwrap_or(0.0);
        let scroll = now.clamp((block.y + block.height - shown).max(0.0), block.y.max(0.0));
        self.node_scroll.insert(node.id.clone(), scroll);
    }

    /// Writes the note being edited, if it's been typed into: once typing has
    /// paused, as the board is saved, or `now` — as the edit ends, or the board
    /// is left. A scratch board writes nothing, as ever.
    pub(super) fn save_note(&mut self, now: bool) {
        let debounce = self.config.autosave_debounce();
        if self.scratch {
            return;
        }
        let Some(editing) = self.editing.as_mut() else {
            return;
        };
        let text = editing.content.text();
        let Some(note) = editing.note.as_mut().filter(|note| note.dirty && (now || note.edited.elapsed() >= debounce)) else {
            return;
        };
        // The editor's last line ends in a break the note's text doesn't:
        // what's after the part edited keeps its own.
        if let Err(error) = note.save(text.trim_end()) {
            eprintln!("could not save {}: {error}", note.path.display());
        }
    }

    /// Whether a note's being edited with typing not yet written, which the
    /// autosave's tick has to keep coming for.
    pub(super) fn note_unsaved(&self) -> bool {
        self.editing.as_ref().and_then(|editing| editing.note.as_ref()).is_some_and(|note| note.dirty)
    }

    /// Reads the embeds now, as the task [`App::update`] starts would — for a
    /// test, which drops every task, and with it any read under way.
    #[cfg(test)]
    pub(super) fn read_embeds_now(&mut self) {
        self.embeds.loading = false;
        self.want_embeds();
        for message in super::update_tests::finish(self.load_embeds()) {
            let _ = self.update(message);
        }
    }

    /// The folder the board is in, from the vault's root: where a link is
    /// found from.
    fn links_from(&self) -> String {
        self.canvas_path
            .parent()
            .and_then(|folder| thinkboard_core::vault::relative_to(&self.base_path, folder))
            .unwrap_or_default()
    }
}
