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

/// Maximum number of combinator hops kept in a parsed selector chain; longer chains fall back to
/// [`SvgSelector::Any`] so matching stays bounded and sound.
const MAX_SELECTOR_COMBINATORS: usize = 8;

/// A CSS combinator joining two compound selectors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectorCombinator {
    /// `A B`
    Descendant,
    /// `A > B`
    Child,
    /// `A + B`
    NextSibling,
    /// `A ~ B`
    SubsequentSibling,
}

/// Attribute comparison operator inside `[name ...]` selectors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttrOp {
    Exists,
    Exact(String),
    Includes(String),
    DashMatch(String),
    Prefix(String),
    Suffix(String),
    Substring(String),
}

/// A single attribute condition inside a compound selector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttrMatch {
    pub name: String,
    pub op: AttrOp,
}

/// Simple selector conditions that must all hold on one element.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompoundSelector {
    pub tag: Option<String>,
    pub ids: Vec<String>,
    pub classes: Vec<String>,
    pub attrs: Vec<AttrMatch>,
    pub first_child: bool,
}

/// A conservatively parsed selector from an SVG `<style>` sheet.
///
/// Any selector syntax not explicitly narrowed here falls back to [`SvgSelector::Any`], which
/// matches every element so segment estimates can never undercount.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SvgSelector {
    /// Matches any element.
    Any,
    /// Right-to-left chain: `subject` matches the element itself, and `rest` holds
    /// `(combinator, compound)` steps moving leftward toward ancestors/siblings.
    Chain {
        subject: CompoundSelector,
        rest: Vec<(SelectorCombinator, CompoundSelector)>,
    },
}

/// A `<style>` rule whose declarations reference one or more paint/marker `#fragment` URLs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CssStyleRule {
    pub selectors: Vec<SvgSelector>,
    pub refs: Vec<CssRef>,
}

/// Scans an SVG `<style>` stylesheet for `@import`, `@font-face` sources, and `url(...)`
/// references.
pub fn scan_stylesheet(css: &str) -> Vec<CssRef> {
    scan_stylesheet_with_rules(css).0
}

/// Scans an SVG `<style>` stylesheet, returning both all CSS URL references and the qualified
/// style rules that reference same-document `#fragment` paint or marker servers.
pub fn scan_stylesheet_with_rules(css: &str) -> (Vec<CssRef>, Vec<CssStyleRule>) {
    let mut parser = Parser::new(css);
    let mut refs = Vec::new();
    let mut rules = Vec::new();
    let mut steps = 0usize;
    scan_tokens(
        &mut parser,
        false,
        false,
        0,
        &mut steps,
        &mut refs,
        Some(&mut rules),
    );
    (refs, rules)
}

/// Scans an inline `style="..."` declaration list for `url(...)` references.
pub fn scan_declarations(css: &str) -> Vec<CssRef> {
    let mut parser = Parser::new(css);
    let mut out = Vec::new();
    let mut steps = 0usize;
    scan_tokens(&mut parser, false, true, 0, &mut steps, &mut out, None);
    out
}

/// Extracts all `url(...)` values from a single presentation attribute value.
pub fn scan_value(value: &str) -> Vec<String> {
    let mut parser = Parser::new(value);
    let mut out = Vec::new();
    let mut steps = 0usize;
    let mut refs = Vec::new();
    scan_tokens(&mut parser, false, true, 0, &mut steps, &mut refs, None);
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

fn is_paint_or_marker_prop(prop: Option<&str>) -> bool {
    match prop {
        None => true,
        Some(p) => matches!(
            p,
            "fill" | "stroke" | "marker" | "marker-start" | "marker-mid" | "marker-end"
        ),
    }
}

fn scan_tokens(
    parser: &mut Parser<'_>,
    in_font_face: bool,
    in_declarations: bool,
    depth: usize,
    steps: &mut usize,
    out: &mut Vec<CssRef>,
    mut out_rules: Option<&mut Vec<CssStyleRule>>,
) {
    if depth > MAX_BLOCK_DEPTH {
        return;
    }
    let mut current_prop: Option<String> = None;
    let mut expect_prop = in_declarations;
    let mut seen_colon = false;
    let mut pending_import = false;
    let mut at_rule: Option<AtRuleKind> = None;
    let mut prelude_start = parser.position();
    let mut prelude_end = prelude_start;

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
                prelude_start = parser.position();
                prelude_end = prelude_start;
            }
            Token::Colon => {
                if current_prop.is_some() {
                    seen_colon = true;
                }
                expect_prop = false;
                prelude_end = parser.position();
            }
            Token::Ident(ident) => {
                if expect_prop && !seen_colon {
                    current_prop = Some(ident.to_ascii_lowercase());
                }
                prelude_end = parser.position();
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
                prelude_end = parser.position();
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
                        scan_tokens(nested, in_font_face, false, depth + 1, steps, out, None);
                        Ok::<(), cssparser::ParseError<()>>(())
                    });
                }
                prelude_end = parser.position();
            }
            Token::CurlyBracketBlock => {
                let block_kind = at_rule.take();
                pending_import = false;
                current_prop = None;
                seen_colon = false;
                expect_prop = in_declarations;

                match block_kind {
                    Some(AtRuleKind::NestedRules) if !in_declarations => {
                        let rules_reborrow = out_rules.as_deref_mut();
                        let _ = parser.parse_nested_block(|nested| {
                            scan_tokens(
                                nested,
                                false,
                                false,
                                depth + 1,
                                steps,
                                out,
                                rules_reborrow,
                            );
                            Ok::<(), cssparser::ParseError<()>>(())
                        });
                    }
                    Some(AtRuleKind::FontFace) => {
                        let _ = parser.parse_nested_block(|nested| {
                            scan_tokens(nested, true, true, depth + 1, steps, out, None);
                            Ok::<(), cssparser::ParseError<()>>(())
                        });
                    }
                    Some(AtRuleKind::Import | AtRuleKind::Other) => {
                        let _ = parser.parse_nested_block(|nested| {
                            scan_tokens(nested, in_font_face, true, depth + 1, steps, out, None);
                            Ok::<(), cssparser::ParseError<()>>(())
                        });
                    }
                    None | Some(AtRuleKind::NestedRules) => {
                        let prelude = if !in_declarations && out_rules.is_some() {
                            Some(parser.slice(prelude_start..prelude_end).to_owned())
                        } else {
                            None
                        };
                        let ref_start = out.len();
                        let _ = parser.parse_nested_block(|nested| {
                            scan_tokens(nested, in_font_face, true, depth + 1, steps, out, None);
                            Ok::<(), cssparser::ParseError<()>>(())
                        });
                        if let (Some(prelude), Some(rules)) = (prelude, out_rules.as_deref_mut()) {
                            let relevant: Vec<CssRef> = out
                                .get(ref_start..)
                                .unwrap_or_default()
                                .iter()
                                .filter(|r| {
                                    r.kind == CssRefKind::Url
                                        && r.url.starts_with('#')
                                        && r.url.len() > 1
                                        && is_paint_or_marker_prop(r.property.as_deref())
                                })
                                .cloned()
                                .collect();
                            if !relevant.is_empty() {
                                let selectors = parse_selector_list(&prelude, steps);
                                if !selectors.is_empty() {
                                    rules.push(CssStyleRule {
                                        selectors,
                                        refs: relevant,
                                    });
                                }
                            }
                        }
                    }
                }
                prelude_start = parser.position();
                prelude_end = prelude_start;
            }
            Token::ParenthesisBlock | Token::SquareBracketBlock => {
                let _ = parser.parse_nested_block(|nested| {
                    scan_tokens(nested, in_font_face, false, depth + 1, steps, out, None);
                    Ok::<(), cssparser::ParseError<()>>(())
                });
                prelude_end = parser.position();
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
            | Token::CloseCurlyBracket => {
                prelude_end = parser.position();
            }
        }
    }
}

/// Parses a comma-separated CSS selector list into conservative [`SvgSelector`] matchers.
fn parse_selector_list(prelude: &str, steps: &mut usize) -> Vec<SvgSelector> {
    let mut parser = Parser::new(prelude);
    let mut out = Vec::new();
    while !parser.is_exhausted() {
        *steps = steps.saturating_add(1);
        if (*steps).is_multiple_of(4096) {
            rustyprint_dom::budget::check_deadline();
        }
        if let Some(sel) = parse_single_selector(&mut parser, steps) {
            out.push(sel);
        }
    }
    out
}

/// Consumes tokens up to the next top-level `,` or EOF and returns a sound selector matcher.
fn parse_single_selector(parser: &mut Parser<'_>, steps: &mut usize) -> Option<SvgSelector> {
    let mut compounds: Vec<CompoundSelector> = Vec::new();
    let mut combinators: Vec<SelectorCombinator> = Vec::new();
    let mut current = CompoundSelector::default();
    let mut has_current = false;
    let mut pending_comb: Option<SelectorCombinator> = None;
    let mut fallback_any = false;
    let mut saw_any_token = false;

    while let Ok(token) = parser.next_including_whitespace() {
        *steps = steps.saturating_add(1);
        if (*steps).is_multiple_of(4096) {
            rustyprint_dom::budget::check_deadline();
        }
        if matches!(token, Token::Comma) {
            break;
        }
        if fallback_any {
            continue;
        }
        match token {
            Token::WhiteSpace(_) => {
                if has_current && pending_comb.is_none() {
                    pending_comb = Some(SelectorCombinator::Descendant);
                }
            }
            Token::Comment(_) => {}
            Token::Delim('>') => {
                saw_any_token = true;
                if !has_current {
                    fallback_any = true;
                } else {
                    pending_comb = Some(SelectorCombinator::Child);
                }
            }
            Token::Delim('+') => {
                saw_any_token = true;
                if !has_current {
                    fallback_any = true;
                } else {
                    pending_comb = Some(SelectorCombinator::NextSibling);
                }
            }
            Token::Delim('~') => {
                saw_any_token = true;
                if !has_current {
                    fallback_any = true;
                } else {
                    pending_comb = Some(SelectorCombinator::SubsequentSibling);
                }
            }
            Token::Delim('*') => {
                saw_any_token = true;
                if let Some(comb) = pending_comb.take() {
                    compounds.push(std::mem::take(&mut current));
                    combinators.push(comb);
                }
                has_current = true;
            }
            Token::Ident(name) => {
                saw_any_token = true;
                if let Some(comb) = pending_comb.take() {
                    compounds.push(std::mem::take(&mut current));
                    combinators.push(comb);
                }
                if current.tag.is_some() {
                    fallback_any = true;
                } else {
                    current.tag = Some(name.as_ref().to_owned());
                    has_current = true;
                }
            }
            Token::IDHash(id) | Token::Hash(id) => {
                saw_any_token = true;
                if let Some(comb) = pending_comb.take() {
                    compounds.push(std::mem::take(&mut current));
                    combinators.push(comb);
                }
                current.ids.push(id.as_ref().to_owned());
                has_current = true;
            }
            Token::Delim('.') => {
                saw_any_token = true;
                if let Some(comb) = pending_comb.take() {
                    compounds.push(std::mem::take(&mut current));
                    combinators.push(comb);
                }
                match parser.next_including_whitespace() {
                    Ok(Token::Ident(cls)) => {
                        current.classes.push(cls.as_ref().to_owned());
                        has_current = true;
                    }
                    Ok(Token::Comma) => {
                        fallback_any = true;
                        break;
                    }
                    Ok(
                        Token::AtKeyword(_)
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
                        | Token::CloseCurlyBracket,
                    )
                    | Err(_) => {
                        fallback_any = true;
                    }
                }
            }
            Token::SquareBracketBlock => {
                saw_any_token = true;
                if let Some(comb) = pending_comb.take() {
                    compounds.push(std::mem::take(&mut current));
                    combinators.push(comb);
                }
                let parsed = parser.parse_nested_block(|nested| {
                    Ok::<Option<AttrMatch>, cssparser::ParseError<()>>(parse_attr_selector(nested))
                });
                match parsed {
                    Ok(Some(attr)) => {
                        current.attrs.push(attr);
                        has_current = true;
                    }
                    Ok(None) | Err(_) => {
                        fallback_any = true;
                    }
                }
            }
            Token::Colon => {
                saw_any_token = true;
                if let Some(comb) = pending_comb.take() {
                    compounds.push(std::mem::take(&mut current));
                    combinators.push(comb);
                }
                match parser.next_including_whitespace() {
                    Ok(Token::Ident(pseudo)) if pseudo.eq_ignore_ascii_case("first-child") => {
                        current.first_child = true;
                        has_current = true;
                    }
                    Ok(Token::Comma) => {
                        fallback_any = true;
                        break;
                    }
                    Ok(
                        Token::Ident(_)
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
                        | Token::Colon
                        | Token::Semicolon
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
                        | Token::CloseCurlyBracket,
                    )
                    | Err(_) => {
                        fallback_any = true;
                    }
                }
            }
            Token::AtKeyword(_)
            | Token::QuotedString(_)
            | Token::UnquotedUrl(_)
            | Token::Delim(_)
            | Token::Number { .. }
            | Token::Percentage { .. }
            | Token::Dimension { .. }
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
            | Token::CurlyBracketBlock
            | Token::BadUrl(_)
            | Token::BadString(_)
            | Token::CloseParenthesis
            | Token::CloseSquareBracket
            | Token::CloseCurlyBracket => {
                saw_any_token = true;
                fallback_any = true;
            }
        }
    }

    if !saw_any_token {
        return None;
    }
    if fallback_any
        || !has_current
        || matches!(
            pending_comb,
            Some(
                SelectorCombinator::Child
                    | SelectorCombinator::NextSibling
                    | SelectorCombinator::SubsequentSibling
            )
        )
        || combinators.len() > MAX_SELECTOR_COMBINATORS
    {
        return Some(SvgSelector::Any);
    }

    let subject = current;
    let mut rest = Vec::with_capacity(combinators.len());
    while let (Some(comb), Some(comp)) = (combinators.pop(), compounds.pop()) {
        rest.push((comb, comp));
    }
    Some(SvgSelector::Chain { subject, rest })
}

fn parse_attr_selector(parser: &mut Parser<'_>) -> Option<AttrMatch> {
    let name = match parser.next().ok()? {
        Token::Ident(name) => name.as_ref().to_owned(),
        Token::AtKeyword(_)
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
        | Token::CurlyBracketBlock
        | Token::BadUrl(_)
        | Token::BadString(_)
        | Token::CloseParenthesis
        | Token::CloseSquareBracket
        | Token::CloseCurlyBracket => return None,
    };
    let op_token = match parser.next() {
        Ok(tok) => tok.clone(),
        Err(_) => {
            return Some(AttrMatch {
                name,
                op: AttrOp::Exists,
            });
        }
    };
    let val = match parser.next().ok()? {
        Token::Ident(v) | Token::QuotedString(v) => v.as_ref().to_owned(),
        Token::AtKeyword(_)
        | Token::Hash(_)
        | Token::IDHash(_)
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
        | Token::CurlyBracketBlock
        | Token::BadUrl(_)
        | Token::BadString(_)
        | Token::CloseParenthesis
        | Token::CloseSquareBracket
        | Token::CloseCurlyBracket => return None,
    };
    // Any trailing modifier (such as case-insensitivity `i`) safely relaxes to `Exists`.
    if !parser.is_exhausted() {
        return Some(AttrMatch {
            name,
            op: AttrOp::Exists,
        });
    }
    let op = match op_token {
        Token::Delim('=') => AttrOp::Exact(val),
        Token::IncludeMatch => AttrOp::Includes(val),
        Token::DashMatch => AttrOp::DashMatch(val),
        Token::PrefixMatch => AttrOp::Prefix(val),
        Token::SuffixMatch => AttrOp::Suffix(val),
        Token::SubstringMatch => AttrOp::Substring(val),
        Token::Ident(_)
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
        | Token::Colon
        | Token::Semicolon
        | Token::Comma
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
    };
    Some(AttrMatch { name, op })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_rules_and_narrows_common_svg_selectors() {
        let css = "\
            .legend { fill: url(#hatch); }\
            g.chart > rect[data-k=\"1\"]:first-child { stroke: url(#s); }\
            rect/*comment*/.cell { fill: url(#c); }\
            a + b, c ~ d { marker-start: url(#m); }\
            rect:is(.x) { fill: url(#any); }\
            @media screen { #box { marker-end: url(#me); } }\
            .plain { fill: #1568a8; }";
        let (refs, rules) = scan_stylesheet_with_rules(css);
        assert_eq!(refs.len(), 6);
        assert_eq!(rules.len(), 6);

        // .legend
        assert_eq!(
            rules[0].selectors,
            vec![SvgSelector::Chain {
                subject: CompoundSelector {
                    classes: vec!["legend".into()],
                    ..CompoundSelector::default()
                },
                rest: vec![],
            }]
        );

        // g.chart > rect[data-k="1"]:first-child
        assert_eq!(
            rules[1].selectors,
            vec![SvgSelector::Chain {
                subject: CompoundSelector {
                    tag: Some("rect".into()),
                    attrs: vec![AttrMatch {
                        name: "data-k".into(),
                        op: AttrOp::Exact("1".into()),
                    }],
                    first_child: true,
                    ..CompoundSelector::default()
                },
                rest: vec![(
                    SelectorCombinator::Child,
                    CompoundSelector {
                        tag: Some("g".into()),
                        classes: vec!["chart".into()],
                        ..CompoundSelector::default()
                    }
                )],
            }]
        );

        // rect/*comment*/.cell stays a single compound selector, not a descendant combinator.
        assert_eq!(
            rules[2].selectors,
            vec![SvgSelector::Chain {
                subject: CompoundSelector {
                    tag: Some("rect".into()),
                    classes: vec!["cell".into()],
                    ..CompoundSelector::default()
                },
                rest: vec![],
            }]
        );

        // a + b, c ~ d
        assert_eq!(rules[3].selectors.len(), 2);

        // Unknown pseudo-class falls back soundly to Any.
        assert_eq!(rules[4].selectors, vec![SvgSelector::Any]);

        // @media nested rule is retained with its #box selector.
        assert_eq!(
            rules[5].selectors,
            vec![SvgSelector::Chain {
                subject: CompoundSelector {
                    ids: vec!["box".into()],
                    ..CompoundSelector::default()
                },
                rest: vec![],
            }]
        );
    }
}
