//! How many path segments an SVG is read into, counted from its markup before it is read,
//! and never fewer than it is read into.
//!
//! A path is read into a segment for each command and each implicit repeat of one. An arc,
//! whether written in path data or made by a circle, an ellipse or a rounded rectangle, is
//! read into cubic curves, as many for a whole ellipse as `(1.1163 × r / 0.1)^(1/6)` for the
//! larger radius `r` in user units, and at least four: a few for a drawing's arcs, but
//! millions for a radius of 10^38. So the radius is bounded from the markup: a plain number
//! or an absolute unit gives it directly; a percentage is of a viewport, no larger than the
//! largest the SVG sets; and `em` and `ex` are of a font size, no larger than the largest
//! the SVG sets, grown by its largest relative font size at every level of nesting.
//!
//! Attributes are looked for by their local name in any namespace, all of them: the library
//! reads one in no namespace or in the SVG, XLink or XML namespace, and the count must not
//! take another of the same name for it.

use resvg::usvg::roxmltree;

/// The tolerance in user units that arcs are flattened to curves with.
const ARC_TOLERANCE: f64 = 0.1;

/// The most curves an arc of any radius is read into: the radius is a 32-bit float.
const MAX_RADIUS: f64 = f32::MAX as f64;

/// CSS pixels for each unit of an absolute length, at most.
const MAX_UNIT: f64 = 96.0;

/// The curves a whole ellipse whose larger radius is `radius` is read into, for a shape,
/// whose lengths the library reads as 32-bit floats: past the largest, it drops the shape.
fn ellipse_curves(radius: f64) -> u64 {
    let radius = if radius.is_finite() {
        radius.abs().min(MAX_RADIUS)
    } else {
        MAX_RADIUS
    };
    curves_of_radius(radius)
}

/// The curves a whole ellipse whose larger radius is `radius`, any 64-bit float, is read
/// into, as the arc flattening works it out: `u64::MAX` for one that overflows.
fn curves_of_radius(radius: f64) -> u64 {
    let curves = (1.1163 * radius.abs() / ARC_TOLERANCE)
        .powf(1.0 / 6.0)
        .max(4.0);
    if !curves.is_finite() {
        return u64::MAX;
    }
    // Each quarter of an ellipse rounds up on its own. The cast saturates.
    (curves.ceil() as u64).saturating_add(4)
}

/// What an arc in path data read into `curves` curves is charged. The path parser buffers
/// an arc's curves and takes them from the front of the buffer one at a time, moving all
/// the rest each time: `curves²/2` moves. Charging a sixty-fourth of the square as well
/// keeps those moves, for all the arcs an SVG has, within 32 times its segment limit, and
/// adds almost nothing for the arcs of a drawing.
fn path_arc_charge(curves: u64) -> u64 {
    curves.saturating_add(curves.saturating_mul(curves) / 64)
}

/// The values of the attributes of `element` with the local name `name`, in any namespace.
fn values<'a>(element: roxmltree::Node<'a, '_>, name: &'a str) -> impl Iterator<Item = &'a str> {
    element
        .attributes()
        .filter(move |attribute| attribute.name() == name)
        .map(|attribute| attribute.value())
}

/// Every node of `xml` in document order, with its depth: 1 for the outermost element.
/// Walks by links between nodes rather than by recursion, however deep they nest.
pub(crate) fn walk<'a, 'input>(
    xml: &'a roxmltree::Document<'input>,
) -> impl Iterator<Item = (roxmltree::Node<'a, 'input>, usize)> {
    let mut next = xml.root().first_child().map(|node| (node, 1));
    std::iter::from_fn(move || {
        let (node, depth) = next?;
        next = match node.first_child() {
            Some(child) => Some((child, depth + 1)),
            None => {
                let mut at = (node, depth);
                loop {
                    if let Some(sibling) = at.0.next_sibling() {
                        break Some((sibling, at.1));
                    }
                    match at.0.parent() {
                        Some(parent) if at.1 > 1 => at = (parent, at.1 - 1),
                        Some(_) | None => break None,
                    }
                }
            }
        };
        Some((node, depth))
    })
}

/// Bounds on what lengths that are not absolute stand for in an SVG.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Bounds {
    /// The largest viewport a percentage can be of, in user units.
    viewport: f64,
    /// The largest font size an `em` can be, in user units.
    font_size: f64,
}

impl Bounds {
    /// The bounds of the SVG `xml`.
    pub fn of(xml: &roxmltree::Document) -> Self {
        let mut deepest = 0i32;
        let mut viewport = Growth::new(300.0);
        let mut font = Growth::new(16.0);
        for (node, depth) in walk(xml).filter(|(node, _)| node.is_element()) {
            deepest = deepest.max(i32::try_from(depth).unwrap_or(i32::MAX));
            if matches!(
                node.tag_name().name(),
                "svg" | "symbol" | "use" | "image" | "pattern" | "marker" | "foreignObject"
            ) {
                for name in ["width", "height"] {
                    values(node, name).for_each(|value| viewport.add_length(value));
                }
                for view_box in values(node, "viewBox") {
                    numbers(view_box).for_each(|n| viewport.absolute(n.abs()));
                }
            }
            values(node, "font-size").for_each(|value| font.add_length(value));
            values(node, "style").for_each(|style| font_sizes(style, &mut font));
            if node.tag_name().name() == "style" {
                // The library joins the text of a style sheet that comments split.
                let text: String = node
                    .children()
                    .filter(roxmltree::Node::is_text)
                    .filter_map(|child| child.text())
                    .collect();
                font_sizes(&text, &mut font);
            }
        }
        let depth = deepest;
        let font_size = font.bound(depth, MAX_RADIUS);
        // A viewport set in `em` is of a font size.
        let viewport = viewport
            .bound(depth, MAX_RADIUS)
            .max(viewport.font_relative * font_size);
        Self {
            viewport: viewport.min(MAX_RADIUS),
            font_size,
        }
    }

    /// The largest value in user units the length `value` can stand for.
    fn length(&self, value: &str) -> f64 {
        match Length::parse(value) {
            Some(Length::Absolute(n)) => n.abs() * MAX_UNIT,
            Some(Length::Percent(n)) => n.abs() / 100.0 * self.viewport,
            Some(Length::FontRelative(n)) => n.abs() * self.font_size,
            // A length the SVG library cannot read either, as one in an unknown unit: it
            // leaves the attribute out.
            None => 0.0,
        }
    }
}

/// The largest value a length of some kind takes: the largest absolute one, grown by the
/// largest relative one at each level of nesting.
struct Growth {
    absolute: f64,
    relative: f64,
    font_relative: f64,
}

impl Growth {
    fn new(initial: f64) -> Self {
        Self {
            absolute: initial,
            relative: 1.0,
            font_relative: 0.0,
        }
    }

    fn absolute(&mut self, value: f64) {
        self.absolute = self.absolute.max(value * MAX_UNIT);
    }

    fn add_length(&mut self, value: &str) {
        match Length::parse(value) {
            Some(Length::Absolute(n)) => self.absolute(n.abs()),
            Some(Length::Percent(n)) => self.relative = self.relative.max(n.abs() / 100.0),
            Some(Length::FontRelative(n)) => {
                self.relative = self.relative.max(n.abs());
                self.font_relative = self.font_relative.max(n.abs());
            }
            // A named size such as `xx-large`, or what cannot be read: at most three steps
            // of a fifth larger, or any number in it, wherever it is.
            None => {
                self.relative = self.relative.max(MAX_NAMED_GROWTH);
                self.any_number(value);
            }
        }
    }

    /// Adds every number in `text` as a length, in the unit that starts what follows it,
    /// whatever comes before it. A number is read from every place one can start, inside a
    /// longer one too, so how the text is split into terms does not matter. A run of the
    /// characters numbers are made of longer than [`MAX_NUMBER_RUN`] counts as infinite,
    /// which keeps the reading linear in the length of the text.
    fn any_number(&mut self, text: &str) {
        let is_number_char =
            |c: char| c.is_ascii_digit() || matches!(c, '.' | '+' | '-' | 'e' | 'E');
        if text
            .split(|c| !is_number_char(c))
            .any(|run| run.len() > MAX_NUMBER_RUN)
        {
            self.relative = f64::INFINITY;
            self.font_relative = f64::INFINITY;
            return;
        }
        let bytes = text.as_bytes();
        for at in 0..bytes.len() {
            let end = number_end(bytes, at);
            if end == at {
                continue;
            }
            // Infinite past the largest float, which is bounded as the largest size.
            let number = text
                .get(at..end)
                .and_then(|number| number.parse::<f64>().ok())
                .map_or(f64::INFINITY, f64::abs);
            let unit = bytes.get(end..).unwrap_or_default();
            let unit_is = |name: &str| {
                unit.get(..name.len())
                    .is_some_and(|start| start.eq_ignore_ascii_case(name.as_bytes()))
            };
            if unit_is("%") {
                self.relative = self.relative.max(number / 100.0);
            } else if unit_is("em") || unit_is("ex") || unit_is("rem") {
                self.relative = self.relative.max(number);
                self.font_relative = self.font_relative.max(number);
            } else {
                // An absolute unit, or none: the library reads the number alone as pixels.
                self.absolute(number);
            }
        }
    }

    fn bound(&self, depth: i32, max: f64) -> f64 {
        let grown = self.absolute * self.relative.powi(depth.saturating_add(1));
        if grown.is_finite() {
            grown.min(max)
        } else {
            max
        }
    }
}

/// The most a named font size grows the font size it is relative to: `xx-large` is three
/// steps of a fifth larger.
const MAX_NAMED_GROWTH: f64 = 1.2 * 1.2 * 1.2;

/// The longest run of the characters numbers are made of that [`Growth::any_number`] reads.
const MAX_NUMBER_RUN: usize = 128;

/// Adds the font sizes set in CSS declarations to `font`: those of `font-size` and of the
/// `font` shorthand.
///
/// The value of a `font` shorthand is not split into terms to find its size, which the
/// library may read from text written in more ways than one: any shorthand counts as the
/// largest named size, and every number in it counts too, as any may be the size. A
/// `font-size` value counts as its length if it is all a number and a known unit, and
/// otherwise in the same way as a shorthand.
///
/// The CSS parser skips comments between the name, the colon and the terms of a value, so
/// they are skipped here too. Every place the text could hold such a declaration counts,
/// inside a comment or a string as well: counting one the library does not read only makes
/// the bound larger.
fn font_sizes(css: &str, font: &mut Growth) {
    let mut rest = css;
    while let Some(at) = rest.find("font") {
        rest = rest.get(at + "font".len()..).unwrap_or_default();
        let (shorthand, name_end) = match rest.strip_prefix("-size") {
            Some(after) => (false, after),
            None => (true, rest),
        };
        if let Some(value) = skip_blanks(name_end).strip_prefix(':') {
            let value = declared_value(skip_blanks(value));
            if shorthand {
                font.relative = font.relative.max(MAX_NAMED_GROWTH);
                font.any_number(value);
            } else {
                font.add_length(value);
            }
        }
    }
}

/// `css` past any white space and comments at its start; an unclosed comment runs to the
/// end.
fn skip_blanks(css: &str) -> &str {
    let mut rest = css.trim_start_matches(|c: char| c.is_ascii_whitespace());
    while let Some(comment) = rest.strip_prefix("/*") {
        rest = comment
            .find("*/")
            .and_then(|end| comment.get(end + 2..))
            .unwrap_or_default()
            .trim_start_matches(|c: char| c.is_ascii_whitespace());
    }
    rest
}

/// The start of `value` up to where the CSS parser ends a declaration's value at the
/// latest: a `;`, a `}` or a `!` outside a comment. A string or a function holding one of
/// them may carry the value further, but the size comes before any string or function in
/// a value the library takes as a font size.
fn declared_value(value: &str) -> &str {
    let bytes = value.as_bytes();
    let mut i = 0;
    while let Some(&byte) = bytes.get(i) {
        match byte {
            b';' | b'}' | b'!' => break,
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i = value
                    .get(i + 2..)
                    .and_then(|comment| comment.find("*/"))
                    .map_or(bytes.len(), |end| i + 2 + end + 2);
            }
            _ => i += 1,
        }
    }
    value.get(..i).unwrap_or(value)
}

/// A length as written: a number and what it is relative to.
#[derive(Debug, PartialEq)]
enum Length {
    /// Without a unit, or in an absolute unit.
    Absolute(f64),
    Percent(f64),
    /// In `em` or `ex`.
    FontRelative(f64),
}

impl Length {
    fn parse(value: &str) -> Option<Self> {
        let value = value.trim();
        let end = number_end(value.as_bytes(), 0);
        let number: f64 = value.get(..end)?.parse().ok()?;
        let unit = value.get(end..)?.trim();
        match unit.to_ascii_lowercase().as_str() {
            "" | "px" | "in" | "cm" | "mm" | "pt" | "pc" | "q" => Some(Self::Absolute(number)),
            "%" => Some(Self::Percent(number)),
            "em" | "ex" | "rem" => Some(Self::FontRelative(number)),
            _ => None,
        }
    }
}

/// The path segments `element` is read into, by itself.
pub(crate) fn of_element(element: roxmltree::Node, bounds: &Bounds) -> u64 {
    // The largest of the lengths `name` gives. `auto`, for an ellipse, takes the other radius.
    let length = |name: &'static str| {
        values(element, name)
            .filter(|value| !value.trim().eq_ignore_ascii_case("auto"))
            .map(|value| bounds.length(value))
            .reduce(f64::max)
    };
    // Each attribute of the name counted, as any of them may be the one read.
    let sum = |name: &'static str, count: fn(&str) -> u64| {
        values(element, name).fold(0u64, |sum, value| sum.saturating_add(count(value)))
    };
    match element.tag_name().name() {
        "path" => sum("d", path_data),
        // A move and a line to each further point, and for a polygon a close.
        "polyline" => sum("points", |points| numbers(points).count() as u64 / 2),
        "polygon" => sum("points", |points| {
            (numbers(points).count() as u64 / 2).saturating_add(1)
        }),
        "line" => 2,
        "circle" => length("r").map_or(0, |r| ellipse_curves(r).saturating_add(2)),
        "ellipse" => {
            let radius = length("rx")
                .into_iter()
                .chain(length("ry"))
                .fold(0.0, f64::max);
            ellipse_curves(radius).saturating_add(2)
        }
        "rect" => {
            let radius = length("rx")
                .into_iter()
                .chain(length("ry"))
                .reduce(f64::max);
            match radius {
                Some(radius) => ellipse_curves(radius).saturating_add(6),
                None => 6,
            }
        }
        _ => 0,
    }
}

/// Upper bound on the number of subpaths a markable shape produces (at least 1 for a basic shape
/// or non-empty path).
pub(crate) fn subpaths_of_element(element: roxmltree::Node) -> u64 {
    match element.tag_name().name() {
        "path" => values(element, "d")
            .fold(0u64, |acc, d| acc.saturating_add(path_subpaths(d)))
            .max(1),
        "polyline" | "polygon" | "line" | "rect" | "circle" | "ellipse" => 1,
        _ => 0,
    }
}

/// Counts explicit `M`/`m` subpaths and implicit subpaths started after a `Z`/`z` command.
fn path_subpaths(d: &str) -> u64 {
    let mut subpaths = 0u64;
    let mut closed = false;
    for byte in d.bytes() {
        if byte.is_ascii_alphabetic() {
            match byte.to_ascii_uppercase() {
                b'E' => {}
                b'M' => {
                    subpaths = subpaths.saturating_add(1);
                    closed = false;
                }
                b'Z' => closed = true,
                b'L' | b'H' | b'V' | b'C' | b'S' | b'Q' | b'T' | b'A' => {
                    if closed {
                        subpaths = subpaths.saturating_add(1);
                        closed = false;
                    }
                }
                _ => break,
            }
        } else if closed && (byte.is_ascii_digit() || matches!(byte, b'+' | b'-' | b'.')) {
            subpaths = subpaths.saturating_add(1);
            closed = false;
        }
    }
    subpaths
}

/// The segments the path data `d` is read into: one for each command and each repeat of
/// one, and for an arc as many curves as its radii can make.
pub(crate) fn path_data(d: &str) -> u64 {
    let bytes = d.as_bytes();
    let mut at = 0;
    let mut count = 0u64;
    let mut command: Option<u8> = None;
    let mut args = [0.0f64; 7];
    let mut filled = 0usize;
    // The largest any coordinate can be: every number so far added up.
    let mut extent = 0.0f64;
    // Whether the last command was a close, after which the parser puts in a move before
    // any command but a move or a close.
    let mut closed = false;
    loop {
        while at < bytes.len() && matches!(bytes.get(at), Some(b' ' | b'\t' | b'\r' | b'\n' | b','))
        {
            at += 1;
        }
        let Some(&byte) = bytes.get(at) else {
            break;
        };
        if byte.is_ascii_alphabetic() {
            match byte.to_ascii_uppercase() {
                b'Z' => {
                    count = count.saturating_add(1);
                    closed = true;
                }
                b'M' => closed = false,
                b'L' | b'H' | b'V' | b'C' | b'S' | b'Q' | b'T' | b'A' => {
                    if closed {
                        count = count.saturating_add(1);
                        closed = false;
                    }
                }
                // The parser stops at what is not a command.
                _ => break,
            }
            command = Some(byte.to_ascii_uppercase());
            filled = 0;
            at += 1;
            continue;
        }
        let Some(current) = command else {
            // A number before any command: the parser stops.
            break;
        };
        // After a close, numbers start an implicit line, as far as counting goes, after the
        // move put in.
        let current = if current == b'Z' {
            if closed {
                count = count.saturating_add(1);
                closed = false;
            }
            b'L'
        } else {
            current
        };
        let arity = arity(current);
        // The two flags of an arc may be written as single digits with nothing between.
        let flag = current == b'A' && matches!(filled, 3 | 4);
        let end = if flag && matches!(byte, b'0' | b'1') {
            at + 1
        } else {
            number_end(bytes, at)
        };
        if end == at {
            break;
        }
        let value: f64 = d
            .get(at..end)
            .and_then(|number| number.parse().ok())
            .unwrap_or(0.0);
        at = end;
        if let Some(slot) = args.get_mut(filled) {
            *slot = value;
        }
        extent += value.abs();
        filled += 1;
        if filled == arity {
            filled = 0;
            let segments = if current == b'A' {
                arc_curves(args[0], args[1], extent)
            } else {
                1
            };
            count = count.saturating_add(segments);
        }
    }
    count
}

/// The numbers each command takes.
fn arity(command: u8) -> usize {
    match command {
        b'H' | b'V' => 1,
        b'C' => 6,
        b'S' | b'Q' => 4,
        b'A' => 7,
        _ => 2,
    }
}

/// What an arc with radii `rx` and `ry` is charged, where no coordinate is larger than
/// `extent`: its curves, and the moves the parser makes for them. The parser works in
/// 64-bit floats, so the radii are not bounded by a 32-bit float. Radii too small to reach
/// from one end to the other are scaled up until they do, which can make the larger radius
/// as large as the distance between the ends times the ratio of the radii.
fn arc_curves(rx: f64, ry: f64, extent: f64) -> u64 {
    let (small, large) = (rx.abs().min(ry.abs()), rx.abs().max(ry.abs()));
    if small == 0.0 {
        // Read as a line.
        return 1;
    }
    // Infinite or not a number: as many as can be.
    let scaled = large * (2.0 * extent / small).max(1.0);
    if !scaled.is_finite() {
        return u64::MAX;
    }
    path_arc_charge(curves_of_radius(scaled))
}

/// Where the number starting at `at` ends: an optional sign, digits with an optional point,
/// and an optional exponent. `at` itself if there is no number.
fn number_end(bytes: &[u8], at: usize) -> usize {
    let digits = |mut i: usize| {
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        i
    };
    let mut i = at;
    if matches!(bytes.get(i), Some(b'+' | b'-')) {
        i += 1;
    }
    let whole = digits(i);
    let mut end = whole;
    if bytes.get(end) == Some(&b'.') {
        end = digits(end + 1);
    }
    if end == i || (end == i + 1 && bytes.get(i) == Some(&b'.')) {
        return at;
    }
    if matches!(bytes.get(end), Some(b'e' | b'E')) {
        let mut exponent = end + 1;
        if matches!(bytes.get(exponent), Some(b'+' | b'-')) {
            exponent += 1;
        }
        let exponent_end = digits(exponent);
        if exponent_end > exponent {
            end = exponent_end;
        }
    }
    end
}

/// The numbers in a list such as `points` or `viewBox`.
fn numbers(list: &str) -> impl Iterator<Item = f64> + '_ {
    let bytes = list.as_bytes();
    let mut at = 0;
    std::iter::from_fn(move || {
        loop {
            let &byte = bytes.get(at)?;
            if byte.is_ascii_digit() || matches!(byte, b'+' | b'-' | b'.') {
                let end = number_end(bytes, at);
                if end > at {
                    let value = list.get(at..end).and_then(|n| n.parse().ok());
                    at = end;
                    return Some(value.unwrap_or(0.0));
                }
            }
            at += 1;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_data_counts_every_segment() {
        for (d, segments) in [
            ("", 0),
            ("M0 0", 1),
            ("M0 0 L1 1", 2),
            // Implicit repeats of the move are lines.
            ("M0 0 1 1 2 2", 3),
            ("M0,0L1,1,2,2,3,3Z", 5),
            ("m0 0h1v1h-1z", 5),
            ("M0 0C1 1 2 2 3 3 4 4 5 5 6 6", 3),
            ("M0 0S1 1 2 2Q1 1 2 2T3 3", 4),
            // Numbers run together.
            ("M0-1.5.5.5L-1e2-1e-2", 3),
            // The parser stops at what it cannot read.
            ("M0 0 L1 1 X 2 2", 2),
            ("1 1 M0 0", 0),
            ("M0 0 L1", 1),
        ] {
            assert_eq!(path_data(d), segments, "{d}");
        }
    }

    #[test]
    fn arcs_count_the_curves_their_radii_make() {
        // Radii of 10 in a drawing of size 20: four curves at the least, plus rounding.
        let small = path_data("M0 0 A10 10 0 0 1 20 0");
        assert_eq!(
            small,
            1 + path_arc_charge(curves_of_radius(10.0 * 40.0 / 10.0))
        );
        assert!(small <= 12, "{small}");
        // Flags written as single digits.
        assert_eq!(path_data("M0 0a10 10 0 1020 0"), small);
        // A radius of 10^38 is millions of curves.
        assert!(path_data("M0 0 A1e38 1e38 0 1 1 1 0") > 3_000_000);
        // A tiny radius against a large one is scaled up to reach the end.
        assert!(path_data("M0 0 A1e-30 1 0 1 1 1 0") > 100_000);
        // A zero radius is a line.
        assert_eq!(path_data("M0 0 A0 5 0 0 1 1 0"), 2);
    }

    #[test]
    fn ellipse_curves_follow_the_flattening() {
        assert_eq!(ellipse_curves(1.0), 8);
        assert_eq!(ellipse_curves(f64::INFINITY), ellipse_curves(MAX_RADIUS));
        assert_eq!(ellipse_curves(f64::NAN), ellipse_curves(MAX_RADIUS));
        // The flattening of a circle of radius 10^38 makes 3,220,802 segments.
        assert!(ellipse_curves(1e38) >= 3_220_800);
    }

    #[test]
    fn lengths_are_read_with_their_units() {
        assert_eq!(Length::parse(" 12 "), Some(Length::Absolute(12.0)));
        assert_eq!(Length::parse("1.5in"), Some(Length::Absolute(1.5)));
        assert_eq!(Length::parse("-3e2PX"), Some(Length::Absolute(-300.0)));
        assert_eq!(Length::parse("50%"), Some(Length::Percent(50.0)));
        assert_eq!(Length::parse("2em"), Some(Length::FontRelative(2.0)));
        assert_eq!(Length::parse("auto"), None);
        assert_eq!(Length::parse("3furlongs"), None);
    }

    fn segments_of(svg: &str) -> u64 {
        let xml = roxmltree::Document::parse(svg).unwrap();
        let bounds = Bounds::of(&xml);
        xml.descendants()
            .filter(roxmltree::Node::is_element)
            .map(|node| of_element(node, &bounds))
            .sum()
    }

    #[test]
    fn shapes_count_the_curves_of_their_corners() {
        let svg = |inner: &str| {
            format!("<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 100 100'>{inner}</svg>")
        };
        assert_eq!(segments_of(&svg("<line/>")), 2);
        assert_eq!(segments_of(&svg("<rect width='10' height='10'/>")), 6);
        assert_eq!(segments_of(&svg("<polyline points='0,0 1,1 2,2'/>")), 3);
        assert_eq!(segments_of(&svg("<polygon points='0,0 1,1 2,2'/>")), 4);
        let circle = segments_of(&svg("<circle r='10'/>"));
        assert!((10..=40).contains(&circle), "{circle}");
        assert!(segments_of(&svg("<circle r='1e38'/>")) > 3_000_000);
        assert!(segments_of(&svg("<rect width='1e38' height='1e38' rx='1e38'/>")) > 3_000_000);
        assert!(segments_of(&svg("<ellipse rx='1' ry='1e38'/>")) > 3_000_000);
    }

    #[test]
    fn relative_radii_are_bounded_by_what_they_are_relative_to() {
        // A percentage of a viewport of 100: small.
        let small = segments_of(
            "<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 100 100'>\
             <circle r='40%'/></svg>",
        );
        assert!(small < 100, "{small}");
        // A percentage of a viewport of 10^36.
        let large = segments_of(
            "<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 1e36 1e36'>\
             <circle r='40%'/></svg>",
        );
        assert!(large > 1_000_000, "{large}");
        // An `em` of a font size set to 10^30, then grown a hundred million times.
        let em = segments_of(
            "<svg xmlns='http://www.w3.org/2000/svg'><g font-size='1e30'>\
             <circle r='1e8em'/></g></svg>",
        );
        assert!(em > 3_000_000, "{em}");
        // Font sizes in style sheets and in `font` count as well.
        for style in [
            "<style>g{font-size:1e30px}</style>",
            "<style>g{font:bold 1e30px serif}</style>",
        ] {
            let em = segments_of(&format!(
                "<svg xmlns='http://www.w3.org/2000/svg'>{style}<g><circle r='1e8em'/></g></svg>"
            ));
            assert!(em > 3_000_000, "{style}: {em}");
        }
        // Relative font sizes grow at each level of nesting.
        let nested = segments_of(&format!(
            "<svg xmlns='http://www.w3.org/2000/svg'>{}<circle r='1em'/>{}</svg>",
            "<g font-size='1000em'>".repeat(12),
            "</g>".repeat(12)
        ));
        assert!(nested > 3_000_000, "{nested}");
    }

    /// The segments the SVG library reads `svg` into.
    fn segments_read(svg: &str) -> u64 {
        use resvg::usvg;
        fn count(group: &usvg::Group) -> u64 {
            group
                .children()
                .iter()
                .map(|child| match child {
                    usvg::Node::Group(group) => count(group),
                    usvg::Node::Path(path) => path.data().verbs().len() as u64,
                    usvg::Node::Image(_) | usvg::Node::Text(_) => 0,
                })
                .sum()
        }
        let tree = usvg::Tree::from_str(svg, &usvg::Options::default()).unwrap();
        count(tree.root())
    }

    #[test]
    fn the_count_is_never_less_than_what_the_library_reads() {
        for inner in [
            "<circle r='10'/>",
            "<circle r='1e30'/>",
            "<circle r='3e38'/>",
            "<circle r='40%'/>",
            "<circle r='2em' font-size='1e20'/>",
            "<g font-size='1e10'><g font-size='1e10em'><circle r='1em'/></g></g>",
            "<ellipse rx='5' ry='1e25'/>",
            "<ellipse rx='auto' ry='1e25'/>",
            "<rect width='1e38' height='1e38' rx='1e38'/>",
            "<rect width='100' height='100' rx='5%'/>",
            "<path d='M0 0 A1e12 1e12 0 1 1 1 0'/>",
            "<path d='M0 0 A1e15 1 30 1 0 1e10 5'/>",
            "<path d='M0 0 A1e-12 1 0 1 1 1 0 a1 1 0 1 1 2 2z'/>",
            "<path d='M0 0 L1 1 2 2 3 3 Q4 4 5 5 T6 6 C1 1 2 2 3 3 S4 4 5 5 H9 V9 Z'/>",
            "<polyline points='0,0 1,1 2,2 3,3'/>",
            "<polygon points='0,0 1,1 2,2'/>",
            "<line x2='5' y2='5'/>",
        ] {
            let svg = format!(
                "<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 1e30 1e30' width='10' \
                 height='10' stroke='black'>{inner}</svg>"
            );
            let counted = segments_of(&svg);
            let read = segments_read(&svg);
            assert!(counted >= read, "{inner}: counted {counted}, read {read}");
        }
    }

    /// SVGs whose count was once below what the SVG library reads them into.
    const UNDERCOUNTED: [&str; 14] = [
        // An attribute in another namespace comes first, and has the same local name as the
        // one the library reads.
        "<circle xmlns:f='urn:foreign' f:r='1' r='1e12'/>",
        "<ellipse xmlns:f='urn:foreign' f:rx='1' f:ry='1' rx='1e12' ry='1e12'/>",
        "<rect xmlns:f='urn:foreign' width='1e12' height='1e12' f:rx='1' rx='1e12'/>",
        "<path xmlns:f='urn:foreign' f:d='M0 0' d='M0 0 A1e12 1e12 0 1 1 1 0'/>",
        "<polyline xmlns:f='urn:foreign' f:points='0 0' points='0,0 1,1 2,2 3,3'/>",
        // A line after a close starts with a move the parser puts in.
        "<path d='M0 0L10 0ZL10 10L0 10Z'/>",
        // What a percentage or an `em` is of, set in another namespace first.
        "<g xmlns:f='urn:foreign' f:font-size='1' font-size='1e20'><circle r='1e10em'/></g>",
        // A font size in a style sheet split by a comment, which the library joins.
        "<style>g{font-<!-- -->size:1e20px}</style><g><circle r='1e10em'/></g>",
        // A font size with a comment in its declaration, or a sign.
        "<style>g{font-size/*x*/:1e20px}</style><g><circle r='1e10em'/></g>",
        "<style>g{font-size:/*;*/1e20px}</style><g><circle r='1e10em'/></g>",
        "<style>g{font-size:+1e20px}</style><g><circle r='1e10em'/></g>",
        "<g style='font-size/*x*/:1e20px'><circle r='1e10em'/></g>",
        "<g style='font-size:/*;*/1e20px'><circle r='1e10em'/></g>",
        "<g style='font-size:+1e20px'><circle r='1e10em'/></g>",
    ];

    #[test]
    fn the_count_reads_attributes_as_the_library_does() {
        for inner in UNDERCOUNTED {
            let svg = format!(
                "<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 1e30 1e30' width='10' \
                 height='10' stroke='black'>{inner}</svg>"
            );
            let counted = segments_of(&svg);
            let read = segments_read(&svg);
            assert!(counted >= read, "{inner}: counted {counted}, read {read}");
        }
        // A viewport set in another namespace first.
        let viewport = segments_of(
            "<svg xmlns='http://www.w3.org/2000/svg' xmlns:f='urn:foreign' \
             f:viewBox='0 0 1 1' viewBox='0 0 1e36 1e36'><circle r='40%'/></svg>",
        );
        assert!(viewport > 1_000_000, "{viewport}");
    }

    #[test]
    fn named_font_sizes_grow_as_much_as_the_library_grows_them() {
        // `xx-large` is the font size it is in made larger by a fifth three times over, at
        // each level of nesting.
        // The size may be written directly against the family, with nothing between them.
        for (sheet, open) in [
            ("", "<g font-size='xx-large'>"),
            ("", "<g style='font-size:xx-large'>"),
            ("", "<g style='font:xx-large serif'>"),
            ("", "<g style='font:xx-large\"serif\"'>"),
            ("", "<g style='font:italic xx-large\"serif\"'>"),
            ("<style>g{font:xx-large\"serif\"}</style>", "<g>"),
            ("<style>g{font:bold xx-large'serif'}</style>", "<g>"),
        ] {
            let svg = format!(
                "<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 1e30 1e30' width='10' \
                 height='10' stroke='black'>{sheet}{}<circle r='1e20em'/>{}</svg>",
                open.repeat(40),
                "</g>".repeat(40)
            );
            let counted = segments_of(&svg);
            let read = segments_read(&svg);
            assert!(
                counted >= read,
                "{sheet}{open}: counted {counted}, read {read}"
            );
        }
    }

    #[test]
    fn font_values_count_every_number_and_named_size_however_they_are_written() {
        // What the size of a `font` shorthand or a `font-size` declaration may be, whatever
        // separates it from what is next to it.
        let bound = |css: &str| {
            let mut font = Growth::new(16.0);
            font_sizes(css, &mut font);
            font.bound(0, MAX_RADIUS)
        };
        for css in [
            "font:1e20px\"serif\"",
            "font:bold 1e20px'serif'",
            "font:x1e20px",
            "font:0.1e21px",
            "font-size:1e20px/**/",
            "font-size:a1e20",
            "font-size : 1e20px!important",
        ] {
            assert!(bound(css) >= 1e20, "{css}: {}", bound(css));
        }
        for css in [
            "font:xx-large\"serif\"",
            "font:larger",
            "font:anything",
            "font-size:xx-large",
            "font-size:XX-LARGE",
        ] {
            assert!(
                bound(css) >= 16.0 * MAX_NAMED_GROWTH,
                "{css}: {}",
                bound(css)
            );
        }
        // A length read as a whole is taken as it is.
        assert_eq!(bound("font-size:12px"), 12.0 * MAX_UNIT);
        // A run of number characters too long to read every number in counts as infinite.
        let long = format!("font:{}px serif", "1".repeat(MAX_NUMBER_RUN + 1));
        assert_eq!(bound(&long), MAX_RADIUS);
    }

    #[test]
    fn a_close_followed_by_a_line_counts_the_move_put_in() {
        // Move, line, close, the move put in, two lines, close.
        assert_eq!(path_data("M0 0L10 0ZL10 10L0 10Z"), 7);
        // No move is put in before a move or a close.
        assert_eq!(path_data("M0 0L1 1ZM5 5L6 6Z"), 6);
        assert_eq!(path_data("M0 0L1 1ZZ"), 4);
    }

    #[test]
    fn path_arcs_are_bounded_through_the_parser_s_own_arithmetic() {
        // Radii past the largest 32-bit float are kept as 64-bit floats while the arc is
        // flattened, and make more curves than any limit.
        for d in [
            "M0 0 A1e300 1e300 0 1 1 1 0",
            "M0 0 A1e60 1e60 0 1 1 1 0",
            // Scaled up to reach an end point far away.
            "M0 0 A1 1e-200 0 1 1 1e100 0",
            // A radius that overflows.
            "M0 0 A1e400 1e400 0 1 1 1 0",
        ] {
            assert!(path_data(d) > u64::MAX / 128, "{d}");
        }
    }

    #[test]
    fn a_path_arc_counts_the_moves_its_curves_take_in_the_parser() {
        // The parser buffers an arc's curves and takes them from the front one at a time,
        // moving the rest each time: n²/2 moves for n curves. An arc of about 100,000
        // curves is charged for them.
        let r = 100_000f64.powi(6) * ARC_TOLERANCE / 1.1163;
        let count = path_data(&format!("M0 0 A{r:e} {r:e} 0 1 1 1 0"));
        assert!(count >= 100_000u64.pow(2) / 64, "{count}");
        // An arc of a drawing is barely charged more than its curves.
        let small = path_data("M0 0 A10 10 0 0 1 20 0");
        assert!(small <= 16, "{small}");
    }

    #[test]
    fn numbers_in_lists() {
        assert_eq!(
            numbers("0,0 1.5-2 3e1 .5").collect::<Vec<_>>(),
            [0.0, 0.0, 1.5, -2.0, 30.0, 0.5]
        );
        assert_eq!(numbers("a b -").count(), 0);
    }
}
