//! Turning what the user typed into a safe search query.
//!
//! FTS5 has its own query syntax (`AND`, `NOT`, `-`, `:`, `*`, `^`, quotes, `NEAR`). Passing user
//! text through would let a stray `"` or `-` break the search and would allow column filters the
//! user never asked for. So the text is parsed here, term by term, and the query is built from
//! the terms: every term becomes a quoted FTS5 string, where the only special character is the
//! quote itself, and that is doubled.
//!
//! The index is a trigram index (see `db.rs`, schema V4): a term matches anywhere inside a
//! column, ignoring case and accents, and must be at least [`MIN_TERM_CHARS`] characters.

/// Shortest term that can be searched. Shorter terms are left out and reported.
pub const MIN_TERM_CHARS: usize = 3;
/// Most terms in one search. The rest are left out and reported.
pub const MAX_TERMS: usize = 12;
/// A longer term is cut to this many characters (a piece of a long word still finds it).
pub const MAX_TERM_CHARS: usize = 64;
/// Most left-out terms reported, so a very long input cannot make a very long answer.
pub const MAX_IGNORED: usize = 20;

/// The columns a filter such as `from:` can limit a term to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Column {
    Subject,
    Sender,
    Recipients,
}

impl Column {
    /// The name of the column in the `message_search` table.
    pub fn name(self) -> &'static str {
        match self {
            Column::Subject => "subject",
            Column::Sender => "sender",
            Column::Recipients => "recipients",
        }
    }
}

/// `from:`, `to:` and `subject:`, lower case, with the column each one limits a term to.
const FILTERS: [(&str, Column); 3] = [
    ("from:", Column::Sender),
    ("to:", Column::Recipients),
    ("subject:", Column::Subject),
];

/// One thing to search for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Term {
    /// The text that must appear, as written (phrases have single spaces).
    pub text: String,
    /// `None`: anywhere (all columns). Otherwise only in that column.
    pub column: Option<Column>,
}

/// The result of reading the typed text.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ParsedQuery {
    /// What will be searched, all of it required (AND).
    pub terms: Vec<Term>,
    /// What was typed but left out: terms under 3 characters, terms beyond the 12th. As typed,
    /// quotes and filter prefix included, in the order typed, at most [`MAX_IGNORED`].
    pub ignored: Vec<String>,
}

/// Reads the text typed in the search box.
///
/// - Whitespace separates terms. `"quoted words"` is one term. An unclosed quote runs to the end.
/// - `from:x`, `to:x` and `subject:x` (any letter case, also `from:"two words"`) limit the term
///   to the sender, recipients or subject. Any other `word:x` is plain text.
/// - Control characters are dropped. A term shorter than [`MIN_TERM_CHARS`] is left out and
///   reported; so is every term after the [`MAX_TERMS`]th. A longer term is cut to
///   [`MAX_TERM_CHARS`].
pub fn parse_query(input: &str) -> ParsedQuery {
    let mut parsed = ParsedQuery::default();
    let mut rest = input;
    loop {
        rest = rest.trim_start();
        if rest.is_empty() {
            break;
        }
        let (typed, term, after) = read_term(rest);
        rest = after;
        let Some(term) = term else {
            leave_out(&mut parsed, typed);
            continue;
        };
        if parsed.terms.len() >= MAX_TERMS || term.text.chars().count() < MIN_TERM_CHARS {
            leave_out(&mut parsed, typed);
            continue;
        }
        parsed.terms.push(Term {
            text: term.text.chars().take(MAX_TERM_CHARS).collect(),
            column: term.column,
        });
    }
    parsed
}

fn leave_out(parsed: &mut ParsedQuery, typed: &str) {
    if parsed.ignored.len() < MAX_IGNORED {
        parsed.ignored.push(typed.to_string());
    }
}

/// Reads one term from the start of `text` (which starts with a non-space). Returns what was
/// typed for it, the term (`None` for a filter with nothing after it), and the text after it.
fn read_term(text: &str) -> (&str, Option<Term>, &str) {
    let (column, value_start) = filter_prefix(text);
    let value = &text[value_start..];
    let (raw_value, after) = if let Some(quoted) = value.strip_prefix('"') {
        match quoted.find('"') {
            Some(end) => (&quoted[..end], &quoted[end + 1..]),
            None => (quoted, ""), // unclosed: runs to the end of the input
        }
    } else {
        let end = value.find(char::is_whitespace).unwrap_or(value.len());
        (&value[..end], &value[end..])
    };
    let typed = &text[..text.len() - after.len()];
    let cleaned = clean(raw_value);
    let term = (!cleaned.is_empty()).then_some(Term {
        text: cleaned,
        column,
    });
    (typed, term, after)
}

/// The filter a term starts with and where its value begins. `(None, 0)` when there is none.
fn filter_prefix(text: &str) -> (Option<Column>, usize) {
    for (prefix, column) in FILTERS {
        let head = text.get(..prefix.len());
        if head.is_some_and(|h| h.eq_ignore_ascii_case(prefix)) {
            return (Some(column), prefix.len());
        }
    }
    (None, 0)
}

/// Drops control characters and makes every run of whitespace one space, so a phrase typed with
/// extra spaces matches the text the index holds (which has single spaces).
fn clean(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for c in text
        .chars()
        .filter(|c| !c.is_control() || c.is_whitespace())
    {
        if c.is_whitespace() {
            pending_space = !out.is_empty();
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(c);
        }
    }
    out
}

/// The FTS5 `MATCH` expression for the terms, or `None` when there are none. Every term is a
/// quoted string (quotes doubled) with an optional column filter, joined by `AND`.
pub fn build_match(terms: &[Term]) -> Option<String> {
    if terms.is_empty() {
        return None;
    }
    let parts: Vec<String> = terms
        .iter()
        .map(|term| {
            let quoted = format!("\"{}\"", term.text.replace('"', "\"\""));
            match term.column {
                Some(column) => format!("{} : {quoted}", column.name()),
                None => quoted,
            }
        })
        .collect();
    Some(parts.join(" AND "))
}

/// How to find the messages for a search and how to tell the full matches from the partial ones.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchPlan {
    /// Every term required (`AND`). A message that matches this has all the words.
    pub all: String,
    /// Present when a message may have only some of the words: every filtered term (`from:`)
    /// required, and at least one of the plain words. It also lists the whole text and each run
    /// of neighbouring words as phrases, which does not change which messages match (a phrase is
    /// inside a message that has its words) but makes `bm25` rank a message that has them in a
    /// row above one that has them apart. `None` when there is only one plain word (nothing to
    /// leave out): then `all` finds the messages.
    pub any: Option<String>,
}

impl MatchPlan {
    /// The expression that finds the messages.
    pub fn retrieve(&self) -> &str {
        self.any.as_deref().unwrap_or(&self.all)
    }

    /// Whether some found messages may be partial matches (have only some of the words).
    pub fn has_partial_tier(&self) -> bool {
        self.any.is_some()
    }
}

/// The plan for the terms, or `None` when there are none.
///
/// Filtered terms (`from:ada`) are always required: they say what the user wants. Only the plain
/// words can be left out, and only when there are at least two of them.
pub fn build_plan(terms: &[Term]) -> Option<MatchPlan> {
    let all = build_match(terms)?;
    let plain: Vec<&Term> = terms.iter().filter(|t| t.column.is_none()).collect();
    if plain.len() < 2 {
        return Some(MatchPlan { all, any: None });
    }
    let quote = |text: &str| format!("\"{}\"", text.replace('"', "\"\""));
    let mut alternatives: Vec<String> = plain.iter().map(|t| quote(&t.text)).collect();
    // Every run of neighbouring plain words, the whole text first, as a phrase.
    for length in (2..=plain.len()).rev() {
        for start in 0..=plain.len() - length {
            let run: Vec<&str> = plain[start..start + length]
                .iter()
                .map(|t| t.text.as_str())
                .collect();
            alternatives.push(quote(&run.join(" ")));
        }
    }
    let group = format!("({})", alternatives.join(" OR "));
    let required: Vec<Term> = terms
        .iter()
        .filter(|t| t.column.is_some())
        .cloned()
        .collect();
    let any = match build_match(&required) {
        Some(required) => format!("{required} AND {group}"),
        None => group,
    };
    Some(MatchPlan {
        all,
        any: Some(any),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    fn texts(query: &str) -> Vec<String> {
        parse_query(query)
            .terms
            .into_iter()
            .map(|t| t.text)
            .collect()
    }

    fn ignored(query: &str) -> Vec<String> {
        parse_query(query).ignored
    }

    fn term(text: &str, column: Option<Column>) -> Term {
        Term {
            text: text.into(),
            column,
        }
    }

    // ---- parsing ----------------------------------------------------------------------------

    #[test]
    fn words_are_separate_terms() {
        assert_eq!(
            texts("invoice march  report"),
            ["invoice", "march", "report"]
        );
        assert_eq!(
            texts("  padded   words\t\nhere "),
            ["padded", "words", "here"]
        );
        assert!(ignored("invoice march").is_empty());
    }

    #[test]
    fn a_quoted_phrase_is_one_term_with_single_spaces() {
        assert_eq!(texts(r#""two words""#), ["two words"]);
        assert_eq!(
            texts("before \"a  phrase\t here\" after"),
            ["before", "a phrase here", "after"]
        );
        assert_eq!(texts(r#""  padded  ""#), ["padded"]);
    }

    #[test]
    fn an_unclosed_quote_runs_to_the_end() {
        assert_eq!(
            texts(r#"start "never closed here"#),
            ["start", "never closed here"]
        );
        assert_eq!(texts(r#""#), Vec::<String>::new());
        assert_eq!(texts(r#"""#), Vec::<String>::new());
        assert_eq!(texts(r#"""""#), Vec::<String>::new());
    }

    #[test]
    fn filters_limit_a_term_to_a_column() {
        let parsed = parse_query("from:john to:mary subject:invoice plain");
        assert_eq!(
            parsed.terms,
            [
                term("john", Some(Column::Sender)),
                term("mary", Some(Column::Recipients)),
                term("invoice", Some(Column::Subject)),
                term("plain", None),
            ]
        );
    }

    #[test]
    fn filters_work_in_any_letter_case_and_with_quoted_values() {
        let parsed = parse_query(r#"FROM:john To:"mary jane" Subject:"big  invoice""#);
        assert_eq!(
            parsed.terms,
            [
                term("john", Some(Column::Sender)),
                term("mary jane", Some(Column::Recipients)),
                term("big invoice", Some(Column::Subject)),
            ]
        );
    }

    #[test]
    fn other_words_with_a_colon_are_plain_text() {
        let parsed = parse_query("foo:bar re:invoice http://example.com cc:someone");
        assert_eq!(
            parsed.terms,
            [
                term("foo:bar", None),
                term("re:invoice", None),
                term("http://example.com", None),
                term("cc:someone", None),
            ]
        );
    }

    #[test]
    fn a_filter_with_no_value_is_left_out() {
        assert_eq!(ignored("from: invoice"), ["from:"]);
        assert_eq!(texts("from: invoice"), ["invoice"]);
        assert_eq!(ignored(r#"subject:"""#), [r#"subject:"""#]);
        assert_eq!(ignored("to:"), ["to:"]);
    }

    #[test]
    fn terms_under_three_characters_are_left_out_and_reported_as_typed() {
        let parsed = parse_query("cv invoice ai from:jo a");
        assert_eq!(parsed.terms, [term("invoice", None)]);
        assert_eq!(parsed.ignored, ["cv", "ai", "from:jo", "a"]);
    }

    #[test]
    fn three_characters_is_the_smallest_term() {
        assert_eq!(texts("abc"), ["abc"]);
        assert_eq!(ignored("ab"), ["ab"]);
        assert_eq!(
            texts("\u{4e2d}\u{6587}\u{5b57}"),
            ["\u{4e2d}\u{6587}\u{5b57}"],
            "three CJK characters"
        );
        assert_eq!(
            ignored("\u{4e2d}\u{6587}"),
            ["\u{4e2d}\u{6587}"],
            "two CJK characters"
        );
        assert_eq!(
            texts("\u{e9}t\u{e9}"),
            ["\u{e9}t\u{e9}"],
            "characters, not bytes"
        );
    }

    #[test]
    fn a_phrase_counts_its_spaces_towards_the_minimum() {
        assert_eq!(texts(r#""a b""#), ["a b"]);
        assert_eq!(ignored(r#""ab""#), [r#""ab""#]);
        assert_eq!(
            ignored(r#""a ""#),
            [r#""a ""#],
            "trailing space is not a character"
        );
        assert_eq!(texts(r#"from:"a b""#), ["a b"]);
    }

    #[test]
    fn control_characters_are_dropped_before_counting() {
        assert_eq!(texts("inv\u{0}oice"), ["invoice"]);
        assert_eq!(texts("inv\u{7}\u{1b}oice"), ["invoice"]);
        assert_eq!(ignored("a\u{0}b"), ["a\u{0}b"]);
        assert_eq!(texts("a\u{0}\u{0}bcd"), ["abcd"]);
    }

    #[test]
    fn only_twelve_terms_are_searched_and_the_rest_reported() {
        let words: Vec<String> = (0..15).map(|i| format!("word{i:02}")).collect();
        let parsed = parse_query(&words.join(" "));
        assert_eq!(parsed.terms.len(), MAX_TERMS);
        assert_eq!(parsed.terms[11].text, "word11");
        assert_eq!(parsed.ignored, ["word12", "word13", "word14"]);
    }

    #[test]
    fn the_report_of_left_out_terms_is_capped() {
        let input = (0..100)
            .map(|i| format!("x{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let parsed = parse_query(&input);
        assert!(parsed.terms.is_empty() || parsed.terms.len() <= MAX_TERMS);
        assert_eq!(parsed.ignored.len(), MAX_IGNORED);
    }

    #[test]
    fn a_long_term_is_cut_to_the_limit() {
        let long = "a".repeat(200);
        let parsed = parse_query(&long);
        assert_eq!(parsed.terms[0].text.chars().count(), MAX_TERM_CHARS);
        assert!(parsed.ignored.is_empty());
        let phrase = parse_query(&format!("\"{}\"", "b ".repeat(100)));
        assert_eq!(phrase.terms[0].text.chars().count(), MAX_TERM_CHARS);
        let multibyte = parse_query(&"\u{e9}".repeat(100));
        assert_eq!(multibyte.terms[0].text.chars().count(), MAX_TERM_CHARS);
    }

    #[test]
    fn nothing_searchable_gives_no_terms_and_no_error() {
        for input in ["", "   ", "\t\n", "\"\"", "\u{0}", "--", "-", "ab cd"] {
            let parsed = parse_query(input);
            assert!(
                parsed.terms.is_empty() || input == "--",
                "{input:?}: {parsed:?}"
            );
        }
        assert_eq!(build_match(&parse_query("").terms), None);
        assert_eq!(build_match(&parse_query("ab cd").terms), None);
    }

    #[test]
    fn punctuation_is_text_not_syntax() {
        let parsed = parse_query("AND OR NOT NEAR");
        let found: Vec<&str> = parsed.terms.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(found, ["AND", "NOT", "NEAR"]);
        assert_eq!(parsed.ignored, ["OR"], "two characters: left out");
        assert_eq!(
            texts("-invoice +report ^start end*"),
            ["-invoice", "+report", "^start", "end*"]
        );
        assert_eq!(
            texts("(group) {braces} [brackets]"),
            ["(group)", "{braces}", "[brackets]"]
        );
        assert_eq!(texts("it's don't"), ["it's", "don't"]);
    }

    // ---- building ---------------------------------------------------------------------------

    #[test]
    fn the_query_is_every_term_quoted_and_joined_by_and() {
        let terms = parse_query("invoice march").terms;
        assert_eq!(
            build_match(&terms).as_deref(),
            Some(r#""invoice" AND "march""#)
        );
        let terms = parse_query(r#"from:john "two words" subject:report"#).terms;
        assert_eq!(
            build_match(&terms).as_deref(),
            Some(r#"sender : "john" AND "two words" AND subject : "report""#)
        );
    }

    #[test]
    fn a_quote_inside_a_term_is_doubled() {
        let terms = [
            term(r#"say "hi" now"#, None),
            term(r#"a"b"#, Some(Column::Subject)),
        ];
        assert_eq!(
            build_match(&terms).as_deref(),
            Some(r#""say ""hi"" now" AND subject : "a""b""#)
        );
    }

    #[test]
    fn column_names_match_the_index_columns() {
        assert_eq!(Column::Subject.name(), "subject");
        assert_eq!(Column::Sender.name(), "sender");
        assert_eq!(Column::Recipients.name(), "recipients");
    }

    // ---- against SQLite ---------------------------------------------------------------------

    /// A real migrated database holding a few messages with known text.
    async fn database() -> Db {
        let db = Db::open_in_memory();
        db.run(|c| {
            for (id, subject, sender, recipients, body) in [
                (1, "Your Invoice is ready", "Ada Lovelace ada@example.com", "me@example.com", "please pay the amount due today"),
                (2, "Meeting tomorrow", "Bob Builder bob@example.org", "me@example.com ada@example.com", "agenda and notes for the meeting"),
                (3, "R\u{e9}sum\u{e9} attached", "J\u{f6}rg M\u{fc}ller jorg@example.de", "me@example.com", "my cv is attached, say \"hello\" to AND OR NOT"),
                (4, "Re: invoice 50% off", "Carol carol@example.net", "me@example.com", "total: 50% or a_b under \\ backslash"),
            ] {
                c.execute(
                    "INSERT INTO message_search (rowid, subject, sender, recipients, attachments, snippet, body)
                     VALUES (?1, ?2, ?3, ?4, '', '', ?5)",
                    rusqlite::params![id, subject, sender, recipients, body],
                )?;
            }
            Ok(())
        })
        .await
        .unwrap();
        db
    }

    /// The ids that a typed query finds, or the SQLite error message.
    async fn search(db: &Db, typed: &str) -> Result<Vec<i64>, String> {
        let Some(expression) = build_match(&parse_query(typed).terms) else {
            return Ok(Vec::new());
        };
        db.run(move |c| {
            let mut stmt = c.prepare(
                "SELECT rowid FROM message_search WHERE message_search MATCH ?1 ORDER BY rowid",
            )?;
            let ids = stmt
                .query_map([expression], |r| r.get(0))?
                .collect::<Result<Vec<i64>, _>>()?;
            Ok(ids)
        })
        .await
        .map_err(|e| e.to_string())
    }

    #[tokio::test]
    async fn typed_text_finds_pieces_of_words() {
        let db = database().await;
        assert_eq!(search(&db, "voic").await, Ok(vec![1, 4]));
        assert_eq!(search(&db, "INVOICE").await, Ok(vec![1, 4]));
        assert_eq!(
            search(&db, "invoice ready").await,
            Ok(vec![1]),
            "all terms are required"
        );
        assert_eq!(search(&db, "meet tomorr").await, Ok(vec![2]));
        assert_eq!(search(&db, "nothingmatches").await, Ok(vec![]));
    }

    #[tokio::test]
    async fn accents_are_ignored_both_ways() {
        let db = database().await;
        assert_eq!(search(&db, "resume").await, Ok(vec![3]));
        assert_eq!(search(&db, "r\u{e9}sum\u{e9}").await, Ok(vec![3]));
        assert_eq!(search(&db, "jorg muller").await, Ok(vec![3]));
        assert_eq!(search(&db, "J\u{d6}RG").await, Ok(vec![3]));
    }

    #[tokio::test]
    async fn phrases_must_match_as_written() {
        let db = database().await;
        assert_eq!(search(&db, r#""amount due""#).await, Ok(vec![1]));
        assert_eq!(
            search(&db, r#""amount  due""#).await,
            Ok(vec![1]),
            "extra spaces are collapsed"
        );
        assert_eq!(
            search(&db, r#""due amount""#).await,
            Ok(vec![]),
            "order matters"
        );
        assert_eq!(
            search(&db, r#""ount du""#).await,
            Ok(vec![1]),
            "pieces of words inside a phrase"
        );
    }

    #[tokio::test]
    async fn filters_limit_the_search_to_a_column() {
        let db = database().await;
        assert_eq!(
            search(&db, "from:ada").await,
            Ok(vec![1]),
            "ada is the sender of 1 and a recipient of 2"
        );
        assert_eq!(search(&db, "to:ada").await, Ok(vec![2]));
        assert_eq!(search(&db, "subject:invoice").await, Ok(vec![1, 4]));
        assert_eq!(search(&db, "subject:ada").await, Ok(vec![]));
        assert_eq!(
            search(&db, "from:ada subject:invoice").await,
            Ok(vec![1]),
            "filters combine"
        );
        assert_eq!(
            search(&db, "from:ada invoice").await,
            Ok(vec![1]),
            "a filter and a plain term"
        );
        assert_eq!(search(&db, r#"subject:"invoice is""#).await, Ok(vec![1]));
        assert_eq!(
            search(&db, "subject:invoice pay").await,
            Ok(vec![1]),
            "the filter does not spread to the next term"
        );
        assert_eq!(search(&db, "pay subject:invoice").await, Ok(vec![1]));
    }

    #[tokio::test]
    async fn special_characters_typed_by_the_user_are_plain_text() {
        let db = database().await;
        // Message 3's body holds `say "hello" to AND OR NOT`.
        // `and` and `not` are also inside "agenda and notes" in message 2: operators are just text.
        assert_eq!(search(&db, "AND NOT").await, Ok(vec![2, 3]));
        assert_eq!(search(&db, "AND NOT hello").await, Ok(vec![3]));
        assert_eq!(search(&db, r#"say "hello""#).await, Ok(vec![3]));
        for typed in [
            "\"",
            "\"\"\"",
            "invoice\"",
            "\"invoice",
            "-invoice",
            "+invoice",
            "^invoice",
            "invoice*",
            "inv*oice",
            "(invoice",
            "invoice)",
            "{a b}",
            "NEAR(a b)",
            "a OR b",
            "NOT invoice",
            "invoice AND",
            "col:invoice",
            "invoice:",
            ":invoice",
            "foo:bar",
            "\\",
            "\\\"",
            "'; DROP TABLE message_search; --",
            "%",
            "_",
            "a_b",
            "50%",
            "\u{0}",
            "inv\u{0}oice",
            "{subject}: x",
            "subject : x",
            "* ",
            "^ ",
        ] {
            let result = search(&db, typed).await;
            assert!(result.is_ok(), "{typed:?} -> {result:?}");
        }
        assert_eq!(
            search(&db, "50%").await,
            Ok(vec![4]),
            "a percent sign is text, not a wildcard"
        );
        assert_eq!(search(&db, "50% off").await, Ok(vec![4]));
        assert_eq!(search(&db, "a_b under").await, Ok(vec![4]));
        assert_eq!(search(&db, "\\ backslash").await, Ok(vec![4]));
    }

    #[tokio::test]
    async fn the_search_table_survives_what_was_typed() {
        let db = database().await;
        let _ = search(&db, "'; DROP TABLE message_search; --").await;
        assert_eq!(search(&db, "meeting").await, Ok(vec![2]));
    }

    /// A tiny deterministic generator, so the fuzz test is repeatable.
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 33
        }
        fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
            items[(self.next() as usize) % items.len()]
        }
    }

    #[tokio::test]
    async fn random_input_never_breaks_the_search() {
        let db = database().await;
        let pieces = [
            "\"",
            "'",
            ":",
            "*",
            "-",
            "+",
            "^",
            "(",
            ")",
            "{",
            "}",
            "[",
            "]",
            "\\",
            " ",
            "  ",
            "\t",
            "\n",
            "\u{0}",
            "\u{7}",
            "AND",
            "OR",
            "NOT",
            "NEAR",
            "from:",
            "to:",
            "subject:",
            "FROM:",
            "col:",
            "inv",
            "voice",
            "ada",
            "meeting",
            "\u{e9}",
            "\u{f6}",
            "\u{4e2d}\u{6587}",
            "\u{1F600}",
            "\u{301}",
            "\u{200b}",
            "%",
            "_",
            ";",
            "--",
            "/*",
            "<",
            ">",
            "a",
            "ab",
            "abc",
            "50%",
            "x".repeat(70).leak(),
        ];
        let mut rng = Lcg(0x5eed);
        for _ in 0..4000 {
            let length = 1 + (rng.next() % 14) as usize;
            let typed: String = (0..length).map(|_| rng.pick(&pieces)).collect();
            let parsed = parse_query(&typed);
            assert!(
                parsed.terms.len() <= MAX_TERMS && parsed.ignored.len() <= MAX_IGNORED,
                "{typed:?}"
            );
            for t in &parsed.terms {
                let n = t.text.chars().count();
                assert!(
                    (MIN_TERM_CHARS..=MAX_TERM_CHARS).contains(&n),
                    "{typed:?} -> {t:?}"
                );
                assert!(
                    !t.text.chars().any(|c| c.is_control()),
                    "{typed:?} -> {t:?}"
                );
            }
            let result = search(&db, &typed).await;
            assert!(result.is_ok(), "{typed:?} -> {result:?}");
            if let Some(plan) = build_plan(&parsed.terms) {
                let result = search_raw(&db, plan.retrieve().to_string()).await;
                assert!(
                    result.is_ok(),
                    "{typed:?} -> {} -> {result:?}",
                    plan.retrieve()
                );
            }
        }
    }

    // ---- the match plan (full and partial matches) ------------------------------------------

    fn plan_of(typed: &str) -> MatchPlan {
        build_plan(&parse_query(typed).terms).unwrap()
    }

    #[test]
    fn one_plain_word_has_no_partial_tier() {
        let plan = plan_of("invoice");
        assert_eq!(plan.all, r#""invoice""#);
        assert_eq!(plan.any, None);
        assert!(!plan.has_partial_tier());
        assert_eq!(plan.retrieve(), r#""invoice""#);
        assert!(build_plan(&[]).is_none());
        assert!(build_plan(&parse_query("cv").terms).is_none());
    }

    #[test]
    fn two_plain_words_may_be_partial_and_the_phrase_is_a_ranking_boost() {
        let plan = plan_of("individual remitt");
        assert_eq!(plan.all, r#""individual" AND "remitt""#);
        assert_eq!(
            plan.any.as_deref(),
            Some(r#"("individual" OR "remitt" OR "individual remitt")"#)
        );
        assert!(plan.has_partial_tier());
        assert_eq!(plan.retrieve(), plan.any.as_deref().unwrap());
    }

    #[test]
    fn three_plain_words_list_the_whole_text_then_each_run_of_neighbours() {
        let plan = plan_of("aaa bbb ccc");
        assert_eq!(
            plan.any.as_deref(),
            Some(r#"("aaa" OR "bbb" OR "ccc" OR "aaa bbb ccc" OR "aaa bbb" OR "bbb ccc")"#)
        );
    }

    #[test]
    fn filtered_terms_stay_required_and_only_plain_words_can_be_left_out() {
        let plan = plan_of("from:ada invoice report");
        assert_eq!(plan.all, r#"sender : "ada" AND "invoice" AND "report""#);
        assert_eq!(
            plan.any.as_deref(),
            Some(r#"sender : "ada" AND ("invoice" OR "report" OR "invoice report")"#)
        );
        let only_filters = plan_of("from:ada subject:invoice");
        assert_eq!(only_filters.any, None, "nothing to leave out");
        let one_plain = plan_of("from:ada invoice");
        assert_eq!(one_plain.any, None, "one plain word: nothing to leave out");
    }

    #[test]
    fn a_quoted_phrase_is_one_word_that_cannot_be_split() {
        let plan = plan_of(r#""two words" other"#);
        assert_eq!(plan.all, r#""two words" AND "other""#);
        assert_eq!(
            plan.any.as_deref(),
            Some(r#"("two words" OR "other" OR "two words other")"#)
        );
    }

    #[test]
    fn quotes_inside_terms_are_doubled_in_the_plan_too() {
        let terms = [term(r#"say "hi""#, None), term("other", None)];
        let plan = build_plan(&terms).unwrap();
        assert!(plan.all.contains(r#""say ""hi""""#), "{}", plan.all);
        assert!(plan.any.unwrap().contains(r#""say ""hi"" other""#));
    }

    /// Ids of messages matching a raw FTS5 expression.
    async fn ids_of(db: &Db, expression: String) -> Vec<i64> {
        search_raw(db, expression).await.unwrap()
    }

    async fn search_raw(db: &Db, expression: String) -> Result<Vec<i64>, String> {
        db.run(move |c| {
            let mut stmt = c.prepare(
                "SELECT rowid FROM message_search WHERE message_search MATCH ?1 ORDER BY rowid",
            )?;
            stmt.query_map([expression], |r| r.get(0))?
                .collect::<Result<Vec<i64>, _>>()
        })
        .await
        .map_err(|e| e.to_string())
    }

    #[tokio::test]
    async fn the_plan_finds_all_word_matches_and_a_superset_of_some_word_matches() {
        let db = database().await;
        // Message 1 has "invoice", message 2 has "meeting", message 4 has "invoice". None has both.
        let plan = plan_of("invoice meeting");
        assert_eq!(
            ids_of(&db, plan.all.clone()).await,
            Vec::<i64>::new(),
            "no message has both"
        );
        assert_eq!(
            ids_of(&db, plan.retrieve().to_string()).await,
            vec![1, 2, 4],
            "some of the words"
        );
        let plan = plan_of("invoice ready");
        assert_eq!(ids_of(&db, plan.all.clone()).await, vec![1]);
        assert_eq!(ids_of(&db, plan.retrieve().to_string()).await, vec![1, 4]);
    }

    #[tokio::test]
    async fn the_phrase_boost_never_widens_the_set_of_messages_found() {
        let db = database().await;
        for typed in [
            "invoice ready",
            "invoice march april",
            "pay amount due",
            "meeting notes agenda",
            "invoice -x",
        ] {
            let plan = plan_of(typed);
            let terms = parse_query(typed).terms;
            let mut union: Vec<i64> = Vec::new();
            for t in &terms {
                union.extend(ids_of(&db, build_match(std::slice::from_ref(t)).unwrap()).await);
            }
            union.sort_unstable();
            union.dedup();
            assert_eq!(
                ids_of(&db, plan.retrieve().to_string()).await,
                union,
                "{typed}"
            );
        }
    }

    #[tokio::test]
    async fn the_plan_expressions_never_make_sqlite_fail() {
        let db = database().await;
        for typed in [
            "\"",
            "a \" b",
            "\"\" \"\"",
            "AND OR NOT",
            "x:y z:w abc def",
            "from:\"a b\" \"c d\" e f",
            "invoice* ^meeting (x) {y}",
            "'; DROP TABLE message_search; -- abc",
            "from: subject: to:",
            "abc def ghi jkl mno pqr stu vwx yz1 yz2 yz3 yz4 yz5 yz6",
        ] {
            if let Some(plan) = build_plan(&parse_query(typed).terms) {
                for expression in [plan.all.clone(), plan.retrieve().to_string()] {
                    let result = search_raw(&db, expression.clone()).await;
                    assert!(result.is_ok(), "{typed:?} -> {expression} -> {result:?}");
                }
            }
        }
    }
}
