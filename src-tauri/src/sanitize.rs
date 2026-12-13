//! Sanitizing HTML mail before it is stored or shown.
//!
//! Mail HTML is hostile input. This module turns it into markup that is safe to put in a
//! sandboxed iframe: no scripts, no frames, no forms, no network requests on its own.
//!
//! Two stages:
//! 1. `ammonia` (an allow-list sanitizer built on html5ever) removes everything not allowed.
//! 2. `mark_remote_images` renames the `src` of remote images to `data-patra-src`, so the page
//!    can show them only when the user asks (see `docs/plans/phase-3-message-view.md`, 5b).
//!
//! Stage 2 scans ammonia's output instead of parsing again. That is sound because ammonia's
//! serializer always writes attributes as `name="value"` with `"` escaped, and escapes `<` and
//! `>` in text, so a raw `<` in the output always starts a tag.

use std::collections::HashSet;

use ammonia::{Builder, UrlRelative};

use crate::sanitize_css;

/// The attribute that carries the URL of a blocked remote image.
pub const REMOTE_SRC_ATTRIBUTE: &str = "data-patra-src";

/// Elements removed together with everything inside them.
const DROP_WITH_CONTENT: [&str; 9] = [
    "script", "style", "iframe", "object", "embed", "form", "noscript", "template", "title",
];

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
    let clean = builder().clean(untrusted).to_string();
    let (html, had_remote_content) = mark_remote_images(&clean);
    Sanitized {
        html,
        had_remote_content,
    }
}

fn builder() -> Builder<'static> {
    let mut builder = Builder::default();
    builder
        .clean_content_tags(HashSet::from(DROP_WITH_CONTENT))
        .url_schemes(HashSet::from(["http", "https", "mailto", "data"]))
        .url_relative(UrlRelative::Deny)
        .link_rel(Some("noopener noreferrer"))
        .strip_comments(true)
        .add_generic_attributes(["style"])
        .attribute_filter(|element, attribute, value| match (element, attribute) {
            ("a", "href") => allowed_link(value).then(|| value.into()),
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

/// Image sources: raster `data:` images and `http(s)` URLs (blocked later by stage 2).
fn allowed_image_source(url: &str) -> bool {
    let url = url.trim_start().to_ascii_lowercase();
    is_remote_url(&url) || is_inline_image(&url)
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

/// Renames `src` to `data-patra-src` on every `<img>` whose source is a remote URL.
/// Returns the new markup and whether anything was renamed.
fn mark_remote_images(sanitized: &str) -> (String, bool) {
    let mut out = String::with_capacity(sanitized.len());
    let mut found = false;
    let mut rest = sanitized;

    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        let tag_and_after = &rest[start..];
        let end = tag_end(tag_and_after);
        let tag = &tag_and_after[..end];
        match rewrite_image_tag(tag) {
            Some(rewritten) => {
                found = true;
                out.push_str(&rewritten);
            }
            None => out.push_str(tag),
        }
        rest = &tag_and_after[end..];
    }
    out.push_str(rest);
    (out, found)
}

/// Byte length of the tag that starts at the beginning of `text` (which begins with `<`).
/// A `>` inside a quoted attribute value does not end the tag. An unterminated tag runs to
/// the end of the text.
fn tag_end(text: &str) -> usize {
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

/// Rewrites one tag if it is an `<img>` with a remote `src`. Returns `None` to keep the tag.
fn rewrite_image_tag(tag: &str) -> Option<String> {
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
        let is_remote_source = name.eq_ignore_ascii_case("src")
            && is_remote_url(value.trim_start().to_ascii_lowercase().as_str());
        if is_remote_source {
            rewritten.push_str(REMOTE_SRC_ATTRIBUTE);
            changed = true;
        } else {
            rewritten.push_str(name);
        }
        rewritten.push_str("=\"");
        rewritten.push_str(value);
        let after_value = &after_equals[value_end..];
        remaining = after_value;
        if let Some(after_quote) = after_value.strip_prefix('"') {
            rewritten.push('"');
            remaining = after_quote;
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
            "<style",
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
    fn style_blocks_and_titles_are_removed_with_their_content() {
        let out = html("<title>Secret title</title><style>p{color:red}</style><p>body</p>");
        assert_eq!(out, "<p>body</p>");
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

    #[test]
    fn other_image_sources_are_removed() {
        for src in [
            "data:image/svg+xml;base64,AAAA",
            "data:text/html;base64,AAAA",
            "cid:logo@mail",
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

    #[test]
    fn the_tag_scanner_handles_quotes_and_unterminated_tags() {
        assert_eq!(
            tag_end(r#"<a title="a>b">rest"#),
            r#"<a title="a>b">"#.len()
        );
        assert_eq!(tag_end("<p"), 2);
        assert_eq!(mark_remote_images("a < b"), ("a < b".to_string(), false));
    }
}
