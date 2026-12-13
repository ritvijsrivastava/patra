//! Filtering the `style` attribute of mail HTML.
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
}
