//! The short piece of text shown under a search result, with the matches marked.
//!
//! SQLite's own `snippet()` is not reliable with a trigram tokenizer, so the excerpt is built
//! here from the text of the matched row. The marks are two private-use characters
//! ([`MARK_START`], [`MARK_END`]) around each match: the page splits the text at them and shows
//! the matches in `<mark>` elements, so no HTML ever comes from the database.
//!
//! Matching folds text and terms the same way the index does (case and accents ignored), one
//! character at a time, so a position found in the folded text maps back to the original text.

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

/// The excerpt for a result row, or `None` when there is nothing to show.
///
/// The columns are tried in the order subject, sender, recipients, attachments, snippet, body,
/// and the first one that contains a term wins. A term with a filter (`from:`) is only looked
/// for in its own column; the others in all of them. When no column contains a term (the row
/// was found through a difference in accent folding), the Gmail snippet is returned unmarked.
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
    let folded_terms: Vec<(Option<Column>, Vec<char>)> = terms
        .iter()
        .map(|t| (t.column, fold(&t.text.chars().collect::<Vec<_>>()).chars))
        .filter(|(_, chars)| !chars.is_empty())
        .collect();
    for field in fields {
        let text: Vec<char> = field.text.chars().filter(|c| !is_mark(*c)).collect();
        let wanted: Vec<&Vec<char>> = folded_terms
            .iter()
            .filter(|(column, _)| column.is_none() || *column == field.filter)
            .filter(|(column, _)| column.is_none() || field.filter.is_some())
            .map(|(_, chars)| chars)
            .collect();
        if wanted.is_empty() {
            continue;
        }
        if let Some(excerpt) = excerpt_of(&text, &wanted) {
            return Some(excerpt);
        }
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

/// The excerpt of one column, or `None` when no term occurs in it.
fn excerpt_of(text: &[char], terms: &[&Vec<char>]) -> Option<String> {
    let folded = fold(text);
    let mut hits: Vec<(usize, usize)> = Vec::new();
    for term in terms {
        let len = term.len();
        if len == 0 || len > folded.chars.len() {
            continue;
        }
        for start in 0..=folded.chars.len() - len {
            if folded.chars[start] == term[0] && folded.chars[start..start + len] == term[..] {
                // Back in the original text: from the first character to just after the last.
                let mut end = folded.origin[start + len - 1] + 1;
                // Accents that follow the last letter belong to it.
                while text.get(end).is_some_and(|c| is_combining_mark(*c)) {
                    end += 1;
                }
                hits.push((folded.origin[start], end));
            }
        }
    }
    let first = hits.iter().map(|(start, _)| *start).min()?;
    let window_start = first.saturating_sub(CONTEXT_BEFORE);
    let window_end = text.len().min(window_start + WINDOW_CHARS);

    // The matches inside the window, clipped to it, with overlapping ones merged.
    let mut marks: Vec<(usize, usize)> = hits
        .into_iter()
        .filter(|(start, end)| *start < window_end && *end > window_start)
        .map(|(start, end)| (start.max(window_start), end.min(window_end)))
        .collect();
    marks.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (start, end) in marks {
        match merged.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }

    let mut out = String::new();
    if window_start > 0 {
        out.push(ELLIPSIS);
    }
    let mut next_mark = merged.iter().peekable();
    for (index, c) in text.iter().enumerate().take(window_end).skip(window_start) {
        if next_mark.peek().is_some_and(|(start, _)| *start == index) {
            out.push(MARK_START);
        }
        out.push(*c);
        if next_mark.peek().is_some_and(|(_, end)| *end == index + 1) {
            out.push(MARK_END);
            next_mark.next();
        }
    }
    if window_end < text.len() {
        out.push(ELLIPSIS);
    }
    Some(crate::text::collapse_whitespace(&out))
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
                let plain = plain.trim_matches('\u{2026}');
                assert!(collapsed.contains(plain), "{plain:?} not in {collapsed:?}");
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
}
