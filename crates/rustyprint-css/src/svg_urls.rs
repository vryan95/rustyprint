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
    /// The byte range of each `rebeccapurple` keyword in the value of a property that takes a
    /// colour or a paint ([`is_color_property`]), as written. A value read as
    /// [`CssText::Value`] is taken to be one.
    pub rebeccapurple: Vec<std::ops::Range<usize>>,
}

/// Reads `css`, which is `kind` of CSS text, for its at-rules, its properties and the
/// `rebeccapurple` keywords in its values.
pub fn features(css: &str, kind: CssText) -> CssFeatures {
    let mut parser = Parser::new(css);
    let mut out = CssFeatures::default();
    let mut steps = 0usize;
    read_features(&mut parser, kind, true, 0, &mut steps, &mut out);
    out
}

/// Whether the property `name` takes a colour or a paint, the fallback of a paint `url()`
/// among them: where a colour keyword is a colour, and not, say, a font family's name.
pub fn is_color_property(name: &str) -> bool {
    matches!(
        name,
        "fill" | "stroke" | "color" | "stop-color" | "flood-color" | "lighting-color"
    )
}

fn read_features(
    parser: &mut Parser<'_>,
    kind: CssText,
    color: bool,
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
    // Whether the value being read is a colour: a value given as one, or that of a property
    // that takes one.
    let mut color = kind == CssText::Value && color;
    loop {
        parser.skip_whitespace();
        let start = parser.position().byte_index();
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
                color = color && kind == CssText::Value;
                in_value = kind == CssText::Value;
                expect_property = kind == CssText::Declarations;
            }
            Token::Colon if kind == CssText::Declarations && !in_value => {
                in_value = true;
                expect_property = false;
            }
            Token::Ident(name) if expect_property => {
                let name = name.to_ascii_lowercase();
                color = is_color_property(&name);
                out.properties.push(name);
                expect_property = false;
            }
            Token::Ident(name)
                if in_value && color && name.eq_ignore_ascii_case("rebeccapurple") =>
            {
                let end = parser.position().byte_index();
                out.rebeccapurple.push(start..end);
            }
            Token::Function(_) if in_value => {
                let _ = parser.parse_nested_block(|nested| {
                    read_features(nested, CssText::Value, color, depth + 1, steps, out);
                    Ok::<(), cssparser::ParseError<()>>(())
                });
            }
            Token::CurlyBracketBlock if kind == CssText::Sheet => {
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
                    read_features(nested, inner, false, depth + 1, steps, out);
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

/// A style rule at the top level of an SVG style sheet, whose selectors the engine reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopLevelRule {
    /// Each selector of its list, in order.
    pub selectors: Vec<RuleSelector>,
    /// Whether it sets a property that can change a static drawing.
    pub has_effect: bool,
    /// Lowercased names of every property declared in this rule.
    properties: Vec<String>,
}

impl TopLevelRule {
    /// Whether the rule sets any property that can change a static drawing and is not
    /// carried by `carried`.
    pub fn has_effect_outside(&self, carried: &dyn Fn(&str) -> bool) -> bool {
        self.properties
            .iter()
            .any(|name| has_effect(name) && !carried(name))
    }
}

/// A selector of a [`TopLevelRule`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleSelector {
    /// The selector as written.
    pub text: String,
    /// Whether it matches only in a state no static rendering has (`:hover`, `::selection`
    /// and the like).
    pub dynamic: bool,
    /// Whether one of its compounds holds `:lang()` or `:link`, outside any selector-list
    /// function: pseudo-classes that can hold in a static rendering.
    pub language_or_link: bool,
}

/// The style rules at the top level of the SVG style sheet `css`, outside at-rules, whose
/// selector list the engine reads, as written, for comparing with what the SVG library's CSS
/// reader reads. A rule whose list the engine cannot read is not one: browsers drop it whole.
/// Each selector's text starts at its first token, after any comment before the rule, as the
/// SVG library starts reading it.
pub fn top_level_rules(css: &str) -> Vec<TopLevelRule> {
    use crate::selector::{Namespaces, SelectorList};
    let mut parser = Parser::new(css);
    let mut out = Vec::new();
    let mut steps = 0usize;
    loop {
        // Past white space, comments and `<!--`/`-->`, to where the rule's prelude starts.
        loop {
            let state = parser.state();
            match parser.next_including_whitespace_and_comments() {
                Ok(Token::WhiteSpace(_) | Token::Comment(_) | Token::CDO | Token::CDC) => {}
                Ok(_) | Err(_) => {
                    parser.reset(&state);
                    break;
                }
            }
        }
        let start = parser.position();
        let mut at_rule = false;
        let mut block = None;
        while let Ok(token) = parser.next() {
            steps = steps.saturating_add(1);
            if steps.is_multiple_of(4096) {
                rustyprint_dom::budget::check_deadline();
            }
            match token {
                Token::AtKeyword(_) => at_rule = true,
                Token::Semicolon if at_rule => break,
                Token::CurlyBracketBlock => {
                    // Up to the `{` just read.
                    let read = parser.slice_from(start);
                    let prelude = read.strip_suffix('{').unwrap_or(read).trim().to_owned();
                    let body = parser
                        .parse_nested_block(|nested| {
                            let from = nested.position();
                            while nested.next().is_ok() {}
                            Ok::<_, cssparser::ParseError<()>>(nested.slice_from(from).to_owned())
                        })
                        .unwrap_or_default();
                    block = Some((prelude, body));
                    break;
                }
                Token::Ident(_)
                | Token::Hash(_)
                | Token::IDHash(_)
                | Token::QuotedString(_)
                | Token::UnquotedUrl(_)
                | Token::Delim(_)
                | Token::Number { .. }
                | Token::Percentage { .. }
                | Token::Dimension { .. }
                | Token::WhiteSpace(_)
                | Token::Comment(_)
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
                | Token::BadUrl(_)
                | Token::BadString(_)
                | Token::CloseParenthesis
                | Token::CloseSquareBracket
                | Token::CloseCurlyBracket => {}
            }
        }
        let Some((prelude, body)) = block else {
            if parser.is_exhausted() {
                break;
            }
            continue;
        };
        if at_rule || SelectorList::parse(&prelude, &Namespaces::default()).is_err() {
            continue;
        }
        let selectors = split_selectors(&prelude)
            .into_iter()
            .map(|text| {
                let list = SelectorList::parse(&text, &Namespaces::default());
                let dynamic = list
                    .as_ref()
                    .is_ok_and(|list| list.0.iter().all(needs_dynamic_state));
                let language_or_link = list
                    .as_ref()
                    .is_ok_and(|list| list.0.iter().any(holds_language_or_link));
                RuleSelector {
                    text,
                    dynamic,
                    language_or_link,
                }
            })
            .collect();
        let (declarations, _) = crate::stylesheet::Stylesheet::parse_style_attribute(&body);
        let properties: Vec<String> = declarations.into_iter().map(|d| d.name).collect();
        let has_effect = properties.iter().any(|name| has_effect(name));
        out.push(TopLevelRule {
            selectors,
            has_effect,
            properties,
        });
    }
    out
}

/// Each selector of the selector list `text`, as written, trimmed.
fn split_selectors(text: &str) -> Vec<String> {
    let mut parser = Parser::new(text);
    parser
        .parse_comma_separated(|input| {
            let start = input.position();
            while input.next_including_whitespace_and_comments().is_ok() {}
            Ok::<_, cssparser::ParseError<()>>(input.slice_from(start).trim().to_owned())
        })
        .unwrap_or_default()
}

/// `@font-face` rules extracted from an SVG stylesheet for print output.
#[derive(Debug, Default)]
pub struct FontFaceRules {
    /// Rules known to apply to print output.
    pub active: Vec<crate::stylesheet::DescriptorRule>,
    /// True if at least one `@font-face` rule appeared inside a `@media` or `@supports`
    /// condition that cannot be evaluated without layout context (so it was not loaded and
    /// must not be dropped silently).
    pub skipped_conditional: bool,
}

/// Extracts all `@font-face` rules from an SVG stylesheet `css` that apply to print output:
/// top-level rules, plus rules inside print-matching `@media`, true `@supports`, `@layer`,
/// `@scope`, and `@container` blocks. Flags any `@font-face` inside an unevaluable `@media`
/// or `@supports` block in [`FontFaceRules::skipped_conditional`].
pub fn font_face_rules(css: &str) -> FontFaceRules {
    let sheet = crate::stylesheet::Stylesheet::parse(css);
    let mut out = FontFaceRules::default();
    let mut steps = 0usize;
    collect_font_faces(
        &sheet.rules,
        &sheet.namespaces,
        false,
        0,
        &mut steps,
        &mut out,
    );
    out
}

fn collect_font_faces(
    rules: &[crate::stylesheet::CssRule],
    namespaces: &crate::selector::Namespaces,
    uncertain: bool,
    depth: usize,
    steps: &mut usize,
    out: &mut FontFaceRules,
) {
    use crate::stylesheet::CssRule;
    if depth > MAX_BLOCK_DEPTH {
        return;
    }
    for rule in rules {
        *steps = steps.saturating_add(1);
        if (*steps).is_multiple_of(4096) {
            rustyprint_dom::budget::check_deadline();
        }
        match rule {
            CssRule::FontFace(face) => {
                if uncertain {
                    out.skipped_conditional = true;
                } else {
                    out.active.push(face.clone());
                }
            }
            CssRule::Media { queries, rules } => match print_media(queries) {
                PrintMedia::Matches => {
                    collect_font_faces(rules, namespaces, uncertain, depth + 1, steps, out);
                }
                PrintMedia::CannotTell => {
                    collect_font_faces(rules, namespaces, true, depth + 1, steps, out);
                }
                PrintMedia::Excluded => {}
            },
            CssRule::Supports { condition, rules } => {
                let declaration = |name: &str, value: &str| {
                    crate::properties::parse_declaration_with(
                        name,
                        value,
                        crate::properties::PropertyScope::WithSvg,
                    )
                    .is_ok()
                };
                if condition.evaluate(namespaces, &declaration) {
                    collect_font_faces(rules, namespaces, uncertain, depth + 1, steps, out);
                } else if cannot_evaluate(condition, 0) {
                    collect_font_faces(rules, namespaces, true, depth + 1, steps, out);
                }
            }
            CssRule::LayerBlock { rules, .. }
            | CssRule::Scope { rules, .. }
            | CssRule::Container { rules, .. } => {
                collect_font_faces(rules, namespaces, uncertain, depth + 1, steps, out);
            }
            CssRule::Style(_)
            | CssRule::CustomMedia { .. }
            | CssRule::LayerStatement(_)
            | CssRule::Import(_)
            | CssRule::Page(_)
            | CssRule::CounterStyle(_)
            | CssRule::PositionTry(_)
            | CssRule::FontPaletteValues(_)
            | CssRule::FontFeatureValues(_)
            | CssRule::Keyframes(_)
            | CssRule::Property(_)
            | CssRule::ColorProfile(_)
            | CssRule::Function { .. } => {}
        }
    }
}

/// Whether the SVG style sheet `css` holds a style rule that the SVG library does not apply,
/// as its CSS reader skips every at-rule and every rule nested in a style rule, and that
/// applies to a static print rendering or may: a rule inside `@media` whose query matches
/// print or cannot be told to, inside `@supports` whose condition holds or that the engine
/// cannot evaluate, inside `@layer`, `@scope` or `@container`, or nested in a style rule. A rule whose every selector needs a state no static rendering
/// has (`:hover`, `:visited` and the like), and one that sets only properties with no effect
/// on a static drawing, is not one. The sheet is read as the engine reads page CSS; what it
/// drops is dropped by browsers too.
pub fn skips_rule_for_print(css: &str) -> bool {
    let sheet = crate::stylesheet::Stylesheet::parse(css);
    sheet
        .rules
        .iter()
        .any(|rule| at_rule_applies(rule, &sheet.namespaces, 0))
}

/// Inline-`<svg>` counterpart of [`skips_rule_for_print`]: the host cascade evaluates
/// `@media` (including size features), `@supports`, `@layer`, `@scope`, `@container` and
/// nested style rules for every property satisfying `carried`. A rule inside those blocks
/// is still reported as unapplied if an enclosing `@media` or `@supports` condition cannot
/// be evaluated by the cascade, or if the rule declares an effective property not carried by
/// the inline cascade (which `usvg` skips inside at-rules and nested rules).
pub fn skips_rule_for_print_inline(css: &str, carried: &dyn Fn(&str) -> bool) -> bool {
    let sheet = crate::stylesheet::Stylesheet::parse(css);
    sheet
        .rules
        .iter()
        .any(|rule| at_rule_applies_inline(rule, &sheet.namespaces, carried, false, 0))
}

fn at_rule_applies_inline(
    rule: &crate::stylesheet::CssRule,
    namespaces: &crate::selector::Namespaces,
    carried: &dyn Fn(&str) -> bool,
    uncertain: bool,
    depth: usize,
) -> bool {
    use crate::stylesheet::CssRule;
    if depth > MAX_BLOCK_DEPTH {
        return false;
    }
    let any = |rules: &[CssRule], next_uncertain: bool| {
        rules
            .iter()
            .any(|rule| rule_applies_inline(rule, namespaces, carried, next_uncertain, depth + 1))
    };
    match rule {
        CssRule::Media { queries, rules } => {
            if print_media_with(queries, true) == PrintMedia::Excluded {
                return false;
            }
            let next_uncertain =
                uncertain || print_media_with(queries, false) == PrintMedia::CannotTell;
            any(rules, next_uncertain)
        }
        CssRule::Supports { condition, rules } => {
            let declaration = |name: &str, value: &str| {
                crate::properties::parse_declaration_with(
                    name,
                    value,
                    crate::properties::PropertyScope::WithSvg,
                )
                .is_ok()
            };
            let holds = condition.evaluate(namespaces, &declaration);
            let unknown = cannot_evaluate(condition, 0);
            if !holds && !unknown {
                return false;
            }
            any(rules, uncertain || (!holds && unknown))
        }
        CssRule::LayerBlock { rules, .. }
        | CssRule::Scope { rules, .. }
        | CssRule::Container { rules, .. } => any(rules, uncertain),
        CssRule::Style(style) => {
            style.selectors.0.iter().any(|s| !needs_dynamic_state(s))
                && any(&style.rules, uncertain)
        }
        CssRule::CustomMedia { .. }
        | CssRule::LayerStatement(_)
        | CssRule::Import(_)
        | CssRule::Page(_)
        | CssRule::CounterStyle(_)
        | CssRule::PositionTry(_)
        | CssRule::FontFace(_)
        | CssRule::FontPaletteValues(_)
        | CssRule::FontFeatureValues(_)
        | CssRule::Keyframes(_)
        | CssRule::Property(_)
        | CssRule::ColorProfile(_)
        | CssRule::Function { .. } => false,
    }
}

fn rule_applies_inline(
    rule: &crate::stylesheet::CssRule,
    namespaces: &crate::selector::Namespaces,
    carried: &dyn Fn(&str) -> bool,
    uncertain: bool,
    depth: usize,
) -> bool {
    let crate::stylesheet::CssRule::Style(style) = rule else {
        return at_rule_applies_inline(rule, namespaces, carried, uncertain, depth);
    };
    let static_selector = style.selectors.0.iter().any(|s| !needs_dynamic_state(s));
    let unapplied_decl = style
        .declarations
        .iter()
        .any(|d| has_effect(&d.name) && (uncertain || !carried(&d.name)));
    static_selector
        && (unapplied_decl
            || style
                .rules
                .iter()
                .any(|rule| rule_applies_inline(rule, namespaces, carried, uncertain, depth + 1)))
}

/// Whether `rule`, a rule the SVG library skips as an at-rule, holds a style rule that
/// applies in print. A style rule outside at-rules is judged only by the rules nested in it,
/// which the library does not apply: the library reads its own declarations, or skips them
/// for its selector, which this does not judge.
fn at_rule_applies(
    rule: &crate::stylesheet::CssRule,
    namespaces: &crate::selector::Namespaces,
    depth: usize,
) -> bool {
    use crate::stylesheet::CssRule;
    if depth > MAX_BLOCK_DEPTH {
        return false;
    }
    let any = |rules: &[CssRule]| {
        rules
            .iter()
            .any(|rule| rule_applies(rule, namespaces, depth + 1))
    };
    match rule {
        CssRule::Media { queries, rules } => media_may_match(queries) && any(rules),
        CssRule::Supports { condition, rules } => {
            supports_may_hold(condition, namespaces) && any(rules)
        }
        CssRule::LayerBlock { rules, .. }
        | CssRule::Scope { rules, .. }
        | CssRule::Container { rules, .. } => any(rules),
        CssRule::Style(style) => {
            style.selectors.0.iter().any(|s| !needs_dynamic_state(s)) && any(&style.rules)
        }
        CssRule::CustomMedia { .. }
        | CssRule::LayerStatement(_)
        | CssRule::Import(_)
        | CssRule::Page(_)
        | CssRule::CounterStyle(_)
        | CssRule::PositionTry(_)
        | CssRule::FontFace(_)
        | CssRule::FontPaletteValues(_)
        | CssRule::FontFeatureValues(_)
        | CssRule::Keyframes(_)
        | CssRule::Property(_)
        | CssRule::ColorProfile(_)
        | CssRule::Function { .. } => false,
    }
}

/// Whether `rule`, inside an at-rule the SVG library skips, applies in print.
fn rule_applies(
    rule: &crate::stylesheet::CssRule,
    namespaces: &crate::selector::Namespaces,
    depth: usize,
) -> bool {
    let crate::stylesheet::CssRule::Style(style) = rule else {
        return at_rule_applies(rule, namespaces, depth);
    };
    let static_selector = style.selectors.0.iter().any(|s| !needs_dynamic_state(s));
    static_selector
        && (style.declarations.iter().any(|d| has_effect(&d.name))
            || style
                .rules
                .iter()
                .any(|rule| rule_applies(rule, namespaces, depth + 1)))
}

/// Whether `selector` matches only in a state no static rendering has: it holds a
/// pseudo-class or pseudo-element the engine never matches in a static document, such as
/// `:hover` or `::selection`.
fn needs_dynamic_state(selector: &crate::selector::Selector) -> bool {
    use crate::selector::{PseudoClass, PseudoElement, Simple};
    matches!(selector.pseudo_element, Some(PseudoElement::Never(_)))
        || selector
            .compounds
            .iter()
            .flat_map(|compound| &compound.0)
            .any(|simple| matches!(simple, Simple::PseudoClass(PseudoClass::Never(_))))
}

/// Whether a compound of `selector` holds `:lang()` or `:link` (which the engine reads as
/// `:any-link`), outside any selector-list function.
fn holds_language_or_link(selector: &crate::selector::Selector) -> bool {
    use crate::selector::{PseudoClass, Simple};
    selector
        .compounds
        .iter()
        .flat_map(|compound| &compound.0)
        .any(|simple| {
            matches!(
                simple,
                Simple::PseudoClass(PseudoClass::Lang(_) | PseudoClass::AnyLink)
            )
        })
}

/// Whether the property `name` can change a static drawing: not the pointer, selection,
/// scrolling hints, nor an animation or transition, which is warned of apart.
fn has_effect(name: &str) -> bool {
    // A vendor prefix, as in `-webkit-user-select`, names the same property.
    let unprefixed = match name.strip_prefix('-') {
        Some(rest) => rest.split_once('-').map_or(rest, |(_, property)| property),
        None => name,
    };
    !(matches!(
        unprefixed,
        "cursor" | "pointer-events" | "user-select" | "touch-action" | "will-change"
    ) || unprefixed.starts_with("animation")
        || unprefixed.starts_with("transition"))
}

/// Whether `queries` matches print output, or may.
fn media_may_match(queries: &crate::media::MediaQueryList) -> bool {
    print_media(queries) != PrintMedia::Excluded
}

/// How a media query list of an SVG image holds for print output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrintMedia {
    /// It matches print output.
    Matches,
    /// It depends on a size, which is not known here, or on a condition the media evaluator
    /// cannot decide, and print output does not exclude it.
    CannotTell,
    /// Print output excludes it, by a media type or a feature fixed for print.
    Excluded,
}

/// How the media query list `media`, as written in a `media` attribute, holds for print
/// output. An empty one matches.
pub fn print_media_of(media: &str) -> PrintMedia {
    let queries = crate::media::MediaQueryList::parse(&mut Parser::new(media));
    print_media_with(&queries, true)
}

/// How the media query list `media` holds for print output when the host CSS cascade
/// evaluates size features against the page viewport (so only truly unknown media features
/// or expressions yield [`PrintMedia::CannotTell`]).
pub fn print_media_inline_of(media: &str) -> PrintMedia {
    let queries = crate::media::MediaQueryList::parse(&mut Parser::new(media));
    print_media_with(&queries, false)
}

fn print_media(queries: &crate::media::MediaQueryList) -> PrintMedia {
    print_media_with(queries, true)
}

/// How `queries` holds for print output, using the engine's three-valued media evaluator.
/// When `unknown_sizes` is true, each size feature (`width`, `height`, `aspect-ratio`,
/// `orientation`, `resolution`, in any form) is marked unknown because the size an SVG
/// image's queries are evaluated at is not known here; anything else the evaluator leaves
/// unknown is also taken as cannot-be-told.
fn print_media_with(queries: &crate::media::MediaQueryList, unknown_sizes: bool) -> PrintMedia {
    use crate::media::MediaQuery;
    if queries.0.is_empty() {
        return PrintMedia::Matches;
    }
    let custom_media = std::collections::HashMap::new();
    let env = crate::media::MediaEnvironment {
        width: 794.0,
        height: 1123.0,
        custom_media: &custom_media,
    };
    let mut found = PrintMedia::Excluded;
    for query in &queries.0 {
        let holds = match query {
            MediaQuery::Typed {
                not,
                media_type,
                condition,
            } => {
                let typed = matches!(
                    media_type,
                    crate::media::MediaType::All | crate::media::MediaType::Print
                );
                let condition = match condition {
                    Some(condition) if unknown_sizes => {
                        sizes_unknown(condition, 0).evaluate(&env, 0)
                    }
                    Some(condition) => condition.evaluate(&env, 0),
                    None => Some(true),
                };
                let holds = if typed { condition } else { Some(false) };
                if *not { holds.map(|v| !v) } else { holds }
            }
            MediaQuery::Condition(condition) if unknown_sizes => {
                sizes_unknown(condition, 0).evaluate(&env, 0)
            }
            MediaQuery::Condition(condition) => condition.evaluate(&env, 0),
            MediaQuery::Invalid => Some(false),
        };
        match holds {
            Some(true) => return PrintMedia::Matches,
            None => found = PrintMedia::CannotTell,
            Some(false) => {}
        }
    }
    found
}

/// Whether `name` is a media feature on the size of what is drawn.
fn is_size_feature(name: &str) -> bool {
    matches!(
        name,
        "width"
            | "height"
            | "aspect-ratio"
            | "orientation"
            | "resolution"
            | "device-width"
            | "device-height"
            | "device-aspect-ratio"
    )
}

/// The name of the media feature `feature` tests, without a `min-` or `max-` prefix.
fn feature_name(feature: &crate::media::MediaFeature) -> &str {
    use crate::media::MediaFeature;
    match feature {
        MediaFeature::Boolean(name)
        | MediaFeature::Plain { name, .. }
        | MediaFeature::Range { name, .. } => name,
    }
}

/// `condition` with each test of a size taken as unknown.
fn sizes_unknown(
    condition: &crate::media::MediaCondition,
    depth: usize,
) -> crate::media::MediaCondition {
    use crate::media::MediaCondition;
    if depth > MAX_BLOCK_DEPTH {
        return MediaCondition::Unknown;
    }
    let all = |all: &[MediaCondition]| -> Vec<MediaCondition> {
        all.iter().map(|c| sizes_unknown(c, depth + 1)).collect()
    };
    match condition {
        MediaCondition::Not(inner) => {
            MediaCondition::Not(Box::new(sizes_unknown(inner, depth + 1)))
        }
        MediaCondition::And(conditions) => MediaCondition::And(all(conditions)),
        MediaCondition::Or(conditions) => MediaCondition::Or(all(conditions)),
        MediaCondition::Feature(feature) if is_size_feature(feature_name(feature)) => {
            MediaCondition::Unknown
        }
        MediaCondition::Feature(_) | MediaCondition::Custom(_) | MediaCondition::Unknown => {
            condition.clone()
        }
    }
}

/// Whether `condition` holds as the engine evaluates `@supports` for page CSS, or holds a
/// test the engine cannot evaluate.
fn supports_may_hold(
    condition: &crate::supports::SupportsCondition,
    namespaces: &crate::selector::Namespaces,
) -> bool {
    let declaration = |name: &str, value: &str| {
        crate::properties::parse_declaration_with(
            name,
            value,
            crate::properties::PropertyScope::WithSvg,
        )
        .is_ok()
    };
    condition.evaluate(namespaces, &declaration) || cannot_evaluate(condition, 0)
}

/// Whether `condition` holds a test the engine does not recognise.
fn cannot_evaluate(condition: &crate::supports::SupportsCondition, depth: usize) -> bool {
    use crate::supports::SupportsCondition;
    if depth > MAX_BLOCK_DEPTH {
        return true;
    }
    match condition {
        SupportsCondition::Unknown => true,
        SupportsCondition::Not(inner) => cannot_evaluate(inner, depth + 1),
        SupportsCondition::And(all) | SupportsCondition::Or(all) => {
            all.iter().any(|c| cannot_evaluate(c, depth + 1))
        }
        SupportsCondition::Declaration { .. }
        | SupportsCondition::Selector(_)
        | SupportsCondition::FontTech(_)
        | SupportsCondition::FontFormat(_) => false,
    }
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

/// Removes declarations whose lowercased property name satisfies `drop_prop` from style rule
/// blocks of the CSS stylesheet `css`, preserving all other declarations, selectors, comments
/// and at-rules verbatim.
pub fn strip_stylesheet_declarations(css: &str, drop_prop: &dyn Fn(&str) -> bool) -> String {
    let mut parser = Parser::new(css);
    let mut out = String::with_capacity(css.len());
    let mut steps = 0usize;
    strip_sheet(
        &mut parser,
        DeclFilter::Drop(drop_prop),
        0,
        &mut steps,
        &mut out,
    );
    out
}

/// Filters declarations inside style rule blocks (and nested rules / applied grouping at-rules)
/// of `css` through [`filter_style_declarations`] with `keep_prop`, keeping only declarations
/// the SVG library's declaration reader can read in full so leading custom or unknown properties
/// cannot hide following declarations.
pub fn filter_stylesheet_declarations(css: &str, keep_prop: &dyn Fn(&str) -> bool) -> String {
    let mut parser = Parser::new(css);
    let mut out = String::with_capacity(css.len());
    let mut steps = 0usize;
    strip_sheet(
        &mut parser,
        DeclFilter::Keep(keep_prop),
        0,
        &mut steps,
        &mut out,
    );
    out
}

/// Removes declarations whose lowercased property name satisfies `drop_prop` from a
/// declaration list (such as a `style="..."` attribute).
pub fn strip_style_declarations(css: &str, drop_prop: &dyn Fn(&str) -> bool) -> String {
    let mut parser = Parser::new(css);
    let mut out = String::with_capacity(css.len());
    let mut steps = 0usize;
    strip_decl_list(
        &mut parser,
        DeclFilter::Drop(drop_prop),
        0,
        &mut steps,
        &mut out,
    );
    out
}

/// Filters a declaration list (such as a `style="..."` attribute) to keep only declarations
/// whose lowercased property name satisfies `keep_prop` and whose value is cleanly readable by
/// `simplecss::DeclarationTokenizer` (non-empty, balanced, and free of syntax that causes the
/// tokenizer to abort and drop following declarations).
pub fn filter_style_declarations(css: &str, keep_prop: &dyn Fn(&str) -> bool) -> String {
    let mut parser = Parser::new(css);
    let mut out = String::with_capacity(css.len());
    let mut steps = 0usize;
    loop {
        let mut prop: Option<String> = None;
        let mut seen_colon = false;
        let mut seen_any = false;
        let mut invalid = false;
        let mut has_value = false;
        let mut value_start: Option<cssparser::SourcePosition> = None;
        let mut value_end: Option<cssparser::SourcePosition> = None;
        let mut seen_bang = false;
        let mut seen_important = false;

        loop {
            let tok_start = parser.position();
            let token = match parser.next_including_whitespace_and_comments() {
                Ok(t) => t.clone(),
                Err(_) => break,
            };
            steps = steps.saturating_add(1);
            if steps.is_multiple_of(4096) {
                rustyprint_dom::budget::check_deadline();
            }
            seen_any = true;
            if matches!(token, Token::Semicolon) {
                break;
            }
            if matches!(token, Token::CurlyBracketBlock) {
                let _ = parser.parse_nested_block(|nested| {
                    while nested.next().is_ok() {}
                    Ok::<(), cssparser::ParseError<()>>(())
                });
                invalid = true;
                break;
            }
            if matches!(token, Token::WhiteSpace(_) | Token::Comment(_)) || invalid {
                continue;
            }
            if !seen_colon {
                match token {
                    Token::Ident(name) if prop.is_none() => {
                        let lower = name.to_ascii_lowercase();
                        if lower.starts_with("--") || !keep_prop(&lower) {
                            invalid = true;
                        } else {
                            prop = Some(lower);
                        }
                    }
                    Token::Colon if prop.is_some() => {
                        seen_colon = true;
                        value_start = Some(parser.position());
                    }
                    Token::Ident(_)
                    | Token::Colon
                    | Token::AtKeyword(_)
                    | Token::Hash(_)
                    | Token::IDHash(_)
                    | Token::QuotedString(_)
                    | Token::UnquotedUrl(_)
                    | Token::Delim(_)
                    | Token::Number { .. }
                    | Token::Percentage { .. }
                    | Token::Dimension { .. }
                    | Token::WhiteSpace(_)
                    | Token::Comment(_)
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
                    | Token::CloseCurlyBracket => {
                        invalid = true;
                    }
                }
                continue;
            }
            if seen_bang {
                if let Token::Ident(kw) = token
                    && kw.eq_ignore_ascii_case("important")
                    && !parser.slice(tok_start..parser.position()).contains('\\')
                {
                    seen_bang = false;
                    seen_important = true;
                } else {
                    invalid = true;
                }
                continue;
            }
            if seen_important {
                invalid = true;
                continue;
            }
            let has_escape = parser.slice(tok_start..parser.position()).contains('\\');
            match token {
                Token::Delim('!') if has_value => {
                    seen_bang = true;
                }
                Token::Ident(id) if !id.starts_with("--") && !has_escape => {
                    has_value = true;
                    value_end = Some(parser.position());
                }
                Token::QuotedString(_)
                | Token::Number { .. }
                | Token::Percentage { .. }
                | Token::Comma => {
                    has_value = true;
                    value_end = Some(parser.position());
                }
                Token::Dimension { .. }
                | Token::Hash(_)
                | Token::IDHash(_)
                | Token::UnquotedUrl(_)
                    if !has_escape =>
                {
                    has_value = true;
                    value_end = Some(parser.position());
                }
                Token::Function(fn_name)
                    if !fn_name.starts_with("--")
                        && !fn_name.eq_ignore_ascii_case("var")
                        && !has_escape =>
                {
                    let mut ok = true;
                    let res = parser.parse_nested_block(|nested| {
                        let start = nested.position();
                        while let Ok(inner) = nested.next_including_whitespace_and_comments() {
                            match inner {
                                Token::BadUrl(_)
                                | Token::BadString(_)
                                | Token::CurlyBracketBlock
                                | Token::SquareBracketBlock
                                | Token::ParenthesisBlock
                                | Token::Function(_) => {
                                    ok = false;
                                }
                                Token::WhiteSpace(_)
                                | Token::Comment(_)
                                | Token::Ident(_)
                                | Token::AtKeyword(_)
                                | Token::Hash(_)
                                | Token::IDHash(_)
                                | Token::QuotedString(_)
                                | Token::UnquotedUrl(_)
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
                                | Token::CloseParenthesis
                                | Token::CloseSquareBracket
                                | Token::CloseCurlyBracket => {}
                            }
                        }
                        let body = nested.slice_from(start);
                        if body.contains('(') || body.contains(')') || body.contains('\\') {
                            ok = false;
                        }
                        Ok::<(), cssparser::ParseError<()>>(())
                    });
                    if res.is_ok() && ok {
                        has_value = true;
                        value_end = Some(parser.position());
                    } else {
                        invalid = true;
                    }
                }
                Token::Ident(_)
                | Token::Dimension { .. }
                | Token::Hash(_)
                | Token::IDHash(_)
                | Token::UnquotedUrl(_)
                | Token::Function(_)
                | Token::AtKeyword(_)
                | Token::Delim(_)
                | Token::Colon
                | Token::WhiteSpace(_)
                | Token::Comment(_)
                | Token::Semicolon
                | Token::CurlyBracketBlock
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
                | Token::CloseCurlyBracket => {
                    invalid = true;
                }
            }
        }
        if !seen_any {
            break;
        }
        if !invalid
            && !seen_bang
            && seen_colon
            && has_value
            && let (Some(name), Some(start), Some(end)) = (prop, value_start, value_end)
        {
            let value = parser.slice(start..end).trim();
            if !value.is_empty() {
                out.push_str(&name);
                out.push(':');
                out.push_str(value);
                if seen_important {
                    out.push_str(" !important");
                }
                out.push(';');
            }
        }
        if parser.is_exhausted() {
            break;
        }
    }
    out
}

/// Whether `@name` is a grouping at-rule whose nested rules the host CSS cascade applies.
fn is_applied_grouping_at_rule(name: &str) -> bool {
    name.eq_ignore_ascii_case("media")
        || name.eq_ignore_ascii_case("supports")
        || name.eq_ignore_ascii_case("layer")
        || name.eq_ignore_ascii_case("container")
        || name.eq_ignore_ascii_case("scope")
}

#[derive(Clone, Copy)]
enum DeclFilter<'a> {
    Drop(&'a dyn Fn(&str) -> bool),
    Keep(&'a dyn Fn(&str) -> bool),
}

fn strip_sheet(
    parser: &mut Parser<'_>,
    filter: DeclFilter<'_>,
    depth: usize,
    steps: &mut usize,
    out: &mut String,
) {
    if depth > MAX_BLOCK_DEPTH {
        let start = parser.position();
        while parser.next_including_whitespace_and_comments().is_ok() {}
        out.push_str(parser.slice_from(start));
        return;
    }
    let mut seg_start = parser.position();
    let mut at_rule: Option<AtRuleKind> = None;
    while let Ok(token) = parser.next_including_whitespace_and_comments() {
        *steps = steps.saturating_add(1);
        if (*steps).is_multiple_of(4096) {
            rustyprint_dom::budget::check_deadline();
        }
        match token {
            Token::AtKeyword(name) => {
                if is_applied_grouping_at_rule(name) {
                    at_rule = Some(AtRuleKind::NestedRules);
                } else {
                    at_rule = Some(AtRuleKind::Other);
                }
            }
            Token::Semicolon => {
                at_rule = None;
            }
            Token::CurlyBracketBlock => match at_rule.take() {
                Some(AtRuleKind::Other | AtRuleKind::Import | AtRuleKind::FontFace) => {}
                Some(AtRuleKind::NestedRules) => {
                    out.push_str(parser.slice_from(seg_start));
                    let _ = parser.parse_nested_block(|nested| {
                        strip_sheet(nested, filter, depth + 1, steps, out);
                        Ok::<(), cssparser::ParseError<()>>(())
                    });
                    out.push('}');
                    seg_start = parser.position();
                }
                None => {
                    out.push_str(parser.slice_from(seg_start));
                    let _ = parser.parse_nested_block(|nested| {
                        strip_decl_list(nested, filter, depth + 1, steps, out);
                        Ok::<(), cssparser::ParseError<()>>(())
                    });
                    out.push('}');
                    seg_start = parser.position();
                }
            },
            Token::Ident(_)
            | Token::Hash(_)
            | Token::IDHash(_)
            | Token::QuotedString(_)
            | Token::UnquotedUrl(_)
            | Token::Delim(_)
            | Token::Number { .. }
            | Token::Percentage { .. }
            | Token::Dimension { .. }
            | Token::WhiteSpace(_)
            | Token::Comment(_)
            | Token::Colon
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
            | Token::BadUrl(_)
            | Token::BadString(_)
            | Token::CloseParenthesis
            | Token::CloseSquareBracket
            | Token::CloseCurlyBracket => {}
        }
    }
    out.push_str(parser.slice_from(seg_start));
}

fn strip_decl_list(
    parser: &mut Parser<'_>,
    filter: DeclFilter<'_>,
    depth: usize,
    steps: &mut usize,
    out: &mut String,
) {
    if depth > MAX_BLOCK_DEPTH {
        let start = parser.position();
        while parser.next_including_whitespace_and_comments().is_ok() {}
        out.push_str(parser.slice_from(start));
        return;
    }
    loop {
        let decl_start = parser.position();
        let mut prop: Option<String> = None;
        let mut seen_colon = false;
        let mut seen_any = false;
        let mut ended_by_semi = false;
        let mut non_decl_first = false;
        let mut nested_at_rule: Option<AtRuleKind> = None;
        let mut handled_block = false;
        while let Ok(token) = parser.next_including_whitespace_and_comments() {
            *steps = steps.saturating_add(1);
            if (*steps).is_multiple_of(4096) {
                rustyprint_dom::budget::check_deadline();
            }
            seen_any = true;
            match token {
                Token::WhiteSpace(_) | Token::Comment(_) => {}
                Token::Semicolon => {
                    ended_by_semi = true;
                    break;
                }
                Token::Ident(name) if prop.is_none() && !seen_colon && !non_decl_first => {
                    prop = Some(name.to_ascii_lowercase());
                }
                Token::Colon if prop.is_some() && !seen_colon => {
                    seen_colon = true;
                }
                Token::AtKeyword(name) if !seen_colon => {
                    non_decl_first = true;
                    prop = None;
                    if nested_at_rule.is_none() {
                        nested_at_rule = Some(if is_applied_grouping_at_rule(name) {
                            AtRuleKind::NestedRules
                        } else {
                            AtRuleKind::Other
                        });
                    }
                }
                Token::CurlyBracketBlock => {
                    if matches!(filter, DeclFilter::Keep(_)) {
                        // `simplecss` cannot read nested rules or `{...}` inside declaration
                        // values; dropping them here prevents them from hiding following
                        // declarations in the enclosing rule (`loss::scan` already inspected
                        // the original stylesheet before rewriting).
                        let _ = parser.parse_nested_block(|nested| {
                            while nested.next_including_whitespace_and_comments().is_ok() {}
                            Ok::<(), cssparser::ParseError<()>>(())
                        });
                        if !seen_colon {
                            handled_block = true;
                            ended_by_semi = true;
                            break;
                        }
                        continue;
                    }
                    // A `{...}` block inside a style rule is a nested rule or nested at-rule.
                    // Recurse into nested style rules and applied grouping at-rules so carried
                    // declarations inside them are stripped too, while keeping unapplied
                    // at-rule blocks (such as `@keyframes`) verbatim.
                    out.push_str(parser.slice_from(decl_start));
                    let recurse = matches!(nested_at_rule, None | Some(AtRuleKind::NestedRules));
                    let _ = parser.parse_nested_block(|nested| {
                        if recurse {
                            strip_decl_list(nested, filter, depth + 1, steps, out);
                        } else {
                            let start = nested.position();
                            while nested.next_including_whitespace_and_comments().is_ok() {}
                            out.push_str(nested.slice_from(start));
                        }
                        Ok::<(), cssparser::ParseError<()>>(())
                    });
                    out.push('}');
                    handled_block = true;
                    ended_by_semi = true;
                    break;
                }
                Token::AtKeyword(_)
                | Token::Hash(_)
                | Token::IDHash(_)
                | Token::QuotedString(_)
                | Token::UnquotedUrl(_)
                | Token::Delim(_)
                | Token::Number { .. }
                | Token::Percentage { .. }
                | Token::Dimension { .. }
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
                | Token::BadUrl(_)
                | Token::BadString(_)
                | Token::CloseParenthesis
                | Token::CloseSquareBracket
                | Token::CloseCurlyBracket
                | Token::Ident(_)
                | Token::Colon => {
                    if !seen_colon {
                        non_decl_first = true;
                        prop = None;
                    }
                }
            }
        }
        if !seen_any {
            break;
        }
        if !handled_block {
            match filter {
                DeclFilter::Drop(drop_prop) => {
                    let drop = seen_colon && prop.as_deref().is_some_and(drop_prop);
                    if !drop {
                        out.push_str(parser.slice_from(decl_start));
                    }
                }
                DeclFilter::Keep(keep_prop) => {
                    let filtered =
                        filter_style_declarations(parser.slice_from(decl_start), keep_prop);
                    out.push_str(&filtered);
                }
            }
        }
        if !ended_by_semi && parser.is_exhausted() {
            break;
        }
    }
}

/// Whether `raw` is a single CSS numeric/length/percentage token whose positive value
/// overflows `f32`/`f64` (for example `1e400` or `1e400px`), distinct from identifiers such
/// as `Infinity` or `NaN`.
pub fn is_overflowing_positive_length(raw: &str) -> bool {
    let mut parser = Parser::new(raw);
    parser
        .parse_entirely(|input| {
            let token = input.next()?;
            let huge = match token {
                Token::Number { value, .. } => value.is_infinite() && value.is_sign_positive(),
                Token::Percentage { unit_value, .. } => {
                    unit_value.is_infinite() && unit_value.is_sign_positive()
                }
                Token::Dimension { value, unit, .. } => {
                    value.is_infinite()
                        && value.is_sign_positive()
                        && crate::values::LengthUnit::from_name(unit).is_some()
                }
                Token::Ident(_)
                | Token::AtKeyword(_)
                | Token::Hash(_)
                | Token::IDHash(_)
                | Token::QuotedString(_)
                | Token::UnquotedUrl(_)
                | Token::Delim(_)
                | Token::WhiteSpace(_)
                | Token::Comment(_)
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
                | Token::CloseCurlyBracket => false,
            };
            Ok::<bool, cssparser::ParseError<()>>(huge)
        })
        .unwrap_or(false)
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
    fn rebeccapurple_is_found_only_in_colour_values() {
        let css = ".a { font-family: rebeccapurple, monospace; fill: rebeccapurple } \
                   .b { stroke: url(#p) rebeccapurple; content: rebeccapurple }";
        let found = features(css, CssText::Sheet);
        let written: Vec<&str> = found
            .rebeccapurple
            .iter()
            .map(|r| &css[r.clone()])
            .collect();
        assert_eq!(written, ["rebeccapurple", "rebeccapurple"]);
        assert!(found.rebeccapurple.iter().all(|r| r.start > 40));
        let style = "font-family:rebeccapurple;color:rebeccapurple";
        let found = features(style, CssText::Declarations).rebeccapurple;
        assert_eq!(found.len(), 1);
        assert_eq!(found.first(), Some(&(32..45)));
    }

    #[test]
    fn print_media_takes_a_size_as_unknown() {
        for (case, media, expected) in [
            ("empty", "", PrintMedia::Matches),
            ("whitespace", "  ", PrintMedia::Matches),
            ("print", "print", PrintMedia::Matches),
            (
                "screen-or-print-hover-none",
                "screen, print and (hover: none)",
                PrintMedia::Matches,
            ),
            (
                "hover-none-or-min-width",
                "(hover: none) or (min-width: 1px)",
                PrintMedia::Matches,
            ),
            ("screen", "screen", PrintMedia::Excluded),
            ("not-print", "not print", PrintMedia::Excluded),
            (
                "dark-scheme",
                "(prefers-color-scheme: dark)",
                PrintMedia::Excluded,
            ),
            (
                "screen-and-size",
                "screen and (min-width: 1px)",
                PrintMedia::Excluded,
            ),
            (
                "hover-and-size",
                "(hover: hover) and (max-width: 1px)",
                PrintMedia::Excluded,
            ),
            (
                "print-size-range",
                "print and (min-width: 100px) and (max-width: 200px)",
                PrintMedia::CannotTell,
            ),
            (
                "range-syntax",
                "(100px <= width <= 200px)",
                PrintMedia::CannotTell,
            ),
            (
                "orientation",
                "(orientation: landscape)",
                PrintMedia::CannotTell,
            ),
            (
                "not-print-orientation",
                "not print and (orientation: portrait)",
                PrintMedia::CannotTell,
            ),
            (
                "screen-or-resolution",
                "screen, (min-resolution: 2dppx)",
                PrintMedia::CannotTell,
            ),
            // Unrecognized value expressions
            (
                "unreadable-calc-print",
                "print and (min-width: calc(4rem + 8px))",
                PrintMedia::CannotTell,
            ),
            (
                "unreadable-calc-height",
                "(max-height: calc(100px * 2))",
                PrintMedia::CannotTell,
            ),
            (
                "unreadable-calc-screen",
                "screen and (min-width: calc(4rem + 8px))",
                PrintMedia::Excluded,
            ),
            (
                "unreadable-calc-or-print",
                "print and (min-width: calc(1px)), print",
                PrintMedia::Matches,
            ),
            (
                "unreadable-calc-not-print",
                "not print and (width > calc(1px))",
                PrintMedia::CannotTell,
            ),
            (
                "unreadable-calc-dark-scheme",
                "(prefers-color-scheme: dark) and (min-width: calc(1px))",
                PrintMedia::Excluded,
            ),
            // Unevaluable media features
            (
                "unevaluable-feature-print",
                "print and (-webkit-min-device-pixel-ratio: 1)",
                PrintMedia::CannotTell,
            ),
            (
                "unevaluable-feature-bare",
                "(-webkit-min-device-pixel-ratio: 1)",
                PrintMedia::CannotTell,
            ),
            (
                "unevaluable-feature-screen",
                "screen and (-webkit-min-device-pixel-ratio: 1)",
                PrintMedia::Excluded,
            ),
            (
                "unevaluable-feature-or-print",
                "print and (-webkit-min-device-pixel-ratio: 1), print",
                PrintMedia::Matches,
            ),
            (
                "unevaluable-feature-not-print",
                "not print and (-webkit-min-device-pixel-ratio: 1)",
                PrintMedia::CannotTell,
            ),
            (
                "unevaluable-feature-dark-scheme",
                "(prefers-color-scheme: dark) and (-webkit-min-device-pixel-ratio: 1)",
                PrintMedia::Excluded,
            ),
        ] {
            assert_eq!(print_media_of(media), expected, "{case}: {media}");
        }
    }

    #[test]
    fn top_level_rules_list_selectors_as_written() {
        assert_eq!(
            top_level_rules(".a, rect:not(.b) { fill: red }").len(),
            1,
            "plain"
        );
        assert_eq!(
            top_level_rules("/* c */ .a { fill: red }").len(),
            1,
            "comment"
        );
        assert_eq!(top_level_rules("<!-- .a { fill: red }").len(), 1, "cdo");
        let css = "<!-- /* c */ .a, rect:not(.b) /* d */ { fill: red }\
                   @media print { .x { fill: red } } @import 'y.css';\
                   .h:hover { cursor: pointer } :bogus(1) { fill: red } g ~ .c { stroke: red }\
                   g:lang(en) .l, a:link:hover, :not(:lang(en)) { fill: red } -->";
        let rules = top_level_rules(css);
        let selectors: Vec<Vec<(&str, bool, bool)>> = rules
            .iter()
            .map(|r| {
                r.selectors
                    .iter()
                    .map(|s| (s.text.as_str(), s.dynamic, s.language_or_link))
                    .collect()
            })
            .collect();
        assert_eq!(
            selectors,
            [
                vec![(".a", false, false), ("rect:not(.b) /* d */", false, false)],
                vec![(".h:hover", true, false)],
                vec![("g ~ .c", false, false)],
                vec![
                    ("g:lang(en) .l", false, true),
                    ("a:link:hover", true, true),
                    (":not(:lang(en))", false, false),
                ],
            ]
        );
        let effects: Vec<bool> = rules.iter().map(|r| r.has_effect).collect();
        assert_eq!(effects, [true, false, true, true]);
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

    #[test]
    fn strip_stylesheet_declarations_recurses_into_nested_rules_and_applied_at_rules() {
        // Case 1: declaration following a nested block is stripped while sibling non-target stays.
        let basic = "g { & .a { clip-path: url(#c); } fill: red !important; clip-path: url(#d); }";
        let stripped_basic = strip_stylesheet_declarations(basic, &|name| name == "fill");
        assert!(
            !stripped_basic.contains("fill"),
            "after-nested-block: fill must be stripped: {stripped_basic}"
        );
        assert!(
            stripped_basic.contains("clip-path: url(#d)"),
            "after-nested-block: non-carried declaration must stay: {stripped_basic}"
        );

        // Case 2: nested rules and applied at-rules recurse; unapplied at-rules stay intact.
        let css = "\
            g { \
                & .a { fill: red !important; clip-path: url(#c); \
                    & rect { fill: blue; mask: url(#m); } \
                } \
                @media print { fill: orange; & .b { fill: yellow; filter: url(#f); } } \
                @keyframes spin { from { fill: purple; } } \
            } \
            @document url-prefix() { rect { fill: teal; } }";
        let stripped = strip_stylesheet_declarations(css, &|name| name == "fill");
        assert!(
            !stripped.contains("fill: red"),
            "nested rule fill must be stripped: {stripped}"
        );
        assert!(
            !stripped.contains("fill: blue"),
            "deeply nested rule fill must be stripped: {stripped}"
        );
        assert!(
            !stripped.contains("fill: orange"),
            "nested @media fill must be stripped: {stripped}"
        );
        assert!(
            !stripped.contains("fill: yellow"),
            "rule inside nested @media must be stripped: {stripped}"
        );
        assert!(
            stripped.contains("clip-path: url(#c)"),
            "non-carried clip-path in nested rule must stay: {stripped}"
        );
        assert!(
            stripped.contains("mask: url(#m)"),
            "non-carried mask in deeply nested rule must stay: {stripped}"
        );
        assert!(
            stripped.contains("filter: url(#f)"),
            "non-carried filter in nested @media must stay: {stripped}"
        );
        assert!(
            stripped.contains("fill: purple"),
            "unapplied @keyframes must not be stripped: {stripped}"
        );
        assert!(
            stripped.contains("fill: teal"),
            "unapplied @document must not be stripped: {stripped}"
        );
    }

    #[test]
    fn filter_style_declarations_normalizes_important_and_drops_escaped_idents() {
        let filtered = filter_style_declarations(
            "clip-path: url(#c) !IMPORTANT; mask: \\75 rl(#m); vector-effect: non-scaling-stroke",
            &|name| matches!(name, "clip-path" | "mask" | "vector-effect"),
        );
        assert_eq!(
            filtered, "clip-path:url(#c) !important;vector-effect:non-scaling-stroke;",
            "uppercase !IMPORTANT must normalize to lowercase and backslash-escaped tokens must drop"
        );
    }

    #[test]
    fn filter_stylesheet_declarations_drops_custom_and_carried_props_keeping_usvg_decls() {
        let css = ".panel { --ink: red; -webkit-foo: 1; clip-path: url(#c); fill: var(--ink); }";
        let filtered = filter_stylesheet_declarations(css, &|name| name == "clip-path");
        assert_eq!(filtered, ".panel {clip-path:url(#c);}");

        let with_blocks = ".panel { --tok: { a: 1 }; & .x { fill: blue; } clip-path: url(#c); }";
        let filtered = filter_stylesheet_declarations(with_blocks, &|name| name == "clip-path");
        assert_eq!(filtered, ".panel {clip-path:url(#c);}");
    }

    #[test]
    fn font_face_rules_collects_active_print_faces_and_skips_screen() {
        let css = "\
            @font-face { font-family: Top; src: url('data:font/ttf;base64,AA=='); }\
            @media screen { @font-face { font-family: ScreenOnly; src: url('screen.ttf'); } }\
            @media print { @font-face { font-family: PrintOnly; src: url('data:font/woff2;base64,AA=='); } }\
            @supports (fill: red) { @font-face { font-family: Supported; src: url('data:font/woff;base64,AA=='); } }\
            @supports (not-a-prop: bogus) { @font-face { font-family: Unsupported; src: url('x.ttf'); } }\
            @layer base { @font-face { font-family: Layered; src: url('data:font/ttf;base64,AA=='); } }";
        let rules = font_face_rules(css);
        assert!(!rules.skipped_conditional);
        let families: Vec<&str> = rules
            .active
            .iter()
            .filter_map(|r| {
                r.declarations
                    .iter()
                    .find(|d| d.name == "font-family")
                    .map(|d| d.value.as_str())
            })
            .collect();
        assert_eq!(families, ["Top", "PrintOnly", "Supported", "Layered"]);

        let cond = font_face_rules(
            "@media (min-width: 1px) { @font-face { font-family: Cond; src: url('data:font/ttf;base64,AA=='); } }",
        );
        assert!(cond.active.is_empty());
        assert!(cond.skipped_conditional);
    }
}
