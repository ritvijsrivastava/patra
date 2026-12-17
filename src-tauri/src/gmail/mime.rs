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
/// Largest inline image kept from a message, in bytes. Bigger images are not shown in the body.
pub const MAX_INLINE_IMAGE_BYTES: usize = 1024 * 1024;
/// Most inline images kept per message.
pub const MAX_INLINE_IMAGES: usize = 20;
/// Name shown for an attachment that has none.
const UNNAMED_ATTACHMENT: &str = "attachment";

/// One MIME part as Gmail sends it (`users.messages.get`, `payload` and `parts`).
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Part {
    /// Gmail's id of the part inside the message, such as `"0"` or `"1.2"`. Stable for the
    /// message, so it finds an attachment again when its `attachmentId` no longer works.
    #[serde(default)]
    pub part_id: String,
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
    /// Gmail's `partId`: the place of the part in the message tree.
    pub part_id: Option<String>,
    pub filename: String,
    pub mime_type: String,
    pub size: u64,
    /// `Content-ID` without the angle brackets, used by `cid:` references.
    pub content_id: Option<String>,
    /// Shown inside the body (`Content-Disposition: inline` with a `Content-ID`).
    pub is_inline: bool,
    /// The decoded bytes of a raster image that Gmail sent inline in the message and that a
    /// `cid:` reference can name (it has a `Content-ID`). Kept only up to
    /// [`MAX_INLINE_IMAGE_BYTES`] each and [`MAX_INLINE_IMAGES`] per message. Other inline data
    /// is dropped: an attachment is downloaded when the user saves it.
    pub data: Option<Vec<u8>>,
}

/// The image types a mail client shows. SVG can carry script and is never one of them.
pub fn is_raster_image(mime: &str) -> bool {
    matches!(
        mime.to_ascii_lowercase().as_str(),
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    )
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
    /// Inline images kept so far, checked against [`MAX_INLINE_IMAGES`].
    inline_images: usize,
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
        let data = if content_id.is_some() && is_raster_image(mime) {
            self.inline_image_data(part)
        } else {
            None
        };
        self.attachments.push(Attachment {
            remote_part_id: part.body.attachment_id.clone(),
            part_id: Some(part.part_id.clone()).filter(|id| !id.is_empty()),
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
            data,
        });
    }

    /// The bytes of an image part that Gmail sent inline, if they fit the limits. An image cut
    /// at the limit is not kept (half an image is not an image).
    fn inline_image_data(&mut self, part: &Part) -> Option<Vec<u8>> {
        let data = part.body.data.as_deref()?;
        if self.inline_images >= MAX_INLINE_IMAGES {
            return None;
        }
        let (bytes, cut) = decode_limited(data, MAX_INLINE_IMAGE_BYTES)?;
        if cut || bytes.is_empty() {
            return None;
        }
        self.inline_images += 1;
        Some(bytes)
    }
}

/// The part with this `partId`, anywhere in the tree (parts deeper than [`MAX_DEPTH`] are not
/// searched, as in [`parse_body`]).
pub fn find_part_by_id<'a>(payload: &'a Part, part_id: &str) -> Option<&'a Part> {
    if part_id.is_empty() {
        return None; // parts without an id (the root) are not addressable
    }
    find_part(payload, 0, &|part| part.part_id == part_id)
}

/// The first part that has this file name and size. For attachments saved before `part_id` was
/// stored: it can pick the wrong one when two attachments share both.
pub fn find_part_by_name_and_size<'a>(
    payload: &'a Part,
    filename: &str,
    size: u64,
) -> Option<&'a Part> {
    find_part(payload, 0, &|part| {
        !part.filename.is_empty() && part.filename == filename && part.body.size == size
    })
}

fn find_part<'a>(part: &'a Part, depth: usize, wanted: &dyn Fn(&Part) -> bool) -> Option<&'a Part> {
    if depth > MAX_DEPTH {
        return None;
    }
    if wanted(part) {
        return Some(part);
    }
    part.parts
        .iter()
        .find_map(|child| find_part(child, depth + 1, wanted))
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
pub(super) fn decode_limited(data: &str, limit: usize) -> Option<(Vec<u8>, bool)> {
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
                part_id: None,
                filename: "report.pdf".into(),
                mime_type: "application/pdf".into(),
                size: 12345,
                content_id: None,
                is_inline: false,
                data: None,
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

    /// An image part with its bytes inline in the message and a `Content-ID`.
    fn inline_data_image(mime: &str, cid: &str, bytes: &[u8]) -> Value {
        json!({
            "partId": "1",
            "mimeType": mime,
            "filename": "pic",
            "headers": [
                {"name": "Content-Disposition", "value": "inline"},
                {"name": "Content-ID", "value": format!("<{cid}>")},
            ],
            "body": {"size": bytes.len(), "data": URL_SAFE_NO_PAD.encode(bytes)},
        })
    }

    fn mixed(parts: Vec<Value>) -> ParsedBody {
        parse(multipart("multipart/related", parts))
    }

    #[test]
    fn the_part_id_of_an_attachment_is_kept() {
        let mut file = file_part("report.pdf", "application/pdf", "ATT1", 5);
        file["partId"] = json!("1.2");
        let parsed = mixed(vec![text_part("text/plain", "x"), file]);
        assert_eq!(parsed.attachments[0].part_id.as_deref(), Some("1.2"));
        assert_eq!(
            parsed.attachments[0].remote_part_id.as_deref(),
            Some("ATT1")
        );
    }

    #[test]
    fn an_attachment_without_a_part_id_has_none() {
        let parsed = mixed(vec![file_part("a.bin", "application/octet-stream", "X", 1)]);
        assert_eq!(parsed.attachments[0].part_id, None);
    }

    #[test]
    fn the_bytes_of_an_inline_image_with_a_content_id_are_kept() {
        let png = [0x89, b'P', b'N', b'G', 1, 2, 3];
        let parsed = mixed(vec![inline_data_image("image/png", "logo@x", &png)]);
        let attachment = &parsed.attachments[0];
        assert_eq!(attachment.data.as_deref(), Some(&png[..]));
        assert_eq!(attachment.content_id.as_deref(), Some("logo@x"));
        assert!(attachment.is_inline);
    }

    #[test]
    fn all_four_raster_types_are_kept_and_svg_and_others_are_not() {
        for mime in [
            "image/png",
            "image/jpeg",
            "image/gif",
            "image/webp",
            "IMAGE/PNG",
        ] {
            let parsed = mixed(vec![inline_data_image(mime, "a@x", b"bytes")]);
            assert!(parsed.attachments[0].data.is_some(), "{mime}");
        }
        for mime in [
            "image/svg+xml",
            "application/pdf",
            "text/plain; x",
            "image/bmp",
        ] {
            let parsed = mixed(vec![inline_data_image(mime, "a@x", b"bytes")]);
            assert!(parsed.attachments[0].data.is_none(), "{mime}");
        }
    }

    #[test]
    fn an_image_without_a_content_id_or_without_inline_data_keeps_no_bytes() {
        let mut no_cid = inline_data_image("image/png", "a@x", b"bytes");
        no_cid["headers"] = json!([]);
        assert!(mixed(vec![no_cid]).attachments[0].data.is_none());

        // Gmail left the bytes out (an `attachmentId` instead): they are fetched when needed.
        let mut by_id = file_part("pic.png", "image/png", "ATT", 100);
        by_id["headers"] = json!([{"name": "Content-ID", "value": "<a@x>"}]);
        let attachment = &mixed(vec![by_id]).attachments[0];
        assert!(attachment.data.is_none());
        assert_eq!(attachment.remote_part_id.as_deref(), Some("ATT"));
    }

    #[test]
    fn an_image_over_one_megabyte_is_not_kept_but_one_at_the_limit_is() {
        let at_limit = vec![7u8; MAX_INLINE_IMAGE_BYTES];
        let parsed = mixed(vec![inline_data_image("image/png", "a@x", &at_limit)]);
        assert_eq!(
            parsed.attachments[0].data.as_ref().map(Vec::len),
            Some(MAX_INLINE_IMAGE_BYTES)
        );

        let over = vec![7u8; MAX_INLINE_IMAGE_BYTES + 1];
        let parsed = mixed(vec![inline_data_image("image/png", "a@x", &over)]);
        assert!(
            parsed.attachments[0].data.is_none(),
            "half an image is not kept"
        );
        assert_eq!(parsed.attachments.len(), 1, "but it is still listed");
    }

    #[test]
    fn at_most_twenty_inline_images_are_kept_per_message() {
        let images = (0..MAX_INLINE_IMAGES + 3)
            .map(|i| inline_data_image("image/png", &format!("c{i}@x"), b"bytes"))
            .collect();
        let parsed = mixed(images);
        let kept = parsed
            .attachments
            .iter()
            .filter(|a| a.data.is_some())
            .count();
        assert_eq!(kept, MAX_INLINE_IMAGES);
        assert_eq!(
            parsed.attachments.len(),
            MAX_INLINE_IMAGES + 3,
            "all are listed"
        );
        assert!(parsed.attachments[MAX_INLINE_IMAGES].data.is_none());
    }

    #[test]
    fn invalid_image_data_keeps_no_bytes_and_does_not_panic() {
        let mut bad = inline_data_image("image/png", "a@x", b"x");
        bad["body"]["data"] = json!("!!not base64!!");
        assert!(mixed(vec![bad]).attachments[0].data.is_none());
        let empty = inline_data_image("image/png", "a@x", b"");
        assert!(mixed(vec![empty]).attachments[0].data.is_none());
    }

    #[test]
    fn a_part_is_found_by_its_part_id_anywhere_in_the_tree() {
        let mut deep = file_part("deep.pdf", "application/pdf", "A2", 7);
        deep["partId"] = json!("1.2");
        let mut top = file_part("top.pdf", "application/pdf", "A1", 5);
        top["partId"] = json!("2");
        let mut inner = multipart("multipart/related", vec![deep]);
        inner["partId"] = json!("1");
        let payload = multipart("multipart/mixed", vec![inner, top]);
        let payload: Part = serde_json::from_value(payload).unwrap();

        let found = find_part_by_id(&payload, "1.2").unwrap();
        assert_eq!(found.filename, "deep.pdf");
        assert_eq!(find_part_by_id(&payload, "2").unwrap().filename, "top.pdf");
        assert!(find_part_by_id(&payload, "9").is_none());
        assert!(
            find_part_by_id(&payload, "").is_none(),
            "the root has no id"
        );
    }

    #[test]
    fn a_part_is_found_by_file_name_and_size() {
        let payload = multipart(
            "multipart/mixed",
            vec![
                file_part("a.pdf", "application/pdf", "A1", 5),
                file_part("a.pdf", "application/pdf", "A2", 9),
                file_part("b.pdf", "application/pdf", "A3", 9),
            ],
        );
        let payload: Part = serde_json::from_value(payload).unwrap();

        let found = find_part_by_name_and_size(&payload, "a.pdf", 9).unwrap();
        assert_eq!(found.body.attachment_id.as_deref(), Some("A2"));
        assert!(find_part_by_name_and_size(&payload, "a.pdf", 1).is_none());
        assert!(
            find_part_by_name_and_size(&payload, "", 0).is_none(),
            "an unnamed part never matches"
        );
    }

    #[test]
    fn finding_a_part_stops_at_the_depth_limit() {
        let mut deep = file_part("x.bin", "application/octet-stream", "X", 1);
        deep["partId"] = json!("deep");
        let mut part = deep;
        for _ in 0..=MAX_DEPTH {
            part = multipart("multipart/mixed", vec![part]);
        }
        let payload: Part = serde_json::from_value(part).unwrap();
        assert!(find_part_by_id(&payload, "deep").is_none());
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
