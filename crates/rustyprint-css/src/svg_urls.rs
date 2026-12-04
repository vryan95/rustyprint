//! Extracts URL references from SVG `<style>` sheets, inline `style` attributes, and
//! URL-valued presentation attributes using the standard CSS tokenizer so CSS escapes,
//! comments, and quoted strings are decoded accurately.

use cssparser::{Parser, Token};

/// Where a CSS URL reference appeared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CssRefKind {
    /// An `@import` rule target.
    Import,
    /// A `url(...)` inside an `@font-face` rule.
    FontFace,
    /// A `url(...)` in a rule declaration or inline `style` attribute.
    Url,
}

/// A decoded URL reference found in CSS text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CssRef {
    pub kind: CssRefKind,
    /// The lowercased CSS property name when known (for example `"fill"`, `"marker-mid"`).
    pub property: Option<String>,
    /// The decoded URL string, trimmed of leading and trailing ASCII whitespace.
    pub url: String,
}

/// Maximum nesting depth when descending into CSS blocks (`{...}`, `(...)`, `[...]`).
const MAX_BLOCK_DEPTH: usize = 64;

/// Scans an SVG `<style>` stylesheet for `@import`, `@font-face` sources, and `url(...)`
/// references.
pub fn scan_stylesheet(css: &str) -> Vec<CssRef> {
    let mut parser = Parser::new(css);
    let mut refs = Vec::new();
    let mut steps = 0usize;
    scan_tokens(&mut parser, false, false, 0, &mut steps, &mut refs);
    refs
}

/// Scans an inline `style="..."` declaration list for `url(...)` references.
pub fn scan_declarations(css: &str) -> Vec<CssRef> {
    let mut parser = Parser::new(css);
    let mut out = Vec::new();
    let mut steps = 0usize;
    scan_tokens(&mut parser, false, true, 0, &mut steps, &mut out);
    out
}

/// Extracts all `url(...)` values from a single presentation attribute value.
pub fn scan_value(value: &str) -> Vec<String> {
    let mut parser = Parser::new(value);
    let mut out = Vec::new();
    let mut steps = 0usize;
    let mut refs = Vec::new();
    scan_tokens(&mut parser, false, true, 0, &mut steps, &mut refs);
    for r in refs {
        out.push(r.url);
    }
    out
}

/// Reads the first URL or string argument from a `url(...)` function block.
fn read_url_function(parser: &mut Parser<'_>) -> Option<String> {
    while let Ok(token) = parser.next_including_whitespace() {
        match token {
            Token::WhiteSpace(_) | Token::Comment(_) => continue,
            Token::QuotedString(s) | Token::UnquotedUrl(s) => return Some(s.trim().to_owned()),
            Token::Ident(_)
            | Token::AtKeyword(_)
            | Token::Hash(_)
            | Token::IDHash(_)
            | Token::Delim(_)
            | Token::Number { .. }
            | Token::Percentage { .. }
            | Token::Dimension { .. }
            | Token::Colon
            | Token::Semicolon
            | Token::Comma
            | Token::IncludeMatch
            | Token::DashMatch
            | Token::PrefixMatch
            | Token::SuffixMatch
            | Token::SubstringMatch
            | Token::CDO
            | Token::CDC
            | Token::Function(_)
            | Token::ParenthesisBlock
            | Token::SquareBracketBlock
            | Token::CurlyBracketBlock
            | Token::BadUrl(_)
            | Token::BadString(_)
            | Token::CloseParenthesis
            | Token::CloseSquareBracket
            | Token::CloseCurlyBracket => return None,
        }
    }
    None
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AtRuleKind {
    Import,
    FontFace,
    NestedRules,
    Other,
}

fn scan_tokens(
    parser: &mut Parser<'_>,
    in_font_face: bool,
    in_declarations: bool,
    depth: usize,
    steps: &mut usize,
    out: &mut Vec<CssRef>,
) {
    if depth > MAX_BLOCK_DEPTH {
        return;
    }
    let mut current_prop: Option<String> = None;
    let mut expect_prop = in_declarations;
    let mut seen_colon = false;
    let mut pending_import = false;
    let mut at_rule: Option<AtRuleKind> = None;

    while let Ok(token) = parser.next() {
        *steps = steps.saturating_add(1);
        if (*steps).is_multiple_of(4096) {
            rustyprint_dom::budget::check_deadline();
        }
        match token {
            Token::AtKeyword(name) => {
                if name.eq_ignore_ascii_case("import") {
                    pending_import = true;
                    at_rule = Some(AtRuleKind::Import);
                } else if name.eq_ignore_ascii_case("font-face") {
                    at_rule = Some(AtRuleKind::FontFace);
                } else if name.eq_ignore_ascii_case("media")
                    || name.eq_ignore_ascii_case("supports")
                    || name.eq_ignore_ascii_case("layer")
                    || name.eq_ignore_ascii_case("container")
                    || name.eq_ignore_ascii_case("document")
                    || name.eq_ignore_ascii_case("scope")
                {
                    at_rule = Some(AtRuleKind::NestedRules);
                } else {
                    at_rule = Some(AtRuleKind::Other);
                }
                current_prop = None;
                seen_colon = false;
                expect_prop = false;
            }
            Token::Semicolon => {
                pending_import = false;
                at_rule = None;
                current_prop = None;
                seen_colon = false;
                expect_prop = in_declarations;
            }
            Token::Colon => {
                if current_prop.is_some() {
                    seen_colon = true;
                }
                expect_prop = false;
            }
            Token::Ident(ident) => {
                if expect_prop && !seen_colon {
                    current_prop = Some(ident.to_ascii_lowercase());
                }
            }
            Token::QuotedString(s) if pending_import => {
                out.push(CssRef {
                    kind: CssRefKind::Import,
                    property: None,
                    url: s.trim().to_owned(),
                });
                pending_import = false;
            }
            Token::UnquotedUrl(u) | Token::BadUrl(u) => {
                let url = u.trim().to_owned();
                if pending_import {
                    out.push(CssRef {
                        kind: CssRefKind::Import,
                        property: None,
                        url,
                    });
                    pending_import = false;
                } else {
                    out.push(CssRef {
                        kind: if in_font_face {
                            CssRefKind::FontFace
                        } else {
                            CssRefKind::Url
                        },
                        property: current_prop.clone(),
                        url,
                    });
                }
            }
            Token::Function(name) => {
                let is_url = name.eq_ignore_ascii_case("url") || name.eq_ignore_ascii_case("src");
                let prop = current_prop.clone();
                let was_import = pending_import;
                if is_url {
                    let parsed = parser.parse_nested_block(|nested| {
                        Ok::<Option<String>, cssparser::ParseError<()>>(read_url_function(nested))
                    });
                    if let Ok(Some(url)) = parsed {
                        if was_import {
                            out.push(CssRef {
                                kind: CssRefKind::Import,
                                property: None,
                                url,
                            });
                            pending_import = false;
                        } else {
                            out.push(CssRef {
                                kind: if in_font_face {
                                    CssRefKind::FontFace
                                } else {
                                    CssRefKind::Url
                                },
                                property: prop,
                                url,
                            });
                        }
                    }
                } else {
                    let _ = parser.parse_nested_block(|nested| {
                        scan_tokens(nested, in_font_face, false, depth + 1, steps, out);
                        Ok::<(), cssparser::ParseError<()>>(())
                    });
                }
            }
            Token::CurlyBracketBlock => {
                let block_kind = at_rule.take();
                pending_import = false;
                current_prop = None;
                seen_colon = false;
                expect_prop = in_declarations;

                match block_kind {
                    Some(AtRuleKind::NestedRules) if !in_declarations => {
                        let _ = parser.parse_nested_block(|nested| {
                            scan_tokens(nested, false, false, depth + 1, steps, out);
                            Ok::<(), cssparser::ParseError<()>>(())
                        });
                    }
                    Some(AtRuleKind::FontFace) => {
                        let _ = parser.parse_nested_block(|nested| {
                            scan_tokens(nested, true, true, depth + 1, steps, out);
                            Ok::<(), cssparser::ParseError<()>>(())
                        });
                    }
                    None
                    | Some(AtRuleKind::Import | AtRuleKind::Other | AtRuleKind::NestedRules) => {
                        let _ = parser.parse_nested_block(|nested| {
                            scan_tokens(nested, in_font_face, true, depth + 1, steps, out);
                            Ok::<(), cssparser::ParseError<()>>(())
                        });
                    }
                }
            }
            Token::ParenthesisBlock | Token::SquareBracketBlock => {
                let _ = parser.parse_nested_block(|nested| {
                    scan_tokens(nested, in_font_face, false, depth + 1, steps, out);
                    Ok::<(), cssparser::ParseError<()>>(())
                });
            }
            Token::QuotedString(_)
            | Token::Hash(_)
            | Token::IDHash(_)
            | Token::Delim(_)
            | Token::Number { .. }
            | Token::Percentage { .. }
            | Token::Dimension { .. }
            | Token::WhiteSpace(_)
            | Token::Comment(_)
            | Token::Comma
            | Token::IncludeMatch
            | Token::DashMatch
            | Token::PrefixMatch
            | Token::SuffixMatch
            | Token::SubstringMatch
            | Token::CDO
            | Token::CDC
            | Token::BadString(_)
            | Token::CloseParenthesis
            | Token::CloseSquareBracket
            | Token::CloseCurlyBracket => {}
        }
    }
}

/// What CSS text is: a style sheet, a declaration list (a `style` attribute) or the value of
/// one property (a presentation attribute).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CssText {
    Sheet,
    Declarations,
    Value,
}

/// What a style sheet, declaration list or value holds that an SVG renderer reads, found with
/// the standard CSS tokenizer.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CssFeatures {
    /// The name of each at-rule, lowercased, in order: `keyframes`, `font-face` and so on.
    pub at_rules: Vec<String>,
    /// The name of each property declared, lowercased, in order.
    pub properties: Vec<String>,
    /// The byte range of each `rebeccapurple` keyword in a property value, as written.
    pub rebeccapurple: Vec<std::ops::Range<usize>>,
    /// Each selector of each style rule outside an at-rule, as written, and whether the
    /// engine's CSS reads it.
    pub selectors: Vec<(String, bool)>,
}

/// Reads `css`, which is `kind` of CSS text, for its at-rules, its properties and the
/// `rebeccapurple` keywords in its values.
pub fn features(css: &str, kind: CssText) -> CssFeatures {
    let mut parser = Parser::new(css);
    let mut out = CssFeatures::default();
    let mut steps = 0usize;
    read_features(&mut parser, kind, 0, &mut steps, &mut out);
    out
}

fn read_features(
    parser: &mut Parser<'_>,
    kind: CssText,
    depth: usize,
    steps: &mut usize,
    out: &mut CssFeatures,
) {
    if depth > MAX_BLOCK_DEPTH {
        return;
    }
    // In a declaration list, whether the property name has been read and its value is next.
    let mut in_value = kind == CssText::Value;
    let mut expect_property = kind == CssText::Declarations;
    // In a style sheet, the at-rule whose prelude is being read.
    let mut at_rule: Option<String> = None;
    // In a style sheet, where the prelude being read starts.
    let mut prelude: Option<cssparser::SourcePosition> = None;
    loop {
        parser.skip_whitespace();
        let position = parser.position();
        let start = position.byte_index();
        if kind == CssText::Sheet && prelude.is_none() {
            prelude = Some(position);
        }
        let Ok(token) = parser.next() else {
            break;
        };
        *steps = steps.saturating_add(1);
        if (*steps).is_multiple_of(4096) {
            rustyprint_dom::budget::check_deadline();
        }
        match token {
            Token::AtKeyword(name) if kind == CssText::Sheet => {
                let name = name.to_ascii_lowercase();
                out.at_rules.push(name.clone());
                at_rule = Some(name);
            }
            Token::Semicolon => {
                at_rule = None;
                prelude = None;
                in_value = kind == CssText::Value;
                expect_property = kind == CssText::Declarations;
            }
            Token::Colon if kind == CssText::Declarations && !in_value => {
                in_value = true;
                expect_property = false;
            }
            Token::Ident(name) if expect_property => {
                out.properties.push(name.to_ascii_lowercase());
                expect_property = false;
            }
            Token::Ident(name) if in_value && name.eq_ignore_ascii_case("rebeccapurple") => {
                let end = parser.position().byte_index();
                out.rebeccapurple.push(start..end);
            }
            Token::Function(_) if in_value => {
                let _ = parser.parse_nested_block(|nested| {
                    read_features(nested, CssText::Value, depth + 1, steps, out);
                    Ok::<(), cssparser::ParseError<()>>(())
                });
            }
            Token::CurlyBracketBlock if kind == CssText::Sheet => {
                if let (None, Some(prelude), 0) = (&at_rule, prelude, depth) {
                    let text = parser.slice(prelude..position);
                    out.selectors.extend(selectors(text));
                }
                prelude = None;
                // Rules hold rules in the at-rules that group them, and declarations
                // anywhere else, as in a style rule, `@font-face` or `@page`.
                let inner = match at_rule.take().as_deref() {
                    Some(
                        "media" | "supports" | "layer" | "container" | "document" | "scope"
                        | "keyframes" | "-webkit-keyframes" | "-moz-keyframes",
                    ) => CssText::Sheet,
                    Some(_) | None => CssText::Declarations,
                };
                let _ = parser.parse_nested_block(|nested| {
                    read_features(nested, inner, depth + 1, steps, out);
                    Ok::<(), cssparser::ParseError<()>>(())
                });
            }
            // Anything else in a style sheet is part of a selector or a prelude, and a block in
            // a declaration list or value holds nothing an SVG renderer reads.
            Token::AtKeyword(_)
            | Token::Colon
            | Token::Ident(_)
            | Token::Function(_)
            | Token::CurlyBracketBlock
            | Token::QuotedString(_)
            | Token::UnquotedUrl(_)
            | Token::Hash(_)
            | Token::IDHash(_)
            | Token::Delim(_)
            | Token::Number { .. }
            | Token::Percentage { .. }
            | Token::Dimension { .. }
            | Token::WhiteSpace(_)
            | Token::Comment(_)
            | Token::Comma
            | Token::IncludeMatch
            | Token::DashMatch
            | Token::PrefixMatch
            | Token::SuffixMatch
            | Token::SubstringMatch
            | Token::CDO
            | Token::CDC
            | Token::ParenthesisBlock
            | Token::SquareBracketBlock
            | Token::BadUrl(_)
            | Token::BadString(_)
            | Token::CloseParenthesis
            | Token::CloseSquareBracket
            | Token::CloseCurlyBracket => {}
        }
    }
}

/// Each selector of the selector list `text`, as written, and whether the engine's CSS reads
/// it as a selector.
fn selectors(text: &str) -> Vec<(String, bool)> {
    use crate::selector::{Namespaces, SelectorList};
    let mut parser = Parser::new(text);
    let written = parser.parse_comma_separated(|input| {
        let start = input.position();
        while input.next_including_whitespace_and_comments().is_ok() {}
        Ok::<_, cssparser::ParseError<()>>(input.slice_from(start).trim().to_owned())
    });
    written
        .unwrap_or_default()
        .into_iter()
        .map(|selector| {
            let read = SelectorList::parse(&selector, &Namespaces::default()).is_ok();
            (selector, read)
        })
        .collect()
}

/// The kinds of SVG value whose reading by CSS is compared with an SVG renderer's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SvgValueKind {
    /// A `fill` or `stroke` paint.
    Paint,
    /// A colour, as of `color`, `stop-color` or `flood-color`.
    Color,
    /// A `<length-percentage>`, as of a shape's `width` or `r`.
    Length,
    /// A `clip-path`, as a basic shape.
    ClipPath,
}

/// Whether CSS reads the whole of `value` as a value of `kind`, as the engine reads it for
/// page content.
pub fn css_reads(kind: SvgValueKind, value: &str) -> bool {
    use crate::properties::types::LengthPercentageValue;
    use crate::properties::{LonghandId, Property};
    let mut parser = Parser::new(value);
    match kind {
        SvgValueKind::Paint => parser
            .parse_entirely(|input| LonghandId::Fill.parse(input))
            .is_ok(),
        SvgValueKind::Color => parser
            .parse_entirely(|input| LonghandId::Color.parse(input))
            .is_ok(),
        SvgValueKind::ClipPath => parser
            .parse_entirely(|input| LonghandId::ClipPath.parse(input))
            .is_ok(),
        SvgValueKind::Length => parser.parse_entirely(LengthPercentageValue::parse).is_ok(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn features_name_at_rules_properties_and_rebeccapurple_keywords() {
        let css = ".rebeccapurple { fill: RebeccaPurple; stroke: url(#p) rebeccapurple }\
                   @keyframes spin { from { opacity: 0 } }\
                   @media print { rect { color: rgb(1 2 3); animation: spin 1s } }\
                   @font-face { font-family: x; src: local(y) }\
                   [fill=rebeccapurple] { stop-color: 'rebeccapurple' }";
        let found = features(css, CssText::Sheet);
        assert_eq!(found.at_rules, ["keyframes", "media", "font-face"]);
        assert_eq!(
            found.properties,
            [
                "fill",
                "stroke",
                "opacity",
                "color",
                "animation",
                "font-family",
                "src",
                "stop-color"
            ]
        );
        let written: Vec<&str> = found
            .rebeccapurple
            .iter()
            .map(|r| &css[r.clone()])
            .collect();
        assert_eq!(written, ["RebeccaPurple", "rebeccapurple"]);
        let selectors: Vec<(&str, bool)> = found
            .selectors
            .iter()
            .map(|(text, read)| (text.as_str(), *read))
            .collect();
        assert_eq!(
            selectors,
            [(".rebeccapurple", true), ("[fill=rebeccapurple]", true)]
        );
        let found = features(
            "rect:nth-child(2) , g > a, :bogus(x) { fill: red } /* c */ @media x { b { } }",
            CssText::Sheet,
        );
        assert_eq!(
            found.selectors,
            [
                ("rect:nth-child(2)".to_owned(), true),
                ("g > a".to_owned(), true),
                (":bogus(x)".to_owned(), false)
            ]
        );

        let style = "fill:rebeccapurple;/* rebeccapurple */stroke : rebeccapurple";
        let found = features(style, CssText::Declarations);
        assert_eq!(found.properties, ["fill", "stroke"]);
        assert_eq!(found.rebeccapurple, [5..18, 47..60]);
        assert!(
            found
                .rebeccapurple
                .iter()
                .all(|r| &style[r.clone()] == "rebeccapurple")
        );

        let found = features(" url(#g) rebeccapurple ", CssText::Value);
        assert_eq!(found.rebeccapurple.len(), 1);
        assert_eq!(found.rebeccapurple.first(), Some(&(9..22)));
        let found = features("rebeccapurple", CssText::Value);
        assert_eq!(found.rebeccapurple.len(), 1);
        assert_eq!(found.rebeccapurple.first(), Some(&(0..13)));
    }

    #[test]
    fn css_reads_paints_colors_and_lengths_as_page_content_does() {
        for paint in [
            "red",
            "rebeccapurple",
            "oklch(0.5 0.1 120)",
            "rgb(1 2 3 / 50%)",
            "none",
        ] {
            assert!(css_reads(SvgValueKind::Paint, paint), "{paint}");
        }
        for paint in ["bogus", "url(#p) bogus", "red red"] {
            assert!(!css_reads(SvgValueKind::Paint, paint), "{paint}");
        }
        assert!(css_reads(SvgValueKind::Color, "lab(50% 20 30)"));
        assert!(!css_reads(SvgValueKind::Color, "nocolor"));
        assert!(css_reads(SvgValueKind::ClipPath, "inset(2px)"));
        assert!(!css_reads(SvgValueKind::ClipPath, "inset(two)"));
        for length in ["10px", "10vw", "2rem", "calc(1px + 2%)", "50%"] {
            assert!(css_reads(SvgValueKind::Length, length), "{length}");
        }
        for length in ["auto", "ten", "10 px"] {
            assert!(!css_reads(SvgValueKind::Length, length), "{length}");
        }
    }

    #[test]
    fn scans_imports_font_faces_and_urls_including_bad_urls() {
        let css = "\
            @import url('http://example.invalid/a.css');\
            @font-face { font-family: x; src: url('http://example.invalid/f.woff2'); }\
            .a { fill: url(#hatch); background: url(http://example.invalid/b c.png); }\
            @media screen { #box { marker-end: url('#arrow'); } }";
        let refs = scan_stylesheet(css);
        assert_eq!(
            refs,
            vec![
                CssRef {
                    kind: CssRefKind::Import,
                    property: None,
                    url: "http://example.invalid/a.css".into(),
                },
                CssRef {
                    kind: CssRefKind::FontFace,
                    property: Some("src".into()),
                    url: "http://example.invalid/f.woff2".into(),
                },
                CssRef {
                    kind: CssRefKind::Url,
                    property: Some("fill".into()),
                    url: "#hatch".into(),
                },
                CssRef {
                    kind: CssRefKind::Url,
                    property: Some("background".into()),
                    url: "http://example.invalid/b c.png".into(),
                },
                CssRef {
                    kind: CssRefKind::Url,
                    property: Some("marker-end".into()),
                    url: "#arrow".into(),
                },
            ]
        );
    }
}
