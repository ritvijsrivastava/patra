//! The short piece of text shown under a search result, with the matches marked.
//!
//! SQLite's own `snippet()` is not reliable with a trigram tokenizer, so the excerpt is built
//! here from the text of the matched row. The marks are two private-use characters
//! ([`MARK_START`], [`MARK_END`]) around each match: the page splits the text at them and shows
//! the matches in `<mark>` elements, so no HTML ever comes from the database.
//!
//! Matching folds text and terms the same way the index does (case and accents ignored), one
//! character at a time, so a position found in the folded text maps back to the original text.
//!
//! Which part of the text is shown follows the search: the place where the words the user typed
//! stand in a row comes first (the whole text, then runs of neighbouring words), then the place
//! that shows the most different words. When no single window can show all the words, two short
//! windows are joined.

use crate::search_query::{Column, Term};
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

/// Put before a match.
pub const MARK_START: char = '\u{e000}';
/// Put after a match.
pub const MARK_END: char = '\u{e001}';
/// About how many characters of the original text an excerpt shows.
pub const WINDOW_CHARS: usize = 120;
/// How many characters before the first match the window starts.
const CONTEXT_BEFORE: usize = 30;
/// When two windows are needed, each is this long, with [`HALF_CONTEXT_BEFORE`] before the match.
const HALF_WINDOW_CHARS: usize = 60;
const HALF_CONTEXT_BEFORE: usize = 15;
/// Windows are tried at the start of this many matches (and of this many phrases) at most.
const MAX_CANDIDATES: usize = 400;
const ELLIPSIS: char = '\u{2026}';

/// The text of a matched row, column by column.
#[derive(Debug, Default, Clone, Copy)]
pub struct RowText<'a> {
    pub subject: &'a str,
    pub sender: &'a str,
    pub recipients: &'a str,
    pub attachments: &'a str,
    pub snippet: &'a str,
    pub body: &'a str,
}

/// A column of the row and the filter that can address it.
#[derive(Clone, Copy)]
struct Field<'a> {
    text: &'a str,
    filter: Option<Column>,
}

/// A term, folded for matching.
struct Needle {
    column: Option<Column>,
    chars: Vec<char>,
}

/// Several plain terms in a row, as one folded string with single spaces.
struct Phrase {
    /// How many terms it joins.
    terms: usize,
    chars: Vec<char>,
}

/// A place in the original text (character indexes, end exclusive) where a term occurs.
#[derive(Clone, Copy)]
struct Hit {
    term: usize,
    start: usize,
    end: usize,
}

/// Where a phrase occurs.
#[derive(Clone, Copy)]
struct PhraseHit {
    terms: usize,
    start: usize,
    end: usize,
}

/// A stretch of text chosen for the excerpt, and what it shows.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Window {
    start: usize,
    end: usize,
    /// Longest run of neighbouring typed words standing in a row inside the window.
    phrase: usize,
    /// Bit `i` is set when term `i` occurs inside the window.
    covered: u32,
}

impl Window {
    fn count(&self) -> u32 {
        self.covered.count_ones()
    }
    /// Better when it shows a longer phrase, then more different words. Earlier wins a tie.
    fn better_than(&self, other: &Window) -> bool {
        (self.phrase, self.count()) > (other.phrase, other.count())
    }
}

/// The excerpt for a result row, or `None` when there is nothing to show.
///
/// The best window over all columns is used: the one showing the typed words in a row, else the
/// one showing the most different words; the column order subject, sender, recipients,
/// attachments, snippet, body breaks ties. A term with a filter (`from:`) is only looked for in
/// its own column; the others in all of them. When the words are too far apart for one window,
/// two short ones are joined with `…`. When no column contains a term (the row was found
/// through a difference in accent folding), the Gmail snippet is returned unmarked.
pub fn make(row: &RowText, terms: &[Term]) -> Option<String> {
    let fields = [
        Field {
            text: row.subject,
            filter: Some(Column::Subject),
        },
        Field {
            text: row.sender,
            filter: Some(Column::Sender),
        },
        Field {
            text: row.recipients,
            filter: Some(Column::Recipients),
        },
        Field {
            text: row.attachments,
            filter: None,
        },
        Field {
            text: row.snippet,
            filter: None,
        },
        Field {
            text: row.body,
            filter: None,
        },
    ];
    let needles: Vec<Needle> = terms
        .iter()
        .map(|t| Needle {
            column: t.column,
            chars: fold(&t.text.chars().collect::<Vec<_>>()).chars,
        })
        .collect();
    let phrases = phrases_of(&needles);

    let mut best: Option<(Vec<char>, Matches, Window)> = None;
    for field in fields {
        let text: Vec<char> = field.text.chars().filter(|c| !is_mark(*c)).collect();
        let matches = find_matches(&text, &needles, &phrases, field.filter);
        let Some(window) = best_window(&matches, text.len(), WINDOW_CHARS, CONTEXT_BEFORE, 0, None)
        else {
            continue;
        };
        if best.as_ref().is_none_or(|(_, _, b)| window.better_than(b)) {
            best = Some((text, matches, window));
        }
    }
    if let Some((text, matches, single)) = best {
        let windows = two_windows_if_better(&text, &matches, single).unwrap_or(vec![single]);
        return Some(render(&text, &matches, &windows));
    }
    let snippet = crate::text::collapse_whitespace(&strip_marks(row.snippet));
    (!snippet.is_empty()).then_some(snippet)
}

/// `text` without the two mark characters (they must not come from the data).
pub fn strip_marks(text: &str) -> String {
    text.chars().filter(|c| !is_mark(*c)).collect()
}

fn is_mark(c: char) -> bool {
    c == MARK_START || c == MARK_END
}

/// Every run of two or more neighbouring plain terms, as a folded phrase, longest first.
fn phrases_of(needles: &[Needle]) -> Vec<Phrase> {
    let plain: Vec<&Needle> = needles
        .iter()
        .filter(|n| n.column.is_none() && !n.chars.is_empty())
        .collect();
    let mut phrases = Vec::new();
    for length in (2..=plain.len()).rev() {
        for start in 0..=plain.len() - length {
            let mut chars = Vec::new();
            for (i, needle) in plain[start..start + length].iter().enumerate() {
                if i > 0 {
                    chars.push(' ');
                }
                chars.extend(&needle.chars);
            }
            phrases.push(Phrase {
                terms: length,
                chars,
            });
        }
    }
    phrases
}

/// The occurrences of the terms and phrases in one column.
struct Matches {
    /// Sorted by start.
    hits: Vec<Hit>,
    phrase_hits: Vec<PhraseHit>,
    /// Bit `i` is set when term `i` occurs anywhere in the column.
    available: u32,
}

/// Text folded for matching, with where each folded character came from.
struct Folded {
    chars: Vec<char>,
    /// `origin[i]` is the index in the original text of the character that gave `chars[i]`.
    origin: Vec<usize>,
}

/// Lower-cases and removes accents, character by character.
fn fold(text: &[char]) -> Folded {
    let mut folded = Folded {
        chars: Vec::with_capacity(text.len()),
        origin: Vec::with_capacity(text.len()),
    };
    for (index, c) in text.iter().enumerate() {
        for lower in c.to_lowercase() {
            for plain in std::iter::once(lower)
                .nfd()
                .filter(|d| !is_combining_mark(*d))
            {
                folded.chars.push(plain);
                folded.origin.push(index);
            }
        }
    }
    folded
}

/// All the places in `folded` where `needle` occurs, as ranges of the original text.
fn occurrences(text: &[char], folded: &Folded, needle: &[char]) -> Vec<(usize, usize)> {
    let len = needle.len();
    let mut found = Vec::new();
    if len == 0 || len > folded.chars.len() {
        return found;
    }
    for start in 0..=folded.chars.len() - len {
        if folded.chars[start] == needle[0] && folded.chars[start..start + len] == needle[..] {
            // Back in the original text: from the first character to just after the last, with
            // the accents that follow the last letter (they belong to it).
            let mut end = folded.origin[start + len - 1] + 1;
            while text.get(end).is_some_and(|c| is_combining_mark(*c)) {
                end += 1;
            }
            found.push((folded.origin[start], end));
        }
    }
    found
}

fn find_matches(
    text: &[char],
    needles: &[Needle],
    phrases: &[Phrase],
    filter: Option<Column>,
) -> Matches {
    let folded = fold(text);
    let mut hits = Vec::new();
    let mut available = 0u32;
    for (term, needle) in needles.iter().enumerate() {
        // A filtered term is only looked for in its own column.
        let applies = needle.column.is_none() || (filter.is_some() && needle.column == filter);
        if !applies || needle.chars.is_empty() {
            continue;
        }
        for (start, end) in occurrences(text, &folded, &needle.chars) {
            hits.push(Hit { term, start, end });
            available |= 1 << term.min(31);
        }
    }
    hits.sort_by_key(|h| (h.start, h.end));
    let mut phrase_hits = Vec::new();
    if !hits.is_empty() {
        for phrase in phrases {
            for (start, end) in occurrences(text, &folded, &phrase.chars) {
                phrase_hits.push(PhraseHit {
                    terms: phrase.terms,
                    start,
                    end,
                });
            }
        }
    }
    Matches {
        hits,
        phrase_hits,
        available,
    }
}

/// The best window of `size` characters, starting `context` before a match, that does not touch
/// `avoid`. Terms in `ignore` (a bit mask) do not count: they are already shown elsewhere.
fn best_window(
    matches: &Matches,
    text_len: usize,
    size: usize,
    context: usize,
    ignore: u32,
    avoid: Option<(usize, usize)>,
) -> Option<Window> {
    let mut anchors: Vec<usize> = matches
        .phrase_hits
        .iter()
        .take(MAX_CANDIDATES)
        .map(|p| p.start)
        .chain(matches.hits.iter().take(MAX_CANDIDATES).map(|h| h.start))
        .collect();
    anchors.sort_unstable();
    anchors.dedup();
    let mut best: Option<Window> = None;
    for anchor in anchors {
        let start = anchor.saturating_sub(context);
        let end = text_len.min(start + size);
        if avoid.is_some_and(|(a, b)| start < b && end > a) {
            continue;
        }
        let mut covered = 0u32;
        let first = matches.hits.partition_point(|h| h.start < start);
        for hit in matches.hits[first..].iter().take_while(|h| h.start < end) {
            if hit.end <= end {
                covered |= 1 << hit.term.min(31);
            }
        }
        covered &= !ignore;
        if covered == 0 {
            continue;
        }
        let phrase = matches
            .phrase_hits
            .iter()
            .filter(|p| p.start >= start && p.end <= end)
            .map(|p| p.terms)
            .max()
            .unwrap_or(0);
        let window = Window {
            start,
            end,
            phrase,
            covered,
        };
        if best.as_ref().is_none_or(|b| window.better_than(b)) {
            best = Some(window);
        }
    }
    best
}

/// Two short windows when together they show more different words than the single window, which
/// happens when the words stand too far apart for one. In order of position.
fn two_windows_if_better(text: &[char], matches: &Matches, single: Window) -> Option<Vec<Window>> {
    if single.covered & matches.available == matches.available {
        return None; // the single window shows every word that is there
    }
    let first = best_window(
        matches,
        text.len(),
        HALF_WINDOW_CHARS,
        HALF_CONTEXT_BEFORE,
        0,
        None,
    )?;
    let second = best_window(
        matches,
        text.len(),
        HALF_WINDOW_CHARS,
        HALF_CONTEXT_BEFORE,
        first.covered,
        Some((first.start, first.end)),
    )?;
    if (first.covered | second.covered).count_ones() <= single.count() {
        return None;
    }
    let mut windows = vec![first, second];
    windows.sort_by_key(|w| w.start);
    Some(windows)
}

/// The text of the windows with every occurrence marked, overlapping or touching ones merged.
fn render(text: &[char], matches: &Matches, windows: &[Window]) -> String {
    let mut out = String::new();
    for (index, window) in windows.iter().enumerate() {
        if index > 0 {
            // Between two windows: the text that was left out.
            out.push(' ');
            out.push(ELLIPSIS);
            out.push(' ');
        } else if window.start > 0 {
            out.push(ELLIPSIS);
        }
        // The matches inside the window, clipped to it, with overlapping ones merged.
        let mut marks: Vec<(usize, usize)> = matches
            .hits
            .iter()
            .filter(|h| h.start < window.end && h.end > window.start)
            .map(|h| (h.start.max(window.start), h.end.min(window.end)))
            .collect();
        marks.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::new();
        for (start, end) in marks {
            match merged.last_mut() {
                Some(last) if start <= last.1 => last.1 = last.1.max(end),
                _ => merged.push((start, end)),
            }
        }
        let mut next_mark = merged.iter().peekable();
        for (position, c) in text.iter().enumerate().take(window.end).skip(window.start) {
            if next_mark
                .peek()
                .is_some_and(|(start, _)| *start == position)
            {
                out.push(MARK_START);
            }
            out.push(*c);
            if next_mark
                .peek()
                .is_some_and(|(_, end)| *end == position + 1)
            {
                out.push(MARK_END);
                next_mark.next();
            }
        }
    }
    if windows.last().is_some_and(|w| w.end < text.len()) {
        out.push(ELLIPSIS);
    }
    crate::text::collapse_whitespace(&out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: char = MARK_START;
    const E: char = MARK_END;

    fn term(text: &str) -> Term {
        Term {
            text: text.into(),
            column: None,
        }
    }

    fn filtered(text: &str, column: Column) -> Term {
        Term {
            text: text.into(),
            column: Some(column),
        }
    }

    fn body(text: &str) -> RowText<'_> {
        RowText {
            body: text,
            ..RowText::default()
        }
    }

    /// Writes marks as `[` and `]` so expectations are readable.
    fn show(excerpt: Option<String>) -> String {
        excerpt
            .unwrap_or_else(|| "<none>".into())
            .replace(S, "[")
            .replace(E, "]")
    }

    #[test]
    fn a_match_at_the_start_the_middle_and_the_end() {
        assert_eq!(
            show(make(&body("invoice is ready"), &[term("invoice")])),
            "[invoice] is ready"
        );
        assert_eq!(
            show(make(&body("your invoice is ready"), &[term("invoice")])),
            "your [invoice] is ready"
        );
        assert_eq!(
            show(make(&body("please pay the invoice"), &[term("invoice")])),
            "please pay the [invoice]"
        );
    }

    #[test]
    fn a_piece_of_a_word_is_marked_as_a_piece() {
        assert_eq!(
            show(make(&body("your invoice is ready"), &[term("voic")])),
            "your in[voic]e is ready"
        );
    }

    #[test]
    fn case_and_accents_are_ignored_in_both_directions_and_the_original_text_is_kept() {
        assert_eq!(
            show(make(
                &body("Your R\u{e9}sum\u{e9} is here"),
                &[term("resume")]
            )),
            "Your [R\u{e9}sum\u{e9}] is here"
        );
        assert_eq!(
            show(make(
                &body("Your Resume is here"),
                &[term("R\u{e9}SUM\u{c9}")]
            )),
            "Your [Resume] is here"
        );
        assert_eq!(
            show(make(
                &body("J\u{f6}rg M\u{fc}ller"),
                &[term("jorg"), term("MULLER")]
            )),
            "[J\u{f6}rg] [M\u{fc}ller]"
        );
        assert_eq!(
            show(make(&body("\u{130}stanbul trip"), &[term("istanbul")])),
            "[\u{130}stanbul] trip",
            "lower-casing can expand a character"
        );
        assert_eq!(
            show(make(&body("Stra\u{df}e"), &[term("stra\u{df}e")])),
            "[Stra\u{df}e]"
        );
    }

    #[test]
    fn decomposed_accents_in_the_text_map_back_correctly() {
        // "e" followed by a combining acute accent is two characters in the text.
        let text = "re\u{301}sume\u{301} done";
        assert_eq!(
            show(make(&body(text), &[term("resume")])),
            "[re\u{301}sume\u{301}] done"
        );
    }

    #[test]
    fn several_terms_and_every_occurrence_in_the_window_are_marked() {
        assert_eq!(
            show(make(
                &body("pay the invoice now, the invoice is due"),
                &[term("invoice"), term("pay")]
            )),
            "[pay] the [invoice] now, the [invoice] is due"
        );
    }

    #[test]
    fn overlapping_and_touching_matches_become_one_mark() {
        assert_eq!(
            show(make(
                &body("the invoice number"),
                &[term("invoi"), term("voice")]
            )),
            "the [invoice] number"
        );
        assert_eq!(
            show(make(&body("abcdef"), &[term("abc"), term("def")])),
            "[abcdef]"
        );
        assert_eq!(show(make(&body("aaaa"), &[term("aaa")])), "[aaaa]");
    }

    #[test]
    fn a_long_text_is_cut_into_a_window_with_ellipses() {
        let text = format!("{} NEEDLE {}", "before ".repeat(40), "after ".repeat(40));
        let excerpt = make(&body(&text), &[term("needle")]).unwrap();
        let shown = excerpt.replace(S, "[").replace(E, "]");
        assert!(
            shown.starts_with('\u{2026}') && shown.ends_with('\u{2026}'),
            "{shown}"
        );
        assert!(shown.contains("[NEEDLE]"), "{shown}");
        let plain = excerpt.replace([S, E], "");
        assert!(
            plain.chars().count() <= WINDOW_CHARS + 2,
            "{} chars",
            plain.chars().count()
        );
        assert!(plain.chars().count() > 80, "a window, not just the match");
        let before_match = shown.split("[NEEDLE]").next().unwrap();
        assert!(
            before_match.chars().count() <= CONTEXT_BEFORE + 2,
            "the match is near the start: {shown}"
        );
    }

    #[test]
    fn only_the_end_is_cut_when_the_match_is_near_the_start() {
        let text = format!("needle {}", "word ".repeat(100));
        let shown = show(make(&body(&text), &[term("needle")]));
        assert!(shown.starts_with("[needle] word"), "{shown}");
        assert!(
            shown.ends_with('\u{2026}') && !shown.starts_with('\u{2026}'),
            "{shown}"
        );
    }

    #[test]
    fn only_the_start_is_cut_when_the_match_is_near_the_end() {
        let text = format!("{} needle", "word ".repeat(100));
        let shown = show(make(&body(&text), &[term("needle")]));
        assert!(
            shown.starts_with('\u{2026}') && shown.ends_with("[needle]"),
            "{shown}"
        );
    }

    #[test]
    fn a_match_cut_by_the_window_edge_is_marked_up_to_the_edge() {
        let text = format!("{}{}", "x".repeat(60), "needle ".repeat(30));
        let shown = show(make(&body(&text), &[term("needle")]));
        assert!(
            shown.matches('[').count() == shown.matches(']').count(),
            "balanced marks: {shown}"
        );
    }

    #[test]
    fn a_match_that_crosses_the_window_edge_is_marked_up_to_the_edge() {
        // The first match is at 30, so the window is [0, 120). The second starts at 117.
        let text = format!("{}needle{}needle tail", "x".repeat(30), "y".repeat(81));
        let shown = show(make(&body(&text), &[term("needle")]));
        assert!(shown.contains("[needle]"), "{shown}");
        assert!(
            shown.ends_with("y[nee]\u{2026}"),
            "the second match is cut at the edge: {shown}"
        );
        assert_eq!(
            shown.matches('[').count(),
            shown.matches(']').count(),
            "{shown}"
        );
    }

    #[test]
    fn matches_after_the_window_are_not_marked() {
        let text = format!("needle {} needle", "filler ".repeat(60));
        let shown = show(make(&body(&text), &[term("needle")]));
        assert_eq!(shown.matches("[needle]").count(), 1, "{shown}");
    }

    #[test]
    fn the_first_column_that_contains_a_term_is_used() {
        let row = RowText {
            subject: "Your invoice",
            sender: "Billing billing@example.com",
            body: "the invoice is attached",
            ..RowText::default()
        };
        assert_eq!(show(make(&row, &[term("invoice")])), "Your [invoice]");
        assert_eq!(
            show(make(&row, &[term("billing")])),
            "[Billing] [billing]@example.com"
        );
        assert_eq!(
            show(make(&row, &[term("attached")])),
            "the invoice is [attached]"
        );
    }

    #[test]
    fn every_column_is_tried_in_order() {
        let row = RowText {
            subject: "s",
            sender: "from-x",
            recipients: "to-x",
            attachments: "att-x",
            snippet: "snip-x",
            body: "body-x",
        };
        let t = [term("-x")];
        assert_eq!(
            show(make(&row, &t)),
            "from[-x]",
            "subject has no match, sender does"
        );
        let row = RowText { sender: "", ..row };
        assert_eq!(show(make(&row, &t)), "to[-x]");
        let row = RowText {
            recipients: "",
            ..row
        };
        assert_eq!(show(make(&row, &t)), "att[-x]");
        let row = RowText {
            attachments: "",
            ..row
        };
        assert_eq!(show(make(&row, &t)), "snip[-x]");
        let row = RowText { snippet: "", ..row };
        assert_eq!(show(make(&row, &t)), "body[-x]");
    }

    #[test]
    fn a_filtered_term_is_only_looked_for_in_its_own_column() {
        let row = RowText {
            subject: "ada wrote",
            sender: "Bob bob@example.com",
            recipients: "ada@example.com",
            body: "ada ada",
            snippet: "preview text",
            ..RowText::default()
        };
        assert_eq!(
            show(make(&row, &[filtered("ada", Column::Recipients)])),
            "[ada]@example.com"
        );
        assert_eq!(
            show(make(&row, &[filtered("ada", Column::Sender)])),
            "preview text",
            "not in the sender: the snippet"
        );
        assert_eq!(
            show(make(&row, &[filtered("ada", Column::Subject)])),
            "[ada] wrote"
        );
    }

    #[test]
    fn a_plain_term_and_a_filtered_term_together() {
        let row = RowText {
            sender: "Ada ada@example.com",
            body: "invoice due",
            ..RowText::default()
        };
        let terms = [filtered("ada", Column::Sender), term("invoice")];
        assert_eq!(
            show(make(&row, &terms)),
            "[Ada] [ada]@example.com",
            "the first column with a term"
        );
        let row = RowText {
            sender: "Bob",
            body: "invoice due",
            ..RowText::default()
        };
        assert_eq!(show(make(&row, &terms)), "[invoice] due");
    }

    #[test]
    fn when_nothing_matches_the_snippet_is_shown_unmarked() {
        let row = RowText {
            subject: "hello",
            snippet: "the  gmail\nsnippet",
            ..RowText::default()
        };
        assert_eq!(show(make(&row, &[term("zzzzz")])), "the gmail snippet");
        assert_eq!(show(make(&row, &[])), "the gmail snippet", "no terms");
        assert_eq!(
            show(make(&RowText::default(), &[term("zzzzz")])),
            "<none>",
            "no snippet either"
        );
    }

    #[test]
    fn mark_characters_in_the_data_never_reach_the_result() {
        let hostile = format!("a{S}b{E}c invoice {S}{S}");
        let excerpt = make(&body(&hostile), &[term("invoice")]).unwrap();
        assert_eq!(excerpt.matches(S).count(), 1);
        assert_eq!(excerpt.matches(E).count(), 1);
        assert_eq!(show(Some(excerpt)), "abc [invoice]");
        let row = RowText {
            snippet: &format!("x{S}y{E}z"),
            ..RowText::default()
        };
        assert_eq!(make(&row, &[term("zzzz")]), Some("xyz".to_string()));
        assert_eq!(strip_marks(&format!("{S}a{E}")), "a");
    }

    #[test]
    fn unicode_text_is_handled_by_characters() {
        assert_eq!(
            show(make(
                &body("\u{4e2d}\u{6587}\u{5b57}\u{7b26} text"),
                &[term("\u{6587}\u{5b57}\u{7b26}")]
            )),
            "\u{4e2d}[\u{6587}\u{5b57}\u{7b26}] text"
        );
        assert_eq!(
            show(make(
                &body("party \u{1F389}\u{1F389}\u{1F389} time"),
                &[term("\u{1F389}\u{1F389}\u{1F389}")]
            )),
            "party [\u{1F389}\u{1F389}\u{1F389}] time"
        );
        let long = format!("{}needle", "\u{e9}".repeat(200));
        let shown = show(make(&body(&long), &[term("needle")]));
        assert!(shown.ends_with("[needle]"), "{shown}");
    }

    #[test]
    fn the_result_without_marks_and_ellipses_is_a_piece_of_the_original_text() {
        let originals = [
            "The quick  brown fox\njumps over the lazy dog. The invoice is due on Friday; please pay by then.",
            "R\u{e9}sum\u{e9} of J\u{f6}rg M\u{fc}ller, \u{4e2d}\u{6587}\u{5b57}\u{7b26}, and more invoice text here",
            "aaa bbb ccc ddd eee fff ggg hhh iii jjj kkk lll mmm nnn ooo ppp qqq rrr sss ttt uuu vvv www xxx yyy zzz",
        ];
        for original in originals {
            let collapsed = crate::text::collapse_whitespace(original);
            for needle in [
                "invoice",
                "jorg",
                "quick",
                "zzz",
                "\u{6587}\u{5b57}\u{7b26}",
                "aaa",
                "e",
            ] {
                let Some(excerpt) = make(&body(original), &[term(needle)]) else {
                    continue;
                };
                let plain = excerpt.replace([S, E], "");
                for piece in plain
                    .split('\u{2026}')
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                {
                    assert!(collapsed.contains(piece), "{piece:?} not in {collapsed:?}");
                }
                assert_eq!(
                    excerpt.matches(S).count(),
                    excerpt.matches(E).count(),
                    "balanced: {excerpt:?}"
                );
            }
        }
    }

    #[test]
    fn a_huge_body_is_handled_quickly() {
        let body_text = format!(
            "{} needle {}",
            "lorem ipsum dolor sit amet ".repeat(7000),
            "tail ".repeat(100)
        );
        assert!(body_text.chars().count() > 150_000);
        let started = std::time::Instant::now();
        let shown = show(make(&body(&body_text), &[term("needle")]));
        assert!(shown.contains("[needle]"), "{shown}");
        let several = show(make(
            &body(&body_text),
            &[term("needle"), term("dolor"), term("amet")],
        ));
        assert!(
            several.contains("[dolor]"),
            "the window is at the first match of any term: {several}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn empty_input_gives_nothing() {
        assert_eq!(make(&RowText::default(), &[]), None);
        assert_eq!(show(make(&body(""), &[term("abc")])), "<none>");
    }

    #[test]
    fn folding_keeps_positions_and_removes_marks() {
        let chars: Vec<char> = "A\u{e9}\u{130}x".chars().collect();
        let folded = fold(&chars);
        assert_eq!(folded.chars.iter().collect::<String>(), "aeix");
        assert_eq!(folded.origin, [0, 1, 2, 3]);
        assert!(fold(&[]).chars.is_empty());
    }

    // ---- several words: phrase first, then the most words, then two windows -----------------

    /// A mail body like the one that showed the problem: `remittance` early, the two words
    /// `individual remittances` much later.
    fn remittance_mail() -> String {
        format!(
            "We are happy to inform you that your cross-border remittance has been credited. {} \
             Details for one individual remittances were processed today. Reference follows.",
            "Filler text about the transaction and the bank. ".repeat(7)
        )
    }

    #[test]
    fn the_typed_words_are_shown_together_where_they_stand_in_a_row() {
        let text = remittance_mail();
        assert!(
            text.find("remittance").unwrap() + 120 < text.find("individual").unwrap(),
            "far apart"
        );
        let shown = show(make(&body(&text), &[term("individual"), term("remitt")]));
        assert!(shown.contains("[individual] [remitt]ances"), "{shown}");
        assert!(
            !shown.contains("cross-border"),
            "the early lone match is not the window: {shown}"
        );
    }

    #[test]
    fn typing_the_longer_word_gives_the_same_window() {
        let text = remittance_mail();
        let shown = show(make(
            &body(&text),
            &[term("individual"), term("remittances")],
        ));
        assert!(shown.contains("[individual] [remittances]"), "{shown}");
    }

    #[test]
    fn the_order_of_the_typed_words_decides_which_phrase_counts() {
        let text = "the individual then remitt later; elsewhere remitt individual stands in a row";
        let shown = show(make(&body(text), &[term("remitt"), term("individual")]));
        assert!(shown.contains("[remitt] [individual] stands"), "{shown}");
    }

    #[test]
    fn words_within_one_window_but_not_in_a_row_are_all_marked() {
        let shown = show(make(
            &body("the individual sent two remittances today"),
            &[term("individual"), term("remitt")],
        ));
        assert_eq!(shown, "the [individual] sent two [remitt]ances today");
    }

    #[test]
    fn words_too_far_apart_for_one_window_get_two_short_windows() {
        let text = format!(
            "start remitt here {} and then individual appears here",
            "filler words ".repeat(40)
        );
        let shown = show(make(&body(&text), &[term("individual"), term("remitt")]));
        assert!(
            shown.contains("[remitt]") && shown.contains("[individual]"),
            "{shown}"
        );
        assert_eq!(
            shown.matches('\u{2026}').count(),
            1,
            "one between the windows; the second one reaches the end of the text: {shown}"
        );
        assert!(
            shown.find("[remitt]").unwrap() < shown.find("[individual]").unwrap(),
            "in the order of the text: {shown}"
        );
        assert!(shown.chars().count() < 200, "{}", shown.chars().count());
        assert_eq!(shown.matches('[').count(), shown.matches(']').count());
    }

    #[test]
    fn two_windows_are_used_only_when_one_cannot_show_all_the_words() {
        let shown = show(make(
            &body("remitt and individual together in one window"),
            &[term("individual"), term("remitt")],
        ));
        assert!(!shown.contains(" \u{2026} "), "{shown}");
        let single = show(make(
            &body(&format!("{} remitt only", "x ".repeat(100))),
            &[term("individual"), term("remitt")],
        ));
        assert!(
            !single.contains(" \u{2026} "),
            "only one of the words exists: {single}"
        );
        assert!(single.contains("[remitt]"));
    }

    #[test]
    fn a_column_that_shows_more_of_the_words_wins_over_an_earlier_one() {
        let row = RowText {
            subject: "Remittance report",
            body: "an individual remittances summary",
            ..RowText::default()
        };
        let shown = show(make(&row, &[term("individual"), term("remitt")]));
        assert_eq!(
            shown, "an [individual] [remitt]ances summary",
            "the body shows both words, the subject only one"
        );
        let one_word_only = RowText {
            subject: "Remittance report",
            body: "nothing here",
            ..RowText::default()
        };
        assert_eq!(
            show(make(&one_word_only, &[term("individual"), term("remitt")])),
            "[Remitt]ance report"
        );
    }

    #[test]
    fn without_a_phrase_the_window_showing_more_different_words_wins() {
        // No window has the words in a row. One window shows two different words, the other one.
        let text = format!(
            "remitt alone {} then individual and remitt close",
            "filler ".repeat(30)
        );
        let shown = show(make(&body(&text), &[term("individual"), term("remitt")]));
        assert!(shown.contains("[individual] and [remitt]"), "{shown}");
        // The same rule between columns: the body shows both words, the subject only one.
        let row = RowText {
            subject: "Remittance report",
            body: "the individual sent remittances",
            ..RowText::default()
        };
        let shown = show(make(&row, &[term("individual"), term("remitt")]));
        assert_eq!(shown, "the [individual] sent [remitt]ances");
    }

    #[test]
    fn neighbouring_words_in_a_row_beat_more_words_apart() {
        // First window: `aaa bbb` in a row. Later window: all three words, apart.
        let text = format!("aaa bbb {} aaa x ccc x bbb", "filler ".repeat(30));
        let shown = show(make(&body(&text), &[term("aaa"), term("bbb"), term("ccc")]));
        assert!(shown.starts_with("[aaa] [bbb]"), "{shown}");
        // With the whole phrase present, that wins.
        let whole = format!("aaa bbb {} aaa bbb ccc end", "filler ".repeat(30));
        let shown = show(make(
            &body(&whole),
            &[term("aaa"), term("bbb"), term("ccc")],
        ));
        assert!(shown.contains("[aaa] [bbb] [ccc]"), "{shown}");
    }

    #[test]
    fn a_partial_match_marks_the_words_that_are_there() {
        let shown = show(make(
            &body("only the remittance report is here"),
            &[term("individual"), term("remitt")],
        ));
        assert_eq!(shown, "only the [remitt]ance report is here");
    }

    #[test]
    fn filtered_terms_still_only_count_in_their_own_column() {
        let row = RowText {
            sender: "Ada ada@example.com",
            body: "ada wrote about an invoice",
            ..RowText::default()
        };
        let shown = show(make(
            &row,
            &[filtered("ada", Column::Sender), term("invoice")],
        ));
        // The sender shows the filtered word, the body only the plain one: one word each, the
        // earlier column wins the tie.
        assert_eq!(shown, "[Ada] [ada]@example.com");
        let both = RowText {
            sender: "Bob",
            body: "invoice from bob",
            ..RowText::default()
        };
        assert_eq!(
            show(make(
                &both,
                &[filtered("ada", Column::Sender), term("invoice")]
            )),
            "[invoice] from bob"
        );
    }

    #[test]
    fn the_windows_never_overlap_and_the_marks_are_always_balanced() {
        let words = ["alpha", "beta", "gamma", "delta"];
        for gap in [0usize, 5, 40, 100, 130, 200, 400] {
            let filler = "x ".repeat(gap / 2);
            let text = words
                .iter()
                .map(|w| format!("{w} {filler}"))
                .collect::<String>();
            let terms: Vec<Term> = words.iter().map(|w| term(w)).collect();
            let excerpt = make(&body(&text), &terms).unwrap();
            assert_eq!(
                excerpt.matches(S).count(),
                excerpt.matches(E).count(),
                "gap {gap}: {excerpt:?}"
            );
            let plain = excerpt.replace([S, E], "");
            let collapsed = crate::text::collapse_whitespace(&text);
            for piece in plain
                .split('\u{2026}')
                .map(str::trim)
                .filter(|p| !p.is_empty())
            {
                assert!(collapsed.contains(piece), "gap {gap}: {piece:?}");
            }
            assert!(excerpt.matches(S).count() >= 1, "gap {gap}");
        }
    }

    #[test]
    fn many_matches_of_many_words_are_handled_quickly() {
        let text = "abc def ghi abcdef ".repeat(12_000); // about 228,000 characters, tens of thousands of matches
        let started = std::time::Instant::now();
        let shown = show(make(&body(&text), &[term("abc"), term("def"), term("ghi")]));
        assert!(shown.contains("[abc]"), "{shown}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_single_word_behaves_as_before() {
        let text = format!("{} needle {}", "before ".repeat(40), "after ".repeat(40));
        let shown = show(make(&body(&text), &[term("needle")]));
        assert!(
            shown.starts_with('\u{2026}')
                && shown.ends_with('\u{2026}')
                && shown.contains("[needle]"),
            "{shown}"
        );
        assert!(!shown.contains(" \u{2026} "));
    }
}
