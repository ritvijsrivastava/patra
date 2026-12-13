//! Plain text from stored mail, for the search index.
//!
//! The stored HTML was produced by `sanitize.rs`, so it is canonical: attributes are quoted,
//! text `<` and `>` are escaped, and `<style>` blocks hold only filtered CSS. That makes a
//! simple scan enough; there is no second HTML parser.
//!
//! The text is made for matching, not for reading: block elements become a space so words do
//! not run together, inline tags vanish so a word split by `<b>` stays one word, and all
//! whitespace collapses to single spaces so a phrase typed with one space matches.

use crate::sanitize::{find_ignore_case, tag_end};

/// Longest text indexed per message, in characters.
pub const MAX_TEXT_CHARS: usize = 200_000;

/// Elements that separate words. A start or end tag of any of these becomes a space.
const BLOCK_TAGS: [&str; 17] = [
    "p",
    "div",
    "br",
    "li",
    "tr",
    "td",
    "th",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "blockquote",
    "pre",
    "hr",
    "table",
];

/// The text to index for a message body. A plain-text part is preferred (it is what the sender
/// wrote); otherwise the text is taken out of the stored HTML. Empty when there is neither.
pub fn indexable_body(html: Option<&str>, text: Option<&str>) -> String {
    if let Some(text) = text.filter(|t| !t.trim().is_empty()) {
        return limit(collapse_whitespace(text));
    }
    html.map(plain_text).unwrap_or_default()
}

/// The text of sanitized HTML: tags removed, entities decoded, whitespace collapsed, at most
/// [`MAX_TEXT_CHARS`] characters.
pub fn plain_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 2);
    let mut rest = html;
    while let Some(start) = next_tag_start(rest) {
        push_decoded(&mut out, &rest[..start]);
        let tag_and_after = &rest[start..];
        let end = tag_end(tag_and_after);
        let tag = &tag_and_after[..end];
        rest = &tag_and_after[end..];
        match tag_name(tag) {
            Some((name, false)) if name == "style" => {
                // The content of a style block is CSS, not text. Skip to its end tag.
                match find_ignore_case(rest, "</style") {
                    Some(close) => {
                        let after_close = &rest[close..];
                        rest = &after_close[tag_end(after_close)..];
                    }
                    None => rest = "",
                }
            }
            Some((name, _)) if BLOCK_TAGS.contains(&name.as_str()) => out.push(' '),
            _ => {}
        }
        if out.len() > MAX_TEXT_CHARS * 4 {
            break; // far more than will be kept; stop early on a huge document
        }
    }
    push_decoded(&mut out, rest);
    limit(collapse_whitespace(&out))
}

/// The index of the next `<` that starts a tag: one followed by a letter or `/`. A lone `<` in
/// text (`a < b`) is text.
fn next_tag_start(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut from = 0;
    while let Some(offset) = text[from..].find('<') {
        let at = from + offset;
        match bytes.get(at + 1) {
            Some(b) if b.is_ascii_alphabetic() || *b == b'/' => return Some(at),
            _ => from = at + 1,
        }
    }
    None
}

/// The lower-case element name of a tag and whether it is an end tag.
fn tag_name(tag: &str) -> Option<(String, bool)> {
    let body = tag.strip_prefix('<')?;
    let (body, closing) = match body.strip_prefix('/') {
        Some(rest) => (rest, true),
        None => (body, false),
    };
    let len = body
        .find(|c: char| c.is_ascii_whitespace() || c == '/' || c == '>')
        .unwrap_or(body.len());
    (len > 0).then(|| (body[..len].to_ascii_lowercase(), closing))
}

/// Appends `text` with the entities that ammonia writes decoded. An `&` that does not start a
/// known entity stays as it is. Decoding is single-pass, so `&amp;lt;` becomes `&lt;`.
fn push_decoded(out: &mut String, text: &str) {
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        let after = &rest[at..];
        let decoded = [
            ("&amp;", "&"),
            ("&lt;", "<"),
            ("&gt;", ">"),
            ("&quot;", "\""),
            ("&#39;", "'"),
            ("&#x27;", "'"),
            ("&nbsp;", " "),
        ]
        .into_iter()
        .find(|(entity, _)| after.starts_with(entity));
        match decoded {
            Some((entity, plain)) => {
                out.push_str(plain);
                rest = &after[entity.len()..];
            }
            None => {
                out.push('&');
                rest = &after[1..];
            }
        }
    }
    out.push_str(rest);
}

/// Every run of whitespace (including non-breaking spaces and newlines) becomes one space; no
/// space at either end.
pub fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for word in text.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

/// At most [`MAX_TEXT_CHARS`] characters, cut at a character boundary, without a trailing space.
fn limit(text: String) -> String {
    match text.char_indices().nth(MAX_TEXT_CHARS) {
        Some((cut, _)) => text[..cut].trim_end().to_string(),
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_elements_separate_words() {
        assert_eq!(plain_text("<p>one</p><p>two</p>"), "one two");
        assert_eq!(plain_text("one<br>two<br/>three"), "one two three");
        assert_eq!(plain_text("<ul><li>a</li><li>b</li></ul>"), "a b");
        assert_eq!(
            plain_text("<table><tr><td>a</td><td>b</td></tr><tr><th>c</th></tr></table>"),
            "a b c"
        );
        assert_eq!(plain_text("<h1>Title</h1>Body<hr>End"), "Title Body End");
        assert_eq!(
            plain_text("<div>a</div><blockquote>b</blockquote><pre>c</pre>"),
            "a b c"
        );
        for level in 1..=6 {
            assert_eq!(
                plain_text(&format!("x<h{level}>y</h{level}>z")),
                "x y z",
                "h{level}"
            );
        }
    }

    #[test]
    fn inline_elements_do_not_split_words() {
        assert_eq!(plain_text("he<b>llo</b> wor<i>ld</i>"), "hello world");
        assert_eq!(plain_text("<span>in</span><span>voice</span>"), "invoice");
        assert_eq!(
            plain_text(r#"<a href="https://x.example/a">link</a>text"#),
            "linktext"
        );
        assert_eq!(plain_text("<b><i><u>x</u></i></b>"), "x");
    }

    #[test]
    fn tags_are_matched_in_any_case_and_with_attributes() {
        assert_eq!(
            plain_text("<P class=\"a\">one</P><DIV>two</DIV>"),
            "one two"
        );
        assert_eq!(plain_text(r#"<p title="a>b">one</p>two"#), "one two");
        assert_eq!(plain_text(r#"<a title="1 < 2 > 0">x</a>"#), "x");
    }

    #[test]
    fn the_entities_ammonia_writes_are_decoded_once() {
        assert_eq!(plain_text("a &amp; b"), "a & b");
        assert_eq!(plain_text("&lt;b&gt;bold&lt;/b&gt;"), "<b>bold</b>");
        assert_eq!(plain_text("&amp;lt;"), "&lt;");
        assert_eq!(
            plain_text("say &quot;hi&quot; it&#39;s it&#x27;s"),
            "say \"hi\" it's it's"
        );
        assert_eq!(plain_text("a&nbsp;b"), "a b");
        assert_eq!(
            plain_text("AT&T and &unknown; and & alone &"),
            "AT&T and &unknown; and & alone &"
        );
    }

    #[test]
    fn whitespace_collapses_to_single_spaces() {
        assert_eq!(plain_text("  a \n\n b\t\tc \u{a0}\u{a0} d  "), "a b c d");
        assert_eq!(plain_text("<p>  a  </p>\n\n<p>\tb</p>"), "a b");
        assert_eq!(collapse_whitespace(" x\r\n y "), "x y");
        assert_eq!(collapse_whitespace(""), "");
        assert_eq!(collapse_whitespace(" \n "), "");
    }

    #[test]
    fn style_blocks_are_skipped_whatever_they_contain() {
        assert_eq!(plain_text("<style>p{color:red}</style><p>text</p>"), "text");
        assert_eq!(plain_text("a<STYLE>.x{color:red}</STYLE>b"), "ab");
        assert_eq!(plain_text("<style>a>b{color:red}</style>kept"), "kept");
        assert_eq!(
            plain_text("x<style>p{color:red}</style><style>q{color:blue}</style>y"),
            "xy"
        );
        assert_eq!(
            plain_text("before<style>p{color:red}"),
            "before",
            "an unclosed block ends the text"
        );
        assert_eq!(
            plain_text("<styled>word</styled>"),
            "word",
            "other elements starting with style stay"
        );
    }

    #[test]
    fn a_lone_less_than_sign_is_text() {
        assert_eq!(plain_text("1 < 2 and 3 <4"), "1 < 2 and 3 <4");
        assert_eq!(plain_text("a <"), "a <");
        assert_eq!(plain_text("a <3 b"), "a <3 b");
        assert_eq!(plain_text("x<>y"), "x<>y");
    }

    #[test]
    fn an_unterminated_tag_at_the_end_is_dropped() {
        assert_eq!(plain_text("text<p"), "text");
        assert_eq!(plain_text("text<a href=\"x"), "text");
    }

    #[test]
    fn unicode_is_kept_as_it_is() {
        assert_eq!(
            plain_text("<p>R\u{e9}sum\u{e9}</p><p>\u{4e2d}\u{6587}\u{65e5}\u{672c}\u{8a9e}</p>"),
            "R\u{e9}sum\u{e9} \u{4e2d}\u{6587}\u{65e5}\u{672c}\u{8a9e}"
        );
        assert_eq!(
            plain_text("caf\u{e9} \u{1F600} \u{200b}x"),
            "caf\u{e9} \u{1F600} \u{200b}x"
        );
    }

    #[test]
    fn empty_and_tag_only_input_gives_nothing() {
        assert_eq!(plain_text(""), "");
        assert_eq!(plain_text("<p></p><br><div> </div>"), "");
        assert_eq!(plain_text("<img src=\"data:image/png;base64,AAAA\">"), "");
    }

    #[test]
    fn realistic_newsletter_markup_gives_searchable_words() {
        let html = r##"<style>.a{color:red}</style><table class="a"><tbody><tr><td><h1>Your <b>invoice</b> is ready</h1></td></tr>
            <tr><td><p>Hi Jos&eacute;,</p><p>Amount due: <span>$12.50</span>&nbsp;USD</p>
            <a href="https://pay.example/i/1">Pay now</a></td></tr></tbody></table>
            <p>Questions? Reply to <a href="mailto:help@example.com">help@example.com</a>.</p>"##;
        let text = plain_text(html);
        assert!(text.contains("Your invoice is ready"), "{text}");
        assert!(text.contains("Amount due: $12.50 USD"), "{text}");
        assert!(text.contains("Pay now"), "{text}");
        assert!(text.contains("help@example.com."), "{text}");
        assert!(
            !text.contains("color") && !text.contains("<") && !text.contains("  "),
            "{text}"
        );
    }

    #[test]
    fn the_text_is_cut_at_the_limit_on_a_character_boundary() {
        let long = "\u{e9}".repeat(MAX_TEXT_CHARS + 500);
        let text = plain_text(&format!("<p>{long}</p>"));
        assert_eq!(text.chars().count(), MAX_TEXT_CHARS);
        let words = "word ".repeat(MAX_TEXT_CHARS);
        let text = plain_text(&words);
        assert!(text.chars().count() <= MAX_TEXT_CHARS);
        assert!(!text.ends_with(' '));
    }

    #[test]
    fn a_huge_document_is_handled_quickly() {
        let html = "<p>line <b>of</b> text &amp; more</p>\n".repeat(150_000); // about 5.7 MB
        let started = std::time::Instant::now();
        let text = plain_text(&html);
        assert!(text.starts_with("line of text & more line of text"));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn the_body_prefers_the_plain_text_part() {
        assert_eq!(
            indexable_body(Some("<p>from html</p>"), Some("from  text\npart")),
            "from text part"
        );
        assert_eq!(indexable_body(None, Some("only text")), "only text");
        assert_eq!(indexable_body(Some("<p>only html</p>"), None), "only html");
        assert_eq!(
            indexable_body(Some("<p>html</p>"), Some("   \n ")),
            "html",
            "a blank text part does not count"
        );
        assert_eq!(indexable_body(None, None), "");
        assert_eq!(indexable_body(Some(""), Some("")), "");
    }

    #[test]
    fn the_plain_text_part_is_limited_too() {
        let text = "x".repeat(MAX_TEXT_CHARS + 10);
        assert_eq!(
            indexable_body(None, Some(&text)).chars().count(),
            MAX_TEXT_CHARS
        );
    }

    #[test]
    fn the_tag_helpers_read_names_and_find_tags() {
        assert_eq!(tag_name("<P class=a>"), Some(("p".into(), false)));
        assert_eq!(tag_name("</DIV>"), Some(("div".into(), true)));
        assert_eq!(tag_name("<br/>"), Some(("br".into(), false)));
        assert_eq!(tag_name("<>"), None);
        assert_eq!(next_tag_start("a < b <p>"), Some(6));
        assert_eq!(next_tag_start("a <3"), None);
        assert_eq!(next_tag_start("a </p>"), Some(2));
    }
}
