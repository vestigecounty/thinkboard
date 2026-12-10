//! Obsidian's wikilinks and embeds — `[[note]]` names a note in the vault, and
//! `![[note]]` draws it in place — and finding the note one names.
//!
//! A wikilink names a note the way whoever wrote it thinks of it, by its name,
//! and leaves finding it to the app: `[[2026-12-10]]` is whichever
//! `2026-12-10.md` the vault holds, in whatever folder. So finding one takes
//! every note's path ([`NoteIndex`], a walk the desktop runs off-thread) and
//! the rule Obsidian picks one by ([`resolve`]).
//!
//! What a board's cards embed is read ahead of drawing them, into [`Embeds`],
//! which the parser takes (`markdown::parse_with`): drawing never reads a file,
//! and nothing here does but [`NoteIndex::scan`] and what [`load`] is handed.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;

use pulldown_cmark::{Event, LinkType, Parser, Tag, TagEnd};

use crate::markdown;

/// The most notes one walk collects — ten times the canvases the vault browser
/// takes, since a vault holds far more notes than boards. Past it a note may
/// not be found by its name, which [`NoteIndex::truncated`] owns up to.
pub const MAX_NOTES: usize = 50_000;

/// How many embeds deep a card draws: a note embedding a note embedding …
/// Past this an embed is drawn as its link, as is one that would embed a note
/// already open above it — a note that embeds itself would never end.
pub const MAX_DEPTH: usize = 4;

/// Every note in a vault, by its vault-relative path.
#[derive(Debug, Default, Clone)]
pub struct NoteIndex {
    /// `/`-separated, with the `.md`, as they are on disk.
    notes: Vec<String>,
    /// The same, lowercased: Obsidian finds a link whatever its case.
    folded: Vec<String>,
    /// When each was last changed, where the filesystem says: what "Add note
    /// from vault…" lists them by before anything's typed.
    modified: Vec<Option<SystemTime>>,
    truncated: bool,
}

impl NoteIndex {
    /// Every `.md` under `root`, skipping what the board walk skips
    /// (`vault::walk`): dot-folders, symlinked folders, anything too deep.
    pub fn scan(root: &Path) -> Self {
        let mut notes = Vec::new();
        let truncated = crate::vault::walk(root, is_note_file, |entry, relative| {
            if notes.len() >= MAX_NOTES {
                return false;
            }
            notes.push((relative, entry.metadata().ok().and_then(|meta| meta.modified().ok())));
            true
        });
        Self { truncated, ..Self::from_entries(notes) }
    }

    /// An index of these vault-relative paths, for a caller that knows them.
    pub fn from_paths(notes: impl IntoIterator<Item = String>) -> Self {
        Self::from_entries(notes.into_iter().map(|note| (note, None)))
    }

    fn from_entries(entries: impl IntoIterator<Item = (String, Option<SystemTime>)>) -> Self {
        let mut entries: Vec<(String, Option<SystemTime>)> = entries.into_iter().collect();
        // Sorted, so which of two equally near notes wins doesn't depend on
        // the order a directory listing happened to come in.
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let (notes, modified): (Vec<String>, Vec<Option<SystemTime>>) = entries.into_iter().unzip();
        let folded = notes.iter().map(|note| note.to_lowercase()).collect();
        Self { notes, folded, modified, truncated: false }
    }

    pub fn len(&self) -> usize {
        self.notes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.notes.is_empty()
    }

    /// Note `index`'s vault-relative path.
    pub fn path(&self, index: usize) -> &str {
        &self.notes[index]
    }

    /// The folders above note `index`, `""` at the root.
    pub fn folder(&self, index: usize) -> &str {
        folder(&self.notes[index])
    }

    /// The notes matching `query`, best first: by name, then by the
    /// vault-relative path at a penalty, as the vault browser ranks boards.
    /// With nothing typed, the most recently changed first — today's daily
    /// note, or the one just written in.
    pub fn rank(&self, query: &str) -> Vec<usize> {
        if query.trim().is_empty() {
            let mut all: Vec<usize> = (0..self.notes.len()).collect();
            // Newest first; the path breaks a tie, as the walk sorted them.
            all.sort_by_key(|&index| std::cmp::Reverse(self.modified[index].unwrap_or(SystemTime::UNIX_EPOCH)));
            return all;
        }
        crate::fuzzy::rank(&self.notes, |note| crate::fuzzy::score_alias(query, note_name(note), Some(note)))
    }

    /// The walk stopped at [`MAX_NOTES`], so a note not found may be there.
    pub fn truncated(&self) -> bool {
        self.truncated
    }
}

fn is_note_file(name: &str) -> bool {
    Path::new(name).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
}

/// A target's note and its section, split at the first `#`: `note#Heading`,
/// `note#^block`, or a bare `note`. An alias (`|`) is the parser's to take off.
pub fn split(target: &str) -> (&str, Option<&str>) {
    match target.split_once('#') {
        Some((note, section)) => (note.trim(), Some(section.trim())),
        None => (target.trim(), None),
    }
}

/// How an embed's target is looked up in [`Embeds`]: its note as written, less
/// a `.md`, in lower case — as Obsidian matches it.
pub fn key(target: &str) -> String {
    let note = split(target).0.trim_start_matches('/').to_lowercase();
    match note.strip_suffix(".md") {
        Some(bare) => bare.to_owned(),
        None => note,
    }
}

/// Whether `target` names a note rather than an attachment: a picture, a PDF,
/// a board. Only notes are drawn in place here — anything else is its link.
///
/// Decided by a list of what isn't a note, not of what is: a note's name can
/// hold a dot of its own (`v1.2 plans`, `2026.12.10`), which reads as an
/// extension that's no file type at all.
pub fn is_note(target: &str) -> bool {
    const NOT_NOTES: &[&str] = &[
        "png", "jpg", "jpeg", "gif", "bmp", "svg", "webp", "avif", "heic", "tif", "tiff", "pdf", "mp3",
        "wav", "m4a", "ogg", "flac", "3gp", "mp4", "webm", "ogv", "mov", "mkv", "canvas", "base",
    ];
    let note = split(target).0;
    match Path::new(note).extension().and_then(|ext| ext.to_str()) {
        Some(ext) => !NOT_NOTES.iter().any(|not| ext.eq_ignore_ascii_case(not)),
        None => true,
    }
}

/// The note `target` names — a wikilink's target as written; its section is
/// left out — as Obsidian finds it from a file in the folder `from`
/// (vault-relative, `""` at the root): a vault-relative path to it, or `None`
/// when there's no such note.
///
/// A path is tried as written from the root, then from `from` (always, for one
/// starting `./` or `../`), then as the end of a longer path. A bare name is
/// any note of that name: the one beside the file linking first, else the one
/// nearest the root — the shortest link, which is the one Obsidian writes.
pub fn resolve<'a>(index: &'a NoteIndex, from: &str, target: &str) -> Option<&'a str> {
    let note = split(target).0.trim_start_matches('/');
    if note.is_empty() {
        return None;
    }
    let wanted = key(note) + ".md";
    let from = from.trim_matches('/').to_lowercase();
    let at = |path: &str| index.folded.iter().position(|folded| folded == path);

    if wanted.contains('/') {
        let relative = || normalize(&format!("{from}/{wanted}"));
        let explicit = wanted.starts_with("./") || wanted.starts_with("../");
        let found = if explicit {
            relative().and_then(|path| at(&path))
        } else {
            at(&wanted).or_else(|| relative().and_then(|path| at(&path)))
        };
        if let Some(found) = found {
            return Some(&index.notes[found]);
        }
        if explicit {
            return None;
        }
    }
    // A name, or the end of a path.
    let tail = format!("/{wanted}");
    index
        .folded
        .iter()
        .enumerate()
        .filter(|(_, path)| *path == &wanted || path.ends_with(&tail))
        .min_by_key(|(_, path)| (folder(path) != from, path.matches('/').count()))
        .map(|(found, _)| index.notes[found].as_str())
}

/// The folder a vault-relative path is in, `""` at the root.
fn folder(path: &str) -> &str {
    path.rfind('/').map_or("", |cut| &path[..cut])
}

/// A `/`-path with its `.` and `..` worked out; `None` if it climbs out of the
/// vault.
fn normalize(path: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

/// The part of `text` under the heading `heading` names: that heading and
/// everything up to the next as high or higher, as Obsidian embeds a section.
/// `heading` may be a trail, `Plans#Lisbon`, as Obsidian writes a heading under
/// a heading — the last is the one found. Headings are compared as Obsidian
/// compares them, whatever their case and spacing; one inside a code block is
/// no heading, which is why this asks the parser rather than looking for `#`.
pub fn section<'a>(text: &'a str, heading: &str) -> Option<&'a str> {
    section_range(text, heading).map(|range| &text[range])
}

/// Where [`section`] is in `text`: what an edit of the section replaces.
pub fn section_range(text: &str, heading: &str) -> Option<std::ops::Range<usize>> {
    let wanted = fold_heading(heading.rsplit('#').next().unwrap_or(heading));
    let mut open: Option<(pulldown_cmark::HeadingLevel, usize, String)> = None;
    let mut found: Option<(pulldown_cmark::HeadingLevel, usize)> = None;
    let end = |start: usize, end: usize| start..start + text[start..end].trim_end().len();
    for (event, range) in Parser::new_ext(text, markdown::EXTENSIONS).into_offset_iter() {
        match event {
            Event::Start(Tag::Heading { level, .. }) => {
                if let Some((at, start)) = found
                    && level <= at
                {
                    return Some(end(start, range.start));
                }
                open = Some((level, range.start, String::new()));
            }
            Event::Text(words) | Event::Code(words) => {
                if let Some((_, _, title)) = &mut open {
                    title.push_str(&words);
                }
            }
            Event::End(TagEnd::Heading(_)) => {
                if let Some((level, start, title)) = open.take()
                    && found.is_none()
                    && fold_heading(&title) == wanted
                {
                    found = Some((level, start));
                }
            }
            _ => {}
        }
    }
    found.map(|(_, start)| end(start, text.len()))
}

/// Whether `text`'s first heading, before anything else, is `name`.
pub fn first_heading_is(text: &str, name: &str) -> bool {
    text.lines()
        .find(|line| !line.trim().is_empty())
        .and_then(|line| line.trim_start().strip_prefix("# "))
        .is_some_and(|heading| heading.trim().eq_ignore_ascii_case(name.trim()))
}

/// The name a note goes by — its file's, less the `.md` — which Obsidian
/// heads a note embedded whole with.
pub fn note_name(path: &str) -> &str {
    let file = path.rsplit('/').next().unwrap_or(path);
    file.strip_suffix(".md").unwrap_or(file)
}

/// The length of the YAML front matter `text` opens with — its `---` lines and
/// the blank lines after it — or 0 for none. Metadata rather than content: a
/// note is drawn, and edited, from after it, and an edit keeps it as it was.
pub fn front_matter_len(text: &str) -> usize {
    let Some(rest) = text.strip_prefix("---\n").or_else(|| text.strip_prefix("---\r\n")) else {
        return 0;
    };
    let Some(end) = rest.find("\n---") else {
        return 0;
    };
    let after = &rest[end + "\n---".len()..];
    // The closing line is `---` alone: `---more` is text, not its end.
    if !(after.is_empty() || after.starts_with('\n') || after.starts_with("\r\n")) {
        return 0;
    }
    text.len() - after.trim_start_matches(['\r', '\n']).len()
}

/// Every `![[…]]` in `text`, picture or note, in the order the parser meets
/// them, with where each is written: the numbering [`markdown::Span::embedded`]
/// counts in, and what an edit of one is traced back to.
pub fn occurrences(text: &str) -> Vec<(String, std::ops::Range<usize>)> {
    Parser::new_ext(text, markdown::EXTENSIONS)
        .into_offset_iter()
        .filter_map(|(event, range)| match event {
            Event::Start(Tag::Image { link_type: LinkType::WikiLink { .. }, dest_url, .. }) => {
                Some((dest_url.to_string(), range))
            }
            _ => None,
        })
        .collect()
}

fn fold_heading(heading: &str) -> String {
    heading.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

/// Every note `text` embeds (`![[note]]`, each once, in order), as written —
/// an attachment's embed isn't one. Read with the parser that draws them, so
/// one inside code doesn't count.
pub fn targets(text: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    Parser::new_ext(text, markdown::EXTENSIONS)
        .filter_map(|event| match event {
            Event::Start(Tag::Image { link_type: LinkType::WikiLink { .. }, dest_url, .. }) => {
                is_note(&dest_url).then(|| dest_url.to_string())
            }
            _ => None,
        })
        .filter(|target| seen.insert(key(target)))
        .collect()
}

/// A note an embed found, read.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Note {
    /// Vault-relative, as the index has it.
    pub path: String,
    /// Its Markdown, front matter dropped.
    pub text: String,
}

/// What the embeds on a board read as, by [`key`]: a note, or `None` for one
/// that isn't in the vault. A target it doesn't hold hasn't been looked for
/// yet — drawn as its link meanwhile, rather than as missing.
///
/// Cheap to clone, which the background rasterizer does per batch.
#[derive(Debug, Clone, Default)]
pub struct Embeds(Option<Arc<Table>>);

#[derive(Debug)]
struct Table {
    notes: HashMap<String, Option<Note>>,
    /// Of everything in `notes`, taken once: the part of a cache key that says
    /// which version of the embedded notes a card was laid out with.
    hash: u64,
}

impl Embeds {
    /// Nothing looked up — what a text with nobody to read its embeds for is
    /// parsed with.
    pub const NONE: Embeds = Embeds(None);

    pub fn new(notes: HashMap<String, Option<Note>>) -> Self {
        if notes.is_empty() {
            return Self::NONE;
        }
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut entries: Vec<_> = notes.iter().collect();
        entries.sort_by(|a, b| a.0.cmp(b.0));
        let mut hasher = DefaultHasher::new();
        entries.hash(&mut hasher);
        Self(Some(Arc::new(Table { notes, hash: hasher.finish() })))
    }

    /// What `target` was found to be: `Some(Some(note))`, `Some(None)` for no
    /// such note, `None` when it hasn't been looked for.
    pub fn lookup(&self, target: &str) -> Option<Option<&Note>> {
        self.0.as_ref()?.notes.get(&key(target)).map(Option::as_ref)
    }

    /// What, beyond its own text, decides how `text` is drawn: `0` for a text
    /// that embeds nothing, or one of these embeds' contents. A cache keyed by
    /// a card's text takes this beside it, so a note changing on disk is a new
    /// key rather than a stale layout or bitmap.
    pub fn fingerprint(&self, text: &str) -> u64 {
        match &self.0 {
            Some(table) if text.contains("![[") => table.hash,
            _ => 0,
        }
    }

    /// Every note found, for watching: a change to one is a change to the
    /// cards that embed it.
    pub fn notes(&self) -> impl Iterator<Item = &Note> {
        self.0.iter().flat_map(|table| table.notes.values().flatten())
    }

    /// The embeds looked for and not found, as [`key`]s: a daily note made
    /// later is one of these until it exists.
    pub fn missing(&self) -> impl Iterator<Item = &str> {
        self.0
            .iter()
            .flat_map(|table| table.notes.iter().filter(|(_, note)| note.is_none()).map(|(key, _)| key.as_str()))
    }

    /// Whether these are the same notes, read the same: a reload that found
    /// nothing changed shouldn't redraw a thing.
    pub fn same_as(&self, other: &Embeds) -> bool {
        match (&self.0, &other.0) {
            (None, None) => true,
            (Some(a), Some(b)) => a.hash == b.hash && a.notes == b.notes,
            _ => false,
        }
    }
}

/// Reads what `texts` embed, and what those notes embed in turn, down to
/// [`MAX_DEPTH`]: each target found in `index` from the folder `from` (the
/// board's) and read by `read`, a vault-relative path to its text — `None` for
/// one that can't be, which is then missing. Everything nested is found from
/// the board's folder too, not from the note embedding it, which only matters
/// for two notes of one name.
pub fn load<'t>(
    texts: impl IntoIterator<Item = &'t str>,
    index: &NoteIndex,
    from: &str,
    read: impl Fn(&str) -> Option<String>,
) -> Embeds {
    let mut notes: HashMap<String, Option<Note>> = HashMap::new();
    let mut queue: VecDeque<(String, usize)> =
        texts.into_iter().flat_map(targets).map(|target| (target, 0)).collect();
    while let Some((target, depth)) = queue.pop_front() {
        let key = key(&target);
        if notes.contains_key(&key) {
            continue;
        }
        let note = resolve(index, from, &target)
            .and_then(|path| Some(Note { path: path.to_owned(), text: read(path)? }));
        if let Some(note) = &note
            && depth + 1 < MAX_DEPTH
        {
            queue.extend(targets(&note.text).into_iter().map(|target| (target, depth + 1)));
        }
        notes.insert(key, note);
    }
    Embeds::new(notes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index(paths: &[&str]) -> NoteIndex {
        NoteIndex::from_paths(paths.iter().map(|path| (*path).to_owned()))
    }

    #[test]
    fn notes_rank_by_name_then_path_and_newest_first_with_nothing_typed() {
        let at = |seconds: u64| Some(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(seconds));
        let vault = NoteIndex::from_entries([
            ("Daily/2026-12-09.md".to_owned(), at(100)),
            ("Daily/2026-12-10.md".to_owned(), at(300)),
            ("Trips/Lisbon plans.md".to_owned(), at(200)),
            ("Lisbon/Packing.md".to_owned(), None),
        ]);
        let paths = |ranked: Vec<usize>| ranked.into_iter().map(|i| vault.path(i).to_owned()).collect::<Vec<_>>();
        assert_eq!(paths(vault.rank("")), ["Daily/2026-12-10.md", "Trips/Lisbon plans.md", "Daily/2026-12-09.md", "Lisbon/Packing.md"]);
        // A name beats a folder of that name.
        assert_eq!(paths(vault.rank("lisbon")), ["Trips/Lisbon plans.md", "Lisbon/Packing.md"]);
        assert_eq!(vault.folder(0), "Daily");
    }

    #[test]
    fn a_name_is_found_in_any_folder_whatever_its_case() {
        let vault = index(&["Daily/2026-12-10.md", "Ideas.md"]);
        assert_eq!(resolve(&vault, "", "2026-12-10"), Some("Daily/2026-12-10.md"));
        assert_eq!(resolve(&vault, "Boards", "ideas"), Some("Ideas.md"));
        assert_eq!(resolve(&vault, "", "Ideas.md"), Some("Ideas.md"));
        assert_eq!(resolve(&vault, "", "Ideas#Later"), Some("Ideas.md"));
        assert_eq!(resolve(&vault, "", "Nowhere"), None);
        assert_eq!(resolve(&vault, "", ""), None);
    }

    #[test]
    fn of_two_notes_of_one_name_the_one_beside_the_board_wins_then_the_shallower() {
        let vault = index(&["Archive/Old/Plans.md", "Trips/Plans.md", "Work/Plans.md"]);
        assert_eq!(resolve(&vault, "Work", "Plans"), Some("Work/Plans.md"));
        // None beside it: the nearest the root, and of those the first by path.
        assert_eq!(resolve(&vault, "Boards", "Plans"), Some("Trips/Plans.md"));
    }

    #[test]
    fn a_path_is_tried_from_the_root_then_the_board_then_as_the_end_of_one() {
        let vault = index(&["Projects/Lisbon/Plan.md", "Lisbon/Plan.md", "Boards/notes/Plan.md"]);
        assert_eq!(resolve(&vault, "Boards", "Lisbon/Plan"), Some("Lisbon/Plan.md"));
        assert_eq!(resolve(&vault, "Boards", "notes/Plan"), Some("Boards/notes/Plan.md"));
        assert_eq!(resolve(&vault, "", "Projects/Lisbon/Plan"), Some("Projects/Lisbon/Plan.md"));
        let deeper = index(&["Projects/Lisbon/Plan.md"]);
        assert_eq!(resolve(&deeper, "", "Lisbon/Plan"), Some("Projects/Lisbon/Plan.md"));
        // Explicitly relative: from the board, or nothing.
        assert_eq!(resolve(&vault, "Boards/notes", "./Plan"), Some("Boards/notes/Plan.md"));
        assert_eq!(resolve(&vault, "Boards/notes", "../../Lisbon/Plan"), Some("Lisbon/Plan.md"));
        assert_eq!(resolve(&vault, "", "../Plan"), None);
    }

    #[test]
    fn an_attachment_isnt_a_note_but_a_dotted_name_is() {
        assert!(is_note("2026-12-10"));
        assert!(is_note("v1.2 plans"));
        assert!(is_note("Ideas.md#Later"));
        assert!(!is_note("Pasted image 20261210.png"));
        assert!(!is_note("scan.PDF"));
        assert!(!is_note("Map.canvas"));
    }

    #[test]
    fn a_section_runs_to_the_next_heading_as_high() {
        let note = "# Day\n\nintro\n\n## Lisbon\n\ntram\n\n### Food\n\npastéis\n\n## Porto\n\nwine";
        assert_eq!(section(note, "Lisbon"), Some("## Lisbon\n\ntram\n\n### Food\n\npastéis"));
        assert_eq!(section(note, "  porto "), Some("## Porto\n\nwine"));
        assert_eq!(section(note, "Lisbon#Food"), Some("### Food\n\npastéis"));
        assert_eq!(section(note, "Madrid"), None);
        // A `#` line in code is no heading.
        assert_eq!(section("```\n# Lisbon\n```\n\n# Porto\n\nwine", "Lisbon"), None);
    }

    #[test]
    fn a_sections_range_is_where_it_is_in_the_note() {
        let note = "# Day\n\n## Lisbon\n\ntram\n\n## Porto\n\nwine\n";
        let range = section_range(note, "Lisbon").unwrap();
        assert_eq!(&note[range.clone()], "## Lisbon\n\ntram");
        assert_eq!(range.start, note.find("## Lisbon").unwrap());
        // The last one runs to the end, less the trailing break.
        assert_eq!(&note[section_range(note, "Porto").unwrap()], "## Porto\n\nwine");
    }

    #[test]
    fn a_note_headed_with_its_own_name_needs_no_header() {
        assert!(first_heading_is("# Meeting notes\n\nbody", "Meeting notes"));
        assert!(first_heading_is("\n\n#  meeting NOTES  \n", "Meeting notes"), "blank lines, case, spacing");
        assert!(!first_heading_is("Intro first\n# Meeting notes", "Meeting notes"), "only the first line counts");
        assert!(!first_heading_is("## Meeting notes", "Meeting notes"), "only a title-level heading");
        assert!(!first_heading_is("# Agenda", "Meeting notes"));
    }

    #[test]
    fn a_notes_name_is_its_files_less_the_extension() {
        assert_eq!(note_name("Daily/2026-12-10.md"), "2026-12-10");
        assert_eq!(note_name("v1.2 plans.md"), "v1.2 plans");
    }

    #[test]
    fn front_matter_is_its_lines_and_the_blank_after() {
        assert_eq!(front_matter_len("---\ntags: daily\n---\n\n# Day"), "---\ntags: daily\n---\n\n".len());
        assert_eq!(front_matter_len("# Day\n\n---\n\nmore"), 0);
        assert_eq!(front_matter_len("---\nnever closed"), 0);
        assert_eq!(front_matter_len("---\na\n---more"), 0);
        assert_eq!(front_matter_len("---\na\n---"), "---\na\n---".len());
    }

    #[test]
    fn occurrences_are_every_embed_where_its_written() {
        let text = "a ![[photo.png]]\n\n![[Day]] `![[code]]` [[link]]";
        let found = occurrences(text);
        let written: Vec<(&str, &str)> = found.iter().map(|(target, range)| (target.as_str(), &text[range.clone()])).collect();
        assert_eq!(written, [("photo.png", "![[photo.png]]"), ("Day", "![[Day]]")]);
    }

    #[test]
    fn targets_are_the_notes_embedded_once_each_not_links_or_pictures_or_code() {
        let text = "![[2026-12-10]] and [[Ideas]] ![[photo.png]]\n\n![[Plans#Lisbon]] ![[plans]] `![[code]]`";
        assert_eq!(targets(text), ["2026-12-10", "Plans#Lisbon"]);
    }

    #[test]
    fn loading_reads_what_the_notes_embed_but_not_round_a_loop() {
        let vault = index(&["Day.md", "Plans.md", "Loop.md"]);
        let read = |path: &str| {
            Some(match path {
                "Day.md" => "![[Plans]]",
                "Plans.md" => "![[Loop]] ![[Gone]]",
                "Loop.md" => "![[Day]]",
                _ => return None,
            }.to_owned())
        };
        let embeds = load(["![[Day]]"], &vault, "", read);
        for name in ["day", "plans", "loop"] {
            assert!(embeds.lookup(name).flatten().is_some(), "{name}");
        }
        assert_eq!(embeds.lookup("Gone"), Some(None));
        assert_eq!(embeds.lookup("Elsewhere"), None);
        assert_eq!(embeds.missing().collect::<Vec<_>>(), ["gone"]);
    }

    #[test]
    fn a_fingerprint_changes_with_a_note_and_only_for_a_text_that_embeds() {
        let note = |text: &str| HashMap::from([("day".to_owned(), Some(Note { path: "Day.md".into(), text: text.into() }))]);
        let (before, after) = (Embeds::new(note("one")), Embeds::new(note("two")));
        assert_ne!(before.fingerprint("![[Day]]"), after.fingerprint("![[Day]]"));
        assert_eq!(before.fingerprint("no embed"), 0);
        assert_eq!(Embeds::NONE.fingerprint("![[Day]]"), 0);
        assert!(before.same_as(&Embeds::new(note("one"))));
        assert!(!before.same_as(&after));
    }
}
