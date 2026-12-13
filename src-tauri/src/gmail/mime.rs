//! Reading the body of a Gmail `format=full` message: pure functions, no network, no database.
//!
//! Gmail returns a message as a tree of MIME parts. Each part has a content type, headers, and
//! either inline `data` (base64url, already decoded from quoted-printable or base64 transfer
//! encoding by Gmail) or an `attachmentId` for content too large to inline.
//!
//! [`parse_body`] walks the tree and returns the HTML and plain text bodies (not yet sanitized)
//! and the list of attachments. It never fails: anything unreadable is skipped and reported
//! through [`ParsedBody::truncated`]. Mail is hostile input, so depth, size and count are
//! capped (see the constants).

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD_INDIFFERENT};
use encoding_rs::{Encoding, UTF_8};
use serde::Deserialize;

/// Deepest part nesting that is read. Real mail is rarely deeper than 5.
pub const MAX_DEPTH: usize = 20;
/// Most decoded body bytes kept per message, HTML and text together.
pub const MAX_BODY_BYTES: usize = 5 * 1024 * 1024;
/// Most attachments listed per message.
pub const MAX_ATTACHMENTS: usize = 500;
/// Name shown for an attachment that has none.
const UNNAMED_ATTACHMENT: &str = "attachment";

/// One MIME part as Gmail sends it (`users.messages.get`, `payload` and `parts`).
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Part {
    #[serde(default)]
    pub mime_type: String,
    /// Empty for parts that are not attachments.
    #[serde(default)]
    pub filename: String,
    #[serde(default)]
    pub headers: Vec<Header>,
    #[serde(default)]
    pub body: PartBody,
    #[serde(default)]
    pub parts: Vec<Part>,
}

#[derive(Debug, Deserialize)]
pub struct Header {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PartBody {
    /// Set when the content is not inlined in `data`.
    pub attachment_id: Option<String>,
    /// Size in bytes of the decoded content.
    #[serde(default)]
    pub size: u64,
    /// base64url content, when inlined.
    pub data: Option<String>,
}

/// What was found in a message.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ParsedBody {
    /// All `text/html` body parts, in order, joined by a newline. Not sanitized.
    pub html: Option<String>,
    /// All `text/plain` body parts, in order, joined by a blank line.
    pub text: Option<String>,
    pub attachments: Vec<Attachment>,
    /// True when something was left out: a cap was hit, a part could not be decoded, or a body
    /// was too large for Gmail to inline.
    pub truncated: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Attachment {
    /// Gmail's `attachmentId`, needed for a later download.
    pub remote_part_id: Option<String>,
    pub filename: String,
    pub mime_type: String,
    pub size: u64,
    /// `Content-ID` without the angle brackets, used by `cid:` references.
    pub content_id: Option<String>,
    /// Shown inside the body (`Content-Disposition: inline` with a `Content-ID`).
    pub is_inline: bool,
}

/// Walks the part tree of `payload` and collects bodies and attachments.
pub fn parse_body(payload: &Part) -> ParsedBody {
    let mut walk = Walk::default();
    walk.visit(payload, 0);
    walk.finish()
}

#[derive(Default)]
struct Walk {
    html: Vec<String>,
    text: Vec<String>,
    attachments: Vec<Attachment>,
    truncated: bool,
    /// Decoded body bytes accepted so far, checked against [`MAX_BODY_BYTES`].
    body_bytes: usize,
}

impl Walk {
    fn finish(self) -> ParsedBody {
        ParsedBody {
            html: join(self.html, "\n"),
            text: join(self.text, "\n\n"),
            attachments: self.attachments,
            truncated: self.truncated,
        }
    }

    fn visit(&mut self, part: &Part, depth: usize) {
        if depth > MAX_DEPTH {
            self.truncated = true;
            return;
        }
        let mime = part.mime_type.to_ascii_lowercase();
        // An attached message has parts of its own, but they are not this message's body.
        let is_attached_message = mime == "message/rfc822";
        if !part.parts.is_empty() && !is_attached_message {
            for child in &part.parts {
                self.visit(child, depth + 1);
            }
            return;
        }
        if is_attached_message || !part.filename.is_empty() || !is_text_body_type(&mime) {
            self.add_attachment(part, &mime);
        } else {
            self.add_body(part, &mime);
        }
    }

    fn add_body(&mut self, part: &Part, mime: &str) {
        let Some(data) = part.body.data.as_deref() else {
            // No data and no attachment id is an empty part. With an id, Gmail kept the body out
            // of the message because it is large.
            self.truncated |= part.body.attachment_id.is_some();
            return;
        };
        let remaining = MAX_BODY_BYTES - self.body_bytes;
        let Some((bytes, cut)) = decode_limited(data, remaining) else {
            self.truncated = true;
            return;
        };
        self.truncated |= cut;
        self.body_bytes += bytes.len();
        let text = decode_charset(&bytes, content_type_charset(&part.headers));
        if mime == "text/html" {
            self.html.push(text);
        } else {
            self.text.push(text);
        }
    }

    fn add_attachment(&mut self, part: &Part, mime: &str) {
        let has_content = part.body.attachment_id.is_some() || part.body.data.is_some();
        if part.filename.is_empty() && !has_content && mime != "message/rfc822" {
            return; // an empty part with nothing to offer
        }
        if self.attachments.len() >= MAX_ATTACHMENTS {
            self.truncated = true;
            return;
        }
        let content_id = header(&part.headers, "content-id")
            .map(|id| {
                id.trim()
                    .trim_start_matches('<')
                    .trim_end_matches('>')
                    .to_string()
            })
            .filter(|id| !id.is_empty());
        let inline = header(&part.headers, "content-disposition")
            .is_some_and(|d| d.trim_start().to_ascii_lowercase().starts_with("inline"));
        self.attachments.push(Attachment {
            remote_part_id: part.body.attachment_id.clone(),
            filename: if part.filename.is_empty() {
                UNNAMED_ATTACHMENT.to_string()
            } else {
                part.filename.clone()
            },
            mime_type: if mime.is_empty() {
                "application/octet-stream".to_string()
            } else {
                mime.to_string()
            },
            size: part.body.size,
            is_inline: inline && content_id.is_some(),
            content_id,
        });
    }
}

fn join(parts: Vec<String>, separator: &str) -> Option<String> {
    let joined = parts.join(separator);
    (!joined.trim().is_empty()).then_some(joined)
}

fn is_text_body_type(mime: &str) -> bool {
    mime == "text/html" || mime == "text/plain"
}

/// First header with this lower-case name, compared case-insensitively.
fn header<'a>(headers: &'a [Header], lowercase_name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case(lowercase_name))
        .map(|h| h.value.as_str())
}

/// The `charset` parameter of the part's `Content-Type`, if any.
fn content_type_charset(headers: &[Header]) -> Option<&str> {
    let content_type = header(headers, "content-type")?;
    content_type.split(';').skip(1).find_map(|parameter| {
        let (name, value) = parameter.split_once('=')?;
        name.trim()
            .eq_ignore_ascii_case("charset")
            .then(|| value.trim().trim_matches('"').trim_matches('\''))
    })
}

/// Decodes bytes with the named charset. An unknown name means UTF-8. Invalid bytes become
/// U+FFFD, so this never fails. A leading byte order mark is removed.
fn decode_charset(bytes: &[u8], charset: Option<&str>) -> String {
    let encoding = charset
        .and_then(|name| Encoding::for_label(name.as_bytes()))
        .unwrap_or(UTF_8);
    let (text, _had_errors) = encoding.decode_without_bom_handling(bytes);
    text.trim_start_matches('\u{feff}').to_string()
}

/// Decodes base64url `data` into at most `limit` bytes. Returns the bytes and whether they were
/// cut at the limit, or `None` when the data is not valid base64.
///
/// Only the part of `data` that can fit is decoded, so a huge part costs no more than the cap.
fn decode_limited(data: &str, limit: usize) -> Option<(Vec<u8>, bool)> {
    // Four base64 characters hold three bytes. One spare group lets the cut be detected.
    let fitting_chars = limit.div_ceil(3) * 4 + 4;
    let (slice, over_limit) = if data.len() > fitting_chars {
        // `get` returns `None` inside a multi-byte character, which base64 never contains.
        (data.get(..fitting_chars)?, true)
    } else {
        (data, false)
    };
    let mut bytes = URL_SAFE_NO_PAD_INDIFFERENT
        .decode(slice.trim_end_matches('='))
        .ok()?;
    let cut = over_limit || bytes.len() > limit;
    bytes.truncate(limit);
    Some((bytes, cut))
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
    use serde_json::{Value, json};

    fn encode(text: &str) -> String {
        URL_SAFE_NO_PAD.encode(text)
    }

    fn text_part(mime: &str, content: &str) -> Value {
        json!({
            "mimeType": mime,
            "filename": "",
            "headers": [{"name": "Content-Type", "value": format!("{mime}; charset=\"UTF-8\"")}],
            "body": {"size": content.len(), "data": encode(content)},
        })
    }

    fn multipart(mime: &str, parts: Vec<Value>) -> Value {
        json!({"mimeType": mime, "filename": "", "headers": [], "body": {"size": 0}, "parts": parts})
    }

    fn file_part(name: &str, mime: &str, id: &str, size: u64) -> Value {
        json!({
            "mimeType": mime,
            "filename": name,
            "headers": [],
            "body": {"attachmentId": id, "size": size},
        })
    }

    fn parse(value: Value) -> ParsedBody {
        parse_body(&serde_json::from_value::<Part>(value).unwrap())
    }

    #[test]
    fn a_single_plain_text_message() {
        let parsed = parse(text_part("text/plain", "Hello there"));
        assert_eq!(parsed.text.as_deref(), Some("Hello there"));
        assert_eq!(parsed.html, None);
        assert!(parsed.attachments.is_empty());
        assert!(!parsed.truncated);
    }

    #[test]
    fn a_single_html_message() {
        let parsed = parse(text_part("text/html", "<p>Hello</p>"));
        assert_eq!(parsed.html.as_deref(), Some("<p>Hello</p>"));
        assert_eq!(parsed.text, None);
    }

    #[test]
    fn an_alternative_message_keeps_both_versions() {
        let parsed = parse(multipart(
            "multipart/alternative",
            vec![
                text_part("text/plain", "plain"),
                text_part("text/html", "<b>rich</b>"),
            ],
        ));
        assert_eq!(parsed.text.as_deref(), Some("plain"));
        assert_eq!(parsed.html.as_deref(), Some("<b>rich</b>"));
    }

    #[test]
    fn a_mixed_message_has_a_body_and_an_attachment() {
        let parsed = parse(multipart(
            "multipart/mixed",
            vec![
                text_part("text/plain", "see attached"),
                file_part("report.pdf", "application/pdf", "ATT1", 12345),
            ],
        ));
        assert_eq!(parsed.text.as_deref(), Some("see attached"));
        assert_eq!(
            parsed.attachments,
            vec![Attachment {
                remote_part_id: Some("ATT1".into()),
                filename: "report.pdf".into(),
                mime_type: "application/pdf".into(),
                size: 12345,
                content_id: None,
                is_inline: false,
            }]
        );
    }

    #[test]
    fn nested_parts_are_walked_in_order() {
        let parsed = parse(multipart(
            "multipart/mixed",
            vec![
                multipart(
                    "multipart/alternative",
                    vec![
                        text_part("text/plain", "plain"),
                        text_part("text/html", "<p>rich</p>"),
                    ],
                ),
                file_part("a.zip", "application/zip", "A", 1),
                file_part("b.zip", "application/zip", "B", 2),
            ],
        ));
        assert_eq!(parsed.html.as_deref(), Some("<p>rich</p>"));
        let names: Vec<_> = parsed
            .attachments
            .iter()
            .map(|a| a.filename.as_str())
            .collect();
        assert_eq!(names, ["a.zip", "b.zip"]);
    }

    #[test]
    fn several_text_parts_are_joined_in_order() {
        let parsed = parse(multipart(
            "multipart/mixed",
            vec![
                text_part("text/plain", "first"),
                file_part("x.png", "image/png", "X", 1),
                text_part("text/plain", "second"),
                text_part("text/html", "<i>one</i>"),
                text_part("text/html", "<i>two</i>"),
            ],
        ));
        assert_eq!(parsed.text.as_deref(), Some("first\n\nsecond"));
        assert_eq!(parsed.html.as_deref(), Some("<i>one</i>\n<i>two</i>"));
        assert_eq!(parsed.attachments.len(), 1);
    }

    #[test]
    fn an_inline_image_is_recorded_with_its_content_id() {
        let mut image = file_part("logo.png", "image/png", "IMG", 10);
        image["headers"] = json!([
            {"name": "Content-Disposition", "value": "inline; filename=\"logo.png\""},
            {"name": "Content-ID", "value": "<logo@mail.example>"},
        ]);
        let parsed = parse(multipart(
            "multipart/related",
            vec![
                text_part("text/html", "<img src=\"cid:logo@mail.example\">"),
                image,
            ],
        ));
        let attachment = &parsed.attachments[0];
        assert!(attachment.is_inline);
        assert_eq!(attachment.content_id.as_deref(), Some("logo@mail.example"));
    }

    #[test]
    fn inline_without_a_content_id_and_an_attachment_with_one_are_not_inline() {
        let mut no_id = file_part("a.png", "image/png", "A", 1);
        no_id["headers"] = json!([{"name": "Content-Disposition", "value": "inline"}]);
        let mut attachment_with_id = file_part("b.png", "image/png", "B", 1);
        attachment_with_id["headers"] = json!([
            {"name": "content-disposition", "value": "attachment"},
            {"name": "content-id", "value": "<b@x>"},
        ]);
        let parsed = parse(multipart(
            "multipart/mixed",
            vec![no_id, attachment_with_id],
        ));
        assert!(!parsed.attachments[0].is_inline);
        assert!(!parsed.attachments[1].is_inline);
        assert_eq!(parsed.attachments[1].content_id.as_deref(), Some("b@x"));
    }

    #[test]
    fn an_attachment_without_a_name_gets_a_fallback_name() {
        let part = json!({"mimeType": "image/gif", "filename": "", "headers": [],
            "body": {"attachmentId": "G", "size": 3}});
        let parsed = parse(multipart("multipart/mixed", vec![part]));
        assert_eq!(parsed.attachments[0].filename, "attachment");
        assert_eq!(parsed.attachments[0].mime_type, "image/gif");
    }

    #[test]
    fn a_text_part_with_a_filename_is_an_attachment_not_the_body() {
        let mut part = text_part("text/plain", "notes");
        part["filename"] = json!("notes.txt");
        part["body"] = json!({"attachmentId": "N", "size": 5});
        let parsed = parse(multipart(
            "multipart/mixed",
            vec![text_part("text/plain", "body"), part],
        ));
        assert_eq!(parsed.text.as_deref(), Some("body"));
        assert_eq!(parsed.attachments[0].filename, "notes.txt");
    }

    #[test]
    fn an_attached_message_is_an_attachment_and_its_parts_are_not_the_body() {
        let attached = json!({
            "mimeType": "message/rfc822", "filename": "forwarded.eml", "headers": [],
            "body": {"attachmentId": "M", "size": 99},
            "parts": [text_part("text/plain", "the forwarded text")],
        });
        let parsed = parse(multipart(
            "multipart/mixed",
            vec![text_part("text/plain", "fyi"), attached],
        ));
        assert_eq!(parsed.text.as_deref(), Some("fyi"));
        assert_eq!(parsed.attachments[0].filename, "forwarded.eml");
        assert_eq!(parsed.attachments[0].mime_type, "message/rfc822");
    }

    #[test]
    fn an_empty_part_and_a_calendar_part_are_handled() {
        let empty = json!({"mimeType": "application/octet-stream", "filename": "", "headers": [], "body": {"size": 0}});
        let calendar = json!({"mimeType": "text/calendar", "filename": "", "headers": [],
            "body": {"size": 4, "data": encode("BEGIN")}});
        let parsed = parse(multipart(
            "multipart/mixed",
            vec![empty, calendar, text_part("text/plain", "x")],
        ));
        assert_eq!(parsed.attachments.len(), 1);
        assert_eq!(parsed.attachments[0].mime_type, "text/calendar");
        assert_eq!(parsed.text.as_deref(), Some("x"));
    }

    #[test]
    fn a_message_without_a_body_is_empty() {
        let parsed = parse(json!({"mimeType": "multipart/mixed"}));
        assert_eq!(parsed, ParsedBody::default());
        let blank = parse(text_part("text/plain", "  \n "));
        assert_eq!(blank.text, None);
    }

    #[test]
    fn a_body_too_large_for_gmail_to_inline_is_reported_as_truncated() {
        let big = json!({"mimeType": "text/html", "filename": "", "headers": [],
            "body": {"attachmentId": "BIG", "size": 30_000_000}});
        let parsed = parse(multipart(
            "multipart/alternative",
            vec![text_part("text/plain", "short"), big],
        ));
        assert!(parsed.truncated);
        assert_eq!(parsed.text.as_deref(), Some("short"));
        assert_eq!(parsed.html, None);
        assert!(parsed.attachments.is_empty());
    }

    #[test]
    fn latin1_and_other_declared_charsets_are_decoded() {
        let mut part = text_part("text/plain", "");
        part["headers"] = json!([{"name": "content-type", "value": "text/plain; format=flowed; CHARSET=ISO-8859-1"}]);
        part["body"]["data"] = json!(URL_SAFE_NO_PAD.encode([0x63, 0x61, 0x66, 0xE9]));
        assert_eq!(parse(part).text.as_deref(), Some("caf\u{e9}"));

        let mut sjis = text_part("text/plain", "");
        sjis["headers"] =
            json!([{"name": "Content-Type", "value": "text/plain; charset=\"Shift_JIS\""}]);
        sjis["body"]["data"] = json!(URL_SAFE_NO_PAD.encode([0x93, 0xFA, 0x96, 0x7B]));
        assert_eq!(parse(sjis).text.as_deref(), Some("\u{65e5}\u{672c}"));
    }

    #[test]
    fn an_unknown_or_missing_charset_means_utf8() {
        let mut part = text_part("text/plain", "na\u{ef}ve \u{2713}");
        part["headers"] =
            json!([{"name": "Content-Type", "value": "text/plain; charset=made-up-9"}]);
        assert_eq!(parse(part).text.as_deref(), Some("na\u{ef}ve \u{2713}"));

        let mut bare = text_part("text/plain", "plain");
        bare["headers"] = json!([]);
        assert_eq!(parse(bare).text.as_deref(), Some("plain"));
    }

    #[test]
    fn a_wrong_charset_declaration_never_fails() {
        // Bytes that are not valid UTF-8 under a UTF-8 declaration become U+FFFD.
        let mut part = text_part("text/plain", "");
        part["body"]["data"] = json!(URL_SAFE_NO_PAD.encode([0x61, 0xFF, 0xFE, 0x62]));
        let text = parse(part).text.unwrap();
        assert!(text.starts_with('a') && text.ends_with('b'), "{text}");
        assert!(text.contains('\u{fffd}'));
    }

    #[test]
    fn a_byte_order_mark_is_removed() {
        let mut part = text_part("text/plain", "");
        part["body"]["data"] = json!(URL_SAFE_NO_PAD.encode("\u{feff}hello"));
        assert_eq!(parse(part).text.as_deref(), Some("hello"));
    }

    #[test]
    fn padded_and_unpadded_base64url_are_both_accepted() {
        let mut part = text_part("text/plain", "");
        part["body"]["data"] = json!(URL_SAFE.encode("ab"));
        assert!(part["body"]["data"].as_str().unwrap().ends_with('='));
        assert_eq!(parse(part).text.as_deref(), Some("ab"));
    }

    #[test]
    fn invalid_base64_skips_the_part_and_reports_it() {
        let mut part = text_part("text/plain", "");
        part["body"]["data"] = json!("!!!not base64!!!");
        let parsed = parse(multipart(
            "multipart/alternative",
            vec![part, text_part("text/html", "<p>ok</p>")],
        ));
        assert!(parsed.truncated);
        assert_eq!(parsed.text, None);
        assert_eq!(parsed.html.as_deref(), Some("<p>ok</p>"));
    }

    #[test]
    fn non_ascii_data_is_rejected_without_panicking() {
        let mut part = text_part("text/plain", "");
        part["body"]["data"] = json!("\u{e9}".repeat(MAX_BODY_BYTES));
        assert!(parse(part).truncated);
    }

    #[test]
    fn a_body_over_the_size_cap_is_cut_and_reported() {
        let big = "a".repeat(MAX_BODY_BYTES + 1000);
        let parsed = parse(text_part("text/plain", &big));
        assert!(parsed.truncated);
        assert_eq!(parsed.text.unwrap().len(), MAX_BODY_BYTES);
    }

    #[test]
    fn the_size_cap_is_shared_by_all_body_parts() {
        let half = "b".repeat(MAX_BODY_BYTES / 2 + 10);
        let parsed = parse(multipart(
            "multipart/alternative",
            vec![
                text_part("text/plain", &half),
                text_part("text/html", &half),
            ],
        ));
        assert!(parsed.truncated);
        let total = parsed.text.unwrap().len() + parsed.html.unwrap().len();
        assert_eq!(total, MAX_BODY_BYTES);
    }

    #[test]
    fn a_body_exactly_at_the_cap_is_not_reported_as_cut() {
        let exact = "c".repeat(MAX_BODY_BYTES);
        let parsed = parse(text_part("text/plain", &exact));
        assert!(!parsed.truncated);
        assert_eq!(parsed.text.unwrap().len(), MAX_BODY_BYTES);
    }

    #[test]
    fn parts_nested_deeper_than_the_limit_are_ignored_and_reported() {
        let mut part = text_part("text/plain", "too deep");
        for _ in 0..=MAX_DEPTH {
            part = multipart("multipart/mixed", vec![part]);
        }
        let parsed = parse(part);
        assert!(parsed.truncated);
        assert_eq!(parsed.text, None);

        let mut ok = text_part("text/plain", "deep enough");
        for _ in 0..MAX_DEPTH {
            ok = multipart("multipart/mixed", vec![ok]);
        }
        let parsed = parse(ok);
        assert!(!parsed.truncated);
        assert_eq!(parsed.text.as_deref(), Some("deep enough"));
    }

    #[test]
    fn the_attachment_list_is_capped() {
        let files = (0..MAX_ATTACHMENTS + 5)
            .map(|i| file_part(&format!("f{i}.bin"), "application/octet-stream", "X", 1))
            .collect();
        let parsed = parse(multipart("multipart/mixed", files));
        assert_eq!(parsed.attachments.len(), MAX_ATTACHMENTS);
        assert!(parsed.truncated);
    }

    #[test]
    fn mime_types_and_header_names_are_case_insensitive() {
        let mut part = text_part("TEXT/HTML", "<p>x</p>");
        part["headers"] = json!([{"name": "CONTENT-TYPE", "value": "TEXT/HTML; Charset=UTF-8"}]);
        assert_eq!(parse(part).html.as_deref(), Some("<p>x</p>"));
    }

    #[test]
    fn decode_limited_cuts_at_the_limit_and_only_decodes_what_fits() {
        let data = URL_SAFE_NO_PAD.encode("0123456789");
        assert_eq!(
            decode_limited(&data, 10),
            Some((b"0123456789".to_vec(), false))
        );
        assert_eq!(decode_limited(&data, 4), Some((b"0123".to_vec(), true)));
        assert_eq!(decode_limited(&data, 0), Some((Vec::new(), true)));
        assert_eq!(decode_limited("", 10), Some((Vec::new(), false)));
        assert_eq!(decode_limited("@@@@", 10), None);
    }

    #[test]
    fn the_wire_format_of_a_real_message_parses() {
        // Shape taken from the Gmail API reference: unknown fields are ignored.
        let json = r#"{"id":"1","threadId":"1","labelIds":["INBOX"],"payload":{"partId":"","mimeType":"text/plain",
            "filename":"","headers":[{"name":"Subject","value":"Hi"}],"body":{"size":2,"data":"aGk"}}}"#;
        let message: Value = serde_json::from_str(json).unwrap();
        let payload: Part = serde_json::from_value(message["payload"].clone()).unwrap();
        assert_eq!(parse_body(&payload).text.as_deref(), Some("hi"));
    }
}
