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

use resvg::usvg::roxmltree;

/// The tolerance in user units that arcs are flattened to curves with.
const ARC_TOLERANCE: f64 = 0.1;

/// The most curves an arc of any radius is read into: the radius is a 32-bit float.
const MAX_RADIUS: f64 = f32::MAX as f64;

/// CSS pixels for each unit of an absolute length, at most.
const MAX_UNIT: f64 = 96.0;

/// The curves a whole ellipse whose larger radius is `radius` is read into.
fn ellipse_curves(radius: f64) -> u64 {
    let radius = if radius.is_finite() {
        radius.abs().min(MAX_RADIUS)
    } else {
        MAX_RADIUS
    };
    let curves = (1.1163 * radius / ARC_TOLERANCE).powf(1.0 / 6.0).max(4.0);
    // Each quarter of an ellipse rounds up on its own.
    (curves.ceil() as u64).saturating_add(4)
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
                    if let Some(value) = node.attribute(name) {
                        viewport.add_length(value);
                    }
                }
                if let Some(view_box) = node.attribute("viewBox") {
                    numbers(view_box).for_each(|n| viewport.absolute(n.abs()));
                }
            }
            if let Some(value) = node.attribute("font-size") {
                font.add_length(value);
            }
            if let Some(style) = node.attribute("style") {
                font_sizes(style, &mut font);
            }
            if node.tag_name().name() == "style" {
                for text in node.children().filter_map(|child| child.text()) {
                    font_sizes(text, &mut font);
                }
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
            // A keyword such as `larger`, or what cannot be read: at most a fifth larger.
            None => self.relative = self.relative.max(1.2),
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

/// Adds the font sizes set in CSS declarations to `font`: those of `font-size` and of the
/// `font` shorthand, where every number counts, as any may be the size.
fn font_sizes(css: &str, font: &mut Growth) {
    let mut rest = css;
    while let Some(at) = rest.find("font") {
        rest = rest.get(at + "font".len()..).unwrap_or_default();
        let value_start = rest
            .strip_prefix("-size")
            .unwrap_or(rest)
            .trim_start()
            .strip_prefix(':');
        let Some(value) = value_start else {
            continue;
        };
        let end = value.find([';', '}']).unwrap_or(value.len());
        let value = value.get(..end).unwrap_or_default();
        for token in value.split(|c: char| c.is_whitespace() || c == '/' || c == ',') {
            let size = token.starts_with(|c: char| c.is_ascii_digit() || c == '.')
                || matches!(token, "larger" | "smaller");
            if size {
                font.add_length(token);
            }
        }
    }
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
    // `auto`, for an ellipse, takes the other radius.
    let length = |name: &str| {
        element
            .attribute(name)
            .filter(|value| !value.trim().eq_ignore_ascii_case("auto"))
            .map(|value| bounds.length(value))
    };
    match element.tag_name().name() {
        "path" => element.attribute("d").map_or(0, path_data),
        // A move and a line to each further point, and for a polygon a close.
        "polyline" => element
            .attribute("points")
            .map_or(0, |points| numbers(points).count() as u64 / 2),
        "polygon" => element.attribute("points").map_or(0, |points| {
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
                b'Z' => count = count.saturating_add(1),
                b'M' | b'L' | b'H' | b'V' | b'C' | b'S' | b'Q' | b'T' | b'A' => {}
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
        // After a close, numbers start an implicit line, as far as counting goes.
        let current = if current == b'Z' { b'L' } else { current };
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

/// The curves an arc with radii `rx` and `ry` is read into, where no coordinate is larger
/// than `extent`. Radii too small to reach from one end to the other are scaled up until
/// they do, which can make the larger radius as large as the distance between the ends
/// times the ratio of the radii.
fn arc_curves(rx: f64, ry: f64, extent: f64) -> u64 {
    let (small, large) = (rx.abs().min(ry.abs()), rx.abs().max(ry.abs()));
    if small == 0.0 || !small.is_finite() {
        // Read as a line.
        return 1;
    }
    let scaled = large * (2.0 * extent / small).max(1.0);
    ellipse_curves(scaled)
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
        assert_eq!(small, 1 + ellipse_curves(10.0 * 40.0 / 10.0));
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

    #[test]
    fn numbers_in_lists() {
        assert_eq!(
            numbers("0,0 1.5-2 3e1 .5").collect::<Vec<_>>(),
            [0.0, 0.0, 1.5, -2.0, 30.0, 0.5]
        );
        assert_eq!(numbers("a b -").count(), 0);
    }
}
