//! Vector profile checks: SVG structure, shapes, paths, colours, strokes, opacity, blend modes,
//! transforms, and single-shape clip paths are drawn with PDF path and graphics-state operators,
//! with no warning and no image object, whether the SVG is a file in an `<img>` or inline `<svg>`.
//!
//! Run with `cargo test -p rustyprint --test svg_profile`.

use std::collections::BTreeSet;

use lopdf::{Document, Object};
use rustyprint::{RenderOptions, render};

const PT_TO_PX: f32 = 4.0 / 3.0;
const EPS: f32 = 0.5;

/// A box drawn after the SVG, proving the rest of the page still renders.
const MARK: &str = "<div style='width:10px;height:10px;background:#123456'></div>";
const MARK_COLOR: [u8; 3] = [0x12, 0x34, 0x56];

#[derive(Debug, Clone, Copy)]
struct BBox {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
}

impl BBox {
    fn from_points(pts: &[(f32, f32)]) -> Option<Self> {
        let &(x, y) = pts.first()?;
        let (mut x0, mut y0, mut x1, mut y1) = (x, y, x, y);
        for &(px, py) in &pts[1..] {
            x0 = x0.min(px);
            y0 = y0.min(py);
            x1 = x1.max(px);
            y1 = y1.max(py);
        }
        Some(Self { x0, y0, x1, y1 })
    }

    fn from_xywh(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self {
            x0: x,
            y0: y,
            x1: x + w,
            y1: y + h,
        }
    }
}

#[derive(Debug, Clone)]
enum Seg {
    Move(f32, f32),
    Line(f32, f32),
    Cubic((f32, f32), (f32, f32), (f32, f32)),
    Close,
}

#[derive(Debug, Clone)]
struct ClipPath {
    bbox: BBox,
    vertices: Vec<(f32, f32)>,
    has_curve: bool,
    even_odd: bool,
}

#[derive(Debug, Clone)]
struct PaintedDraw {
    is_fill: bool,
    is_stroke: bool,
    fill_color: [u8; 3],
    stroke_color: [u8; 3],
    segments: Vec<Seg>,
    bbox: BBox,
    clips: Vec<ClipPath>,
}

/// What a rendered PDF holds, read from reachable page and Form XObject streams.
struct Pdf {
    ops: Vec<lopdf::content::Operation>,
    draws: Vec<PaintedDraw>,
    states: Vec<lopdf::Dictionary>,
    images: usize,
}

fn mul(a: [f32; 6], b: [f32; 6]) -> [f32; 6] {
    [
        a[0] * b[0] + a[2] * b[1],
        a[1] * b[0] + a[3] * b[1],
        a[0] * b[2] + a[2] * b[3],
        a[1] * b[2] + a[3] * b[3],
        a[0] * b[4] + a[2] * b[5] + a[4],
        a[1] * b[4] + a[3] * b[5] + a[5],
    ]
}

fn apply(m: [f32; 6], x: f32, y: f32) -> (f32, f32) {
    (m[0] * x + m[2] * y + m[4], m[1] * x + m[3] * y + m[5])
}

fn number(object: &Object) -> Option<f32> {
    match object {
        Object::Integer(i) => Some(*i as f32),
        Object::Real(r) => Some(*r),
        _ => None,
    }
}

fn rgb_from_operands(operands: &[Object]) -> Option<[u8; 3]> {
    if operands.len() != 3 {
        return None;
    }
    Some([
        (number(&operands[0])? * 255.0).round() as u8,
        (number(&operands[1])? * 255.0).round() as u8,
        (number(&operands[2])? * 255.0).round() as u8,
    ])
}

fn resolve_dict<'a>(doc: &'a Document, obj: &'a Object) -> Option<&'a lopdf::Dictionary> {
    match obj {
        Object::Dictionary(d) => Some(d),
        Object::Reference(id) => doc.get_object(*id).ok()?.as_dict().ok(),
        _ => None,
    }
}

#[derive(Clone)]
struct WalkState {
    ctm: [f32; 6],
    fill_color: [u8; 3],
    stroke_color: [u8; 3],
    clips: Vec<ClipPath>,
}

struct PendingPath {
    segments: Vec<Seg>,
    points: Vec<(f32, f32)>,
    vertices: Vec<(f32, f32)>,
    has_curve: bool,
}

impl PendingPath {
    fn new() -> Self {
        Self {
            segments: Vec::new(),
            points: Vec::new(),
            vertices: Vec::new(),
            has_curve: false,
        }
    }

    fn clear(&mut self) {
        self.segments.clear();
        self.points.clear();
        self.vertices.clear();
        self.has_curve = false;
    }
}

fn pt_to_css((x_pt, y_pt): (f32, f32), page_h_pt: f32) -> (f32, f32) {
    (x_pt * PT_TO_PX, (page_h_pt - y_pt) * PT_TO_PX)
}

impl Pdf {
    fn walk_stream(
        &mut self,
        doc: &Document,
        bytes: &[u8],
        resources: &lopdf::Dictionary,
        page_h_pt: f32,
        init: WalkState,
    ) {
        if let Ok(gs_obj) = resources.get(b"ExtGState")
            && let Some(gs_dict) = resolve_dict(doc, gs_obj)
        {
            for (_, val) in gs_dict.iter() {
                if let Some(d) = resolve_dict(doc, val) {
                    self.states.push(d.clone());
                }
            }
        }

        let content = lopdf::content::Content::decode(bytes).expect("decode content stream");
        let mut stack = vec![init];
        let mut path = PendingPath::new();
        let mut pending_clip: Option<bool> = None;

        for op in content.operations {
            self.ops.push(op.clone());
            let cur = stack.last_mut().expect("non-empty state stack");
            match op.operator.as_str() {
                "q" => {
                    let copy = cur.clone();
                    stack.push(copy);
                }
                "Q" => {
                    assert!(stack.len() > 1, "unbalanced Q in PDF content stream");
                    stack.pop();
                }
                "cm" if op.operands.len() == 6 => {
                    let m = [
                        number(&op.operands[0]).expect("cm a"),
                        number(&op.operands[1]).expect("cm b"),
                        number(&op.operands[2]).expect("cm c"),
                        number(&op.operands[3]).expect("cm d"),
                        number(&op.operands[4]).expect("cm e"),
                        number(&op.operands[5]).expect("cm f"),
                    ];
                    cur.ctm = mul(cur.ctm, m);
                }
                "rg" => {
                    if let Some(rgb) = rgb_from_operands(&op.operands) {
                        cur.fill_color = rgb;
                    }
                }
                "RG" => {
                    if let Some(rgb) = rgb_from_operands(&op.operands) {
                        cur.stroke_color = rgb;
                    }
                }
                "m" if op.operands.len() == 2 => {
                    let p = pt_to_css(
                        apply(
                            cur.ctm,
                            number(&op.operands[0]).expect("m x"),
                            number(&op.operands[1]).expect("m y"),
                        ),
                        page_h_pt,
                    );
                    path.segments.push(Seg::Move(p.0, p.1));
                    path.points.push(p);
                    path.vertices.push(p);
                }
                "l" if op.operands.len() == 2 => {
                    let p = pt_to_css(
                        apply(
                            cur.ctm,
                            number(&op.operands[0]).expect("l x"),
                            number(&op.operands[1]).expect("l y"),
                        ),
                        page_h_pt,
                    );
                    path.segments.push(Seg::Line(p.0, p.1));
                    path.points.push(p);
                    path.vertices.push(p);
                }
                "c" if op.operands.len() == 6 => {
                    let p1 = pt_to_css(
                        apply(
                            cur.ctm,
                            number(&op.operands[0]).expect("c x1"),
                            number(&op.operands[1]).expect("c y1"),
                        ),
                        page_h_pt,
                    );
                    let p2 = pt_to_css(
                        apply(
                            cur.ctm,
                            number(&op.operands[2]).expect("c x2"),
                            number(&op.operands[3]).expect("c y2"),
                        ),
                        page_h_pt,
                    );
                    let p3 = pt_to_css(
                        apply(
                            cur.ctm,
                            number(&op.operands[4]).expect("c x3"),
                            number(&op.operands[5]).expect("c y3"),
                        ),
                        page_h_pt,
                    );
                    path.segments.push(Seg::Cubic(p1, p2, p3));
                    path.points.extend([p1, p2, p3]);
                    path.vertices.push(p3);
                    path.has_curve = true;
                }
                "re" if op.operands.len() == 4 => {
                    let x = number(&op.operands[0]).expect("re x");
                    let y = number(&op.operands[1]).expect("re y");
                    let w = number(&op.operands[2]).expect("re w");
                    let h = number(&op.operands[3]).expect("re h");
                    let corners = [
                        pt_to_css(apply(cur.ctm, x, y), page_h_pt),
                        pt_to_css(apply(cur.ctm, x + w, y), page_h_pt),
                        pt_to_css(apply(cur.ctm, x + w, y + h), page_h_pt),
                        pt_to_css(apply(cur.ctm, x, y + h), page_h_pt),
                    ];
                    path.segments.push(Seg::Move(corners[0].0, corners[0].1));
                    for c in &corners[1..] {
                        path.segments.push(Seg::Line(c.0, c.1));
                    }
                    path.segments.push(Seg::Close);
                    path.points.extend(corners);
                    path.vertices.extend(corners);
                }
                "h" => {
                    path.segments.push(Seg::Close);
                }
                "W" => pending_clip = Some(false),
                "W*" => pending_clip = Some(true),
                "n" => {
                    if let Some(even_odd) = pending_clip.take()
                        && let Some(bbox) = BBox::from_points(&path.points)
                    {
                        cur.clips.push(ClipPath {
                            bbox,
                            vertices: path.vertices.clone(),
                            has_curve: path.has_curve,
                            even_odd,
                        });
                    }
                    path.clear();
                }
                "f" | "f*" | "F" | "S" | "s" | "B" | "B*" | "b" | "b*" => {
                    if let Some(even_odd) = pending_clip.take()
                        && let Some(bbox) = BBox::from_points(&path.points)
                    {
                        cur.clips.push(ClipPath {
                            bbox,
                            vertices: path.vertices.clone(),
                            has_curve: path.has_curve,
                            even_odd,
                        });
                    }
                    let is_fill = matches!(
                        op.operator.as_str(),
                        "f" | "f*" | "F" | "B" | "B*" | "b" | "b*"
                    );
                    let is_stroke =
                        matches!(op.operator.as_str(), "S" | "s" | "B" | "B*" | "b" | "b*");
                    if let Some(bbox) = BBox::from_points(&path.points) {
                        self.draws.push(PaintedDraw {
                            is_fill,
                            is_stroke,
                            fill_color: cur.fill_color,
                            stroke_color: cur.stroke_color,
                            segments: path.segments.clone(),
                            bbox,
                            clips: cur.clips.clone(),
                        });
                    }
                    path.clear();
                }
                "Do" => {
                    let name = op.operands[0].as_name().expect("XObject name");
                    let xobjs = resources
                        .get(b"XObject")
                        .ok()
                        .and_then(|o| resolve_dict(doc, o))
                        .expect("XObject resource dictionary");
                    let id = xobjs
                        .get(name)
                        .expect("XObject entry")
                        .as_reference()
                        .expect("XObject ref");
                    let stream = doc
                        .get_object(id)
                        .expect("XObject object")
                        .as_stream()
                        .expect("XObject stream");
                    let subtype = stream
                        .dict
                        .get(b"Subtype")
                        .and_then(Object::as_name)
                        .expect("XObject Subtype");
                    match subtype {
                        b"Image" => self.images += 1,
                        b"Form" => {
                            let form_bytes = stream
                                .decompressed_content()
                                .expect("Form XObject content decompresses");
                            let mut form_state = cur.clone();
                            if let Ok(mat_obj) = stream.dict.get(b"Matrix")
                                && let Ok(arr) = mat_obj.as_array()
                                && arr.len() == 6
                            {
                                let fm = [
                                    number(&arr[0]).expect("Matrix 0"),
                                    number(&arr[1]).expect("Matrix 1"),
                                    number(&arr[2]).expect("Matrix 2"),
                                    number(&arr[3]).expect("Matrix 3"),
                                    number(&arr[4]).expect("Matrix 4"),
                                    number(&arr[5]).expect("Matrix 5"),
                                ];
                                form_state.ctm = mul(form_state.ctm, fm);
                            }
                            let form_res = stream
                                .dict
                                .get(b"Resources")
                                .ok()
                                .and_then(|o| resolve_dict(doc, o))
                                .unwrap_or(resources);
                            self.walk_stream(doc, &form_bytes, form_res, page_h_pt, form_state);
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    }

    fn read(bytes: &[u8]) -> Self {
        let doc = Document::load_mem(bytes).expect("valid PDF");
        let mut pdf = Self {
            ops: Vec::new(),
            draws: Vec::new(),
            states: Vec::new(),
            images: 0,
        };

        for page_id in doc.get_pages().values() {
            let page_dict = doc
                .get_object(*page_id)
                .and_then(Object::as_dict)
                .expect("page dict");
            let media_box = page_dict
                .get(b"MediaBox")
                .and_then(Object::as_array)
                .expect("MediaBox");
            let page_h_pt =
                number(&media_box[3]).expect("MediaBox y1") - number(&media_box[1]).expect("y0");
            let resources = page_dict
                .get(b"Resources")
                .ok()
                .and_then(|o| resolve_dict(&doc, o))
                .expect("page Resources");
            let content = doc.get_page_content(*page_id);
            pdf.walk_stream(
                &doc,
                &content,
                resources,
                page_h_pt,
                WalkState {
                    ctm: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                    fill_color: [0, 0, 0],
                    stroke_color: [0, 0, 0],
                    clips: Vec::new(),
                },
            );
        }

        pdf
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

    /// The values of `key` in every reachable graphics state.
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

    fn fill_draw(&self, color: [u8; 3]) -> Option<&PaintedDraw> {
        self.draws
            .iter()
            .find(|d| d.is_fill && d.fill_color == color)
    }

    fn stroke_draw(&self, color: [u8; 3]) -> Option<&PaintedDraw> {
        self.draws
            .iter()
            .find(|d| d.is_stroke && d.stroke_color == color)
    }
}

fn assert_bbox_near(actual: BBox, expected: BBox, label: &str) {
    assert!(
        (actual.x0 - expected.x0).abs() <= EPS
            && (actual.y0 - expected.y0).abs() <= EPS
            && (actual.x1 - expected.x1).abs() <= EPS
            && (actual.y1 - expected.y1).abs() <= EPS,
        "{label}: expected {expected:?}, got {actual:?}"
    );
}

fn assert_point_near(actual: (f32, f32), expected: (f32, f32), label: &str) {
    assert!(
        (actual.0 - expected.0).abs() <= EPS && (actual.1 - expected.1).abs() <= EPS,
        "{label}: expected ({:.2}, {:.2}), got ({:.2}, {:.2})",
        expected.0,
        expected.1,
        actual.0,
        actual.1
    );
}

fn page(body: &str) -> String {
    format!(
        "<!doctype html><html><head><style>\
         @page {{ size: 200px 200px; margin: 0; }}\
         html, body {{ margin: 0; padding: 0; }}\
         img, svg {{ display: block; }}\
         </style></head><body>{body}</body></html>"
    )
}

/// Renders `svg` as a file in an `<img>` and as an inline `<svg>` element, and checks for each
/// that it gave no warning, holds no image, and drew the marker after it.
fn render_vector(name: &str, svg: &str) -> [(&'static str, Pdf); 2] {
    let mut options = RenderOptions::default();
    options
        .assets
        .files
        .insert("profile.svg".into(), svg.as_bytes().to_vec());
    let file = render(&page(&format!("<img src='profile.svg'>{MARK}")), &options).expect("renders");
    let inline =
        render(&page(&format!("{svg}{MARK}")), &RenderOptions::default()).expect("renders");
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
// Structure
// ---------------------------------------------------------------------------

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

fn transform_rect_bbox(m: [f32; 6], x: f32, y: f32, w: f32, h: f32) -> BBox {
    let corners = [
        apply(m, x, y),
        apply(m, x + w, y),
        apply(m, x + w, y + h),
        apply(m, x, y + h),
    ];
    BBox::from_points(&corners).expect("4 corners")
}

#[test]
fn profile_every_transform() {
    let rot = |deg: f32| -> [f32; 6] {
        let (s, c) = deg.to_radians().sin_cos();
        [c, s, -s, c, 0.0, 0.0]
    };
    let trans = |tx: f32, ty: f32| [1.0, 0.0, 0.0, 1.0, tx, ty];
    let scale = |sx: f32, sy: f32| [sx, 0.0, 0.0, sy, 0.0, 0.0];
    let skew_x = |deg: f32| [1.0, 0.0, deg.to_radians().tan(), 1.0, 0.0, 0.0];
    let skew_y = |deg: f32| [1.0, deg.to_radians().tan(), 0.0, 1.0, 0.0, 0.0];

    let cases: [(&str, [f32; 6]); 10] = [
        ("translate(5 5)", trans(5.0, 5.0)),
        ("translate(5)", trans(5.0, 0.0)),
        ("scale(2)", scale(2.0, 2.0)),
        ("scale(2 0.5)", scale(2.0, 0.5)),
        ("rotate(30)", rot(30.0)),
        (
            "rotate(30 10 10)",
            mul(trans(10.0, 10.0), mul(rot(30.0), trans(-10.0, -10.0))),
        ),
        ("skewX(20)", skew_x(20.0)),
        ("skewY(20)", skew_y(20.0)),
        ("matrix(1 0.2 0.3 1 2 3)", [1.0, 0.2, 0.3, 1.0, 2.0, 3.0]),
        (
            "translate(10,10) rotate(45) scale(0.5) skewX(10)",
            mul(
                trans(10.0, 10.0),
                mul(rot(45.0), mul(scale(0.5, 0.5), skew_x(10.0))),
            ),
        ),
    ];

    for (transform, mat) in cases {
        let body = format!(
            "<g transform='{transform}'><rect width='8' height='8' fill='#305070'/></g>\
             <rect transform='{transform}' x='1' width='2' height='2' fill='#703050'/>\
             <rect x='30' y='30' width='4' height='4' fill='#507030'/>"
        );
        let expected_group = transform_rect_bbox(mat, 0.0, 0.0, 8.0, 8.0);
        let expected_shape = transform_rect_bbox(mat, 1.0, 0.0, 2.0, 2.0);
        let expected_ctrl = BBox::from_xywh(30.0, 30.0, 4.0, 4.0);

        for (how, pdf) in render_vector(transform, &svg("width='40' height='40'", &body)) {
            let group_draw = pdf
                .fill_draw([0x30, 0x50, 0x70])
                .unwrap_or_else(|| panic!("{transform} ({how}): missing group rect"));
            assert_bbox_near(
                group_draw.bbox,
                expected_group,
                &format!("{transform} ({how}) group rect"),
            );
            let shape_draw = pdf
                .fill_draw([0x70, 0x30, 0x50])
                .unwrap_or_else(|| panic!("{transform} ({how}): missing transformed rect"));
            assert_bbox_near(
                shape_draw.bbox,
                expected_shape,
                &format!("{transform} ({how}) shape rect"),
            );
            let ctrl_draw = pdf
                .fill_draw([0x50, 0x70, 0x30])
                .unwrap_or_else(|| panic!("{transform} ({how}): missing untransformed control"));
            assert_bbox_near(
                ctrl_draw.bbox,
                expected_ctrl,
                &format!("{transform} ({how}) untransformed control"),
            );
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
// Shapes and paint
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
    // Absolute and relative forms represent the exact same geometry:
    // M(2,2) -> L(10,2) -> H(14,2) -> V(14,8) -> C(14,10 16,10 16,12)
    // -> S(18,14 20,14) [reflected cp1 = (16,14)]
    // -> Q(22,16 24,14) [elevated cubic cps (21.33,15.33), (22.67,15.33)]
    // -> T(28,14) [reflected quad cp = (26,12), cubic cps (25.33,12.67), (26.67,12.67)]
    // -> A4 3 20 0 1 (34,14) -> A4 4 0 1 0 (38,18) -> Z.
    let assert_full_path = |segs: &[Seg], dy: f32, label: &str| {
        let shift = |(x, y): (f32, f32)| (x, y + dy);
        assert!(segs.len() >= 11, "{label}: too few segments: {segs:?}");
        match segs[0] {
            Seg::Move(x, y) => assert_point_near((x, y), shift((2.0, 2.0)), &format!("{label} M")),
            ref other => panic!("{label}: expected Move, got {other:?}"),
        }
        match segs[1] {
            Seg::Line(x, y) => assert_point_near((x, y), shift((10.0, 2.0)), &format!("{label} L")),
            ref other => panic!("{label}: expected L, got {other:?}"),
        }
        match segs[2] {
            Seg::Line(x, y) => assert_point_near((x, y), shift((14.0, 2.0)), &format!("{label} H")),
            ref other => panic!("{label}: expected H, got {other:?}"),
        }
        match segs[3] {
            Seg::Line(x, y) => assert_point_near((x, y), shift((14.0, 8.0)), &format!("{label} V")),
            ref other => panic!("{label}: expected V, got {other:?}"),
        }
        match segs[4] {
            Seg::Cubic(c1, c2, end) => {
                assert_point_near(c1, shift((14.0, 10.0)), &format!("{label} C cp1"));
                assert_point_near(c2, shift((16.0, 10.0)), &format!("{label} C cp2"));
                assert_point_near(end, shift((16.0, 12.0)), &format!("{label} C end"));
            }
            ref other => panic!("{label}: expected C cubic, got {other:?}"),
        }
        match segs[5] {
            Seg::Cubic(c1, c2, end) => {
                assert_point_near(c1, shift((16.0, 14.0)), &format!("{label} S reflected cp1"));
                assert_point_near(c2, shift((18.0, 14.0)), &format!("{label} S cp2"));
                assert_point_near(end, shift((20.0, 14.0)), &format!("{label} S end"));
            }
            ref other => panic!("{label}: expected S cubic, got {other:?}"),
        }
        match segs[6] {
            Seg::Cubic(c1, c2, end) => {
                assert_point_near(c1, shift((21.333, 15.333)), &format!("{label} Q cp1"));
                assert_point_near(c2, shift((22.667, 15.333)), &format!("{label} Q cp2"));
                assert_point_near(end, shift((24.0, 14.0)), &format!("{label} Q end"));
            }
            ref other => panic!("{label}: expected Q cubic, got {other:?}"),
        }
        match segs[7] {
            Seg::Cubic(c1, c2, end) => {
                assert_point_near(
                    c1,
                    shift((25.333, 12.667)),
                    &format!("{label} T reflected cp1"),
                );
                assert_point_near(
                    c2,
                    shift((26.667, 12.667)),
                    &format!("{label} T reflected cp2"),
                );
                assert_point_near(end, shift((28.0, 14.0)), &format!("{label} T end"));
            }
            ref other => panic!("{label}: expected T cubic, got {other:?}"),
        }
        // Remaining segments before Close are cubic approximations of the two arcs ending at
        // (34, 14) and (38, 18).
        assert!(
            matches!(segs.last(), Some(Seg::Close)),
            "{label}: expected trailing Close in {segs:?}"
        );
        let arc_ends: Vec<(f32, f32)> = segs[8..segs.len() - 1]
            .iter()
            .filter_map(|s| match *s {
                Seg::Cubic(_, _, end) => Some(end),
                _ => None,
            })
            .collect();
        assert!(
            arc_ends.len() >= 2,
            "{label}: expected cubic arc segments, got {:?}",
            &segs[8..]
        );
        assert!(
            arc_ends
                .iter()
                .any(|&p| (p.0 - 34.0).abs() <= EPS && (p.1 - (14.0 + dy)).abs() <= EPS),
            "{label}: first arc endpoint (34, {}) missing from {arc_ends:?}",
            14.0 + dy
        );
        assert_point_near(
            *arc_ends.last().expect("second arc end"),
            shift((38.0, 18.0)),
            &format!("{label} second arc end"),
        );
    };

    for (name, d) in [
        (
            "absolute",
            "M2 2 L10 2 H14 V8 C14 10 16 10 16 12 S18 14 20 14 Q22 16 24 14 T28 14 A4 3 20 0 1 34 14 A4 4 0 1 0 38 18 Z",
        ),
        (
            "relative",
            "m2 2 l8 0 h4 v6 c0 2 2 2 2 4 s2 2 4 2 q2 2 4 0 t4 0 a4 3 20 0 1 6 0 a4 4 0 1 0 4 4 z",
        ),
    ] {
        let body = format!(
            "<path d='{d}' fill='none' stroke='#204060'/>\
             <path transform='translate(0 20)' d='{d}' fill='#406020'/>"
        );
        for (how, pdf) in render_vector(name, &svg("width='40' height='40'", &body)) {
            let stroke = pdf
                .stroke_draw([0x20, 0x40, 0x60])
                .unwrap_or_else(|| panic!("{name} ({how}): missing stroked path"));
            assert_full_path(&stroke.segments, 0.0, &format!("{name} ({how}) stroke"));
            let fill = pdf
                .fill_draw([0x40, 0x60, 0x20])
                .unwrap_or_else(|| panic!("{name} ({how}): missing filled path"));
            assert_full_path(&fill.segments, 20.0, &format!("{name} ({how}) fill"));
        }
    }

    // Implicit lineto coordinates after M/L/m.
    let implicit = "M2 2 4 4 6 2 L8 4 10 2 12 4 m2 0 2 2 2 -2 z";
    let body = format!(
        "<path d='{implicit}' fill='none' stroke='#204060'/>\
         <path transform='translate(0 20)' d='{implicit}' fill='#406020'/>"
    );
    let expected_pts = [
        (2.0, 2.0),
        (4.0, 4.0),
        (6.0, 2.0),
        (8.0, 4.0),
        (10.0, 2.0),
        (12.0, 4.0),
        (14.0, 4.0),
        (16.0, 6.0),
        (18.0, 4.0),
    ];
    for (how, pdf) in render_vector("implicit", &svg("width='40' height='40'", &body)) {
        for (kind, draw, dy) in [
            (
                "stroke",
                pdf.stroke_draw([0x20, 0x40, 0x60])
                    .expect("implicit stroked path"),
                0.0,
            ),
            (
                "fill",
                pdf.fill_draw([0x40, 0x60, 0x20])
                    .expect("implicit filled path"),
                20.0,
            ),
        ] {
            let pts: Vec<(f32, f32)> = draw
                .segments
                .iter()
                .filter_map(|s| match *s {
                    Seg::Move(x, y) | Seg::Line(x, y) => Some((x, y)),
                    _ => None,
                })
                .collect();
            assert_eq!(
                pts.len(),
                expected_pts.len(),
                "implicit {kind} ({how}): {pts:?}"
            );
            for (i, (&got, &(ex, ey))) in pts.iter().zip(expected_pts.iter()).enumerate() {
                assert_point_near(
                    got,
                    (ex, ey + dy),
                    &format!("implicit {kind} ({how}) pt[{i}]"),
                );
            }
            assert!(
                matches!(draw.segments.last(), Some(Seg::Close)),
                "implicit {kind} ({how}) must close"
            );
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
    let (s10, c10) = 10.0_f32.to_radians().sin_cos();
    let rot10 = [c10, s10, -s10, c10, 0.0, 0.0];
    let rotated_rect_bbox = transform_rect_bbox(rot10, 2.0, 2.0, 10.0, 10.0);

    let cases: &[(&str, &str, BBox, bool)] = &[
        (
            "rect",
            "<rect x='2' y='2' width='10' height='10'/>",
            BBox::from_xywh(2.0, 2.0, 10.0, 10.0),
            false,
        ),
        (
            "circle",
            "<circle cx='10' cy='10' r='8'/>",
            BBox::from_xywh(2.0, 2.0, 16.0, 16.0),
            true,
        ),
        (
            "ellipse",
            "<ellipse cx='10' cy='10' rx='8' ry='4'/>",
            BBox::from_xywh(2.0, 6.0, 16.0, 8.0),
            true,
        ),
        (
            "polygon",
            "<polygon points='0,0 20,0 10,20'/>",
            BBox::from_xywh(0.0, 0.0, 20.0, 20.0),
            false,
        ),
        (
            "path",
            "<path d='M0 0 Q20 0 20 20 Z'/>",
            BBox::from_xywh(0.0, 0.0, 20.0, 20.0),
            true,
        ),
        (
            "transformed",
            "<rect x='2' y='2' width='10' height='10' transform='rotate(10)'/>",
            rotated_rect_bbox,
            false,
        ),
    ];

    let obb_expected = BBox::from_xywh(20.0, 0.0, 20.0, 20.0);

    for &(name, shape, expected_bbox, expect_curve) in cases {
        let body = format!(
            "<clipPath id='c'>{shape}</clipPath>\
             <rect width='20' height='20' fill='#3C5A78' clip-path='url(#c)'/>\
             <clipPath id='u' clipPathUnits='objectBoundingBox'><circle cx='0.5' cy='0.5' r='0.5'/></clipPath>\
             <g clip-path='url(#u)'><rect x='20' width='20' height='20' fill='#785A3C'/></g>"
        );
        for (how, pdf) in render_vector(name, &svg("width='40' height='20'", &body)) {
            let clipped_draw = pdf
                .fill_draw([0x3C, 0x5A, 0x78])
                .unwrap_or_else(|| panic!("{name} ({how}): missing user-space clipped rect"));
            let explicit_clip = clipped_draw
                .clips
                .iter()
                .find(|c| {
                    !c.even_odd
                        && (c.bbox.x0 - expected_bbox.x0).abs() <= EPS
                        && (c.bbox.y0 - expected_bbox.y0).abs() <= EPS
                        && (c.bbox.x1 - expected_bbox.x1).abs() <= EPS
                        && (c.bbox.y1 - expected_bbox.y1).abs() <= EPS
                        && c.has_curve == expect_curve
                })
                .unwrap_or_else(|| {
                    panic!(
                        "{name} ({how}): no explicit clip matching {expected_bbox:?} (curve={expect_curve}) in {:?}",
                        clipped_draw.clips
                    )
                });
            if name == "polygon" {
                assert!(
                    explicit_clip
                        .vertices
                        .iter()
                        .any(|&(x, y)| (x - 10.0).abs() <= EPS && (y - 20.0).abs() <= EPS),
                    "polygon ({how}): triangle apex (10, 20) missing from {:?}",
                    explicit_clip.vertices
                );
            }

            let obb_draw = pdf.fill_draw([0x78, 0x5A, 0x3C]).unwrap_or_else(|| {
                panic!("{name} ({how}): missing objectBoundingBox clipped rect")
            });
            assert!(
                obb_draw.clips.iter().any(|c| {
                    !c.even_odd
                        && c.has_curve
                        && (c.bbox.x0 - obb_expected.x0).abs() <= EPS
                        && (c.bbox.y0 - obb_expected.y0).abs() <= EPS
                        && (c.bbox.x1 - obb_expected.x1).abs() <= EPS
                        && (c.bbox.y1 - obb_expected.y1).abs() <= EPS
                }),
                "{name} ({how}): missing objectBoundingBox circle clip {obb_expected:?} in {:?}",
                obb_draw.clips
            );
        }
    }
}
