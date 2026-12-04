//! The vector profile of requirements 5.1 and 5.2: every feature listed there is drawn with
//! PDF path and graphics-state operators, with no warning and no image object, whether the
//! SVG is a file in an `<img>` or an inline `<svg>` element.
//!
//! Run with `cargo test -p rustyprint --test svg_profile`.

use std::collections::BTreeSet;

use lopdf::{Document, Object};
use rustyprint::{RenderOptions, render};

/// A box drawn after the SVG, proving the rest of the page still renders.
const MARK: &str = "<div style='width:10px;height:10px;background:#123456'></div>";
const MARK_COLOR: [u8; 3] = [0x12, 0x34, 0x56];

/// What a rendered PDF holds, read from its structure.
struct Pdf {
    /// Every operator of the page content and of the form XObjects it draws, in order.
    ops: Vec<lopdf::content::Operation>,
    /// Every graphics state parameter dictionary.
    states: Vec<lopdf::Dictionary>,
    images: usize,
}

impl Pdf {
    fn read(bytes: &[u8]) -> Self {
        let doc = Document::load_mem(bytes).expect("valid PDF");
        let mut ops = Vec::new();
        for page in doc.get_pages().values() {
            let content = doc.get_page_content(*page);
            ops.extend(
                lopdf::content::Content::decode(&content)
                    .expect("operators")
                    .operations,
            );
        }
        let mut states = Vec::new();
        let mut images = 0;
        for object in doc.objects.values() {
            let dict = match object {
                Object::Dictionary(dict) => dict,
                Object::Stream(stream) => {
                    let subtype = stream.dict.get(b"Subtype").and_then(Object::as_name);
                    match subtype {
                        Ok(b"Image") => images += 1,
                        Ok(b"Form") => {
                            let content = stream
                                .decompressed_content()
                                .unwrap_or_else(|_| stream.content.clone());
                            if let Ok(content) = lopdf::content::Content::decode(&content) {
                                ops.extend(content.operations);
                            }
                        }
                        _ => {}
                    }
                    &stream.dict
                }
                _ => continue,
            };
            let is_state = dict
                .get(b"Type")
                .and_then(Object::as_name)
                .is_ok_and(|name| name == b"ExtGState")
                || dict.has(b"ca")
                || dict.has(b"CA")
                || dict.has(b"BM");
            if is_state {
                states.push(dict.clone());
            }
        }
        Self {
            ops,
            states,
            images,
        }
    }

    fn operators(&self) -> BTreeSet<String> {
        self.ops.iter().map(|op| op.operator.clone()).collect()
    }

    fn has(&self, operator: &str) -> bool {
        self.ops.iter().any(|op| op.operator == operator)
    }

    fn count(&self, operator: &str) -> usize {
        self.ops.iter().filter(|op| op.operator == operator).count()
    }

    /// The operands of every `operator`, as numbers.
    fn operands(&self, operator: &str) -> Vec<Vec<f32>> {
        self.ops
            .iter()
            .filter(|op| op.operator == operator)
            .map(|op| op.operands.iter().filter_map(number).collect())
            .collect()
    }

    /// Every RGB colour set for filling (`rg`) or stroking (`RG`).
    fn colors(&self, operator: &str) -> Vec<[u8; 3]> {
        self.operands(operator)
            .into_iter()
            .filter(|operands| operands.len() == 3)
            .map(|c| {
                [
                    (c[0] * 255.0).round() as u8,
                    (c[1] * 255.0).round() as u8,
                    (c[2] * 255.0).round() as u8,
                ]
            })
            .collect()
    }

    /// The values of `key` in every graphics state.
    fn state_numbers(&self, key: &[u8]) -> Vec<f32> {
        self.states
            .iter()
            .filter_map(|state| state.get(key).ok().and_then(number))
            .collect()
    }

    fn blend_modes(&self) -> Vec<String> {
        self.states
            .iter()
            .filter_map(|state| state.get(b"BM").ok())
            .filter_map(|mode| match mode {
                Object::Name(name) => Some(String::from_utf8_lossy(name).into_owned()),
                Object::Array(names) => names
                    .first()
                    .and_then(|name| name.as_name().ok())
                    .map(|name| String::from_utf8_lossy(name).into_owned()),
                _ => None,
            })
            .collect()
    }
}

fn number(object: &Object) -> Option<f32> {
    match object {
        Object::Integer(i) => Some(*i as f32),
        Object::Real(r) => Some(*r),
        _ => None,
    }
}

/// Renders `svg` as a file in an `<img>` and as an inline `<svg>` element, and checks for each
/// that it gave no warning, holds no image, and drew the marker after it.
fn render_vector(name: &str, svg: &str) -> [(&'static str, Pdf); 2] {
    let mut options = RenderOptions::default();
    options
        .assets
        .files
        .insert("profile.svg".into(), svg.as_bytes().to_vec());
    let file = render(&format!("<img src='profile.svg'>{MARK}"), &options).expect("renders");
    let inline = render(&format!("{svg}{MARK}"), &RenderOptions::default()).expect("renders");
    [("file", file), ("inline", inline)].map(|(how, out)| {
        assert!(
            out.warnings.is_empty(),
            "{name} ({how}): expected no warning, got {:?}",
            out.warnings
        );
        let pdf = Pdf::read(&out.pdf);
        assert_eq!(pdf.images, 0, "{name} ({how}): expected no image object");
        assert!(
            pdf.colors("rg").contains(&MARK_COLOR),
            "{name} ({how}): the marker after the SVG is not drawn"
        );
        (how, pdf)
    })
}

fn svg(size: &str, body: &str) -> String {
    format!("<svg xmlns='http://www.w3.org/2000/svg' {size}>{body}</svg>")
}

// ---------------------------------------------------------------------------
// 5.1 Structure
// ---------------------------------------------------------------------------

#[test]
fn profile_root_with_and_without_view_box_and_size() {
    let body = "<rect x='2' y='2' width='16' height='16' fill='#2A7F3B'/>";
    for size in [
        "width='20' height='20'",
        "viewBox='0 0 20 20'",
        "viewBox='0 0 20 20' width='40' height='40'",
        "",
        "width='20'",
        "height='20' viewBox='0 0 20 20'",
    ] {
        for (how, pdf) in render_vector(size, &svg(size, body)) {
            assert!(
                pdf.colors("rg").contains(&[0x2A, 0x7F, 0x3B]),
                "{size} ({how}): the rectangle is not drawn"
            );
            assert!(pdf.has("f") || pdf.has("f*"), "{size} ({how}): no fill");
        }
    }
}

#[test]
fn profile_groups_defs_symbols_uses_and_nested_svgs() {
    let body = "<defs><rect id='r' width='4' height='4' fill='#A01010'/></defs>\
                <symbol id='s' viewBox='0 0 10 10'><circle cx='5' cy='5' r='5' fill='#10A010'/></symbol>\
                <g fill='#1010A0'><rect x='10' width='4' height='4'/></g>\
                <use href='#r' x='20'/>\
                <use xlink:href='#r' x='30' xmlns:xlink='http://www.w3.org/1999/xlink'/>\
                <use href='#s' x='0' y='10' width='10' height='10'/>\
                <svg x='20' y='20' width='10' height='10' viewBox='0 0 1 1'>\
                  <rect width='1' height='1' fill='#A0A010'/></svg>";
    for (how, pdf) in render_vector("structure", &svg("width='40' height='40'", body)) {
        let colors = pdf.colors("rg");
        for color in [
            [0xA0, 0x10, 0x10],
            [0x10, 0xA0, 0x10],
            [0x10, 0x10, 0xA0],
            [0xA0, 0xA0, 0x10],
        ] {
            assert!(colors.contains(&color), "{how}: {color:?} not drawn");
        }
        // The rectangle in `<defs>` is drawn by its two `<use>` elements only.
        assert_eq!(
            colors.iter().filter(|c| **c == [0xA0, 0x10, 0x10]).count(),
            2,
            "{how}"
        );
    }
}

#[test]
fn profile_every_transform() {
    for transform in [
        "translate(5 5)",
        "translate(5)",
        "scale(2)",
        "scale(2 0.5)",
        "rotate(30)",
        "rotate(30 10 10)",
        "skewX(20)",
        "skewY(20)",
        "matrix(1 0.2 0.3 1 2 3)",
        "translate(10,10) rotate(45) scale(0.5) skewX(10)",
    ] {
        let body = format!(
            "<g transform='{transform}'><rect width='8' height='8' fill='#305070'/></g>\
             <rect transform='{transform}' x='1' width='2' height='2' fill='#703050'/>"
        );
        for (how, pdf) in render_vector(transform, &svg("width='40' height='40'", &body)) {
            assert!(
                pdf.has("cm"),
                "{transform} ({how}): no transformation matrix"
            );
            let colors = pdf.colors("rg");
            assert!(colors.contains(&[0x30, 0x50, 0x70]), "{transform} ({how})");
            assert!(colors.contains(&[0x70, 0x30, 0x50]), "{transform} ({how})");
        }
    }
}

#[test]
fn profile_display_none_and_visibility_hidden_draw_nothing_without_a_warning() {
    let body = "<rect width='10' height='10' fill='#0F0F70'/>\
                <rect display='none' width='10' height='10' fill='#EE0000'/>\
                <g style='display:none'><rect width='10' height='10' fill='#EE0001'/></g>\
                <rect visibility='hidden' width='10' height='10' fill='#EE0002'/>\
                <g visibility='hidden'><rect width='10' height='10' fill='#EE0003'/>\
                  <rect visibility='visible' x='10' width='10' height='10' fill='#0F700F'/></g>";
    for (how, pdf) in render_vector("hidden", &svg("width='20' height='10'", body)) {
        let colors = pdf.colors("rg");
        assert!(colors.contains(&[0x0F, 0x0F, 0x70]), "{how}");
        assert!(colors.contains(&[0x0F, 0x70, 0x0F]), "{how}: visible child");
        for hidden in 0..4u8 {
            assert!(
                !colors.contains(&[0xEE, 0, hidden]),
                "{how}: {hidden} drawn"
            );
        }
    }
}

#[test]
fn profile_non_rendering_attributes_are_accepted_without_a_warning() {
    let body = "<rect role='img' aria-label='a box' aria-hidden='false' tabindex='0' \
                class='box' id='box' data-kind='box' data-x='1' \
                width='10' height='10' fill='#336699'/>";
    let root = "width='10' height='10' role='img' aria-labelledby='t' tabindex='-1' \
                class='chart' id='chart' data-chart='1' version='1.1' baseProfile='full' \
                xml:space='preserve' xml:lang='en'";
    for (how, pdf) in render_vector("attributes", &svg(root, body)) {
        assert!(pdf.colors("rg").contains(&[0x33, 0x66, 0x99]), "{how}");
    }
}

// ---------------------------------------------------------------------------
// 5.2 Shapes and paint
// ---------------------------------------------------------------------------

#[test]
fn profile_every_shape() {
    let body = "<rect x='1' y='1' width='10' height='8' rx='2' ry='3' fill='#010203'/>\
                <rect x='12' y='1' width='6' height='6' rx='2' fill='#010204'/>\
                <circle cx='25' cy='5' r='4' fill='#010205'/>\
                <ellipse cx='35' cy='5' rx='4' ry='2' fill='#010206'/>\
                <line x1='0' y1='12' x2='40' y2='12' stroke='#010207'/>\
                <polyline points='0,15 5,20 10,15 15,20' fill='none' stroke='#010208'/>\
                <polygon points='20,15 25,20 30,15' fill='#010209'/>\
                <path d='M32 15 L38 15 L35 20 Z' fill='#01020A'/>";
    for (how, pdf) in render_vector("shapes", &svg("width='40' height='22'", body)) {
        let fills = pdf.colors("rg");
        for blue in [3u8, 4, 5, 6, 9, 10] {
            assert!(fills.contains(&[1, 2, blue]), "{how}: fill {blue}");
        }
        let strokes = pdf.colors("RG");
        for blue in [7u8, 8] {
            assert!(strokes.contains(&[1, 2, blue]), "{how}: stroke {blue}");
        }
        // Rounded corners, circles and ellipses are curves.
        assert!(pdf.count("c") >= 12, "{how}: {:?}", pdf.operators());
        assert!(pdf.has("S"), "{how}: no stroke");
    }
}

#[test]
fn profile_every_path_command() {
    let commands = [
        (
            "absolute",
            "M2 2 L10 2 H14 V8 C14 10 16 10 16 12 S18 14 20 14 Q22 16 24 14 T28 14 A4 3 20 0 1 34 14 A4 4 0 1 0 38 18 Z",
        ),
        (
            "relative",
            "m2 2 l8 0 h4 v6 c0 2 2 2 2 4 s2 2 4 2 q2 2 4 0 t4 0 a4 3 20 0 1 6 0 a4 4 0 1 0 4 4 z",
        ),
        ("implicit", "M2 2 4 4 6 2 L8 4 10 2 12 4 m2 0 2 2 2 -2 z"),
    ];
    for (name, d) in commands {
        let body = format!(
            "<path d='{d}' fill='none' stroke='#204060'/>\
             <path transform='translate(0 20)' d='{d}' fill='#406020'/>"
        );
        for (how, pdf) in render_vector(name, &svg("width='40' height='40'", &body)) {
            assert!(
                pdf.colors("RG").contains(&[0x20, 0x40, 0x60]),
                "{name} ({how})"
            );
            assert!(
                pdf.colors("rg").contains(&[0x40, 0x60, 0x20]),
                "{name} ({how})"
            );
            for operator in ["m", "l", "S"] {
                assert!(pdf.has(operator), "{name} ({how}): no `{operator}`");
            }
            if name != "implicit" {
                assert!(
                    pdf.has("c"),
                    "{name} ({how}): curves and arcs are not curves"
                );
                assert!(pdf.has("h"), "{name} ({how}): no closed path");
            }
        }
    }
}

#[test]
fn profile_every_color_syntax() {
    let colors: &[(&str, [u8; 3])] = &[
        ("red", [255, 0, 0]),
        ("rebeccapurple", [0x66, 0x33, 0x99]),
        ("CornflowerBlue", [0x64, 0x95, 0xED]),
        ("#0a0", [0, 0xAA, 0]),
        ("#0a08", [0, 0xAA, 0]),
        ("#123456", [0x12, 0x34, 0x56]),
        ("#12345680", [0x12, 0x34, 0x56]),
        ("rgb(10, 20, 30)", [10, 20, 30]),
        ("rgb(10%, 20%, 30%)", [26, 51, 77]),
        ("rgba(40, 50, 60, 0.5)", [40, 50, 60]),
        ("hsl(120, 100%, 25%)", [0, 128, 0]),
        ("hsla(240, 100%, 50%, 0.5)", [0, 0, 255]),
    ];
    for (value, rgb) in colors {
        let body = format!(
            "<rect width='10' height='10' fill='{value}'/>\
             <rect x='12' width='10' height='10' fill='none' stroke='{value}'/>"
        );
        for (how, pdf) in render_vector(value, &svg("width='30' height='12'", &body)) {
            let near = |found: &[u8; 3]| found.iter().zip(rgb).all(|(a, b)| a.abs_diff(*b) <= 1);
            assert!(pdf.colors("rg").iter().any(near), "{value} ({how}): fill");
            assert!(pdf.colors("RG").iter().any(near), "{value} ({how}): stroke");
        }
    }
    // Colours with an alpha are drawn translucent.
    for value in [
        "#0a08",
        "#12345680",
        "rgba(40, 50, 60, 0.5)",
        "hsla(240, 100%, 50%, 0.5)",
    ] {
        let body = format!("<rect width='10' height='10' fill='{value}'/>");
        for (how, pdf) in render_vector(value, &svg("width='10' height='10'", &body)) {
            assert!(
                pdf.state_numbers(b"ca")
                    .iter()
                    .any(|a| *a > 0.4 && *a < 0.6),
                "{value} ({how}): no fill alpha"
            );
        }
    }
    // `currentColor` takes `color`; `none` and `transparent` paint nothing.
    let body = "<g color='#5A6B7C'><rect width='10' height='10' fill='currentColor'/>\
                <rect x='12' width='6' height='6' fill='none' stroke='currentColor'/></g>\
                <rect width='10' height='10' fill='none'/>\
                <rect width='10' height='10' fill='transparent' stroke='transparent'/>";
    for (how, pdf) in render_vector("keywords", &svg("width='20' height='10'", body)) {
        assert!(pdf.colors("rg").contains(&[0x5A, 0x6B, 0x7C]), "{how}");
        assert!(pdf.colors("RG").contains(&[0x5A, 0x6B, 0x7C]), "{how}");
        // The marker's fill, the two `currentColor` paints and nothing else.
        assert_eq!(
            pdf.count("f") + pdf.count("f*"),
            2,
            "{how}: {:?}",
            pdf.operators()
        );
    }
}

#[test]
fn profile_fill_rule_and_clip_rule() {
    let star = "M10 0 L16 20 L0 7 L20 7 L4 20 Z";
    let body = format!(
        "<path d='{star}' fill='#102030' fill-rule='evenodd'/>\
         <path d='{star}' transform='translate(20)' fill='#203040' fill-rule='nonzero'/>\
         <clipPath id='e'><path d='{star}' clip-rule='evenodd'/></clipPath>\
         <clipPath id='n'><path d='{star}' clip-rule='nonzero'/></clipPath>\
         <rect y='20' width='20' height='20' fill='#304050' clip-path='url(#e)' transform='translate(0 20)'/>\
         <rect x='20' y='20' width='20' height='20' fill='#405060' clip-path='url(#n)'/>"
    );
    for (how, pdf) in render_vector("rules", &svg("width='40' height='60'", &body)) {
        assert!(pdf.has("f*"), "{how}: no even-odd fill");
        assert!(pdf.has("f"), "{how}: no nonzero fill");
        assert!(pdf.has("W*"), "{how}: no even-odd clip");
        assert!(pdf.has("W"), "{how}: no nonzero clip");
        let fills = pdf.colors("rg");
        assert!(fills.contains(&[0x30, 0x40, 0x50]), "{how}");
        assert!(fills.contains(&[0x40, 0x50, 0x60]), "{how}");
    }
}

#[test]
fn profile_every_stroke_property() {
    let body = "<path d='M2 2 L20 10 L2 18' fill='none' stroke='#112233' stroke-width='3' \
                stroke-linecap='round' stroke-linejoin='bevel' stroke-miterlimit='7' \
                stroke-dasharray='4 2 1' stroke-dashoffset='1.5'/>\
                <path d='M22 2 L38 10 L22 18' fill='none' stroke='#112234' stroke-width='2' \
                stroke-linecap='square' stroke-linejoin='round'/>\
                <path d='M2 22 L20 30 L2 38' fill='none' stroke='#112235' \
                stroke-linecap='butt' stroke-linejoin='miter' stroke-miterlimit='2'/>";
    for (how, pdf) in render_vector("strokes", &svg("width='40' height='40'", body)) {
        // Lengths are in points: the SVG's CSS pixels at 0.75 points each.
        const PT: f32 = 0.75;
        let near = |a: f32, b: f32| (a - b).abs() < 0.001;
        let widths: Vec<f32> = pdf.operands("w").into_iter().flatten().collect();
        for width in [3.0, 2.0, 1.0] {
            assert!(
                widths.iter().any(|w| near(*w, width * PT)),
                "{how}: {widths:?}"
            );
        }
        let caps: Vec<f32> = pdf.operands("J").into_iter().flatten().collect();
        for cap in [0.0, 1.0, 2.0] {
            assert!(caps.contains(&cap), "{how}: cap {cap} in {caps:?}");
        }
        let joins: Vec<f32> = pdf.operands("j").into_iter().flatten().collect();
        for join in [0.0, 1.0, 2.0] {
            assert!(joins.contains(&join), "{how}: join {join} in {joins:?}");
        }
        let limits: Vec<f32> = pdf.operands("M").into_iter().flatten().collect();
        assert!(
            limits.contains(&7.0) && limits.contains(&2.0),
            "{how}: {limits:?}"
        );
        // An odd dash list is repeated to an even one, with its offset.
        let dash = pdf
            .ops
            .iter()
            .find(|op| op.operator == "d")
            .unwrap_or_else(|| panic!("{how}: no dash pattern"));
        let pattern: Vec<f32> = dash.operands[0]
            .as_array()
            .expect("dash array")
            .iter()
            .filter_map(number)
            .collect();
        let expected = [4.0, 2.0, 1.0, 4.0, 2.0, 1.0].map(|d| d * PT);
        assert_eq!(pattern.len(), expected.len(), "{how}: {pattern:?}");
        assert!(
            pattern.iter().zip(expected).all(|(a, b)| near(*a, b)),
            "{how}: {pattern:?}"
        );
        let offset = number(&dash.operands[1]).unwrap_or(f32::NAN);
        assert!(near(offset, 1.5 * PT), "{how}: offset {offset}");
    }
}

#[test]
fn profile_opacity_fill_opacity_stroke_opacity_and_group_opacity() {
    let body = "<rect width='10' height='10' fill='#AA0000' opacity='0.5'/>\
                <rect x='12' width='10' height='10' fill='#00AA00' fill-opacity='0.25'/>\
                <rect x='24' width='10' height='10' fill='none' stroke='#0000AA' stroke-opacity='0.75'/>\
                <g opacity='0.4'>\
                  <rect y='12' width='20' height='10' fill='#AAAA00'/>\
                  <rect x='10' y='12' width='20' height='10' fill='#00AAAA'/>\
                </g>";
    for (how, pdf) in render_vector("opacity", &svg("width='40' height='24'", body)) {
        let fill = pdf.state_numbers(b"ca");
        let stroke = pdf.state_numbers(b"CA");
        let near = |list: &[f32], value: f32| list.iter().any(|a| (a - value).abs() < 0.01);
        assert!(near(&fill, 0.5), "{how}: element opacity, {fill:?}");
        assert!(near(&fill, 0.25), "{how}: fill-opacity, {fill:?}");
        assert!(near(&stroke, 0.75), "{how}: stroke-opacity, {stroke:?}");
        // The group is made transparent as a whole: its two overlapping shapes are drawn
        // opaque in a transparency group that is drawn at 0.4.
        assert!(near(&fill, 0.4), "{how}: group opacity, {fill:?}");
        let opaque_fills = pdf
            .colors("rg")
            .iter()
            .filter(|c| [[0xAA, 0xAA, 0], [0, 0xAA, 0xAA]].contains(*c))
            .count();
        assert_eq!(opaque_fills, 2, "{how}");
        assert!(pdf.has("Do"), "{how}: the group is not drawn as a group");
    }
}

#[test]
fn profile_mix_blend_mode_normal_and_multiply() {
    let body = "<rect width='20' height='20' fill='#FFCC00'/>\
                <rect x='5' y='5' width='10' height='10' fill='#00CCFF' style='mix-blend-mode:multiply'/>\
                <g style='mix-blend-mode:multiply'><rect x='10' width='10' height='10' fill='#CC00FF'/></g>\
                <rect x='15' width='5' height='5' fill='#808080' style='mix-blend-mode:normal'/>";
    for (how, pdf) in render_vector("blend", &svg("width='20' height='20'", body)) {
        let modes = pdf.blend_modes();
        assert!(modes.iter().any(|m| m == "Multiply"), "{how}: {modes:?}");
        assert!(
            modes.iter().all(|m| m == "Multiply" || m == "Normal"),
            "{how}: {modes:?}"
        );
        assert!(pdf.colors("rg").contains(&[0x80, 0x80, 0x80]), "{how}");
    }
}

#[test]
fn profile_single_shape_and_path_clip_paths() {
    for (name, shape) in [
        ("rect", "<rect x='2' y='2' width='10' height='10'/>"),
        ("circle", "<circle cx='10' cy='10' r='8'/>"),
        ("ellipse", "<ellipse cx='10' cy='10' rx='8' ry='4'/>"),
        ("polygon", "<polygon points='0,0 20,0 10,20'/>"),
        ("path", "<path d='M0 0 Q20 0 20 20 Z'/>"),
        (
            "transformed",
            "<rect x='2' y='2' width='10' height='10' transform='rotate(10)'/>",
        ),
    ] {
        let body = format!(
            "<clipPath id='c'>{shape}</clipPath>\
             <rect width='20' height='20' fill='#3C5A78' clip-path='url(#c)'/>\
             <clipPath id='u' clipPathUnits='objectBoundingBox'><circle cx='0.5' cy='0.5' r='0.5'/></clipPath>\
             <g clip-path='url(#u)'><rect x='20' width='20' height='20' fill='#785A3C'/></g>"
        );
        for (how, pdf) in render_vector(name, &svg("width='40' height='20'", &body)) {
            assert!(pdf.has("W") || pdf.has("W*"), "{name} ({how}): no clip");
            let fills = pdf.colors("rg");
            assert!(fills.contains(&[0x3C, 0x5A, 0x78]), "{name} ({how})");
            assert!(fills.contains(&[0x78, 0x5A, 0x3C]), "{name} ({how})");
        }
    }
}
