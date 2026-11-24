//! The subsequence matcher behind every "type a few letters" list in the app —
//! the command palette, the vault browser and the pickers. Kept here rather
//! than beside any one of them so all rank by identical rules.

use std::ops::Range;

/// What a matched letter is worth before anything around it counts.
const MATCH: i32 = 16;
/// A letter that starts a word: the text's first, or one after a space or
/// punctuation. A separator typed is one meant, so it scores the same.
const BOUNDARY: i32 = 8;
/// A word starting inside another: a capital after a small letter, as in
/// `ThinkBoard`, or a digit after a letter, as in `gpt5`.
const CAMEL: i32 = 7;
/// The least a letter continuing a run adds — a run that started on a word
/// keeps that word's bonus for every letter of it.
const CONSECUTIVE: i32 = 4;
/// Letters skipped between two matched ones: the first, then each after it.
const GAP_START: i32 = 3;
const GAP_EXTENSION: i32 = 1;
/// The first letter typed counts its bonus twice: where a match starts says
/// most about whether it's the thing meant.
const FIRST: i32 = 2;

/// Case-insensitive subsequence match with a score (higher = better): runs,
/// word starts and the letters between them all count. `None` if not every
/// query char appears in order. An empty query matches everything with score 0.
pub fn score(query: &str, text: &str) -> Option<i32> {
    align(query, text).map(|(score, _)| score)
}

/// Where `query` matched in `text`: byte ranges of `text`, merged into runs —
/// the letters a row shows in bold. The alignment [`score`] scored, so what is
/// bolded is what was scored. Empty when it doesn't match, and for an empty
/// query, which matches without matching any letter.
pub fn matched(query: &str, text: &str) -> Vec<Range<usize>> {
    let Some((_, at)) = align(query, text) else {
        return Vec::new();
    };
    let mut runs: Vec<Range<usize>> = Vec::new();
    for range in at {
        match runs.last_mut() {
            Some(run) if run.end >= range.start => run.end = range.end,
            _ => runs.push(range),
        }
    }
    runs
}

/// One letter of the text, lowercased, with what matching it is worth and
/// where in the text it came from. Lowercasing can turn one char into two;
/// both point at the char they came from, and only the first takes its bonus.
struct Letter {
    lower: char,
    bonus: i32,
    at: Range<usize>,
}

fn letters(text: &str) -> Vec<Letter> {
    let mut out = Vec::with_capacity(text.len());
    let mut prev: Option<char> = None;
    for (at, ch) in text.char_indices() {
        let bonus = match prev {
            _ if !ch.is_alphanumeric() => BOUNDARY,
            None => BOUNDARY,
            Some(prev) if !prev.is_alphanumeric() => BOUNDARY,
            Some(prev) if prev.is_lowercase() && ch.is_uppercase() => CAMEL,
            Some(prev) if !prev.is_numeric() && ch.is_numeric() => CAMEL,
            _ => 0,
        };
        let range = at..at + ch.len_utf8();
        for (i, lower) in ch.to_lowercase().enumerate() {
            out.push(Letter { lower, bonus: if i == 0 { bonus } else { 0 }, at: range.clone() });
        }
        prev = Some(ch);
    }
    out
}

/// The best placing of the query's letters in the text, and its score.
///
/// Not the first place each letter appears: walked that way, `gemini` took
/// the `g` and `e` of `google/` and matched `google/gemini-2.5-pro` as
/// g·e·mini, under `openai/gpt-5-image-mini` — whose `mini` starts a word.
/// Every placing is weighed instead (fzf's scoring, as a table over query
/// letter × text letter), so the run that spells the word is the one found.
fn align(query: &str, text: &str) -> Option<(i32, Vec<Range<usize>>)> {
    let q: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
    if q.is_empty() {
        return Some((0, Vec::new()));
    }
    let t = letters(text);
    // Most rows don't match at all; a walk over the text turns those away
    // before the table is built.
    let mut found = 0;
    for letter in &t {
        if found < q.len() && letter.lower == q[found] {
            found += 1;
        }
    }
    if found < q.len() {
        return None;
    }

    // `cells[i * m + j]`: the best score with query letter `i` on text letter
    // `j`, the bonus of the run it's in, and where letter `i - 1` went.
    #[derive(Clone, Copy)]
    struct Cell {
        score: i32,
        run: i32,
        from: usize,
    }
    let (n, m) = (q.len(), t.len());
    let mut cells: Vec<Option<Cell>> = vec![None; n * m];
    for i in 0..n {
        // The best earlier placing of letter `i - 1` that leaves a gap before
        // `j`, already charged for that gap — kept as `j` moves, so a row
        // costs one pass rather than one per letter.
        let mut gap: Option<(i32, usize)> = None;
        for j in 0..m {
            if i > 0 && j >= 2 {
                gap = gap.map(|(score, k)| (score - GAP_EXTENSION, k));
                if let Some(before) = cells[(i - 1) * m + j - 2] {
                    let opened = before.score - GAP_START;
                    if gap.is_none_or(|(score, _)| opened > score) {
                        gap = Some((opened, j - 2));
                    }
                }
            }
            if t[j].lower != q[i] {
                continue;
            }
            let bonus = t[j].bonus;
            cells[i * m + j] = if i == 0 {
                Some(Cell { score: MATCH + bonus * FIRST, run: bonus, from: j })
            } else {
                let run = j.checked_sub(1).and_then(|k| cells[(i - 1) * m + k]).map(|before| {
                    // A word starting partway through a run lends the rest of
                    // it its bonus, as the run's own start would have.
                    let run = if bonus >= BOUNDARY && bonus > before.run { bonus } else { before.run };
                    Cell { score: before.score + MATCH + bonus.max(run).max(CONSECUTIVE), run, from: j - 1 }
                });
                let skip = gap.map(|(score, k)| Cell { score: score + MATCH + bonus, run: bonus, from: k });
                // A tie goes to the run: the same score, drawn as one stretch.
                match (run, skip) {
                    (Some(run), Some(skip)) => Some(if skip.score > run.score { skip } else { run }),
                    (run, skip) => run.or(skip),
                }
            };
        }
    }

    // The best last letter, the leftmost of equals, then back along `from`.
    let last = (n - 1) * m;
    let (mut j, best) = (0..m)
        .filter_map(|j| Some((j, cells[last + j]?.score)))
        .fold(None, |best: Option<(usize, i32)>, (j, score)| match best {
            Some((_, top)) if top >= score => best,
            _ => Some((j, score)),
        })?;
    let mut at = vec![0..0; n];
    for i in (0..n).rev() {
        at[i] = t[j].at.clone();
        j = cells[i * m + j]?.from;
    }
    Some((best, at))
}

/// How far a hidden search term ranks below a visible one.
///
/// Small on purpose: a keyword match is a real match, just a weaker signal than
/// the name you can see. Large enough that a title match always wins, small
/// enough that a keyword match still beats a poor title match: half a letter,
/// where a gap of a few letters costs more.
pub const ALIAS_PENALTY: i32 = MATCH / 2;

/// Scores `query` against what a row *says*, falling back to terms it carries
/// but doesn't show, at [`ALIAS_PENALTY`].
///
/// The same shape in four places — the palette's keywords, a theme's author, a
/// model's display name, a board's vault-relative path — and it wants to stay
/// the same in all of them: a row found by something invisible should never
/// outrank one found by what's printed on it.
pub fn score_alias(query: &str, title: &str, alias: Option<&str>) -> Option<i32> {
    score(query, title)
        .or_else(|| score(query, alias?).map(|score| score - ALIAS_PENALTY))
}

/// The indices of `items` that match, best first.
///
/// A **stable** sort, which is what lets each caller's own order stand in for a
/// tiebreak — registry order in the palette, modified time in the vault.
pub fn rank<T>(items: &[T], mut score: impl FnMut(&T) -> Option<i32>) -> Vec<usize> {
    let mut scored: Vec<(usize, i32)> = items
        .iter()
        .enumerate()
        .filter_map(|(i, item)| Some((i, score(item)?)))
        .collect();
    scored.sort_by_key(|&(_, score)| std::cmp::Reverse(score));
    scored.into_iter().map(|(i, _)| i).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_word_starts_and_contiguity() {
        // Subsequence found → Some; missing char → None.
        assert!(score("nb", "New board").is_some());
        assert!(score("xyz", "New board").is_none());
        // A contiguous, word-start prefix beats a scattered match.
        let prefix = score("new", "New board").unwrap();
        let scattered = score("new", "Rename widget").unwrap_or(i32::MIN);
        assert!(prefix > scattered);
    }

    #[test]
    fn the_matched_letters_are_the_ones_scored() {
        let runs = |query, text| -> Vec<(usize, usize)> {
            matched(query, text).into_iter().map(|run| (run.start, run.end)).collect()
        };
        // A word-start run, then letters picked out across words.
        assert_eq!(runs("add", "Add card"), [(0, 3)]);
        assert_eq!(runs("nb", "New board"), [(0, 1), (4, 5)]);
        assert_eq!(runs("CARD", "Add linked card"), [(11, 15)], "case doesn't matter");
        // Only where the whole query matched, and never for an empty one.
        assert!(matched("xyz", "New board").is_empty());
        assert!(matched("", "New board").is_empty());
        // Ranges are bytes of the text as written, past a multi-byte char.
        assert_eq!(runs("e", "Café menu"), [(7, 8)]);
        for (query, text) in [("nb", "New board"), ("zz", "Fuzzy"), ("qx", "Quick")] {
            assert_eq!(score(query, text).is_some(), !matched(query, text).is_empty(), "{query} in {text}");
        }
    }

    #[test]
    fn the_word_typed_beats_its_letters_scattered() {
        // Walked greedily, the `g` and `e` of "google" were taken and the
        // model whose `mini` starts a word ranked first.
        let models = ["openai/gpt-5-image-mini", "google/gemini-2.5-pro"];
        assert_eq!(rank(&models, |id| score("gemini", id)), [1, 0]);
        assert_eq!(matched("gemini", "google/gemini-2.5-pro").first(), Some(&(7..13)), "bolded as one word");
        assert_eq!(matched("gemini", "google/gemini-2.5-pro").len(), 1);
        // A run beats the same letters spread out, wherever it sits.
        assert!(score("card", "Add card").unwrap() > score("card", "Clear all redo").unwrap());
    }

    #[test]
    fn a_capital_or_a_digit_starts_a_word() {
        assert_eq!(matched("tb", "ThinkBoard"), [0..1, 5..6]);
        assert!(score("tb", "ThinkBoard").unwrap() > score("tb", "Throwback").unwrap());
        // A digit after a letter, not one after another digit.
        assert!(score("5", "gpt5").unwrap() > score("5", "v15").unwrap());
    }

    #[test]
    fn an_empty_query_matches_everything() {
        assert_eq!(score("", "anything at all"), Some(0));
    }

    #[test]
    fn a_hidden_term_never_outranks_a_visible_one() {
        // "schoonover" is Solarized's author and appears nowhere on the row, so
        // it must find the theme — but a theme actually *called* something must
        // win over one that merely mentions it.
        let by_alias = score_alias("solar", "Nord", Some("solarized")).expect("matches");
        let by_title = score_alias("solar", "Solarized Dark", None).expect("matches");
        assert!(by_title > by_alias, "{by_title} should beat {by_alias}");
    }

    #[test]
    fn no_alias_means_only_the_title_matches() {
        assert!(score_alias("gruv", "Gruvbox Dark", None).is_some());
        assert!(score_alias("schoonover", "Gruvbox Dark", None).is_none());
    }

    #[test]
    fn ranking_is_stable_so_the_callers_own_order_breaks_ties() {
        // Equal scores keep registry order in the palette and modified order in
        // the vault; a sort that reordered them would shuffle the list under a
        // query that says nothing about which comes first.
        let items = ["copy", "copy", "copy"];
        assert_eq!(rank(&items, |t| score("copy", t)), [0, 1, 2]);
    }

    #[test]
    fn ranking_drops_what_does_not_match() {
        let items = ["alpha", "beta", "gamma"];
        // Only the rows that match, and the best first: "gam" is a word-start
        // run in "gamma" and absent from the other two.
        assert_eq!(rank(&items, |t| score("gam", t)), [2]);
        assert!(rank(&items, |t| score("zzz", t)).is_empty());
        assert_eq!(rank(&items, |t| score("", t)).len(), 3, "an empty query keeps everything");
    }

}
