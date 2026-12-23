//! What the start tags of an SVG hold, counted in one pass before the XML parser reads
//! them.
//!
//! The parser checks each attribute of an element against every one before it for a
//! duplicate, which is quadratic in the attributes of one element: some 34 seconds for an
//! element of 200,000 attributes. Each element that declares a namespace also copies the
//! namespaces in scope from its parent, checking each against those it holds so far,
//! which is quadratic in the prefixes in scope. Neither can be interrupted. So the
//! attributes of each start tag and the namespace prefixes declared are counted first, in
//! the document after its prolog and in the replacement text of every internal entity,
//! where the parser reads start tags too.
//!
//! The count never falls short of what the parser sees. Comments, CDATA sections and
//! processing instructions are skipped to their ends, as the parser skips them, and quoted
//! values are read to their closing quotes, as the parser reads them; every quoted value in
//! a start tag counts as an attribute, a namespace declaration included. Where the parser
//! would fail (a section or value without its end) nothing after it is read by the parser,
//! and the count stops. Anything else that is not well-formed is read on past, which can
//! only count more.

use std::collections::HashSet;

/// What went past a limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Crowded {
    /// An element with more attributes than [`MAX_ELEMENT_ATTRIBUTES`].
    Attributes,
    /// More namespace prefixes declared than [`MAX_NAMESPACE_PREFIXES`].
    Namespaces,
}

/// The most attributes, namespace declarations included, one element may have. The
/// parser's duplicate check then makes at most half a million comparisons for an element,
/// and some 0.7 seconds of parsing for 8 MiB of such elements, measured. Elements people
/// write have a few dozen at most.
pub(crate) const MAX_ELEMENT_ATTRIBUTES: usize = 1024;

/// The most distinct namespace prefixes, the default namespace counting as one, an SVG may
/// declare. The namespaces in scope for an element are at most these and `xml`, each
/// distinct, so an element that declares one copies at most 33, making some five hundred
/// comparisons: measured, 390,000 such elements parse in half a second, where with 63
/// prefixes in scope they take 1.8 seconds. Drawing programs declare about ten.
pub(crate) const MAX_NAMESPACE_PREFIXES: usize = 32;

/// Counts the attributes of each start tag and the namespace prefixes declared in each of
/// `texts`: the document after its prolog and the replacement texts of its entities.
pub(crate) fn check<'a>(texts: impl IntoIterator<Item = &'a str>) -> Result<(), Crowded> {
    let mut prefixes = HashSet::new();
    for text in texts {
        scan(text, &mut prefixes)?;
    }
    Ok(())
}

/// How far a scan goes between checks of the render deadline.
const STRIDE: usize = 64 * 1024;

fn scan<'a>(text: &'a str, prefixes: &mut HashSet<&'a str>) -> Result<(), Crowded> {
    let bytes = text.as_bytes();
    let mut at = 0usize;
    let mut checked = 0usize;
    loop {
        if at >= checked {
            rustyprint_dom::budget::check_deadline();
            checked = at.saturating_add(STRIDE);
        }
        let Some(open) = text.get(at..).and_then(|rest| rest.find('<')) else {
            return Ok(());
        };
        let start = at + open;
        let rest = text.get(start + 1..).unwrap_or_default();
        // Past the markup that is not a start tag: to its end, or no further if it has none,
        // as the parser stops there.
        let skip = |opening: usize, end: &str| {
            rest.get(opening..)
                .and_then(|inner| inner.find(end))
                .map(|found| start + 1 + opening + found + end.len())
        };
        let next = if rest.starts_with("!--") {
            skip(3, "-->")
        } else if rest.starts_with("![CDATA[") {
            skip(8, "]]>")
        } else if rest.starts_with('?') {
            skip(1, "?>")
        } else if rest.starts_with(['!', '/']) {
            Some(start + 2)
        } else {
            // A start tag, or what the parser fails on, which is counted as one.
            start_tag(text, start + 1, prefixes)?
        };
        match next {
            Some(next) => at = next.max(start + 1),
            None => return Ok(()),
        }
        if at >= bytes.len() {
            return Ok(());
        }
    }
}

/// Counts the start tag whose name begins at `at`; where the scan goes on, or `None` if
/// the parser stops inside it.
fn start_tag<'a>(
    text: &'a str,
    at: usize,
    prefixes: &mut HashSet<&'a str>,
) -> Result<Option<usize>, Crowded> {
    let bytes = text.as_bytes();
    let mut i = at;
    let mut attributes = 0usize;
    // The name before the last `=`, which says what the next value is for.
    let mut name_start = None;
    let mut name: Option<&'a str> = None;
    while let Some(&c) = bytes.get(i) {
        match c {
            b'>' => return Ok(Some(i + 1)),
            // Not well-formed: the tag ends here as far as counting goes, and what follows
            // is read as markup.
            b'<' => return Ok(Some(i)),
            b'\'' | b'"' => {
                let Some(close) = text.get(i + 1..).and_then(|rest| rest.find(c as char)) else {
                    return Ok(None);
                };
                attributes += 1;
                if attributes > MAX_ELEMENT_ATTRIBUTES {
                    return Err(Crowded::Attributes);
                }
                if let Some(declared) = name.take().and_then(namespace_prefix) {
                    prefixes.insert(declared);
                    if prefixes.len() > MAX_NAMESPACE_PREFIXES {
                        return Err(Crowded::Namespaces);
                    }
                }
                i += 1 + close + 1;
                continue;
            }
            b'=' => {
                if let Some(start) = name_start.take() {
                    name = text.get(start..i);
                }
            }
            b' ' | b'\t' | b'\r' | b'\n' | b'/' => {
                if name_start.is_some_and(|start| start < i) {
                    name = name_start.and_then(|start| text.get(start..i));
                }
                name_start = None;
            }
            _ => {
                if name_start.is_none() {
                    name_start = Some(i);
                }
            }
        }
        i += 1;
    }
    Ok(None)
}

/// The prefix an attribute named `name` declares a namespace for: `""` for `xmlns`.
fn namespace_prefix(name: &str) -> Option<&str> {
    if name == "xmlns" {
        Some("")
    } else {
        name.strip_prefix("xmlns:")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attributes(count: usize) -> String {
        (0..count).map(|i| format!(" a{i}='v'")).collect()
    }

    #[test]
    fn each_start_tag_is_counted_against_the_limit() {
        let at = format!("<svg><g{}/></svg>", attributes(MAX_ELEMENT_ATTRIBUTES));
        assert_eq!(check([at.as_str()]), Ok(()));
        let over = format!("<svg><g{}/></svg>", attributes(MAX_ELEMENT_ATTRIBUTES + 1));
        assert_eq!(check([over.as_str()]), Err(Crowded::Attributes));
        // Spread over elements, they are fine.
        let spread = format!("<svg>{}</svg>", "<g a='1' b=\"2\"/>".repeat(5_000));
        assert_eq!(check([spread.as_str()]), Ok(()));
        // Values may hold `>`, quotes of the other kind and `=`.
        let values = format!("<g{}/>", " a='>\"=' ".repeat(MAX_ELEMENT_ATTRIBUTES + 1));
        assert_eq!(check([values.as_str()]), Err(Crowded::Attributes));
    }

    #[test]
    fn what_is_not_a_start_tag_is_not_counted() {
        let many = attributes(MAX_ELEMENT_ATTRIBUTES + 1);
        for text in [
            format!("<svg><!--<g{many}>--></svg>"),
            format!("<svg><![CDATA[<g{many}>]]></svg>"),
            format!("<svg><?pi <g{many}>?></svg>"),
            format!("<svg><g a=\"<g{}\"/></svg>", many.replace('\'', "")),
            format!("<svg></g{many}></svg>"),
        ] {
            assert_eq!(check([text.as_str()]), Ok(()), "{text}");
        }
    }

    #[test]
    fn the_count_stops_where_the_parser_does() {
        let many = attributes(MAX_ELEMENT_ATTRIBUTES + 1);
        // After a comment, a section or a value without its end, the parser reads nothing.
        for text in [
            format!("<svg><!-- <g{many}/>"),
            format!("<svg><g a=\"<g{many}/>"),
        ] {
            assert_eq!(check([text.as_str()]), Ok(()), "{text}");
        }
        // Text that is not well-formed is read on past, and counted.
        let after = format!("<svg><g a b='1' <g{many}/></svg>");
        assert_eq!(check([after.as_str()]), Err(Crowded::Attributes));
    }

    #[test]
    fn replacement_texts_are_counted_too() {
        let crowd = format!("<g{}/>", attributes(MAX_ELEMENT_ATTRIBUTES + 1));
        assert_eq!(
            check(["<svg>&crowd;</svg>", crowd.as_str()]),
            Err(Crowded::Attributes)
        );
    }

    #[test]
    fn distinct_namespace_prefixes_are_counted_across_the_document() {
        let declare = |from: usize, count: usize| -> String {
            (from..from + count)
                .map(|i| format!(" xmlns:p{i}='urn:p'"))
                .collect()
        };
        let at = format!(
            "<svg xmlns='urn:s'><g{}/><g{}/></svg>",
            declare(0, 30),
            declare(30, 1)
        );
        assert_eq!(check([at.as_str()]), Ok(()));
        let over = format!(
            "<svg xmlns='urn:s'><g{}/><g{}/></svg>",
            declare(0, 30),
            declare(30, 2)
        );
        assert_eq!(check([over.as_str()]), Err(Crowded::Namespaces));
        // Declared again and again, a prefix is one.
        let again = format!(
            "<svg>{}</svg>",
            "<g xmlns='urn:s' xmlns:x='urn:x'/>".repeat(10_000)
        );
        assert_eq!(check([again.as_str()]), Ok(()));
        // Spaces around `=` do not hide a declaration.
        let spaced = format!(
            "<svg>{}</svg>",
            (0..33)
                .map(|i| format!("<g xmlns:q{i} = 'u'/>"))
                .collect::<String>()
        );
        assert_eq!(check([spaced.as_str()]), Err(Crowded::Namespaces));
    }
}
