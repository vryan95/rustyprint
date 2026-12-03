//! What the start tags of an SVG hold, counted in one pass before the XML parser reads
//! them.
//!
//! The parser checks each attribute of an element against every one before it for a
//! duplicate, which is quadratic in the attributes of one element: some 34 seconds for an
//! element of 200,000 attributes, which cannot be interrupted. So the attributes of each
//! start tag are counted first, in the document after its prolog and in the replacement
//! text of every internal entity, where the parser reads start tags too.
//!
//! The count never falls short of what the parser sees. Comments, CDATA sections and
//! processing instructions are skipped to their ends, as the parser skips them, and quoted
//! values are read to their closing quotes, as the parser reads them; every quoted value in
//! a start tag counts as an attribute, a namespace declaration included. Where the parser
//! would fail (a section or value without its end) nothing after it is read by the parser,
//! and the count stops. Anything else that is not well-formed is read on past, which can
//! only count more.

/// What went past a limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Crowded {
    /// An element with more attributes than [`MAX_ELEMENT_ATTRIBUTES`].
    Attributes,
}

/// The most attributes, namespace declarations included, one element may have. The
/// parser's duplicate check then makes at most half a million comparisons for an element,
/// and some 0.7 seconds of parsing for 8 MiB of such elements, measured. Elements people
/// write have a few dozen at most.
pub(crate) const MAX_ELEMENT_ATTRIBUTES: usize = 1024;

/// Counts the attributes of each start tag in each of `texts`: the document after its
/// prolog and the replacement texts of its entities.
pub(crate) fn check<'a>(texts: impl IntoIterator<Item = &'a str>) -> Result<(), Crowded> {
    for text in texts {
        scan(text)?;
    }
    Ok(())
}

/// How far a scan goes between checks of the render deadline.
const STRIDE: usize = 64 * 1024;

fn scan(text: &str) -> Result<(), Crowded> {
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
            start_tag(text, start + 1)?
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
fn start_tag(text: &str, at: usize) -> Result<Option<usize>, Crowded> {
    let bytes = text.as_bytes();
    let mut i = at;
    let mut attributes = 0usize;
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
                i += 1 + close + 1;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    Ok(None)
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
}
