//! Filtering the CSS of mail HTML: `style` attributes ([`filter_style`]) and `<style>` blocks
//! ([`filter_stylesheet`]).
//!
//! Only a small allow-list of properties with simple values survives (plan section 5a). The
//! input is tokenized by `cssparser`, never split by hand, so `url(a;b)`, comments, escapes
//! like `u\72l(` and unterminated strings cannot slip through: every token of a value must be
//! one the property accepts, otherwise the whole declaration is dropped.
//!
//! Nothing here can load a resource: `url()`, `image-set()`, `@import`, `var()`, `calc()` and
//! every other function except the color functions are rejected.

use cssparser::{
    BasicParseErrorKind, Delimiter, ParseError, ParseErrorKind, Parser, Token,
    serialize_identifier, serialize_string,
};

/// A `style` attribute longer than this is dropped whole. Real mail is far below it.
const MAX_STYLE_LENGTH: usize = 8 * 1024;
/// At most this many tokens in one value (`font-family` lists are the longest real case).
const MAX_VALUE_TOKENS: usize = 32;
/// Longest accepted identifier or quoted string.
const MAX_WORD_LENGTH: usize = 100;
/// Numbers beyond this (in any unit) are dropped. Stops absurd sizes and offsets.
const MAX_NUMBER: f32 = 2000.0;

const LENGTH_UNITS: [&str; 10] = ["px", "em", "rem", "pt", "pc", "cm", "mm", "in", "ex", "ch"];
const ANGLE_UNITS: [&str; 4] = ["deg", "rad", "turn", "grad"];
const COLOR_FUNCTIONS: [&str; 4] = ["rgb", "rgba", "hsl", "hsla"];

const DISPLAY: [&str; 12] = [
    "block",
    "inline",
    "inline-block",
    "table",
    "table-row",
    "table-cell",
    "table-header-group",
    "table-row-group",
    "table-footer-group",
    "table-column",
    "table-column-group",
    "none",
];
const TEXT_ALIGN: [&str; 6] = ["left", "right", "center", "justify", "start", "end"];
const TEXT_DECORATION: [&str; 4] = ["none", "underline", "line-through", "overline"];
const FONT_STYLE: [&str; 3] = ["normal", "italic", "oblique"];
const FONT_WEIGHT: [&str; 4] = ["normal", "bold", "bolder", "lighter"];
const WHITE_SPACE: [&str; 5] = ["normal", "nowrap", "pre", "pre-wrap", "pre-line"];
const VERTICAL_ALIGN: [&str; 8] = [
    "baseline",
    "top",
    "middle",
    "bottom",
    "text-top",
    "text-bottom",
    "sub",
    "super",
];

/// Which values a property accepts.
#[derive(Clone, Copy)]
enum Rule {
    /// A color: keyword, `#hex`, or `rgb()/rgba()/hsl()/hsla()`.
    Color,
    /// One to four lengths, percentages, numbers or keywords (`auto`, `inherit`, ...).
    Lengths,
    /// A border shorthand: lengths, keywords and colors in any order.
    Border,
    /// Font names: identifiers and quoted strings separated by commas.
    FontFamily,
    /// Only the listed keywords.
    Words(&'static [&'static str]),
    /// The listed keywords, or a number (`font-weight: 700`) or a length.
    WordsOrNumbers(&'static [&'static str]),
}

const BORDER_PROPERTIES: [&str; 20] = [
    "border",
    "border-top",
    "border-right",
    "border-bottom",
    "border-left",
    "border-width",
    "border-style",
    "border-color",
    "border-top-width",
    "border-right-width",
    "border-bottom-width",
    "border-left-width",
    "border-top-style",
    "border-right-style",
    "border-bottom-style",
    "border-left-style",
    "border-top-color",
    "border-right-color",
    "border-bottom-color",
    "border-left-color",
];

/// The rule for a lower-case property name, or `None` when the property is not allowed.
fn rule_for(property: &str) -> Option<Rule> {
    Some(match property {
        "color" | "background-color" => Rule::Color,
        "font-size" | "line-height" | "letter-spacing" | "margin" | "margin-top"
        | "margin-right" | "margin-bottom" | "margin-left" | "padding" | "padding-top"
        | "padding-right" | "padding-bottom" | "padding-left" | "width" | "max-width"
        | "height" | "min-height" => Rule::Lengths,
        "font-family" => Rule::FontFamily,
        "text-align" => Rule::Words(&TEXT_ALIGN),
        "text-decoration" => Rule::Words(&TEXT_DECORATION),
        "font-style" => Rule::Words(&FONT_STYLE),
        "font-weight" => Rule::WordsOrNumbers(&FONT_WEIGHT),
        "white-space" => Rule::Words(&WHITE_SPACE),
        "vertical-align" => Rule::WordsOrNumbers(&VERTICAL_ALIGN),
        "display" => Rule::Words(&DISPLAY),
        _ if BORDER_PROPERTIES.contains(&property) => Rule::Border,
        _ => return None,
    })
}

type Failure = ParseError<()>;

/// Filters one `style` attribute value. Returns the safe declarations, or `None` when nothing
/// is left (the attribute is then removed).
pub fn filter_style(style: &str) -> Option<String> {
    if style.len() > MAX_STYLE_LENGTH {
        return None;
    }
    let mut parser = Parser::new(style);
    let mut kept: Vec<String> = Vec::new();
    while !parser.is_exhausted() {
        // `parse_until_after` always moves past the next `;`, so a bad declaration is skipped
        // and the loop always makes progress.
        let declaration = parser.parse_until_after(Delimiter::Semicolon, parse_declaration);
        if let Ok(Some(declaration)) = declaration {
            kept.push(declaration);
        }
    }
    (!kept.is_empty()).then(|| kept.join(";"))
}

fn parse_declaration<'i>(parser: &mut Parser<'i>) -> Result<Option<String>, Failure> {
    let property = parser.expect_ident()?.to_ascii_lowercase();
    parser.expect_colon()?;
    let Some(rule) = rule_for(&property) else {
        return Ok(None);
    };
    let value = parse_value(parser, rule)?;
    Ok((!value.is_empty()).then(|| format!("{property}:{value}")))
}

/// A value this module does not accept. The caller drops the declaration.
fn rejected() -> Failure {
    ParseError {
        kind: ParseErrorKind::Custom(()),
    }
}

fn parse_value<'i>(parser: &mut Parser<'i>, rule: Rule) -> Result<String, Failure> {
    let mut out = String::new();
    let mut tokens = 0;
    let mut done = false;
    loop {
        let token = match parser.next() {
            Ok(token) => token.clone(),
            Err(e) if e.kind == BasicParseErrorKind::EndOfInput => break,
            Err(e) => return Err(e.into()),
        };
        if done {
            // Nothing may follow `!important`.
            return Err(rejected());
        }
        tokens += 1;
        if tokens > MAX_VALUE_TOKENS {
            return Err(rejected());
        }
        if token == Token::Delim('!') {
            parser.expect_ident_matching("important")?;
            done = true;
            continue;
        }
        if token == Token::Comma {
            if !matches!(rule, Rule::FontFamily) || out.is_empty() {
                return Err(rejected());
            }
            out.push(',');
            continue;
        }
        let text = accept(parser, &token, rule)?;
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&text);
    }
    if out.is_empty() || out.ends_with(',') {
        return Err(rejected());
    }
    Ok(out)
}

/// Checks one token against the rule and returns its safe text.
fn accept<'i>(parser: &mut Parser<'i>, token: &Token<'i>, rule: Rule) -> Result<String, Failure> {
    match (rule, token) {
        (Rule::Color | Rule::Border, Token::Hash(hex) | Token::IDHash(hex))
            if is_hex_color(hex) =>
        {
            Ok(format!("#{hex}"))
        }
        (Rule::Color | Rule::Border, Token::Function(name))
            if COLOR_FUNCTIONS.iter().any(|f| name.eq_ignore_ascii_case(f)) =>
        {
            let name = name.to_ascii_lowercase();
            let inner = parser.parse_nested_block(parse_color_arguments)?;
            Ok(format!("{name}({inner})"))
        }
        (Rule::Color | Rule::Lengths | Rule::Border, Token::Ident(word)) if is_plain_word(word) => {
            Ok(word.to_ascii_lowercase())
        }
        (Rule::Words(words) | Rule::WordsOrNumbers(words), Token::Ident(word))
            if words.iter().any(|w| word.eq_ignore_ascii_case(w)) =>
        {
            Ok(word.to_ascii_lowercase())
        }
        (Rule::FontFamily, Token::Ident(word)) if is_plain_word(word) => {
            let mut out = String::new();
            serialize_identifier(word, &mut out).map_err(|_| rejected())?;
            Ok(out)
        }
        (Rule::FontFamily, Token::QuotedString(name)) if name.len() <= MAX_WORD_LENGTH => {
            let mut out = String::new();
            serialize_string(name, &mut out).map_err(|_| rejected())?;
            Ok(out)
        }
        (Rule::Lengths | Rule::Border | Rule::WordsOrNumbers(_), Token::Number { value, .. })
            if value.abs() <= MAX_NUMBER =>
        {
            Ok(number(*value))
        }
        (
            Rule::Lengths | Rule::Border | Rule::WordsOrNumbers(_),
            Token::Percentage { unit_value, .. },
        ) if (unit_value * 100.0).abs() <= MAX_NUMBER => {
            Ok(format!("{}%", number(unit_value * 100.0)))
        }
        (
            Rule::Lengths | Rule::Border | Rule::WordsOrNumbers(_),
            Token::Dimension { value, unit, .. },
        ) if value.abs() <= MAX_NUMBER
            && LENGTH_UNITS.iter().any(|u| unit.eq_ignore_ascii_case(u)) =>
        {
            Ok(format!("{}{}", number(*value), unit.to_ascii_lowercase()))
        }
        _ => Err(rejected()),
    }
}

/// The arguments of `rgb()`, `hsl()` and friends: numbers, percentages, angles, commas, `/`.
fn parse_color_arguments<'i>(parser: &mut Parser<'i>) -> Result<String, Failure> {
    let mut out = String::new();
    let mut count = 0;
    loop {
        let token = match parser.next() {
            Ok(token) => token.clone(),
            Err(e) if e.kind == BasicParseErrorKind::EndOfInput => break,
            Err(e) => return Err(e.into()),
        };
        count += 1;
        if count > 8 {
            return Err(rejected());
        }
        match token {
            Token::Comma => out.push(','),
            Token::Delim('/') => out.push_str(" /"),
            Token::Number { value, .. } if value.abs() <= MAX_NUMBER => {
                push_word(&mut out, &number(value))
            }
            Token::Percentage { unit_value, .. } if (unit_value * 100.0).abs() <= MAX_NUMBER => {
                push_word(&mut out, &format!("{}%", number(unit_value * 100.0)));
            }
            Token::Dimension {
                value, ref unit, ..
            } if value.abs() <= MAX_NUMBER
                && ANGLE_UNITS.iter().any(|u| unit.eq_ignore_ascii_case(u)) =>
            {
                push_word(
                    &mut out,
                    &format!("{}{}", number(value), unit.to_ascii_lowercase()),
                );
            }
            Token::Ident(ref word) if word.eq_ignore_ascii_case("none") => {
                push_word(&mut out, "none")
            }
            _ => return Err(rejected()),
        }
    }
    if out.is_empty() {
        return Err(rejected());
    }
    Ok(out)
}

fn push_word(out: &mut String, word: &str) {
    if !out.is_empty() {
        out.push(' ');
    }
    out.push_str(word);
}

/// A plain keyword: letters, digits and `-`, not too long. Never anything that could start a
/// function, a URL or a custom property.
fn is_plain_word(word: &str) -> bool {
    !word.is_empty()
        && word.len() <= MAX_WORD_LENGTH
        && !word.starts_with("--")
        && word.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

fn is_hex_color(hex: &str) -> bool {
    matches!(hex.len(), 3 | 4 | 6 | 8) && hex.chars().all(|c| c.is_ascii_hexdigit())
}

/// Formats a number without a trailing `.0` and without exponent notation.
fn number(value: f32) -> String {
    let text = format!("{value:.3}");
    text.trim_end_matches('0').trim_end_matches('.').to_string()
}

// ---- <style> blocks ---------------------------------------------------------------------------

/// A `<style>` block longer than this is dropped whole.
const MAX_STYLESHEET_LENGTH: usize = 64 * 1024;
/// Most rules kept from one block, counting rules inside `@media`.
const MAX_RULES: usize = 500;
/// Longest selector list kept.
const MAX_SELECTOR_LENGTH: usize = 500;
/// How deep `:not(...)` may nest.
const MAX_SELECTOR_DEPTH: usize = 3;

const PSEUDO_CLASSES: [&str; 11] = [
    "hover",
    "active",
    "focus",
    "link",
    "first-child",
    "last-child",
    "only-child",
    "first-of-type",
    "last-of-type",
    "empty",
    "root",
];
const PSEUDO_FUNCTIONS: [&str; 5] = [
    "not",
    "nth-child",
    "nth-last-child",
    "nth-of-type",
    "nth-last-of-type",
];
/// Units accepted in a media query besides the length units.
const MEDIA_UNITS: [&str; 2] = ["dpi", "dppx"];

/// Filters the text of one `<style>` block. Returns the safe rules, or `None` when none are left
/// (the whole element is then removed).
///
/// Kept: rules whose selector uses only types, classes, ids, attribute tests, the combinators
/// ` `, `>`, `+`, `~`, and a short list of pseudo-classes; declarations through the same
/// allow-list as [`filter_style`]; and `@media` blocks of such rules. Dropped: every other
/// at-rule (`@import`, `@font-face`, `@keyframes`, `@charset`, `@supports`, ...), pseudo-elements,
/// and any rule that would put a `<` in the output.
///
/// The output is rebuilt from tokens. It never contains `<`, so it cannot end the `<style>`
/// element it is placed in.
pub fn filter_stylesheet(css: &str) -> Option<String> {
    if css.len() > MAX_STYLESHEET_LENGTH {
        return None;
    }
    let mut parser = Parser::new(css);
    let mut rules = Vec::new();
    parse_rules(&mut parser, false, &mut rules);
    (!rules.is_empty()).then(|| rules.join("\n"))
}

/// Reads rules until the end of the input (or block) and appends the safe ones to `out`.
fn parse_rules(parser: &mut Parser<'_>, in_media: bool, out: &mut Vec<String>) {
    while out.len() < MAX_RULES {
        let before = parser.state();
        let token = match parser.next() {
            Ok(token) => token.clone(),
            Err(_) => return,
        };
        match token {
            Token::CDO | Token::CDC | Token::Semicolon => {}
            Token::AtKeyword(name) if name.eq_ignore_ascii_case("media") && !in_media => {
                if let Some(rule) = parse_media_rule(parser) {
                    out.push(rule);
                }
            }
            Token::AtKeyword(_) => skip_at_rule(parser),
            _ => {
                parser.reset(&before);
                if let Some(rule) = parse_qualified_rule(parser) {
                    out.push(rule);
                }
            }
        }
    }
}

/// Skips an at-rule: up to its `;`, or through its `{...}` block.
fn skip_at_rule(parser: &mut Parser<'_>) {
    let _ = parser.parse_until_after(Delimiter::Semicolon | Delimiter::CurlyBracketBlock, |_| {
        Ok::<(), Failure>(())
    });
}

/// Reads `@media <query> { rules }` (the `@media` is already consumed).
fn parse_media_rule(parser: &mut Parser<'_>) -> Option<String> {
    let query = parser
        .parse_until_before(Delimiter::CurlyBracketBlock, parse_media_query)
        .ok();
    parser.expect_curly_bracket_block().ok()?;
    let mut inner = Vec::new();
    let nested = parser.parse_nested_block(|block| {
        if query.is_some() {
            parse_rules(block, true, &mut inner);
        }
        // `parse_nested_block` fails when input is left over (the rule limit was reached).
        while block.next_including_whitespace().is_ok() {}
        Ok::<(), Failure>(())
    });
    if nested.is_err() || inner.is_empty() {
        return None;
    }
    Some(format!("@media {}{{{}}}", query?, inner.join("\n")))
}

/// Reads `selectors { declarations }`. The block is always consumed, so a bad rule is skipped
/// and reading continues after it.
fn parse_qualified_rule(parser: &mut Parser<'_>) -> Option<String> {
    let selectors = parser
        .parse_until_before(Delimiter::CurlyBracketBlock, |p| parse_selectors(p, 0))
        .ok();
    parser.expect_curly_bracket_block().ok()?;
    let declarations = parser
        .parse_nested_block(parse_declaration_block)
        .ok()
        .filter(|d| !d.is_empty());
    let rule = format!("{}{{{}}}", selectors?, declarations?);
    // A `<` could end the `<style>` element. Real CSS has none outside strings.
    (!rule.contains('<')).then_some(rule)
}

fn parse_declaration_block<'i>(parser: &mut Parser<'i>) -> Result<String, Failure> {
    let mut kept = Vec::new();
    while !parser.is_exhausted() {
        // Always moves past the next `;`, so a bad declaration is skipped and this terminates.
        if let Ok(Some(declaration)) =
            parser.parse_until_after(Delimiter::Semicolon, parse_declaration)
        {
            kept.push(declaration);
        }
    }
    Ok(kept.join(";"))
}

/// A comma-separated selector list made only of allowed tokens.
fn parse_selectors<'i>(parser: &mut Parser<'i>, depth: usize) -> Result<String, Failure> {
    let mut out = String::new();
    loop {
        let token = match parser.next_including_whitespace() {
            Ok(token) => token.clone(),
            Err(e) if e.kind == BasicParseErrorKind::EndOfInput => break,
            Err(e) => return Err(e.into()),
        };
        match token {
            Token::WhiteSpace(_) => push_space(&mut out),
            Token::Ident(word) if is_name(&word) => {
                serialize_identifier(&word, &mut out).map_err(|_| rejected())?;
            }
            Token::Hash(_) | Token::IDHash(_) => out.push_str(&token_text(&token)),
            Token::Delim(c @ ('.' | '*' | '>' | '+' | '~')) => out.push(c),
            Token::Comma => push_comma(&mut out),
            Token::Colon => out.push_str(&parse_pseudo_class(parser, depth)?),
            Token::SquareBracketBlock => {
                let test = parser.parse_nested_block(parse_attribute_test)?;
                out.push_str(&format!("[{test}]"));
            }
            _ => return Err(rejected()),
        }
        if out.len() > MAX_SELECTOR_LENGTH {
            return Err(rejected());
        }
    }
    let out = out.trim().to_string();
    if out.is_empty() || out.ends_with(',') || out.starts_with(',') {
        return Err(rejected());
    }
    Ok(out)
}

/// What follows a `:` in a selector. Only the listed pseudo-classes; never `::pseudo-elements`.
fn parse_pseudo_class<'i>(parser: &mut Parser<'i>, depth: usize) -> Result<String, Failure> {
    let token = parser.next_including_whitespace()?.clone();
    match token {
        Token::Ident(name) if PSEUDO_CLASSES.iter().any(|p| name.eq_ignore_ascii_case(p)) => {
            Ok(format!(":{}", name.to_ascii_lowercase()))
        }
        Token::Function(name)
            if PSEUDO_FUNCTIONS
                .iter()
                .any(|f| name.eq_ignore_ascii_case(f)) =>
        {
            let name = name.to_ascii_lowercase();
            let inner = if name == "not" {
                if depth >= MAX_SELECTOR_DEPTH {
                    return Err(rejected());
                }
                parser.parse_nested_block(|p| parse_selectors(p, depth + 1))?
            } else {
                parser.parse_nested_block(parse_nth)?
            };
            Ok(format!(":{name}({inner})"))
        }
        _ => Err(rejected()),
    }
}

/// The argument of `:nth-child(...)` and friends: `odd`, `even`, `2n+1`, `3`, `-n+2`.
fn parse_nth<'i>(parser: &mut Parser<'i>) -> Result<String, Failure> {
    let mut parts: Vec<String> = Vec::new();
    loop {
        let token = match parser.next() {
            Ok(token) => token.clone(),
            Err(e) if e.kind == BasicParseErrorKind::EndOfInput => break,
            Err(e) => return Err(e.into()),
        };
        match token {
            Token::Number { .. } | Token::Dimension { .. } | Token::Delim('+' | '-') => {}
            Token::Ident(ref word) if is_name(word) => {}
            _ => return Err(rejected()),
        }
        parts.push(token_text(&token));
        if parts.len() > 6 {
            return Err(rejected());
        }
    }
    if parts.is_empty() {
        return Err(rejected());
    }
    Ok(parts.join(" "))
}

/// The inside of `[...]`: `attr`, `attr=value`, `attr^="value"`, and so on.
fn parse_attribute_test<'i>(parser: &mut Parser<'i>) -> Result<String, Failure> {
    let mut out = String::new();
    let mut count = 0;
    loop {
        let token = match parser.next() {
            Ok(token) => token.clone(),
            Err(e) if e.kind == BasicParseErrorKind::EndOfInput => break,
            Err(e) => return Err(e.into()),
        };
        count += 1;
        match token {
            Token::Ident(ref word) if is_name(word) => {}
            Token::QuotedString(ref text) if text.len() <= MAX_WORD_LENGTH => {}
            Token::Delim('=')
            | Token::IncludeMatch
            | Token::DashMatch
            | Token::PrefixMatch
            | Token::SuffixMatch
            | Token::SubstringMatch => {}
            _ => return Err(rejected()),
        }
        out.push_str(&token_text(&token));
        if count > 3 {
            return Err(rejected());
        }
    }
    if out.is_empty() {
        return Err(rejected());
    }
    Ok(out)
}

/// A media query list: `screen`, `(max-width: 600px)`, `screen and (min-width: 480px), print`.
fn parse_media_query<'i>(parser: &mut Parser<'i>) -> Result<String, Failure> {
    let mut out = String::new();
    loop {
        let token = match parser.next_including_whitespace() {
            Ok(token) => token.clone(),
            Err(e) if e.kind == BasicParseErrorKind::EndOfInput => break,
            Err(e) => return Err(e.into()),
        };
        match token {
            Token::WhiteSpace(_) => push_space(&mut out),
            Token::Ident(word) if is_name(&word) => out.push_str(&word.to_ascii_lowercase()),
            Token::Comma => push_comma(&mut out),
            Token::ParenthesisBlock => {
                let feature = parser.parse_nested_block(parse_media_feature)?;
                out.push_str(&format!("({feature})"));
            }
            _ => return Err(rejected()),
        }
        if out.len() > MAX_SELECTOR_LENGTH {
            return Err(rejected());
        }
    }
    let out = out.trim().to_string();
    if out.is_empty() || out.ends_with(',') || out.starts_with(',') {
        return Err(rejected());
    }
    Ok(out)
}

/// The inside of a media feature: `min-width: 480px`, `orientation: portrait`, `color`.
fn parse_media_feature<'i>(parser: &mut Parser<'i>) -> Result<String, Failure> {
    let mut out = String::new();
    let mut count = 0;
    loop {
        let token = match parser.next() {
            Ok(token) => token.clone(),
            Err(e) if e.kind == BasicParseErrorKind::EndOfInput => break,
            Err(e) => return Err(e.into()),
        };
        count += 1;
        if count > 6 {
            return Err(rejected());
        }
        match token {
            Token::Colon => out.push(':'),
            Token::Delim('/') => out.push('/'),
            Token::Ident(ref word) if is_name(word) => {
                push_spaced(&mut out, &word.to_ascii_lowercase());
            }
            Token::Number { value, .. } if value.abs() <= MAX_NUMBER => {
                push_spaced(&mut out, &number(value));
            }
            Token::Dimension {
                value, ref unit, ..
            } if value.abs() <= MAX_NUMBER
                && (LENGTH_UNITS.iter().chain(&MEDIA_UNITS))
                    .any(|u| unit.eq_ignore_ascii_case(u)) =>
            {
                push_spaced(
                    &mut out,
                    &format!("{}{}", number(value), unit.to_ascii_lowercase()),
                );
            }
            _ => return Err(rejected()),
        }
    }
    if out.is_empty() {
        return Err(rejected());
    }
    Ok(out)
}

/// One space between parts: none at the start, none doubled, none after a comma.
fn push_space(out: &mut String) {
    if !out.is_empty() && !out.ends_with([' ', ',']) {
        out.push(' ');
    }
}

/// A comma with no space before it (a space after it is not kept either).
fn push_comma(out: &mut String) {
    while out.ends_with(' ') {
        out.pop();
    }
    out.push(',');
}

/// An identifier of reasonable length. Unlike [`is_plain_word`] this allows `_` and non-ASCII
/// letters, which class names use; `serialize_identifier` escapes it on output.
fn is_name(word: &str) -> bool {
    !word.is_empty() && word.len() <= MAX_WORD_LENGTH
}

/// Appends `word`, separated from the previous word by a space unless a `:` or `/` precedes it.
fn push_spaced(out: &mut String, word: &str) {
    if !out.is_empty() && !out.ends_with([':', '/']) {
        out.push(' ');
    }
    out.push_str(word);
}

/// The CSS text of one token, with identifiers and strings escaped by `cssparser`.
fn token_text(token: &Token<'_>) -> String {
    use cssparser::ToCss;
    token.to_css_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kept(style: &str) -> String {
        filter_style(style).unwrap_or_default()
    }

    #[test]
    fn allowed_properties_are_kept_and_normalized() {
        assert_eq!(kept("color: red"), "color:red");
        assert_eq!(
            kept("COLOR:#FF0000 ; Background-Color : #abc"),
            "color:#FF0000;background-color:#abc"
        );
        assert_eq!(
            kept("font-size:14px;line-height:1.5;letter-spacing:.5px"),
            "font-size:14px;line-height:1.5;letter-spacing:0.5px"
        );
        assert_eq!(kept("margin:0 auto 10px 0"), "margin:0 auto 10px 0");
        assert_eq!(kept("padding:5%"), "padding:5%");
        assert_eq!(kept("border:1px solid #ccc"), "border:1px solid #ccc");
        assert_eq!(
            kept("border-bottom:2px dashed rgb(1,2,3)"),
            "border-bottom:2px dashed rgb(1, 2, 3)"
        );
        assert_eq!(
            kept("text-align:center;text-decoration:underline"),
            "text-align:center;text-decoration:underline"
        );
        assert_eq!(
            kept("font-weight:700;font-style:italic"),
            "font-weight:700;font-style:italic"
        );
        assert_eq!(
            kept("white-space:nowrap;vertical-align:top;display:inline-block"),
            "white-space:nowrap;vertical-align:top;display:inline-block"
        );
        assert_eq!(
            kept("width:600px;max-width:100%;height:20px;min-height:10px"),
            "width:600px;max-width:100%;height:20px;min-height:10px"
        );
    }

    #[test]
    fn color_functions_are_kept() {
        assert_eq!(kept("color:rgb(255,0,0)"), "color:rgb(255, 0, 0)");
        assert_eq!(kept("color:RGBA(0 0 0 / 50%)"), "color:rgba(0 0 0 / 50%)");
        assert_eq!(
            kept("color:hsl(120deg,50%,50%)"),
            "color:hsl(120deg, 50%, 50%)"
        );
    }

    #[test]
    fn font_families_keep_names_and_quotes() {
        assert_eq!(
            kept("font-family: Arial, 'Helvetica Neue', sans-serif"),
            r#"font-family:Arial, "Helvetica Neue", sans-serif"#
        );
    }

    #[test]
    fn important_is_accepted_and_dropped() {
        assert_eq!(kept("color:red !important"), "color:red");
        assert_eq!(kept("color:red !important extra"), "");
    }

    #[test]
    fn any_url_is_rejected_however_it_is_written() {
        for style in [
            "background-color:url(http://x.example/a.png)",
            "color:url('http://x.example')",
            "border:1px solid url(http://x.example)",
            "background-color:URL(http://x.example)",
            "background-color:u\\72l(http://x.example)",
            "background-color:\\75rl(http://x.example)",
            "background-color:ur/**/l(http://x.example)",
            "background-color:url( http://x.example )",
            "background-color:image-set('a.png' 1x)",
            "color:-webkit-image-set(url(a.png) 1x)",
        ] {
            assert_eq!(kept(style), "", "{style}");
        }
    }

    #[test]
    fn a_rejected_declaration_does_not_remove_its_neighbours() {
        assert_eq!(
            kept("color:red;background-color:url(http://x.example);font-size:12px"),
            "color:red;font-size:12px"
        );
    }

    #[test]
    fn properties_outside_the_list_are_dropped() {
        for style in [
            "position:fixed",
            "position:absolute;top:0;left:0",
            "float:left",
            "z-index:9999",
            "content:'x'",
            "behavior:url(x.htc)",
            "-moz-binding:url(x.xml#a)",
            "filter:blur(5px)",
            "animation:spin 1s",
            "animation-name:spin",
            "transition:all 1s",
            "background:url(http://x.example/a.png)",
            "background:red",
            "background-image:url(http://x.example/a.png)",
            "list-style-image:url(http://x.example)",
            "cursor:url(http://x.example), auto",
            "border-image:url(http://x.example) 30",
            "border-radius:50%",
            "opacity:0",
            "visibility:hidden",
            "overflow:scroll",
            "--custom:red",
        ] {
            assert_eq!(kept(style), "", "{style}");
        }
    }

    #[test]
    fn display_is_limited_to_safe_values() {
        for value in ["flex", "grid", "contents", "list-item", "run-in"] {
            assert_eq!(kept(&format!("display:{value}")), "", "{value}");
        }
    }

    #[test]
    fn functions_other_than_color_functions_are_rejected() {
        for style in [
            "width:calc(100% - 10px)",
            "color:var(--x)",
            "width:min(10px,20px)",
            "color:expression(alert(1))",
            "font-size:attr(data-x)",
            "color:var(1)",
            "color:calc(1)",
            "color:url(1)",
            "color:rgb(var(--x),0,0)",
            "color:rgb(url(x),0,0)",
            "color:rgb(",
        ] {
            assert_eq!(kept(style), "", "{style}");
        }
    }

    #[test]
    fn script_like_values_are_rejected() {
        for style in [
            "color:javascript:alert(1)",
            "width:expression(alert(1))",
            "color:'red'",
            "margin:@import",
        ] {
            assert_eq!(kept(style), "", "{style}");
        }
    }

    #[test]
    fn huge_sizes_are_dropped() {
        assert_eq!(kept("width:2001px"), "");
        assert_eq!(kept("height:99999px"), "");
        assert_eq!(kept("margin-left:-5000px"), "");
        assert_eq!(kept("padding:1e10px"), "");
        assert_eq!(kept("width:2000px"), "width:2000px");
        assert_eq!(kept("width:300%"), "width:300%");
        assert_eq!(kept("width:3000%"), "");
    }

    #[test]
    fn units_outside_the_list_are_dropped() {
        for unit in ["vw", "vh", "dvh", "fr", "q", "cqw"] {
            assert_eq!(kept(&format!("width:10{unit}")), "", "{unit}");
        }
    }

    #[test]
    fn invalid_hex_colors_are_dropped() {
        for value in ["#12", "#12345", "#xyz", "#1234567", "#"] {
            assert_eq!(kept(&format!("color:{value}")), "", "{value}");
        }
    }

    #[test]
    fn malformed_input_is_skipped_without_panicking() {
        assert_eq!(kept(""), "");
        assert_eq!(kept(";;;"), "");
        assert_eq!(
            kept("color:red;;;font-size:12px;;"),
            "color:red;font-size:12px"
        );
        assert_eq!(kept("color"), "");
        assert_eq!(kept("color:"), "");
        assert_eq!(kept(":red"), "");
        assert_eq!(kept("color red"), "");
        // The end of the input closes a string (CSS syntax); the value is re-quoted safely.
        assert_eq!(
            kept("color:red;font-family:'unterminated"),
            r#"color:red;font-family:"unterminated""#
        );
        // A newline inside a string makes it a bad string, which is rejected. The tokenizer then
        // starts a new string at the second quote that runs to the end, as browsers do.
        assert_eq!(
            kept("color:red;font-family:'broken\nstring';font-size:12px"),
            "color:red"
        );
        assert_eq!(kept("color:red}font-size:12px"), "");
        assert_eq!(kept("color:red;{font-size:12px}"), "color:red");
        assert_eq!(kept("/* only a comment */"), "");
        assert_eq!(kept("color:/* c */red/* d */"), "color:red");
        assert_eq!(kept("font-family:,Arial"), "");
        assert_eq!(kept("font-family:Arial,"), "");
        assert_eq!(kept("color:red,blue"), "");
    }

    #[test]
    fn a_huge_value_or_attribute_is_dropped() {
        let long_word = "a".repeat(1_000_000);
        assert_eq!(kept(&format!("color:{long_word}")), "");
        assert_eq!(kept(&format!("font-family:'{long_word}'")), "");
        assert_eq!(
            kept(&format!("color:red;font-size:{}px", "9".repeat(1_000_000))),
            ""
        );
        let many = "color:red;".repeat(2000);
        assert_eq!(kept(&many), "");
        let tokens = format!("margin:{}", "1px ".repeat(40));
        assert_eq!(kept(&tokens), "");
    }

    #[test]
    fn quotes_and_semicolons_inside_a_string_stay_inside_it() {
        let out = kept(r#"font-family:"a\"b;c", x;color:red"#);
        assert_eq!(out, r#"font-family:"a\"b;c", x;color:red"#);
        assert!(!out.contains('<') && !out.contains('>'), "{out}");
    }

    // ---- <style> blocks ---------------------------------------------------------------------

    fn sheet(css: &str) -> String {
        filter_stylesheet(css).unwrap_or_default()
    }

    #[test]
    fn simple_rules_are_kept_and_normalized() {
        assert_eq!(sheet("p { color : red ; }"), "p{color:red}");
        assert_eq!(
            sheet("p{color:red}\n\nh1,h2{font-size:20px;margin:0}"),
            "p{color:red}\nh1,h2{font-size:20px;margin:0}"
        );
        assert_eq!(
            sheet("/* c */ p /* d */ { color: red /* e */ }"),
            "p{color:red}"
        );
        assert_eq!(sheet("P{COLOR:RED}"), "P{color:red}");
    }

    #[test]
    fn selectors_with_classes_ids_and_combinators_are_kept() {
        assert_eq!(sheet(".a{color:red}"), ".a{color:red}");
        assert_eq!(
            sheet("#main .a > li + li ~ p{color:red}"),
            "#main .a > li + li ~ p{color:red}"
        );
        assert_eq!(sheet("*{margin:0}"), "*{margin:0}");
        assert_eq!(sheet("a.b#c{color:red}"), "a.b#c{color:red}");
        assert_eq!(sheet("td,th{padding:0}"), "td,th{padding:0}");
        assert_eq!(
            sheet("body{background-color:#fff}"),
            "body{background-color:#fff}"
        );
    }

    #[test]
    fn allowed_pseudo_classes_and_functions_are_kept() {
        assert_eq!(sheet("a:hover{color:red}"), "a:hover{color:red}");
        assert_eq!(
            sheet("li:first-child{margin:0}"),
            "li:first-child{margin:0}"
        );
        assert_eq!(sheet("li:not(.x){margin:0}"), "li:not(.x){margin:0}");
        assert_eq!(
            sheet("tr:nth-child(odd){margin:0}"),
            "tr:nth-child(odd){margin:0}"
        );
        assert!(sheet("tr:nth-child(2n+1){margin:0}").starts_with("tr:nth-child(2n"));
        assert_eq!(
            sheet("a:not(:hover){color:red}"),
            "a:not(:hover){color:red}"
        );
    }

    #[test]
    fn attribute_tests_are_kept() {
        assert_eq!(sheet("a[href]{color:red}"), "a[href]{color:red}");
        assert_eq!(
            sheet("a[target=_blank]{color:red}"),
            "a[target=_blank]{color:red}"
        );
        assert_eq!(
            sheet(r#"a[href^="https://x.example"]{color:red}"#),
            r#"a[href^="https://x.example"]{color:red}"#
        );
        assert_eq!(
            sheet("td[align=center]{color:red}"),
            "td[align=center]{color:red}"
        );
    }

    #[test]
    fn class_and_attribute_names_may_contain_underscores_and_unicode() {
        assert_eq!(sheet(".btn_primary{color:red}"), ".btn_primary{color:red}");
        assert_eq!(
            sheet(".caf\u{e9}-\u{4e2d}{color:red}"),
            ".caf\u{e9}-\u{4e2d}{color:red}"
        );
        assert_eq!(sheet("#_x .a__b{color:red}"), "#_x .a__b{color:red}");
        assert_eq!(sheet("h1 , h2 ,h3{color:red}"), "h1,h2,h3{color:red}");
    }

    #[test]
    fn rejected_selectors_drop_only_their_own_rule() {
        for selector in [
            "p::before",
            "p::first-line",
            "a:visited",
            "p:has(img)",
            "p:is(a)",
            "p:lang(en)",
            "p:unknown",
            "p:",
            "@x",
            "p;q",
            "p!q",
            "p|q",
            ",p",
            "p,",
            "p[a=b c]",
            "p[a b c d e]",
        ] {
            let out = sheet(&format!("{selector}{{color:red}} b{{color:blue}}"));
            assert_eq!(out, "b{color:blue}", "{selector}");
        }
    }

    #[test]
    fn nesting_depth_and_length_of_selectors_are_limited() {
        assert_eq!(sheet("a:not(b:not(c:not(d:not(e)))){color:red}"), "");
        assert!(!sheet("a:not(b:not(c:not(d))){color:red}").is_empty());
        let long = format!("{}{{color:red}}", "a,".repeat(400) + "a");
        assert_eq!(sheet(&long), "");
    }

    #[test]
    fn media_blocks_keep_safe_rules_and_normalize_the_query() {
        assert_eq!(
            sheet("@media (max-width: 600px){p{color:red}}"),
            "@media (max-width:600px){p{color:red}}"
        );
        assert_eq!(
            sheet("@media screen and (min-width:480px) , print{.a{display:block}}"),
            "@media screen and (min-width:480px),print{.a{display:block}}"
        );
        assert_eq!(
            sheet("@MEDIA (min-width: 20em) and (max-width: 40em){a{color:red}b{position:fixed}}"),
            "@media (min-width:20em) and (max-width:40em){a{color:red}}"
        );
        assert_eq!(
            sheet("@media (orientation: portrait){p{color:red}}"),
            "@media (orientation:portrait){p{color:red}}"
        );
        assert_eq!(
            sheet("@media (-webkit-min-device-pixel-ratio: 2){p{color:red}}"),
            "@media (-webkit-min-device-pixel-ratio:2){p{color:red}}"
        );
        assert_eq!(
            sheet("@media (min-resolution: 192dpi){p{color:red}}"),
            "@media (min-resolution:192dpi){p{color:red}}"
        );
    }

    #[test]
    fn bad_media_blocks_and_nested_media_are_dropped() {
        for css in [
            "@media url(x){p{color:red}}",
            "@media (max-width: calc(1px + 2px)){p{color:red}}",
            "@media {p{color:red}}",
            "@media (max-width: 600px){}",
            "@media (max-width: 600px){p{position:fixed}}",
            "@media (max-width: 600px){@media print{p{color:red}}}",
            "@media (max-width: 600px)",
            "@media",
            "@media (a:b:c:d:e:f:g:h){p{color:red}}",
        ] {
            assert_eq!(sheet(css), "", "{css}");
        }
    }

    #[test]
    fn every_other_at_rule_is_dropped_with_its_block_and_reading_continues() {
        for at in [
            "@import url(https://x.example/a.css);",
            "@import 'a.css';",
            "@charset \"utf-8\";",
            "@namespace url(http://www.w3.org/1999/xhtml);",
            "@font-face{font-family:x;src:url(https://x.example/f.woff)}",
            "@keyframes k{from{color:red}to{color:blue}}",
            "@-webkit-keyframes k{from{color:red}}",
            "@supports (display:grid){p{color:red}}",
            "@page{margin:0}",
            "@viewport{width:device-width}",
            "@document url(x){p{color:red}}",
            "@unknown foo bar;",
        ] {
            let out = sheet(&format!("{at} p{{color:red}}"));
            assert_eq!(out, "p{color:red}", "{at}");
        }
    }

    #[test]
    fn nothing_that_loads_a_resource_survives() {
        for css in [
            "p{background:url(https://x.example/a.png)}",
            "p{background-image:url(https://x.example/a.png)}",
            "p{color:red;list-style:url(a.png)}",
            "p{cursor:url(a.cur),auto}",
            "p{border-image:url(a.png) 1}",
            "p{content:url(a.png)}",
            "p{color:u\\72l(https://x.example)}",
            "p{background:image-set('a.png' 1x)}",
            "p{behavior:url(x.htc)}",
            "p{-moz-binding:url(x.xml#a)}",
            "p{width:expression(alert(1))}",
        ] {
            let out = sheet(css);
            assert!(
                !out.contains("url") && !out.contains("x.example"),
                "{css} -> {out}"
            );
        }
    }

    #[test]
    fn the_output_never_contains_a_less_than_sign() {
        for css in [
            r#"p{font-family:"</style><script>alert(1)</script>"}"#,
            r#"p{font-family:"a<b"}"#,
            r#"a[title="</style>"]{color:red}"#,
            "<!-- p{color:red} -->",
            "p{color:red}</style><b>",
        ] {
            let out = sheet(css);
            assert!(!out.contains('<'), "{css} -> {out}");
        }
    }

    #[test]
    fn html_comment_markers_around_rules_are_ignored() {
        assert_eq!(sheet("<!-- p{color:red} -->"), "p{color:red}");
        assert_eq!(sheet("<!--\np{color:red}\n-->"), "p{color:red}");
    }

    #[test]
    fn malformed_stylesheets_are_skipped_without_panicking() {
        assert_eq!(sheet(""), "");
        assert_eq!(sheet("{"), "");
        assert_eq!(sheet("}"), "");
        assert_eq!(sheet("{}"), "");
        assert_eq!(sheet("p"), "");
        assert_eq!(sheet("p{"), "");
        assert_eq!(sheet("p{color:red"), "p{color:red}");
        // A stray `}` becomes part of the next rule's selector, which then is invalid (as in browsers).
        assert_eq!(sheet("p{color:red}}}} q{color:blue}"), "p{color:red}");
        assert_eq!(
            sheet("p{color:red} } q{color:blue} r{color:green}"),
            "p{color:red}\nr{color:green}"
        );
        // An unclosed function swallows the rest of the sheet.
        assert_eq!(sheet("p:nth-child({color:red} b{color:blue}"), "");
        assert_eq!(sheet("p{{color:red}} q{color:blue}"), "q{color:blue}");
        assert_eq!(sheet(";;; p{color:red}"), "p{color:red}");
        assert_eq!(
            sheet("p{color:red;;;;font-size:12px}"),
            "p{color:red;font-size:12px}"
        );
        assert_eq!(sheet("p{color}"), "");
        assert_eq!(sheet("p{}"), "");
        assert_eq!(sheet("p{color:'unterminated"), "");
        assert_eq!(sheet("p{color:red} /* unterminated"), "p{color:red}");
    }

    #[test]
    fn one_bad_declaration_does_not_remove_its_neighbours_in_a_rule() {
        assert_eq!(
            sheet("p{color:red;background:url(x);font-size:12px;position:fixed}"),
            "p{color:red;font-size:12px}"
        );
    }

    #[test]
    fn limits_on_size_and_rule_count_apply() {
        assert_eq!(
            filter_stylesheet(&"p{color:red}".repeat(6000)),
            None,
            "over 64 KB"
        );
        let many = "p{color:red}".repeat(900); // 10 KB, more than MAX_RULES
        let out = sheet(&many);
        assert_eq!(out.lines().count(), MAX_RULES);
        let nested: String = format!("@media print{{{}}}", "p{color:red}".repeat(700));
        assert_eq!(sheet(&nested).matches("p{color:red}").count(), MAX_RULES);
    }

    #[test]
    fn a_stylesheet_of_only_garbage_is_none() {
        assert_eq!(
            filter_stylesheet("@import 'x'; @font-face{} p{position:fixed}"),
            None
        );
        assert_eq!(filter_stylesheet(""), None);
    }

    #[test]
    fn the_stylesheet_filter_survives_adversarial_input() {
        for css in [
            "((((((((((((((((((((((((((((((((",
            "))))))))))))))",
            "{{{{{{{{{{{{{{{{",
            "p{color:rgb(((((((((}",
            "@media (((((((((({",
            "p:not(p:not(p:not(p:not(p:not(",
            "\u{0}\u{1}\u{2}p{color:red}",
            "p{color:red}\u{feff}q{color:blue}",
            "\\",
            "p{color:\\",
            "a[\\",
        ] {
            let _ = sheet(css);
        }
        let deep = "(".repeat(100_000);
        let _ = sheet(&format!("p{{color:rgb{deep}}}"));
    }
}
