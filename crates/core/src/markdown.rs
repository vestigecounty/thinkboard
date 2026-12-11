//! Minimal Markdown → styled spans, for rendering node text (read mode).
//!
//! Flattens `pulldown-cmark` events into a linear run of [`Span`]s carrying
//! inline style (bold/italic/code/link) and block context (heading level,
//! list bullets, paragraph breaks). The rasterizer turns each span into a
//! cosmic-text attribute run. A table's cells are spans too, each marked with
//! where it sits ([`Cell`]), which the desktop lays out as a grid. An
//! Obsidian embed, `![[note]]`, is the note's own spans spliced in, each
//! marked with how deep it is ([`Span::embed`]), which the desktop sets in
//! under a bar. This is intentionally simple: no images or block backgrounds
//! yet.

use crate::embed::{self, Embeds};
use crate::syntax::{self, Syntax};
use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, LinkType, Options, Parser, Tag, TagEnd};

/// What Markdown this module reads, beyond CommonMark: task lists, tables and
/// wikilinks, all of which Obsidian renders. `is_simple` parses with the same
/// set, or a table would read to it as a paragraph of pipes.
pub(crate) const EXTENSIONS: Options =
    Options::ENABLE_TASKLISTS.union(Options::ENABLE_TABLES).union(Options::ENABLE_WIKILINKS);

/// A task's box, open and ticked, as written into the spans: the space
/// after it is the gap before its text where it's set as text, as on iOS.
/// The desktop draws a box where one stands (`Span::task_box`).
pub const OPEN_BOX: &str = "\u{25A1} ";
pub const TICKED_BOX: &str = "\u{2611} ";

/// A run of text sharing one style.
#[derive(Debug, Clone, PartialEq)]
pub struct Span {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    /// Monospace (inline code or code block).
    pub code: bool,
    /// 0 = body text; 1–6 = heading level.
    pub heading: u8,
    /// Part of a link (rendered in the accent color).
    pub link: bool,
    /// The link's destination, when this span is part of a link — from
    /// `[text](url)`, an `<url>` autolink, or a bare `http(s)://…` URL.
    pub url: Option<String>,
    /// The note a wikilink names, as written (`note`, `note#Heading`), when
    /// this span is part of one — found in the vault only when it's followed.
    /// Also an embed drawn as its link: a picture, or a note not drawn.
    pub note: Option<String>,
    /// Syntax class within a highlighted code block (`Plain` elsewhere).
    pub syntax: Syntax,
    /// Inside a blockquote — drawn muted, beside a bar.
    pub quote: bool,
    /// Set back from the body text: a finished task, a quote.
    pub muted: bool,
    /// The table cell this span is in, if it's in one.
    pub cell: Option<Cell>,
    /// A task's box: which task on the card it is, counting from 0 in reading
    /// order — what a click on it ticks or clears ([`toggle_task`]). Only the
    /// box carries it, not the item's text or its indent.
    pub task: Option<u16>,
    /// How many embeds deep this span is: 0 for the card's own text, 1 for a
    /// note it embeds, 2 for one that note embeds. Consecutive spans of one
    /// depth or more are one embedded block.
    pub embed: u8,
    /// Which of the card's own `![[…]]` it was drawn from, counting every one
    /// in the card's text, drawn or not, as `embed::occurrences` does: what a
    /// double-click in an embedded note edits. A nested note's spans carry the
    /// card's embed they're inside.
    pub embedded: Option<u16>,
    /// Whether the document it's from — the card's text, or the note it was
    /// embedded from — is simple enough to centre ([`is_simple`]). An
    /// embedded note is aligned by its own, as it would be on a card.
    pub simple: bool,
    /// How many list items deep it is: 0 outside a list, 1 in an item, 2 in
    /// an item nested in one. An item's lines after its first — wrapped, or
    /// broken by a newline — hang under its text, not under its bullet.
    pub list: u8,
    /// Part of a list item's bullet, number or box, or the indent before
    /// it: what the item's first line starts with, which its text is set
    /// beside.
    pub marker: bool,
}

impl Span {
    /// Whether this span is a task's box, and if so whether it's ticked. An
    /// embedded note's box is one too, though its `task` is `None`: it's
    /// drawn, and doesn't tick from the card.
    pub fn task_box(&self) -> Option<bool> {
        match self.text.as_str() {
            _ if !self.marker => None,
            OPEN_BOX => Some(false),
            TICKED_BOX => Some(true),
            _ => None,
        }
    }
}

/// Where a span sits in a table. Cells come in reading order — the header row,
/// then each row left to right — and an empty cell has no spans, so a
/// renderer sizes the grid from the largest row and column it sees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    /// Which table on the card, counting from 0, so two tables one after the
    /// other stay two grids.
    pub table: u16,
    pub row: u16,
    pub column: u16,
    /// In the header row: set bold, as Obsidian does.
    pub header: bool,
    /// The column's alignment, from its delimiter (`:---`, `:---:`, `---:`).
    pub align: CellAlign,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellAlign {
    Left,
    Center,
    Right,
}

/// The table being read: which one, its columns' alignments, and the cell the
/// next span goes in.
struct Table {
    id: u16,
    aligns: Vec<Alignment>,
    row: u16,
    column: u16,
    header: bool,
}

impl Table {
    fn cell(&self) -> Cell {
        let align = match self.aligns.get(usize::from(self.column)) {
            Some(Alignment::Center) => CellAlign::Center,
            Some(Alignment::Right) => CellAlign::Right,
            _ => CellAlign::Left,
        };
        Cell { table: self.id, row: self.row, column: self.column, header: self.header, align }
    }
}

/// Parses `source` into styled spans. Block breaks are encoded as spans of
/// `"\n\n"`; list items get a `"• "` prefix and a trailing newline — a task
/// item a `"□ "` or `"☑ "` in its place, as Obsidian draws a checkbox rather
/// than a bullet. A finished task's text, and a quote's, are `muted`. An
/// embed is drawn as its link: nothing here has read the note.
pub fn parse(source: &str) -> Vec<Span> {
    parse_with(source, &Embeds::NONE)
}

/// [`parse`], with each `![[note]]` that `embeds` has read drawn as that note:
/// its spans in the embed's place, a block of their own, a level deeper
/// ([`Span::embed`]). A note embedded is parsed as a document of its own, as
/// Obsidian renders one — a fence it leaves open can't swallow the card.
pub fn parse_with(source: &str, embeds: &Embeds) -> Vec<Span> {
    document(source, embeds, &mut Vec::new())
}

/// The spans of one document — a card's text, or a note embedded in it —
/// with `open` the notes it's embedded in, outermost first, by path.
fn document(source: &str, embeds: &Embeds, open: &mut Vec<String>) -> Vec<Span> {
    let mut out: Vec<Span> = Vec::new();
    let mut bold = 0u32;
    let mut italic = 0u32;
    let mut link = 0u32;
    // The destination of the link currently open (if any), so its text spans
    // carry it. Kept in lockstep with `link`.
    let mut link_url: Option<String> = None;
    // The note the wikilink open names, likewise, and whether its label has
    // been written already (an unpiped one is labelled from its target, not
    // from the text the parser gives it).
    let mut link_note: Option<String> = None;
    let mut labelled = false;
    // Inside an embed's `![[…]]`, whose text is the target and not to draw;
    // and how many have been met, drawn or not.
    let mut in_embed = 0u32;
    let mut embeds_met = 0u16;
    let mut heading = 0u8;
    // The lists open, outermost first: a numbered one's next number, and
    // `None` for one of bullets.
    let mut lists: Vec<Option<u64>> = Vec::new();
    // List items open, the innermost's depth: what each span is stamped
    // with (`Span::list`).
    let mut items = 0u8;
    let mut quote_depth = 0usize;
    // Inside a ticked task item, whose text is set back like a quote's.
    let mut task_done = false;
    // Fenced code is buffered across text events, then tokenized as a whole so
    // multi-line strings and block comments highlight correctly.
    let mut code_block: Option<CodeLang> = None;
    let mut table: Option<Table> = None;
    let mut tables = 0u16;
    // Tasks met so far: the next box's number, counted as `toggle_task`
    // counts them.
    let mut tasks = 0u16;

    let plain =
        |text: &str, code: bool, bold: bool, italic: bool, heading: u8, url: Option<String>| Span {
            text: text.to_owned(),
            bold,
            italic,
            code,
            heading,
            link: url.is_some(),
            url,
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
    // A wikilink's text, which reads as a link and names a note.
    let wiki = |text: &str, note: &str, bold: bool, italic: bool, heading: u8| Span {
        link: true,
        note: Some(note.to_owned()),
        ..plain(text, false, bold, italic, heading, None)
    };
    // Quote, done-task, table-cell and list-item styling is a property of
    // where a span falls, so it is stamped on here rather than threaded
    // through every constructor. A macro, not a closure: a closure would hold
    // `out` for the whole loop, and a task marker has to reach back into it.
    fn add(out: &mut Vec<Span>, span: Span, quote: bool, muted: bool, cell: Option<Cell>, list: u8) {
        if !span.text.is_empty() {
            let bold = span.bold || cell.is_some_and(|cell| cell.header);
            out.push(Span { quote, muted: span.muted || muted, cell, bold, list, ..span });
        }
    }

    for event in Parser::new_ext(source, EXTENSIONS) {
        // An embed's own text is its target, already dealt with.
        if in_embed > 0 {
            match event {
                Event::Start(Tag::Image { .. }) => in_embed += 1,
                Event::End(TagEnd::Image) => in_embed -= 1,
                _ => {}
            }
            continue;
        }
        let (quoted, set_back) = (quote_depth > 0, quote_depth > 0 || task_done);
        let cell = table.as_ref().map(Table::cell);
        // Stamped with the items open when it's pushed, not when the event
        // began: an item's bullet is inside it, and so is the line break
        // that ends it.
        macro_rules! push {
            ($span:expr) => {
                add(&mut out, $span, quoted, set_back, cell, items)
            };
        }
        match event {
            Event::Start(tag) => match tag {
                Tag::Heading { level, .. } => heading = heading_level(level),
                Tag::Strong => bold += 1,
                Tag::Emphasis => italic += 1,
                Tag::Link { link_type: LinkType::WikiLink { has_pothole }, dest_url, .. } => {
                    link += 1;
                    if !has_pothole {
                        push!(wiki(&wiki_label(&dest_url), &dest_url, bold > 0, italic > 0, heading));
                    }
                    labelled = !has_pothole;
                    link_note = Some(dest_url.to_string());
                }
                Tag::Image { link_type: LinkType::WikiLink { .. }, dest_url, .. } => {
                    in_embed = 1;
                    let this = embeds_met;
                    embeds_met = embeds_met.saturating_add(1);
                    match embedded(&dest_url, embeds, open, cell.is_some()) {
                        Some(mut spans) => {
                            // The note's own quotes, tasks and tables are its
                            // own, so its spans aren't stamped with the
                            // card's context as `push!` would. Its tasks
                            // don't tick from here, and its tables are
                            // numbered after the card's so far.
                            let first = tables;
                            for span in &mut spans {
                                span.embed += 1;
                                span.task = None;
                                // Numbered as this document numbers them: the
                                // card's own numbering is the one that's left.
                                span.embedded = Some(this);
                                if let Some(cell) = &mut span.cell {
                                    cell.table += first;
                                    tables = tables.max(cell.table + 1);
                                }
                            }
                            out.extend(spans);
                        }
                        None => push!(wiki(&wiki_label(&dest_url), &dest_url, bold > 0, italic > 0, heading)),
                    }
                }
                Tag::Link { dest_url, .. } => {
                    link += 1;
                    link_url = Some(dest_url.to_string());
                }
                Tag::CodeBlock(kind) => code_block = Some(CodeLang::new(&kind)),
                Tag::List(start) => {
                    // A list inside an item starts on a line of its own. In a
                    // tight list nothing else ends the item's text — no
                    // paragraph closes — and the nested items ran on after it.
                    if !lists.is_empty() && out.last().is_some_and(|s| !s.text.ends_with('\n')) {
                        push!(plain("\n", false, false, false, 0, None));
                    }
                    lists.push(start);
                }
                Tag::BlockQuote(_) => quote_depth += 1,
                Tag::Item => {
                    items = items.saturating_add(1);
                    let indent = "    ".repeat(lists.len().saturating_sub(1));
                    // A numbered list's items count on from the number it
                    // starts at, whatever they're numbered in the source, and
                    // with a full stop, whichever it was written with — as
                    // Obsidian draws them.
                    let marker = match lists.last_mut() {
                        Some(Some(next)) => {
                            let number = *next;
                            *next = next.saturating_add(1);
                            format!("{indent}{number}. ")
                        }
                        _ => format!("{indent}\u{2022} "),
                    };
                    push!(Span { marker: true, ..plain(&marker, false, false, false, 0, None) });
                }
                Tag::Table(aligns) => {
                    table = Some(Table { id: tables, aligns, row: 0, column: 0, header: false });
                    tables += 1;
                }
                Tag::TableHead => {
                    if let Some(table) = &mut table {
                        table.header = true;
                    }
                }
                _ => {}
            },
            Event::End(tag) => match tag {
                TagEnd::Heading(_) => {
                    heading = 0;
                    push!(plain("\n\n", false, false, false, 0, None));
                }
                TagEnd::Strong => bold = bold.saturating_sub(1),
                TagEnd::Emphasis => italic = italic.saturating_sub(1),
                TagEnd::Link => {
                    link = link.saturating_sub(1);
                    if link == 0 {
                        link_url = None;
                        link_note = None;
                        labelled = false;
                    }
                }
                TagEnd::CodeBlock => {
                    if let Some(block) = code_block.take() {
                        for (text, syntax) in block.highlight() {
                            push!(Span {
                                text,
                                bold: false,
                                italic: false,
                                code: true,
                                heading: 0,
                                link: false,
                                url: None,
                                note: None,
                                syntax,
                                quote: false,
                                muted: false,
                                cell: None,
                                task: None,
                                embed: 0,
                                embedded: None,
                                simple: false,
                                list: 0,
                                marker: false,
                            });
                        }
                    }
                    push!(plain("\n\n", false, false, false, 0, None));
                }
                TagEnd::Item => {
                    task_done = false;
                    // An item whose text has ended its line already — on a
                    // nested list's last item, or on a paragraph, as a loose
                    // list's items are — adds no break of its own. Added, a
                    // loose list's items stood two blank lines apart, twice
                    // the gap between paragraphs.
                    if line_breaks(&out) == 0 {
                        push!(plain("\n", false, false, false, 0, None));
                    }
                    items = items.saturating_sub(1);
                }
                TagEnd::BlockQuote(_) => quote_depth = quote_depth.saturating_sub(1),
                TagEnd::List(_) => {
                    lists.pop();
                    // Only the outermost list closes a block, a blank line
                    // after it — which a loose list's last paragraph has
                    // left already; a nested one hands back to the item
                    // it's in.
                    if lists.is_empty() {
                        let breaks = "\n".repeat(2usize.saturating_sub(line_breaks(&out)));
                        push!(plain(&breaks, false, false, false, 0, None));
                    }
                }
                TagEnd::Paragraph => push!(plain("\n\n", false, false, false, 0, None)),
                TagEnd::TableCell => {
                    if let Some(table) = &mut table {
                        table.column += 1;
                    }
                }
                // The header holds its cells directly, without a row of its own.
                TagEnd::TableHead | TagEnd::TableRow => {
                    if let Some(table) = &mut table {
                        (table.row, table.column, table.header) = (table.row + 1, 0, false);
                    }
                }
                TagEnd::Table => table = None,
                _ => {}
            },
            Event::Text(text) => match (&mut code_block, &link_note) {
                (Some(block), _) => block.source.push_str(&text),
                (None, Some(_)) if labelled => {}
                (None, Some(note)) => push!(wiki(&text, note, bold > 0, italic > 0, heading)),
                (None, None) => push!(plain(&text, false, bold > 0, italic > 0, heading, link_url.clone())),
            },
            Event::Code(text) => push!(plain(&text, true, bold > 0, italic > 0, heading, None)),
            // Obsidian's default renders a single newline as a line break
            // (not a re-flowed space), so preserve it.
            Event::SoftBreak => {
                push!(plain("\n", false, bold > 0, italic > 0, heading, link_url.clone()))
            }
            Event::HardBreak => push!(plain("\n", false, false, false, heading, None)),
            Event::Rule => {
                push!(plain("\u{2014}\u{2014}\u{2014}\n\n", false, false, false, 0, None))
            }
            // Arrives just after its item opened, so the marker that item
            // pushed is the last span. A box goes in a bullet's place, and
            // after a number, which a numbered task keeps, as Obsidian
            // shows it — a span of its own, apart from a nested item's
            // indent or its number, so that a click finds the box and not
            // the space before it.
            Event::TaskListMarker(checked) => {
                if let Some(marker) = out.pop_if(|s| s.marker) {
                    match marker.text.strip_suffix("\u{2022} ") {
                        Some(indent) if !indent.is_empty() => out.push(Span { text: indent.to_owned(), ..marker.clone() }),
                        Some(_) => {}
                        // A finished task's number is set back with it.
                        None => out.push(Span { muted: checked, ..marker.clone() }),
                    }
                    // □ and ☑ rather than the ☐ that pairs with ☑ by name:
                    // the system UI face has □ and ☑ at one size, and no ☐ —
                    // which fell back to Menlo, a size smaller and lighter.
                    // The desktop draws a box in their place
                    // (`Span::task_box`); they're what iOS sets.
                    let text = (if checked { TICKED_BOX } else { OPEN_BOX }).to_owned();
                    out.push(Span { text, muted: checked, task: Some(tasks), ..marker });
                }
                // Counted whether or not a box was drawn, to stay in step
                // with `toggle_task`, which counts every marker.
                tasks = tasks.saturating_add(1);
                task_done = checked;
            }
            _ => {}
        }
    }

    autolink_bare_urls(&mut out);
    trim_blank_edges(&mut out);
    // Its own spans, which a note embedded in it doesn't share.
    let simple = is_simple(source);
    for span in out.iter_mut().filter(|span| span.embed == 0) {
        span.simple = simple;
    }
    out
}

/// What an embed of `target` draws, when it draws more than its link: the
/// note's spans — or its section's, for `note#Heading` — or a line saying why
/// there's nothing to show. `None` leaves it a link: a picture or a block
/// (not drawn in place yet), a note not looked for, one already open above
/// it or too deep, or an embed inside a table cell, which has no room for one.
fn embedded(target: &str, embeds: &Embeds, open: &mut Vec<String>, in_cell: bool) -> Option<Vec<Span>> {
    let (name, section) = embed::split(target);
    if in_cell || !embed::is_note(target) || section.is_some_and(|section| section.starts_with('^')) {
        return None;
    }
    let Some(note) = embeds.lookup(target)? else {
        return Some(vec![aside(format!("{name} isn't in the vault yet"))]);
    };
    let path = note.path.to_lowercase();
    if open.len() >= embed::MAX_DEPTH || open.contains(&path) {
        return None;
    }
    let text = match section {
        Some(heading) => match embed::section(&note.text, heading) {
            Some(text) => text,
            None => return Some(vec![aside(format!("{name} has no heading \u{201C}{heading}\u{201D}"))]),
        },
        None => &note.text,
    };
    open.push(path);
    let mut spans = document(text.trim(), embeds, open);
    open.pop();
    // Its bar alone, with nothing beside it, reads as nothing at all.
    if spans.is_empty() {
        return Some(vec![aside(format!("{name} is empty"))]);
    }
    // A note embedded whole is headed with its name, as Obsidian heads it —
    // its inline title. Set as a third-level heading: in a first heading's
    // size it stood over the note's own as large as they were, too big for
    // a card. A section starts with its own heading, and a note whose first
    // heading is its name says it already: headed again, the same words
    // stood twice, as they did on a note card's header.
    let title = embed::note_name(&note.path);
    if section.is_none() && !embed::first_heading_is(&note.text, title) {
        // Aligned with the note it heads.
        let simple = spans.first().is_some_and(|span| span.simple);
        let heading = |text: &str| Span { heading: 3, simple, ..aside(text.to_owned()) };
        let blank = Span { heading: 0, ..heading("\n\n") };
        spans.splice(0..0, [Span { italic: false, muted: false, ..heading(title) }, Span { italic: false, muted: false, ..blank }]);
    }
    Some(spans)
}

/// How many line breaks the spans so far end on, counted across spans: a
/// line ended is one, a blank line after it two.
fn line_breaks(out: &[Span]) -> usize {
    let mut breaks = 0;
    for span in out.iter().rev() {
        let text = span.text.trim_end_matches('\n');
        breaks += span.text.len() - text.len();
        if !text.is_empty() {
            break;
        }
    }
    breaks
}

/// A line an embed shows in place of its note: set back, in italics.
fn aside(text: String) -> Span {
    Span {
        text,
        bold: false,
        italic: true,
        code: false,
        heading: 0,
        link: false,
        url: None,
        note: None,
        syntax: Syntax::Plain,
        quote: false,
        muted: true,
        cell: None,
        task: None,
        embed: 0,
        embedded: None,
        simple: true,
        list: 0,
        marker: false,
    }
}

/// What a wikilink reads as when it has no label of its own: its target, a
/// section after a `>` as Obsidian writes it (`Plans > Lisbon`).
fn wiki_label(target: &str) -> String {
    match embed::split(target) {
        ("", Some(section)) => section.to_owned(),
        (note, Some(section)) => format!("{note} > {section}"),
        (note, None) => note.to_owned(),
    }
}

/// Whether `a` and `b` differ only in which tasks are ticked: an `[ ]` for
/// an `[x]` or `[X]`, or back, and nothing else. Laid out, the two are the
/// same but for a box and a shade, which is how a card's bitmap is kept
/// across an undo of a tick. Read from the bytes, not the parser, so a `[ ]`
/// in code counts too: it errs toward keeping a bitmap a moment longer.
pub fn only_ticks_apart(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a == b || a.len() != b.len() {
        return false;
    }
    let mark = |c: u8| matches!(c, b' ' | b'x' | b'X');
    (0..a.len()).filter(|&i| a[i] != b[i]).all(|i| {
        i > 0 && i + 1 < a.len() && a[i - 1] == b'[' && a[i + 1] == b']' && mark(a[i]) && mark(b[i])
    })
}

/// `source` with its `n`th task — counting from 0, as [`Span::task`] does —
/// ticked if it was open and cleared if it was ticked; `None` if it has no
/// such task. The marker is found by the parser that drew the box, so a
/// `[ ]` in code or mid-sentence is never taken for one, and only the marker
/// changes: the rest of the text is left byte for byte.
///
/// Counted in the text trimmed, as a card's is before it's parsed for
/// drawing: indented four spaces at the very start, a list is code until
/// it's trimmed, and the two counts would disagree.
pub fn toggle_task(source: &str, n: u16) -> Option<String> {
    let trimmed = source.trim();
    let start = source.len() - source.trim_start().len();
    let (checked, range) = Parser::new_ext(trimmed, EXTENSIONS)
        .into_offset_iter()
        .filter_map(|(event, range)| match event {
            Event::TaskListMarker(checked) => Some((checked, range)),
            _ => None,
        })
        .nth(usize::from(n))?;
    let mut out = source.to_owned();
    out.replace_range(start + range.start..start + range.end, if checked { "[ ]" } else { "[x]" });
    Some(out)
}

/// Splits any bare `http(s)://…` URL out of plain spans into its own link span,
/// so plainly-typed URLs render styled and become clickable. Code spans and
/// spans already inside a Markdown/autolink link are left untouched.
fn autolink_bare_urls(spans: &mut Vec<Span>) {
    if !spans.iter().any(|s| !s.code && !s.link && has_bare_url(&s.text)) {
        return;
    }
    let mut out = Vec::with_capacity(spans.len());
    for span in spans.drain(..) {
        if span.code || span.link {
            out.push(span);
        } else {
            split_urls(span, &mut out);
        }
    }
    *spans = out;
}

fn has_bare_url(text: &str) -> bool {
    text.contains("http://") || text.contains("https://")
}

/// Pushes `span`, split around each bare URL into plain / link / plain spans
/// that inherit its style.
fn split_urls(span: Span, out: &mut Vec<Span>) {
    if !has_bare_url(&span.text) {
        out.push(span);
        return;
    }
    // Own the text so `span` stays available as the style template.
    let text = span.text.clone();
    let (mut i, mut last) = (0, 0);
    while i < text.len() {
        let rest = &text[i..];
        if rest.starts_with("http://") || rest.starts_with("https://") {
            let end = url_end(&text, i);
            if end > i {
                if last < i {
                    out.push(styled(&span, &text[last..i], None));
                }
                let url = &text[i..end];
                out.push(styled(&span, url, Some(url.to_owned())));
                (last, i) = (end, end);
                continue;
            }
        }
        i += rest.chars().next().map_or(1, char::len_utf8);
    }
    if last < text.len() {
        out.push(styled(&span, &text[last..], None));
    }
}

/// `span`'s style applied to different `text` and link destination.
fn styled(span: &Span, text: &str, url: Option<String>) -> Span {
    Span {
        text: text.to_owned(),
        link: url.is_some(),
        url,
        ..span.clone()
    }
}

/// The byte offset just past the bare URL starting at `start`: consumes
/// non-space, non-delimiter characters, then trims trailing sentence
/// punctuation and an unbalanced closing paren (so `(see https://x.com).` and
/// `https://x.com,` link only the URL).
fn url_end(text: &str, start: usize) -> usize {
    let mut end = start;
    for (off, ch) in text[start..].char_indices() {
        if ch.is_whitespace() || matches!(ch, '<' | '>' | '`' | '"' | '\\' | '|') {
            break;
        }
        end = start + off + ch.len_utf8();
    }
    let mut slice = &text[start..end];
    while let Some(last) = slice.chars().next_back() {
        let trim = matches!(last, '.' | ',' | ';' | ':' | '!' | '?' | '\'')
            || (last == ')' && slice.matches(')').count() > slice.matches('(').count());
        if !trim {
            break;
        }
        slice = &slice[..slice.len() - last.len_utf8()];
    }
    start + slice.len()
}

/// Whether `source` is simple enough to center: plain paragraphs (any number)
/// with only bold/italic emphasis. Any richer structure — headings, lists,
/// code, links, blockquotes, rules, images — reads better left-aligned.
/// Checked against the raw events (not our span model) so block constructs the
/// spans flatten away are still caught.
///
/// An embedded note, `![[note]]`, is passed over: it's a block of its own,
/// aligned by the same rule as its own text ([`Span::simple`]), as it would
/// be on a card of its own. Left out, it took the centring from the card's
/// text around it, which was as simple as ever.
pub fn is_simple(source: &str) -> bool {
    let mut in_embed = 0u32;
    for event in Parser::new_ext(source.trim(), EXTENSIONS) {
        if in_embed > 0 {
            match event {
                Event::Start(Tag::Image { .. }) => in_embed += 1,
                Event::End(TagEnd::Image) => in_embed -= 1,
                _ => {}
            }
            continue;
        }
        match event {
            Event::Start(Tag::Image { link_type: LinkType::WikiLink { .. }, dest_url, .. }) if embed::is_note(&dest_url) => {
                in_embed = 1;
            }
            Event::Start(Tag::Paragraph | Tag::Emphasis | Tag::Strong)
            | Event::End(TagEnd::Paragraph | TagEnd::Emphasis | TagEnd::Strong)
            | Event::Text(_)
            | Event::SoftBreak
            | Event::HardBreak => {}
            // Headings, lists, code, links, quotes, rules, images, HTML, …
            _ => return false,
        }
    }
    true
}

/// A fenced code block accumulating its source, with the fence's language tag.
struct CodeLang {
    lang: String,
    source: String,
}

impl CodeLang {
    fn new(kind: &CodeBlockKind) -> Self {
        let lang = match kind {
            CodeBlockKind::Fenced(info) => info.split_whitespace().next().unwrap_or("").to_owned(),
            CodeBlockKind::Indented => String::new(),
        };
        CodeLang { lang, source: String::new() }
    }

    fn highlight(&self) -> Vec<(String, Syntax)> {
        syntax::highlight(&self.source, &self.lang)
    }
}

fn heading_level(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

/// Drops leading/trailing whitespace-only spans so the block never starts or
/// ends with blank lines.
/// `spans` with each table written out as rows of text — cells separated by
/// `" | "`, a row to a line — for a renderer that draws spans as they come and
/// has no grid. Without it a table's cells would run together into one word.
pub fn flatten_tables(spans: Vec<Span>) -> Vec<Span> {
    let mut out = Vec::with_capacity(spans.len());
    let mut last: Option<Cell> = None;
    for span in spans {
        let gap = match (last, span.cell) {
            (Some(was), Some(is)) if was.table == is.table && was.row == is.row && was.column != is.column => " | ",
            (Some(was), Some(is)) if was.table == is.table && was.row != is.row => "\n",
            (Some(_), _) => "\n\n",
            _ => "",
        };
        if !gap.is_empty() {
            out.push(Span { text: gap.to_owned(), bold: false, link: false, url: None, note: None, cell: None, ..span.clone() });
        }
        last = span.cell;
        out.push(Span { cell: None, ..span });
    }
    out
}

fn trim_blank_edges(spans: &mut Vec<Span>) {
    while spans.first().is_some_and(|s| s.text.trim().is_empty()) {
        spans.remove(0);
    }
    while spans.last().is_some_and(|s| s.text.trim().is_empty()) {
        spans.pop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_of(spans: &[Span]) -> String {
        spans.iter().map(|s| s.text.as_str()).collect()
    }

    #[test]
    fn a_tables_cells_say_where_they_sit() {
        let spans = parse("Plan:\n\n| Day | Where |\n|---|:---:|\n| Fri | **Alfama** |\n| Sat | Belém |\n\nAfter.");
        let cells: Vec<(&str, u16, u16, bool)> = spans
            .iter()
            .filter_map(|s| s.cell.map(|c| (s.text.as_str(), c.row, c.column, c.header)))
            .collect();
        assert_eq!(
            cells,
            [
                ("Day", 0, 0, true),
                ("Where", 0, 1, true),
                ("Fri", 1, 0, false),
                ("Alfama", 1, 1, false),
                ("Sat", 2, 0, false),
                ("Belém", 2, 1, false),
            ]
        );
        // The header is bold, the column's alignment comes from its delimiter,
        // and what's around the table isn't in it.
        assert!(spans.iter().filter(|s| s.cell.is_some_and(|c| c.header)).all(|s| s.bold));
        assert!(spans.iter().filter(|s| s.cell.is_some_and(|c| c.column == 1)).all(|s| s.cell.unwrap().align == CellAlign::Center));
        assert_eq!(spans.first().unwrap().text, "Plan:");
        assert_eq!(spans.last().unwrap().text, "After.");
        assert!(spans.first().unwrap().cell.is_none() && spans.last().unwrap().cell.is_none());
        assert!(!is_simple("| a | b |\n|---|---|\n| 1 | 2 |"), "a table isn't centred like a paragraph");
    }

    #[test]
    fn a_table_flattens_to_rows_of_text() {
        let spans = flatten_tables(parse("| a | b |\n|---|---|\n| 1 | 2 |\n\nAfter."));
        assert_eq!(text_of(&spans), "a | b\n1 | 2\n\nAfter.");
        assert!(spans.iter().all(|s| s.cell.is_none()));
    }

    #[test]
    fn plain_text_is_a_single_body_span() {
        let spans = parse("just a label");
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].text, "just a label");
        assert!(!spans[0].bold && !spans[0].italic && spans[0].heading == 0);
    }

    #[test]
    fn inline_emphasis_and_code() {
        let spans = parse("a **bold** and *italic* and `code`");
        let bold = spans.iter().find(|s| s.text == "bold").unwrap();
        assert!(bold.bold && !bold.italic);
        let italic = spans.iter().find(|s| s.text == "italic").unwrap();
        assert!(italic.italic && !italic.bold);
        let code = spans.iter().find(|s| s.text == "code").unwrap();
        assert!(code.code);
    }

    #[test]
    fn heading_carries_its_level() {
        let spans = parse("# Title\n\nbody");
        let title = spans.iter().find(|s| s.text == "Title").unwrap();
        assert_eq!(title.heading, 1);
        let body = spans.iter().find(|s| s.text == "body").unwrap();
        assert_eq!(body.heading, 0);
    }

    #[test]
    fn list_items_get_bullets() {
        let spans = parse("- one\n- two");
        assert!(text_of(&spans).contains("\u{2022} one"));
        assert!(text_of(&spans).contains("\u{2022} two"));
    }

    #[test]
    fn a_nested_list_is_on_lines_of_its_own() {
        // Tight: nothing but the list itself ends the item's text.
        assert_eq!(text_of(&parse("- one\n    - inner\n- two")), "\u{2022} one\n    \u{2022} inner\n\u{2022} two");
        let tasks = text_of(&parse("- [ ] pack\n    - [x] passport\n- [ ] go"));
        assert_eq!(tasks, "\u{25A1} pack\n    \u{2611} passport\n\u{25A1} go");
        // Two levels in, then straight back out to the top.
        assert_eq!(
            text_of(&parse("- a\n    - b\n        - c\n- d")),
            "\u{2022} a\n    \u{2022} b\n        \u{2022} c\n\u{2022} d"
        );
    }

    #[test]
    fn task_items_get_a_box_in_place_of_the_bullet() {
        let spans = parse("- [ ] to do\n- [x] done\n- plain");
        let text = text_of(&spans);
        assert!(text.contains("\u{25A1} to do"), "{text:?}");
        assert!(text.contains("\u{2611} done"), "{text:?}");
        assert!(text.contains("\u{2022} plain"), "an ordinary item keeps its bullet");
        assert!(!text.contains("[ ]") && !text.contains("[x]"));

        let done = spans.iter().find(|s| s.text == "done").unwrap();
        let open = spans.iter().find(|s| s.text == "to do").unwrap();
        assert!(done.muted && !open.muted, "a finished task is set back, an open one isn't");
    }

    #[test]
    fn each_box_is_a_span_of_its_own_numbered_in_reading_order() {
        let spans = parse("- [ ] pack\n    - [x] passport\n- plain\n- [ ] go");
        let boxes: Vec<(&str, Option<u16>)> =
            spans.iter().filter(|s| s.task.is_some()).map(|s| (s.text.as_str(), s.task)).collect();
        assert_eq!(boxes, [("\u{25A1} ", Some(0)), ("\u{2611} ", Some(1)), ("\u{25A1} ", Some(2))]);
        assert!(text_of(&spans).contains("    \u{2611} passport"), "the nested box keeps its indent, before it");
        assert!(spans.iter().filter(|s| s.task.is_none()).all(|s| !s.text.contains('\u{25A1}')));
    }

    #[test]
    fn a_numbered_list_counts_on_from_where_it_starts() {
        assert_eq!(text_of(&parse("1. Land\n2. Check in")), "1. Land\n2. Check in");
        // Counted, as Obsidian counts them, whatever each is numbered in the
        // source, and written with a full stop either way.
        assert_eq!(text_of(&parse("3. c\n1. d\n1. e")), "3. c\n4. d\n5. e");
        assert_eq!(text_of(&parse("1) a\n1) b")), "1. a\n2. b");
        // A list inside an item counts from its own start; bullets stay
        // bullets.
        assert_eq!(
            text_of(&parse("1. a\n    1. x\n    2. y\n2. b\n    - z")),
            "1. a\n    1. x\n    2. y\n2. b\n    \u{2022} z"
        );
        let spans = parse("9. i\n10. j");
        let markers: Vec<&str> = spans.iter().filter(|s| s.marker).map(|s| s.text.as_str()).collect();
        assert_eq!(markers, ["9. ", "10. "]);
    }

    #[test]
    fn a_numbered_task_keeps_its_number_with_its_box_after_it() {
        // As Obsidian shows one: the number, then the box, then the text.
        let spans = parse("1. [ ] pack\n2. [x] book\n    1. [ ] seats");
        assert_eq!(text_of(&spans), "1. \u{25A1} pack\n2. \u{2611} book\n    1. \u{25A1} seats");
        let boxes: Vec<(&str, Option<u16>)> =
            spans.iter().filter(|s| s.task.is_some()).map(|s| (s.text.as_str(), s.task)).collect();
        assert_eq!(boxes, [("\u{25A1} ", Some(0)), ("\u{2611} ", Some(1)), ("\u{25A1} ", Some(2))]);
        // The number and the box are the item's marker; a finished one's
        // number is set back with its box and its text.
        let at = |text: &str| spans.iter().find(|s| s.text == text).unwrap_or_else(|| panic!("no {text:?}"));
        assert!(at("1. ").marker && at("2. ").marker && at("\u{2611} ").marker);
        assert!(!at("1. ").muted && at("2. ").muted);
        // And a click finds the box it drew.
        assert_eq!(toggle_task("1. [ ] pack\n2. [x] book", 1).unwrap(), "1. [ ] pack\n2. [ ] book");
    }

    #[test]
    fn a_loose_list_is_spaced_as_paragraphs_are() {
        // A blank line between items is how Markdown asks for room between
        // them: one blank line, as between paragraphs. Its paragraph and its
        // item each ended a line, and they stood two apart.
        assert_eq!(text_of(&parse("- a\n\n- b\n\nAfter")), "\u{2022} a\n\n\u{2022} b\n\nAfter");
        assert_eq!(text_of(&parse("- a\n\n  more\n- b")), "\u{2022} a\n\nmore\n\n\u{2022} b");
        assert_eq!(text_of(&parse("- [ ] a\n\n- [x] b")), "\u{25A1} a\n\n\u{2611} b");
        // A tight one is as it was, with a blank line after it.
        assert_eq!(text_of(&parse("- a\n- b\n\nAfter")), "\u{2022} a\n\u{2022} b\n\nAfter");
        assert_eq!(text_of(&parse("- a\n    - b\n\nAfter")), "\u{2022} a\n    \u{2022} b\n\nAfter");
    }

    #[test]
    fn an_items_spans_say_how_deep_it_is_and_which_are_its_bullet() {
        // What the layout hangs an item's lines by: its text set beside its
        // bullet, and the lines it runs on to under its text.
        let spans = parse("Trip\n\n- [ ] pack\n  the bag\n    - passport\n- go\n\nAfter");
        let at = |text: &str| spans.iter().find(|s| s.text == text).unwrap_or_else(|| panic!("no {text:?}"));
        let depths = ["Trip", "pack", "the bag", "passport", "go", "After"].map(|text| at(text).list);
        assert_eq!(depths, [0, 1, 1, 2, 1, 0]);
        let markers: Vec<&str> = spans.iter().filter(|s| s.marker).map(|s| s.text.as_str()).collect();
        assert_eq!(markers, ["\u{25A1} ", "    \u{2022} ", "\u{2022} "]);
    }

    #[test]
    fn two_texts_only_ticks_apart_differ_in_their_boxes_alone() {
        assert!(only_ticks_apart("- [ ] pack\n- [x] go", "- [x] pack\n- [ ] go"));
        assert!(only_ticks_apart("- [X] pack", "- [ ] pack"));
        assert!(!only_ticks_apart("- [ ] pack", "- [ ] pack"), "the same text isn't a tick");
        assert!(!only_ticks_apart("- [ ] pack", "- [ ] pick"));
        assert!(!only_ticks_apart("- [ ] pack", "- [x] pick"), "a tick and a word");
        assert!(!only_ticks_apart("- ( ) pack", "- (x) pack"), "not a box");
    }

    #[test]
    fn toggling_a_task_flips_its_marker_and_nothing_else() {
        let source = "Trip\n\n- [ ] pack\n    - [x] passport\n- [X] book";
        assert_eq!(toggle_task(source, 0).unwrap(), "Trip\n\n- [x] pack\n    - [x] passport\n- [X] book");
        assert_eq!(toggle_task(source, 1).unwrap(), "Trip\n\n- [ ] pack\n    - [ ] passport\n- [X] book");
        assert_eq!(toggle_task(source, 2).unwrap(), "Trip\n\n- [ ] pack\n    - [x] passport\n- [ ] book");
        assert_eq!(toggle_task(source, 3), None);
        // Twice is where it started.
        assert_eq!(toggle_task(&toggle_task(source, 0).unwrap(), 0).unwrap(), source);
    }

    #[test]
    fn only_a_real_marker_is_toggled() {
        // In code, mid-sentence and in a fence, `[ ]` is text, and the box
        // numbered 0 is the one that's drawn.
        let source = "say `- [ ]` and [ ] here\n\n```\n- [ ] not this\n```\n\n- [ ] this";
        assert_eq!(parse(source).iter().filter(|s| s.task.is_some()).count(), 1);
        assert_eq!(toggle_task(source, 0).unwrap(), source.replace("- [ ] this", "- [x] this"));
    }

    #[test]
    fn tasks_are_counted_in_the_text_as_it_is_drawn() {
        // Trimmed for drawing, these are a list; untrimmed, the first is code.
        let source = "\n    - [ ] first\n- [ ] second\n";
        assert_eq!(parse(source.trim()).iter().filter(|s| s.task.is_some()).count(), 2);
        assert_eq!(toggle_task(source, 0).unwrap(), "\n    - [x] first\n- [ ] second\n");
    }

    #[test]
    fn a_quote_is_marked_and_set_back() {
        let spans = parse("before\n\n> said *quietly*\n\nafter");
        let said = spans.iter().find(|s| s.text.starts_with("said")).unwrap();
        let quietly = spans.iter().find(|s| s.text == "quietly").unwrap();
        let after = spans.iter().find(|s| s.text == "after").unwrap();
        assert!(said.quote && said.muted && quietly.quote && quietly.italic);
        assert!(!after.quote && !after.muted);
    }

    #[test]
    fn links_are_flagged() {
        let spans = parse("see [the docs](https://x)");
        let link = spans.iter().find(|s| s.text == "the docs").unwrap();
        assert!(link.link);
        assert_eq!(link.url.as_deref(), Some("https://x"));
    }

    #[test]
    fn bare_urls_become_links() {
        let spans = parse("see https://example.com now");
        let link = spans.iter().find(|s| s.link).unwrap();
        assert_eq!(link.text, "https://example.com");
        assert_eq!(link.url.as_deref(), Some("https://example.com"));
        assert!(text_of(&spans).contains("see "));
        assert!(text_of(&spans).contains(" now"));
    }

    #[test]
    fn trailing_sentence_punctuation_stays_out_of_the_url() {
        let spans = parse("visit https://example.com.");
        let link = spans.iter().find(|s| s.link).unwrap();
        assert_eq!(link.url.as_deref(), Some("https://example.com"));
    }

    #[test]
    fn urls_inside_code_are_not_linked() {
        let spans = parse("`https://example.com`");
        assert!(spans.iter().all(|s| !s.link));
    }

    #[test]
    fn a_wrapping_paren_excludes_the_closing_paren() {
        let spans = parse("(see https://example.com/path)");
        let link = spans.iter().find(|s| s.link).unwrap();
        assert_eq!(link.url.as_deref(), Some("https://example.com/path"));
    }

    #[test]
    fn simple_content_is_plain_or_emphasized() {
        assert!(is_simple("just a label"));
        assert!(is_simple("a **bold** and *italic* line"));
        // Line breaks and blank lines are still simple (plain text).
        assert!(is_simple("first line\nsecond line"));
        assert!(is_simple("first paragraph\n\nsecond paragraph"));
    }

    #[test]
    fn rich_content_is_not_simple() {
        assert!(!is_simple("# Heading"));
        assert!(!is_simple("has `code`"));
        assert!(!is_simple("a [link](x)"));
        assert!(!is_simple("- a list\n- item"));
        assert!(!is_simple("> a blockquote"));
    }

    #[test]
    fn single_newline_is_kept_as_a_line_break() {
        // Obsidian-style: a single newline stays a break, not a re-flowed space.
        let spans = parse("first line\nsecond line");
        assert!(text_of(&spans).contains("first line\nsecond line"));
    }

    /// Embeds of these notes, by name, each at `<name>.md`.
    fn embeds(notes: &[(&str, &str)]) -> Embeds {
        let index = embed::NoteIndex::from_paths(notes.iter().map(|(name, _)| format!("{name}.md")));
        let texts: Vec<String> = notes.iter().map(|(name, _)| format!("![[{name}]]")).collect();
        let read = |path: &str| {
            notes.iter().find(|(name, _)| format!("{name}.md") == path).map(|(_, text)| (*text).to_owned())
        };
        embed::load(texts.iter().map(String::as_str), &index, "", read)
    }

    fn notes_named(spans: &[Span]) -> Vec<(&str, &str)> {
        spans.iter().filter_map(|s| Some((s.text.as_str(), s.note.as_deref()?))).collect()
    }

    #[test]
    fn a_wikilink_reads_as_its_label_and_names_its_note() {
        let spans = parse("See [[Ideas]], [[Plans#Lisbon]] and [[2026-12-10|today]].");
        assert_eq!(text_of(&spans), "See Ideas, Plans > Lisbon and today.");
        assert_eq!(
            notes_named(&spans),
            [("Ideas", "Ideas"), ("Plans > Lisbon", "Plans#Lisbon"), ("today", "2026-12-10")]
        );
        assert!(spans.iter().filter(|s| s.note.is_some()).all(|s| s.link && s.url.is_none()));
        // In code it's what was typed.
        assert_eq!(text_of(&parse("`[[Ideas]]`")), "[[Ideas]]");
    }

    #[test]
    fn an_embed_nobody_has_read_is_its_link() {
        let spans = parse("![[2026-12-10]]");
        assert_eq!(notes_named(&spans), [("2026-12-10", "2026-12-10")]);
        assert!(spans.iter().all(|s| s.embed == 0));
    }

    #[test]
    fn an_embedded_note_is_its_own_spans_a_level_deeper() {
        let day = "# Day\n\n- [ ] call Ana\n\n> said so\n\n| a |\n|---|\n| 1 |";
        let card = "Before\n\n![[Day]]\n\n- [ ] mine\n\n| x |\n|---|\n| y |";
        let spans = parse_with(card, &embeds(&[("Day", day)]));
        let inside: Vec<&Span> = spans.iter().filter(|s| s.embed == 1).collect();
        let text: String = inside.iter().map(|s| s.text.as_str()).collect();
        assert!(text.starts_with("Day") && text.contains("call Ana") && text.contains("said so"), "{text:?}");
        assert!(inside.iter().find(|s| s.text == "Day").is_some_and(|s| s.heading == 1));
        // Its quote is its own; its task doesn't tick from the card, and the
        // card's own task is still the first.
        assert!(inside.iter().any(|s| s.quote && s.text.contains("said so")));
        assert!(inside.iter().all(|s| s.task.is_none()));
        assert_eq!(spans.iter().filter_map(|s| s.task).collect::<Vec<_>>(), [0]);
        // Its box is a box all the same, to be drawn.
        assert_eq!(inside.iter().filter_map(|s| s.task_box()).collect::<Vec<_>>(), [false]);
        // Its table and the card's are two tables.
        let table_of = |text: &str| spans.iter().find(|s| s.text == text).and_then(|s| s.cell).map(|c| c.table);
        assert_eq!((table_of("1"), table_of("y")), (Some(0), Some(1)));
        // One block: nothing of the card's between the note's spans.
        let first = spans.iter().position(|s| s.embed == 1).unwrap();
        let last = spans.iter().rposition(|s| s.embed == 1).unwrap();
        assert!(spans[first..=last].iter().all(|s| s.embed == 1));
    }

    #[test]
    fn an_embed_mid_sentence_still_shows_the_note() {
        let spans = parse_with("Today: ![[Day]] and on.", &embeds(&[("Day", "plans")]));
        assert_eq!(spans.iter().filter(|s| s.embed == 1).map(|s| s.text.as_str()).collect::<String>(), "Day\n\nplans");
        assert!(text_of(&spans).starts_with("Today: ") && text_of(&spans).ends_with(" and on."));
    }

    #[test]
    fn a_note_embedded_whole_is_headed_with_its_name_once() {
        let spans = parse_with("![[plans]]", &embeds(&[("Plans", "Lisbon")]));
        // Its file's name, as written there, set as a first heading.
        let title = &spans[0];
        assert_eq!((title.text.as_str(), title.heading, title.embed), ("Plans", 3, 1));
        assert_eq!(text_of(&spans), "Plans\n\nLisbon");
        // Not when it's headed with its name already.
        let spans = parse_with("![[Plans]]", &embeds(&[("Plans", "# Plans\n\nLisbon")]));
        assert_eq!(text_of(&spans), "Plans\n\nLisbon");
        assert_eq!(spans.iter().filter(|s| s.text == "Plans").count(), 1);
    }

    #[test]
    fn an_embed_of_a_section_is_that_section() {
        let plans = "# Trip\n\n## Lisbon\n\ntram\n\n## Porto\n\nwine";
        let spans = parse_with("![[Plans#Lisbon]]", &embeds(&[("Plans", plans)]));
        assert_eq!(text_of(&spans), "Lisbon\n\ntram");
        let spans = parse_with("![[Plans#Madrid]]", &embeds(&[("Plans", plans)]));
        assert_eq!(text_of(&spans), "Plans has no heading \u{201C}Madrid\u{201D}");
    }

    #[test]
    fn a_note_not_in_the_vault_says_so_in_its_place() {
        let spans = parse_with("![[2026-12-10]]", &embeds(&[("Day", "x")]));
        // Not looked for: it wasn't among the texts loaded.
        assert_eq!(notes_named(&spans), [("2026-12-10", "2026-12-10")]);
        let index = embed::NoteIndex::default();
        let missing = embed::load(["![[2026-12-10]]"], &index, "", |_| None);
        let spans = parse_with("![[2026-12-10]]", &missing);
        assert_eq!(text_of(&spans), "2026-12-10 isn't in the vault yet");
        assert!(spans.iter().all(|s| s.embed == 1 && s.muted && s.italic));
    }

    #[test]
    fn a_note_embedding_itself_stops_at_its_link() {
        let spans = parse_with("![[Loop]]", &embeds(&[("Loop", "again ![[Loop]]")]));
        assert_eq!(text_of(&spans), "Loop\n\nagain Loop");
        assert_eq!(notes_named(&spans), [("Loop", "Loop")]);
        assert!(spans.iter().all(|s| s.embed == 1));
    }

    #[test]
    fn an_embedded_span_knows_which_of_the_cards_embeds_it_came_from() {
        // The picture counts, drawn or not, so the numbers match where each
        // `![[…]]` is written.
        let spans = parse_with("![[photo.png]]\n\n![[A]]\n\n![[B]]", &embeds(&[("A", "a ![[B]]"), ("B", "b")]));
        let from = |text: &str| spans.iter().find(|s| s.text.contains(text) && s.embed > 0).and_then(|s| s.embedded);
        // A's own spans and the B nested in it are both from the card's 2nd.
        assert_eq!(from("a "), Some(1));
        assert_eq!(spans.iter().filter(|s| s.text == "b").map(|s| s.embedded).collect::<Vec<_>>(), [Some(1), Some(2)]);
        assert!(spans.iter().filter(|s| s.embed == 0).all(|s| s.embedded.is_none()));
    }

    #[test]
    fn an_embed_leaves_the_text_around_it_as_simple_as_it_was() {
        assert!(is_simple("Lyrics:\n\n![[Song]]\n\nabove"));
        // A link is still a link, and a picture still a picture.
        assert!(!is_simple("See [[Song]]"));
        assert!(!is_simple("![[photo.png]]"));
    }

    #[test]
    fn an_embedded_note_is_as_simple_as_its_own_text() {
        let notes = embeds(&[("Poem", "a line\nanother line"), ("Plan", "- a list")]);
        let spans = parse_with("Lyrics:\n\n![[Poem]]\n\n![[Plan]]", &notes);
        let simple = |text: &str| spans.iter().find(|s| s.text.contains(text)).map(|s| s.simple);
        assert_eq!(simple("Lyrics"), Some(true), "the card's text");
        assert_eq!(simple("a line"), Some(true));
        assert_eq!(simple("Poem"), Some(true), "and its title with it");
        assert_eq!(simple("a list"), Some(false));
    }

    #[test]
    fn notes_embedding_notes_nest_a_level_each() {
        let spans = parse_with("![[A]]", &embeds(&[("A", "a ![[B]]"), ("B", "b")]));
        let depth_of = |text: &str| spans.iter().find(|s| s.text.contains(text)).map(|s| s.embed);
        assert_eq!((depth_of("a"), depth_of("b")), (Some(1), Some(2)));
    }

    #[test]
    fn a_picture_or_a_block_embedded_is_its_link_for_now() {
        let spans = parse_with("![[photo.png]] ![[Day#^abc]]", &embeds(&[("Day", "x")]));
        assert_eq!(notes_named(&spans), [("photo.png", "photo.png"), ("Day > ^abc", "Day#^abc")]);
    }
}
