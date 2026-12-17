//! Sanitizing HTML mail before it is stored or shown.
//!
//! Mail HTML is hostile input. This module turns it into markup that is safe to put in a
//! sandboxed iframe: no scripts, no frames, no forms, no network requests on its own.
//!
//! Stages, in order:
//! - `ammonia` (an allow-list sanitizer built on html5ever) removes everything not allowed.
//!   `<style>` elements are allowed through it, but ammonia does not look inside them.
//! - `filter_style_blocks` rebuilds the content of every `<style>` element with
//!   `sanitize_css::filter_stylesheet`. The pair is repeated until the output no longer changes
//!   (`sanitize_stable`).
//! - `mark_images` renames the `src` of remote images to `data-patra-src`, so the page can show
//!   them only when the user asks (see `docs/plans/phase-3-message-view.md`, 5b), and the
//!   `src="cid:..."` of images the message carries itself to `data-patra-cid`.
//!
//! The `cid:` marker is what Phase 6 part B turns back into pictures: [`cid_references`] lists
//! the Content-IDs a message refers to (so their bytes are fetched and stored), and
//! [`fill_inline_images`] puts the stored bytes in as `data:` images when the message is opened.
//! The stored HTML stays small and never holds the image bytes.
//!
//! The last two scan ammonia's output instead of parsing again. That is sound because ammonia's
//! serializer always writes attributes as `name="value"` with `"` escaped, and escapes `<` and
//! `>` in text, so a raw `<` in the output starts a tag. The one place a raw `<` can appear is
//! the content of a `<style>`; the filter runs first and removes every `<` from it.

use std::collections::HashSet;

use ammonia::{Builder, UrlRelative};

use crate::sanitize_css;

/// The attribute that carries the URL of a blocked remote image.
pub const REMOTE_SRC_ATTRIBUTE: &str = "data-patra-src";

/// The attribute that carries the Content-ID of an image the message carries itself (its
/// `src` was `cid:<id>`). Only the sanitizer writes it: ammonia removes it from mail.
pub const CID_ATTRIBUTE: &str = "data-patra-cid";

/// Longest Content-ID that is kept. Real ones are under 100 bytes.
const MAX_CID_LENGTH: usize = 256;

/// Elements removed together with everything inside them.
const DROP_WITH_CONTENT: [&str; 8] = [
    "script", "iframe", "object", "embed", "form", "noscript", "template", "title",
];

/// How many times the sanitizer may re-run on its own output before it gives up on `<style>`.
const MAX_STABILITY_PASSES: usize = 3;

/// Raster image types accepted as inline `data:` images. SVG is left out on purpose.
const INLINE_IMAGE_TYPES: [&str; 4] = ["png", "jpeg", "gif", "webp"];

/// Sanitized HTML plus what the sanitizer had to hold back.
#[derive(Debug, PartialEq, Eq)]
pub struct Sanitized {
    /// Safe markup. Remote images carry `data-patra-src` instead of `src`.
    pub html: String,
    /// True when at least one remote image was blocked.
    pub had_remote_content: bool,
}

/// Sanitizes untrusted mail HTML.
pub fn sanitize_html(untrusted: &str) -> Sanitized {
    let clean = sanitize_stable(untrusted);
    let (html, had_remote_content) = mark_images(&clean);
    Sanitized {
        html,
        had_remote_content,
    }
}

/// Runs ammonia and the `<style>` filter, and returns markup that survives another round of
/// parsing unchanged.
///
/// Why: a `<style>` element holds raw text, and a browser ends it at the first `</style`. If text
/// in a `<style>` (for instance one inside `<svg>` or `<math>`, where parsing differs) came out of
/// one parse as text but is read back as markup, it would skip ammonia (mutation XSS). The
/// filter rewrites the style content, which could leave such markup in the output. So the pair
/// is repeated: when `filter(ammonia(x)) == x`, parsing the output again changes nothing, which
/// rules this out. If the output does not settle, the message is sanitized with every `<style>`
/// removed. Precaution: none of the known payloads in the tests needed the repeat.
fn sanitize_stable(untrusted: &str) -> String {
    let raw = builder(true).clean(untrusted).to_string();
    if !contains_style_tag(&raw) {
        return raw;
    }
    let mut current = filter_style_blocks(&raw);
    for _ in 0..MAX_STABILITY_PASSES {
        let next = filter_style_blocks(&builder(true).clean(&current).to_string());
        if next == current {
            return current;
        }
        current = next;
    }
    builder(false).clean(untrusted).to_string()
}

/// Whether `html` has a `<style` anywhere, in any letter case.
fn contains_style_tag(html: &str) -> bool {
    find_ignore_case(html, "<style").is_some()
}

/// The byte index of the first `needle` (lower-case ASCII) in `haystack`, ignoring ASCII case.
pub(crate) fn find_ignore_case(haystack: &str, needle: &str) -> Option<usize> {
    haystack
        .as_bytes()
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle.as_bytes()))
}

/// Rebuilds the content of every `<style>` element with the CSS filter, and removes the element
/// when nothing is left. Works on ammonia's output: attributes are quoted, text `<` is escaped,
/// and a `<style>` ends at the first `</style`.
fn filter_style_blocks(sanitized: &str) -> String {
    let mut out = String::with_capacity(sanitized.len());
    let mut rest = sanitized;
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        let tag_and_after = &rest[start..];
        let end = tag_end(tag_and_after);
        let tag = &tag_and_after[..end];
        rest = &tag_and_after[end..];
        if !is_style_start_tag(tag) {
            out.push_str(tag);
            continue;
        }
        let Some(content_end) = find_ignore_case(rest, "</style") else {
            // Never closed: nothing after it can be trusted as markup.
            return out;
        };
        let content = &rest[..content_end];
        let after_close = &rest[content_end..];
        rest = &after_close[tag_end(after_close)..];
        if let Some(css) = sanitize_css::filter_stylesheet(content) {
            out.push_str("<style>");
            out.push_str(&css);
            out.push_str("</style>");
        }
    }
    out.push_str(rest);
    out
}

/// Whether `tag` (text from `<` to `>`) opens a `<style>` element.
fn is_style_start_tag(tag: &str) -> bool {
    let Some(body) = tag.strip_prefix('<') else {
        return false;
    };
    let name_len = body
        .find(|c: char| c.is_ascii_whitespace() || c == '/' || c == '>')
        .unwrap_or(body.len());
    body[..name_len].eq_ignore_ascii_case("style")
}

fn builder(with_styles: bool) -> Builder<'static> {
    let mut builder = Builder::default();
    let mut dropped = HashSet::from(DROP_WITH_CONTENT);
    if with_styles {
        builder.add_tags(["style"]);
    } else {
        dropped.insert("style");
    }
    builder
        .clean_content_tags(dropped)
        // `cid` only gets an image source through ammonia; `mark_images` turns it into a marker.
        .url_schemes(HashSet::from(["http", "https", "mailto", "data", "cid"]))
        .url_relative(UrlRelative::Deny)
        .link_rel(Some("noopener noreferrer"))
        .strip_comments(true)
        .add_generic_attributes(["style", "class", "id"])
        .attribute_filter(|element, attribute, value| match (element, attribute) {
            ("a", "href") => allowed_link(value).then(|| value.into()),
            // Quotation sources are never loaded, but `cid` is only let through for images.
            (_, "cite") if is_cid_url(&value.trim_start().to_ascii_lowercase()) => None,
            ("img", "src") => allowed_image_source(value).then(|| value.into()),
            (_, "style") => sanitize_css::filter_style(value).map(Into::into),
            _ => Some(value.into()),
        });
    builder
}

/// Links may only open a web page or a mail client.
fn allowed_link(url: &str) -> bool {
    let url = url.trim_start().to_ascii_lowercase();
    ["http://", "https://", "mailto:"]
        .iter()
        .any(|scheme| url.starts_with(scheme))
}

/// Image sources: raster `data:` images, `http(s)` URLs (blocked later by stage 2) and `cid:`
/// references (turned into a marker by stage 2).
fn allowed_image_source(url: &str) -> bool {
    let url = url.trim_start().to_ascii_lowercase();
    is_remote_url(&url) || is_inline_image(&url) || is_cid_url(&url)
}

fn is_cid_url(lowercase_url: &str) -> bool {
    lowercase_url.starts_with("cid:")
}

fn is_remote_url(lowercase_url: &str) -> bool {
    lowercase_url.starts_with("http://") || lowercase_url.starts_with("https://")
}

fn is_inline_image(lowercase_url: &str) -> bool {
    INLINE_IMAGE_TYPES.iter().any(|kind| {
        lowercase_url
            .strip_prefix("data:image/")
            .and_then(|rest| rest.strip_prefix(kind))
            .is_some_and(|rest| rest.starts_with(';') || rest.starts_with(','))
    })
}

/// Rewrites the `src` of images in ammonia's output: a remote URL moves to `data-patra-src`
/// (blocked until the user asks) and a `cid:` reference moves to `data-patra-cid`, or is removed
/// when its Content-ID is not one we can safely keep. Returns the new markup and whether a
/// remote image was found.
fn mark_images(sanitized: &str) -> (String, bool) {
    let mut found_remote = false;
    let html = rewrite_images(sanitized, &mut |name, value| {
        if !name.eq_ignore_ascii_case("src") {
            return Edit::Keep;
        }
        let url = value.trim_start().to_ascii_lowercase();
        if is_remote_url(&url) {
            found_remote = true;
            Edit::Rename(REMOTE_SRC_ATTRIBUTE)
        } else if is_cid_url(&url) {
            match cid_marker_value(value.trim_start()) {
                Some(id) => Edit::Set(CID_ATTRIBUTE, id),
                None => Edit::Remove,
            }
        } else {
            Edit::Keep
        }
    });
    (html, found_remote)
}

/// The text after `cid:`, if it is a Content-ID worth keeping: short, made of letters, digits and
/// `@ . _ - + = ~ %` only (so it cannot end the attribute it is written into), and a valid
/// percent-encoding. It is kept as written, and decoded when it is compared.
fn cid_marker_value(src: &str) -> Option<String> {
    let id = src.get(4..)?; // after "cid:", which the caller checked
    let plain = |c: char| c.is_ascii_alphanumeric() || "@._-+=~%".contains(c);
    let valid = !id.is_empty() && id.len() <= MAX_CID_LENGTH && id.chars().all(plain);
    (valid && decode_content_id(id).is_some()).then(|| id.to_string())
}

/// A Content-ID as it was written in a `cid:` URL, with `%40`-style escapes decoded. `None` for a
/// broken escape or bytes that are not UTF-8.
pub fn decode_content_id(written: &str) -> Option<String> {
    let bytes = written.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = written.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// The Content-IDs the images of stored (already sanitized) `html` refer to, decoded, in order,
/// each once. These are the images whose bytes are worth fetching and keeping.
pub fn cid_references(html: &str) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    rewrite_images(html, &mut |name, value| {
        let id = name
            .eq_ignore_ascii_case(CID_ATTRIBUTE)
            .then(|| decode_content_id(value))
            .flatten();
        if let Some(id) = id.filter(|id| !ids.contains(id)) {
            ids.push(id);
        }
        Edit::Keep
    });
    ids
}

/// Turns the `data-patra-cid` markers of stored `html` into pictures. `find` gets a Content-ID
/// and answers with the `data:` URL of the image to show; an image it does not know keeps no
/// source (the browser shows the alt text). The marker is always removed. An image that
/// already has a `src` is left alone.
pub fn fill_inline_images(html: &str, find: impl Fn(&str) -> Option<String>) -> String {
    rewrite_images(html, &mut |name, value| {
        if !name.eq_ignore_ascii_case(CID_ATTRIBUTE) {
            return Edit::Keep;
        }
        match decode_content_id(value).and_then(|id| find(&id)) {
            Some(url) => Edit::Set("src", url),
            None => Edit::Remove,
        }
    })
}

/// The `data:` URL to show `bytes` as an image, or `None` when they are not a PNG, JPEG, GIF or
/// WebP. The type is read from the bytes, never from what the mail declared: an SVG (which can
/// carry script) or a web page with an `image/png` label is refused.
pub fn image_data_uri(bytes: &[u8]) -> Option<String> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let kind = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "png"
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        "jpeg"
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        "gif"
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "webp"
    } else {
        return None;
    };
    Some(format!(
        "data:image/{kind};base64,{}",
        STANDARD.encode(bytes)
    ))
}

/// What to do with one attribute of an `<img>`.
enum Edit {
    Keep,
    /// Same value, new name.
    Rename(&'static str),
    /// New name and new value.
    Set(&'static str, String),
    Remove,
}

/// Applies `edit` to every `name="value"` attribute of every `<img>` in ammonia's output (see the
/// module docs for why scanning it is sound). Attributes without a quoted value are kept.
fn rewrite_images(sanitized: &str, edit: &mut dyn FnMut(&str, &str) -> Edit) -> String {
    let mut out = String::with_capacity(sanitized.len());
    let mut rest = sanitized;

    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        let tag_and_after = &rest[start..];
        let end = tag_end(tag_and_after);
        let tag = &tag_and_after[..end];
        match rewrite_image_tag(tag, edit) {
            Some(rewritten) => out.push_str(&rewritten),
            None => out.push_str(tag),
        }
        rest = &tag_and_after[end..];
    }
    out.push_str(rest);
    out
}

/// Byte length of the tag that starts at the beginning of `text` (which begins with `<`).
/// A `>` inside a quoted attribute value does not end the tag. An unterminated tag runs to
/// the end of the text.
pub(crate) fn tag_end(text: &str) -> usize {
    let mut in_quotes = false;
    for (index, byte) in text.bytes().enumerate().skip(1) {
        match byte {
            b'"' => in_quotes = !in_quotes,
            b'>' if !in_quotes => return index + 1,
            _ => {}
        }
    }
    text.len()
}

/// Rewrites one tag if it is an `<img>` and `edit` changes one of its attributes. Returns `None`
/// to keep the tag as it is.
fn rewrite_image_tag(tag: &str, edit: &mut dyn FnMut(&str, &str) -> Edit) -> Option<String> {
    let body = tag.strip_prefix('<')?;
    let name_len = body
        .find(|c: char| c.is_ascii_whitespace() || c == '/' || c == '>')
        .unwrap_or(body.len());
    if !body[..name_len].eq_ignore_ascii_case("img") {
        return None;
    }

    let mut rewritten = String::with_capacity(tag.len() + REMOTE_SRC_ATTRIBUTE.len());
    rewritten.push('<');
    rewritten.push_str(&body[..name_len]);
    let mut remaining = &body[name_len..];
    let mut changed = false;

    loop {
        let trimmed = remaining.trim_start_matches(|c: char| c.is_ascii_whitespace());
        rewritten.push_str(&remaining[..remaining.len() - trimmed.len()]);
        remaining = trimmed;
        if remaining.is_empty() || remaining.starts_with('>') || remaining.starts_with('/') {
            rewritten.push_str(remaining);
            break;
        }

        let name_end = remaining
            .find(|c: char| c == '=' || c.is_ascii_whitespace() || c == '>' || c == '/')
            .unwrap_or(remaining.len());
        let (name, after_name) = remaining.split_at(name_end);
        let Some(after_equals) = after_name.strip_prefix("=\"") else {
            rewritten.push_str(name);
            remaining = after_name;
            continue;
        };
        let value_end = after_equals.find('"').unwrap_or(after_equals.len());
        let value = &after_equals[..value_end];
        let after_value = &after_equals[value_end..];
        remaining = after_value.strip_prefix('"').unwrap_or(after_value);
        let closing_quote = if after_value.starts_with('"') {
            "\""
        } else {
            ""
        };
        match edit(name, value) {
            Edit::Keep => {
                rewritten.push_str(&format!("{name}=\"{value}{closing_quote}"));
            }
            Edit::Rename(new_name) => {
                changed = true;
                rewritten.push_str(&format!("{new_name}=\"{value}{closing_quote}"));
            }
            Edit::Set(new_name, new_value) => {
                changed = true;
                rewritten.push_str(&format!("{new_name}=\"{new_value}\""));
            }
            Edit::Remove => {
                changed = true;
                // Also drops the space before it, so no double space is left behind.
                while rewritten.ends_with(|c: char| c.is_ascii_whitespace()) {
                    rewritten.pop();
                }
            }
        }
    }
    changed.then_some(rewritten)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn html(untrusted: &str) -> String {
        sanitize_html(untrusted).html
    }

    /// Nothing that could run code or load a resource may survive in the output.
    fn assert_inert(output: &str) {
        let lower = output.to_ascii_lowercase();
        for forbidden in [
            "<script",
            "<iframe",
            "<object",
            "<embed",
            "<form",
            "<input",
            "<meta",
            "<link",
            "<base",
            "onerror",
            "onclick",
            "onload",
            "javascript:",
            "file:",
        ] {
            assert!(!lower.contains(forbidden), "{forbidden} in {output}");
        }
    }

    #[test]
    fn scripts_are_removed_with_their_content() {
        let out = html("<p>hi</p><script>alert(1)</script><p>there</p>");
        assert_eq!(out, "<p>hi</p><p>there</p>");
    }

    #[test]
    fn event_handlers_are_removed() {
        let out = html(
            r#"<img src="data:image/png;base64,AAAA" onerror="alert(1)"><b onclick="x()">b</b>"#,
        );
        assert_inert(&out);
        assert!(out.contains("<b>b</b>"), "{out}");
    }

    #[test]
    fn javascript_links_are_removed_in_every_spelling() {
        for href in [
            "javascript:alert(1)",
            "JaVaScRiPt:alert(1)",
            "  javascript:alert(1)",
            "java&#x09;script:alert(1)",
            "java\tscript:alert(1)",
            "&#106;avascript:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "vbscript:x",
        ] {
            let out = html(&format!(r#"<a href="{href}">x</a>"#));
            assert_inert(&out);
            assert!(!out.contains("href"), "{href} -> {out}");
            assert!(out.contains(">x</a>"), "{out}");
        }
    }

    #[test]
    fn file_and_relative_links_are_removed() {
        for href in [
            "file:///etc/passwd",
            "//evil.example/x",
            "/x",
            "x.html",
            "#top",
        ] {
            let out = html(&format!(r#"<a href="{href}">x</a>"#));
            assert!(!out.contains("href"), "{href} -> {out}");
        }
    }

    #[test]
    fn web_and_mail_links_survive_with_a_safe_rel() {
        let out = html(
            r#"<a href="https://example.com/a?b=1&c=2">web</a><a href="mailto:a@b.example">m</a>"#,
        );
        assert!(
            out.contains(r#"href="https://example.com/a?b=1&amp;c=2""#),
            "{out}"
        );
        assert!(out.contains(r#"href="mailto:a@b.example""#), "{out}");
        assert_eq!(
            out.matches(r#"rel="noopener noreferrer""#).count(),
            2,
            "{out}"
        );
        assert!(!out.contains("target"), "{out}");
    }

    #[test]
    fn frames_objects_forms_and_page_level_tags_are_removed() {
        let out = html(
            r#"<iframe src="https://x.example">fallback</iframe>
               <object data="x"></object><embed src="x">
               <form action="https://x.example"><input name="a"><button>go</button></form>
               <meta http-equiv="refresh" content="0;url=https://x.example">
               <link rel="stylesheet" href="https://x.example/a.css">
               <base href="https://x.example/">
               <p>kept</p>"#,
        );
        assert_inert(&out);
        assert!(!out.contains("fallback"), "{out}");
        assert!(out.contains("<p>kept</p>"), "{out}");
    }

    #[test]
    fn titles_are_removed_with_their_content() {
        assert_eq!(
            html("<title>Secret title</title><p>body</p>"),
            "<p>body</p>"
        );
    }

    #[test]
    fn svg_and_math_cannot_carry_scripts() {
        let out = html(
            r#"<svg onload="alert(1)"><script>alert(1)</script></svg><math><mi xlink:href="javascript:alert(1)">x</mi></math>"#,
        );
        assert_inert(&out);
    }

    #[test]
    fn a_remote_image_is_blocked_and_reported() {
        let result = sanitize_html(
            r#"<p><img src="https://track.example/p.gif?id=1&u=2" alt="pixel" width="1"></p>"#,
        );
        assert!(result.had_remote_content);
        assert!(!result.html.contains(" src="), "{}", result.html);
        assert!(
            result
                .html
                .contains(r#"data-patra-src="https://track.example/p.gif?id=1&amp;u=2""#),
            "{}",
            result.html
        );
        assert!(result.html.contains(r#"alt="pixel""#), "{}", result.html);
    }

    #[test]
    fn an_http_image_is_blocked_too() {
        let result = sanitize_html(r#"<IMG SRC="HTTP://track.example/p.gif">"#);
        assert!(result.had_remote_content);
        assert!(!result.html.contains(" src="), "{}", result.html);
        assert!(result.html.contains("data-patra-src="), "{}", result.html);
    }

    #[test]
    fn inline_raster_images_are_kept_and_not_reported() {
        for kind in ["png", "jpeg", "gif", "webp"] {
            let result = sanitize_html(&format!(r#"<img src="data:image/{kind};base64,AAAA">"#));
            assert!(!result.had_remote_content, "{kind}");
            assert!(
                result
                    .html
                    .contains(&format!(r#"src="data:image/{kind};base64,AAAA""#)),
                "{}",
                result.html
            );
            assert!(!result.html.contains("data-patra-src"), "{}", result.html);
        }
    }

    // ---- `cid:` images (Phase 6, part B) ---------------------------------------------------

    #[test]
    fn a_cid_image_keeps_a_marker_with_its_content_id_and_no_source() {
        let result = sanitize_html(r#"<p>hi</p><img src="cid:logo@mail.example" alt="Logo">"#);
        assert!(
            !result.had_remote_content,
            "a cid image is not remote content"
        );
        assert!(!result.html.contains("src="), "{}", result.html);
        assert!(
            result
                .html
                .contains(r#"data-patra-cid="logo@mail.example""#),
            "{}",
            result.html
        );
        assert!(result.html.contains(r#"alt="Logo""#), "{}", result.html);
        assert!(result.html.starts_with("<p>hi</p><img "), "{}", result.html);
    }

    #[test]
    fn the_cid_scheme_and_letter_case_do_not_matter() {
        for src in ["CID:logo@x", "Cid:logo@x", "  cid:logo@x"] {
            let out = html(&format!(r#"<IMG SRC="{src}">"#));
            assert!(out.contains(r#"data-patra-cid="#), "{src}: {out}");
            assert!(!out.to_ascii_lowercase().contains(" src="), "{src}: {out}");
        }
    }

    #[test]
    fn an_escaped_content_id_is_kept_as_written_and_decoded_when_compared() {
        let out = html(r#"<img src="cid:image001.png%4001D9">"#);
        assert!(
            out.contains(r#"data-patra-cid="image001.png%4001D9""#),
            "{out}"
        );
        assert_eq!(cid_references(&out), ["image001.png@01D9"]);
    }

    #[test]
    fn hostile_content_ids_never_leave_a_source_or_break_out_of_the_attribute() {
        for src in [
            "cid:",
            "cid:a b",
            "cid:a&quot;onerror=&quot;alert(1)",
            "cid:a&#39;onerror=&#39;alert(1)",
            "cid:a&gt;b&lt;c",
            "cid:<script>alert(1)</script>",
            "cid:a>b",
            "cid:a&amp;b",
            "cid:%zz",
            "cid:%ff%fe",
            "cid:%",
            "cid:\u{202e}evil",
            "cid:日本",
            "cid:a\nb",
        ] {
            let out = html(&format!(r#"<img src="{src}" alt="x">"#));
            assert_inert(&out);
            assert!(!out.contains("data-patra-cid"), "{src:?} -> {out}");
            assert!(!out.contains("src="), "{src:?} -> {out}");
            assert!(out.contains(r#"alt="x""#), "{src:?} -> {out}");
        }
    }

    #[test]
    fn a_very_long_content_id_is_dropped() {
        let ok = format!(r#"<img src="cid:{}">"#, "a".repeat(MAX_CID_LENGTH));
        assert!(html(&ok).contains("data-patra-cid"));
        let long = format!(r#"<img src="cid:{}">"#, "a".repeat(MAX_CID_LENGTH + 1));
        assert!(!html(&long).contains("data-patra-cid"));
    }

    #[test]
    fn a_marker_in_the_mail_itself_is_removed_so_only_the_sanitizer_makes_them() {
        let out = html(r#"<img data-patra-cid="logo@x" src="data:image/png;base64,AAAA">"#);
        assert!(!out.contains("data-patra-cid"), "{out}");
        assert!(out.contains(r#"src="data:image/png;base64,AAAA""#));
    }

    #[test]
    fn cid_links_and_other_cid_attributes_are_still_removed() {
        let out = html(
            r#"<a href="cid:x@y">link</a><img src="data:image/png;base64,AAAA" longdesc="cid:x@y"><blockquote cite="cid:x@y">q</blockquote>"#,
        );
        assert!(!out.contains("cid:"), "{out}");
        assert!(out.contains("link"));
    }

    #[test]
    fn a_cid_in_css_is_not_loaded() {
        let out = html(
            r#"<div style="background: url(cid:x@y)">a</div><style>p { background: url(cid:x@y) }</style>"#,
        );
        assert!(!out.contains("cid:"), "{out}");
    }

    #[test]
    fn cid_references_lists_each_content_id_once_in_order() {
        let out = html(
            r#"<img src="cid:b@x"><p><img src="cid:a@x"><img src="cid:b@x"></p><img src="https://x.example/p.png"><img src="data:image/png;base64,AAAA">"#,
        );
        assert_eq!(cid_references(&out), ["b@x", "a@x"]);
        assert!(cid_references("<p>no images</p>").is_empty());
        assert!(cid_references("").is_empty());
    }

    #[test]
    fn a_marker_inside_text_or_an_attribute_is_not_a_reference() {
        let out = html(
            r#"<p>data-patra-cid="x@y"</p><img alt="data-patra-cid=&quot;z@y&quot;" src="data:image/png;base64,AAAA">"#,
        );
        assert!(cid_references(&out).is_empty(), "{out}");
    }

    #[test]
    fn stored_markers_become_data_images_when_the_message_is_opened() {
        let stored = html(r#"<p>a</p><img src="cid:logo@x" alt="Logo" width="40"><p>b</p>"#);
        let filled = fill_inline_images(&stored, |id| {
            (id == "logo@x").then(|| "data:image/png;base64,AAAA".to_string())
        });
        assert!(
            filled.contains(r#"src="data:image/png;base64,AAAA""#),
            "{filled}"
        );
        assert!(
            filled.contains(r#"alt="Logo""#) && filled.contains(r#"width="40""#),
            "{filled}"
        );
        assert!(!filled.contains("data-patra-cid"), "{filled}");
        assert!(
            filled.starts_with("<p>a</p><img ") && filled.ends_with("<p>b</p>"),
            "{filled}"
        );
    }

    #[test]
    fn an_image_that_is_not_stored_keeps_no_source_and_its_alt_text() {
        let stored = html(r#"<img src="cid:missing@x" alt="Missing">"#);
        let filled = fill_inline_images(&stored, |_| None);
        assert!(
            !filled.contains("src=") && !filled.contains("data-patra-cid"),
            "{filled}"
        );
        assert!(filled.contains(r#"alt="Missing""#), "{filled}");
    }

    #[test]
    fn filling_leaves_everything_else_as_it_was() {
        let stored = html(
            r#"<p>x</p><img src="https://x.example/p.png"><img src="data:image/gif;base64,AAAA"><b>y</b>"#,
        );
        assert_eq!(
            fill_inline_images(&stored, |_| Some("data:image/png;base64,ZZ".into())),
            stored
        );
        assert_eq!(fill_inline_images("", |_| None), "");
        assert_eq!(fill_inline_images("plain < text", |_| None), "plain < text");
    }

    #[test]
    fn the_same_content_id_can_fill_several_images() {
        let stored = html(r#"<img src="cid:a@x"><img src="cid:a@x"><img src="cid:b@x">"#);
        let filled = fill_inline_images(&stored, |id| {
            (id == "a@x").then(|| "data:image/png;base64,AA".to_string())
        });
        assert_eq!(
            filled.matches(r#"src="data:image/png;base64,AA""#).count(),
            2,
            "{filled}"
        );
        assert_eq!(
            filled.matches("<img>").count() + filled.matches("<img ").count(),
            3
        );
    }

    #[test]
    fn the_image_type_comes_from_the_bytes() {
        let png = b"\x89PNG\r\n\x1a\nrest";
        let jpeg = [0xff, 0xd8, 0xff, 0xe0, 0, 1];
        let webp = b"RIFF\x10\0\0\0WEBPVP8 ";
        assert!(
            image_data_uri(png)
                .unwrap()
                .starts_with("data:image/png;base64,")
        );
        assert!(
            image_data_uri(&jpeg)
                .unwrap()
                .starts_with("data:image/jpeg;base64,")
        );
        assert!(
            image_data_uri(b"GIF87a..")
                .unwrap()
                .starts_with("data:image/gif;base64,")
        );
        assert!(
            image_data_uri(b"GIF89a..")
                .unwrap()
                .starts_with("data:image/gif;base64,")
        );
        assert!(
            image_data_uri(webp)
                .unwrap()
                .starts_with("data:image/webp;base64,")
        );
    }

    #[test]
    fn bytes_that_are_not_a_raster_image_are_refused_whatever_they_were_called() {
        for bytes in [
            &b"<svg xmlns='http://www.w3.org/2000/svg' onload='alert(1)'></svg>"[..],
            b"<html><script>alert(1)</script></html>",
            b"%PDF-1.7",
            b"RIFF\x10\0\0\0WAVEfmt ",
            b"RIFF\x10\0\0",
            b"\x89PNG",
            b"GIF",
            b"",
            b"\xff\xd8",
        ] {
            assert_eq!(image_data_uri(bytes), None, "{bytes:?}");
        }
    }

    #[test]
    fn the_data_url_holds_the_bytes_in_base64() {
        use base64::{Engine, engine::general_purpose::STANDARD};
        let bytes = b"\x89PNG\r\n\x1a\n\x00\x01\xfe\xff";
        let uri = image_data_uri(bytes).unwrap();
        let encoded = uri.strip_prefix("data:image/png;base64,").unwrap();
        assert_eq!(STANDARD.decode(encoded).unwrap(), bytes);
        assert!(
            encoded
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+/=".contains(c))
        );
    }

    #[test]
    fn content_ids_decode_like_a_url_path() {
        assert_eq!(decode_content_id("a%40b").as_deref(), Some("a@b"));
        assert_eq!(decode_content_id("plain@x").as_deref(), Some("plain@x"));
        assert_eq!(decode_content_id("%e6%97%a5").as_deref(), Some("日"));
        assert_eq!(decode_content_id("%zz"), None);
        assert_eq!(decode_content_id("100%"), None);
        assert_eq!(decode_content_id("%ff"), None, "not UTF-8");
    }

    #[test]
    fn other_image_sources_are_removed() {
        for src in [
            "data:image/svg+xml;base64,AAAA",
            "data:text/html;base64,AAAA",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "//track.example/p.gif",
            "p.gif",
        ] {
            let result = sanitize_html(&format!(r#"<img src="{src}" alt="x">"#));
            assert!(!result.had_remote_content, "{src}");
            assert!(!result.html.contains("src="), "{src} -> {}", result.html);
        }
    }

    #[test]
    fn srcset_and_picture_sources_are_removed() {
        let out = html(
            r#"<picture><source srcset="https://x.example/a.png"><img srcset="https://x.example/b.png 2x" src="data:image/png;base64,AAAA"></picture>"#,
        );
        assert!(!out.contains("srcset"), "{out}");
        assert!(!out.contains("x.example"), "{out}");
    }

    #[test]
    fn a_supplied_remote_source_attribute_cannot_smuggle_an_image() {
        let result = sanitize_html(
            r#"<img data-patra-src="https://track.example/p.gif" src="data:image/png;base64,AAAA">"#,
        );
        assert!(!result.html.contains("track.example"), "{}", result.html);
        assert!(!result.had_remote_content);
    }

    #[test]
    fn text_that_looks_like_an_image_tag_is_not_rewritten() {
        let result = sanitize_html(
            r#"<p>use &lt;img src="https://x.example/a.png"&gt; here</p><img alt="&lt;img src=&quot;https://x.example/a.png&quot;&gt;" src="data:image/png;base64,AAAA">"#,
        );
        assert!(!result.had_remote_content, "{}", result.html);
        assert!(!result.html.contains("data-patra-src"), "{}", result.html);
    }

    #[test]
    fn only_remote_images_are_rewritten_when_images_are_mixed() {
        let result = sanitize_html(
            r#"<img src="data:image/gif;base64,AAAA"><img alt="a" src="https://x.example/1.png" width="10"><img src="https://x.example/2.png">"#,
        );
        assert!(result.had_remote_content);
        assert_eq!(
            result.html.matches("data-patra-src=").count(),
            2,
            "{}",
            result.html
        );
        assert_eq!(
            result.html.matches(r#" src="data:image/gif"#).count(),
            1,
            "{}",
            result.html
        );
        assert_eq!(
            result.html.matches(" src=\"https").count(),
            0,
            "{}",
            result.html
        );
    }

    #[test]
    fn allowed_markup_survives() {
        let input = r#"<table><tbody><tr><th>h</th><td>cell <b>bold</b> <i>it</i></td></tr></tbody></table>
            <h1>t</h1><ul><li>one</li></ul><blockquote>q</blockquote><pre>a  b</pre><p>x<br>y</p>"#;
        let out = html(input);
        for kept in [
            "<table>",
            "<th>h</th>",
            "<b>bold</b>",
            "<h1>t</h1>",
            "<li>one</li>",
            "<blockquote>q</blockquote>",
            "<pre>a  b</pre>",
            "<br>",
        ] {
            assert!(out.contains(kept), "{kept} missing in {out}");
        }
    }

    #[test]
    fn comments_are_removed() {
        assert_eq!(html("<p>a</p><!-- secret --><p>b</p>"), "<p>a</p><p>b</p>");
    }

    #[test]
    fn broken_and_nested_markup_never_panics_or_leaks() {
        for input in [
            "<p><b><i>unclosed",
            "<<script>script>alert(1)<</script>/script>",
            "<img src=\"https://x.example/a.png",
            "<img src=https://x.example/a.png onerror=alert(1)>",
            "<a href=\"https://x.example\" href=\"javascript:alert(1)\">x</a>",
            "<div><div><div><script>alert(1)</script></div></div>",
            "<img/src=\"https://x.example/a.png\"/onerror=alert(1)>",
            "<img\nsrc\n=\n\"https://x.example/a.png\">",
            "",
            "plain text only",
        ] {
            let result = sanitize_html(input);
            assert_inert(&result.html);
            assert!(
                !result.html.contains(" src=\"https"),
                "{input} -> {}",
                result.html
            );
        }
    }

    #[test]
    fn a_two_megabyte_document_is_handled() {
        let mut input = String::from("<html><body>");
        while input.len() < 2 * 1024 * 1024 {
            input.push_str(r#"<p>line <a href="https://x.example">link</a><img src="https://x.example/a.png"></p>"#);
        }
        let started = std::time::Instant::now();
        let result = sanitize_html(&input);
        assert!(result.had_remote_content);
        assert!(!result.html.contains(" src=\"https"));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(20),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn safe_inline_styles_survive_and_unsafe_ones_do_not() {
        let out = html(
            r#"<p style="color:#336699;background:url(http://track.example/a.png);font-size:14px;position:fixed">x</p>"#,
        );
        assert!(
            out.contains(r#"style="color:#336699;font-size:14px""#),
            "{out}"
        );
        assert!(!out.contains("track.example"), "{out}");
        assert!(!out.contains("position"), "{out}");
    }

    #[test]
    fn a_style_with_nothing_safe_left_is_removed() {
        let out = html(r#"<td style="background-image:url(http://track.example/a.png)">x</td>"#);
        assert!(!out.contains("style"), "{out}");
        assert!(!out.contains("track.example"), "{out}");
    }

    #[test]
    fn styles_work_on_any_element_and_cannot_break_out_of_the_attribute() {
        let out = html(
            r#"<span style='font-family:"a&quot; onmouseover=&quot;alert(1)", x'>t</span><table style="width:600px"><tr><td style="text-align:center">c</td></tr></table>"#,
        );
        assert_inert(&out);
        assert!(out.contains("width:600px"), "{out}");
        assert!(out.contains("text-align:center"), "{out}");
        assert!(!out.contains(r#" onmouseover="#), "{out}");
    }

    // ---- <style> blocks (KI-18) -------------------------------------------------------------

    #[test]
    fn a_style_block_is_kept_after_filtering_and_classes_and_ids_survive() {
        let out = html(
            r#"<style type="text/css" media="print">.big{color:#336699;font-size:20px;position:fixed}</style><p class="big" id="intro">hi</p>"#,
        );
        assert_eq!(
            out,
            r#"<style>.big{color:#336699;font-size:20px}</style><p class="big" id="intro">hi</p>"#
        );
    }

    #[test]
    fn style_blocks_inside_head_and_between_content_are_kept_in_place() {
        let out = html(
            "<html><head><style>p{color:red}</style></head><body><p>a</p><style>b{color:blue}</style><p>b</p></body></html>",
        );
        assert_eq!(
            out,
            "<style>p{color:red}</style><p>a</p><style>b{color:blue}</style><p>b</p>"
        );
    }

    #[test]
    fn media_queries_pseudo_classes_and_attribute_tests_work() {
        let out = html(
            "<style>a:hover{color:red}@media (max-width: 600px){.col{display:block;width:100%}}td:nth-child(2n+1){padding:0}a[href^=\"https://x\"]{color:blue}</style><p>x</p>",
        );
        assert!(out.contains("a:hover{color:red}"), "{out}");
        assert!(
            out.contains("@media (max-width:600px){.col{display:block;width:100%}}"),
            "{out}"
        );
        assert!(
            out.contains("td:nth-child(2n +1){padding:0}")
                || out.contains("td:nth-child(2n+1){padding:0}"),
            "{out}"
        );
        assert!(out.contains("a[href^=\"https://x\"]{color:blue}"), "{out}");
    }

    #[test]
    fn nothing_in_a_style_block_can_load_a_resource() {
        let out = html(
            r#"<style>@import url(https://track.example/a.css);@font-face{font-family:x;src:url(https://track.example/f.woff)}
            p{background-color:red;color:red}
            .a{background:url(https://track.example/a.png)}
            .b{color:url(https://track.example/b)}
            @keyframes k{from{color:red}}
            .c::before{color:red}</style><p>x</p>"#,
        );
        assert!(!out.contains("track.example"), "{out}");
        assert!(
            !out.contains("@import") && !out.contains("@font-face") && !out.contains("@keyframes"),
            "{out}"
        );
        assert!(out.contains("p{background-color:red;color:red}"), "{out}");
        assert!(!out.contains("::before"), "{out}");
    }

    #[test]
    fn a_style_block_with_nothing_safe_left_is_removed() {
        for css in [
            "@import url(x.css);",
            "p{position:fixed}",
            "",
            "   ",
            "p{",
            "}}{{",
        ] {
            let out = html(&format!("<style>{css}</style><p>x</p>"));
            assert_eq!(out, "<p>x</p>", "{css:?}");
        }
    }

    #[test]
    fn a_style_block_cannot_end_itself_to_smuggle_markup() {
        for css in [
            r#"a{font-family:"</style><script>alert(1)</script>"}"#,
            r#"a{font-family:"</style><img src=x onerror=alert(1)>"}"#,
            "</style><script>alert(1)</script><style>",
            r#"a[title="</style><img src=x onerror=alert(1)>"]{color:red}"#,
        ] {
            let out = html(&format!("<style>{css}</style><p>x</p>"));
            assert_inert(&out);
            // Whatever escaped the style block was sanitized as normal markup.
            assert!(
                !out.contains("onerror") && !out.contains(" src="),
                "{css} -> {out}"
            );
        }
    }

    #[test]
    fn known_mutation_xss_payloads_come_out_inert_and_stable() {
        for payload in [
            r#"<svg></p><style><a id="</style><img src=1 onerror=alert(1)>">"#,
            r#"<math><mtext><table><mglyph><style><!--</style><img title="--&gt;&lt;img src=1 onerror=alert(1)&gt;">"#,
            r#"<form><math><mtext></form><form><mglyph><style></math><img src onerror=alert(1)>"#,
            r#"<svg><style><img src=x onerror=alert(1)></style></svg>"#,
            r#"<math><style><img src=x onerror=alert(1)></style></math>"#,
            r#"<noscript><style></noscript><img src=x onerror=alert(1)>"#,
            r#"<style><style><img src=x onerror=alert(1)></style></style>"#,
            r#"<svg><desc><style><img src=x onerror=alert(1)></style></desc></svg>"#,
            r#"<STYLE>@import 'x';</STYLE><img src=x onerror=alert(1)>"#,
        ] {
            let out = html(payload);
            assert_inert(&out);
            assert!(
                !out.to_ascii_lowercase().contains("onerror"),
                "{payload} -> {out}"
            );
            // Sanitizing the result again must change nothing: it cannot mutate when re-parsed.
            assert_eq!(html(&out), out, "{payload} -> {out}");
        }
    }

    #[test]
    fn sanitizing_twice_gives_the_same_result() {
        for input in [
            "<p>plain</p>",
            r#"<a href="https://x.example">l</a><img src="data:image/png;base64,AAAA">"#,
            "<style>p{color:red}</style><p class=a>x</p>",
            "<table><tr><td style=\"color:red\">x</td></tr></table>",
            "<ul><li>a<li>b</ul><b>unclosed",
        ] {
            let once = html(input);
            assert_eq!(html(&once), once, "{input}");
        }
    }

    #[test]
    fn a_style_block_does_not_hide_a_remote_image_or_confuse_the_image_scan() {
        let result = sanitize_html(
            r#"<style>/* <img src="https://x.example/a.png"> */ p{color:red}</style><img src="https://track.example/p.gif">"#,
        );
        assert!(result.had_remote_content);
        assert!(!result.html.contains(" src=\"https"), "{}", result.html);
        assert_eq!(
            result.html.matches("data-patra-src=").count(),
            1,
            "{}",
            result.html
        );
    }

    #[test]
    fn a_huge_style_block_is_dropped_and_a_normal_one_next_to_it_is_kept() {
        let big = format!("p{{color:red}}{}", "q{color:red}".repeat(6000));
        let out = html(&format!(
            "<style>{big}</style><style>b{{color:blue}}</style><p>x</p>"
        ));
        assert_eq!(out, "<style>b{color:blue}</style><p>x</p>");
    }

    #[test]
    fn a_large_document_with_styles_is_handled() {
        let mut input = String::from("<style>p{color:red}.a{font-size:12px}</style>");
        while input.len() < 2 * 1024 * 1024 {
            input.push_str(r#"<p class="a">line <a href="https://x.example">link</a></p>"#);
        }
        let started = std::time::Instant::now();
        let result = sanitize_html(&input);
        assert!(result.html.starts_with("<style>p{color:red}"));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(30),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn the_style_tag_scanner_handles_case_attributes_and_unclosed_blocks() {
        assert_eq!(
            filter_style_blocks("<STYLE media=\"x\">p{color:red}</STYLE>"),
            "<style>p{color:red}</style>"
        );
        assert_eq!(
            filter_style_blocks("a<style>p{color:red}</style>b"),
            "a<style>p{color:red}</style>b"
        );
        assert_eq!(filter_style_blocks("a<style>p{color:red}"), "a");
        assert_eq!(
            filter_style_blocks("<p>x</p><styled>y</styled>"),
            "<p>x</p><styled>y</styled>"
        );
        assert!(is_style_start_tag("<style>") && is_style_start_tag("<STYLE a=\"1\">"));
        assert!(!is_style_start_tag("<styles>") && !is_style_start_tag("</style>"));
    }

    #[test]
    fn the_tag_scanner_handles_quotes_and_unterminated_tags() {
        assert_eq!(
            tag_end(r#"<a title="a>b">rest"#),
            r#"<a title="a>b">"#.len()
        );
        assert_eq!(tag_end("<p"), 2);
        assert_eq!(mark_images("a < b"), ("a < b".to_string(), false));
    }
}
