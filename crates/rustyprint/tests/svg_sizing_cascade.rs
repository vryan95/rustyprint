//! Sizing, placement, CSS image sources, pagination, inline cascade, and degenerate-number
//! tests for SVG images.
//!
//! Run with `cargo test -p rustyprint --test svg_sizing_cascade`.

mod common;

use std::collections::HashMap;
use std::io::Cursor;

use common::page_count;
use lopdf::{Document, Object};
use rustyprint::{Assets, RenderOptions, render};

const PT_TO_PX: f32 = 4.0 / 3.0;
const EPS: f32 = 0.5;

/// Minimal page wrapper with zero margins and a fixed 600×800 CSS px page so coordinates
/// map directly from `(0, 0)` at the top-left corner.
fn page(body: &str) -> String {
    format!(
        "<!doctype html><html><head><style>\
         @page {{ size: 600px 800px; margin: 0; }}\
         html, body {{ margin: 0; padding: 0; }}\
         img, svg {{ display: block; }}\
         </style></head><body>{body}</body></html>"
    )
}

fn page_inline_flow(body: &str) -> String {
    format!(
        "<!doctype html><html><head><style>\
         @page {{ size: 600px 800px; margin: 0; }}\
         html, body {{ margin: 0; padding: 0; }}\
         </style></head><body>{body}</body></html>"
    )
}

fn base64(bytes: &[u8]) -> String {
    const DIGITS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n =
            chunk.iter().fold(0u32, |acc, &b| (acc << 8) | u32::from(b)) << (8 * (3 - chunk.len()));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(DIGITS[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn data_svg_uri(svg: &str) -> String {
    format!("data:image/svg+xml;base64,{}", base64(svg.as_bytes()))
}

fn render_with_files(html: &str, files: &[(&str, Vec<u8>)]) -> rustyprint::Output {
    let mut assets = Assets::default();
    for (name, bytes) in files {
        assets.files.insert((*name).to_owned(), bytes.clone());
    }
    let options = RenderOptions {
        assets,
        ..RenderOptions::default()
    };
    render(html, &options).expect("render succeeds")
}

fn solid_png(width: u32, height: u32, rgb: [u8; 3]) -> Vec<u8> {
    let image = image::RgbImage::from_pixel(width, height, image::Rgb(rgb));
    let mut out = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(image)
        .write_to(&mut out, image::ImageFormat::Png)
        .expect("encode png");
    out.into_inner()
}

/// Axis-aligned bounding box in CSS pixels (origin top-left).
#[derive(Debug, Clone, Copy, PartialEq)]
struct BBox {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
}

impl BBox {
    fn from_xywh(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self {
            x0: x,
            y0: y,
            x1: x + w,
            y1: y + h,
        }
    }

    fn width(self) -> f32 {
        self.x1 - self.x0
    }

    fn height(self) -> f32 {
        self.y1 - self.y0
    }

    fn intersect(self, other: Self) -> Option<Self> {
        let x0 = self.x0.max(other.x0);
        let y0 = self.y0.max(other.y0);
        let x1 = self.x1.min(other.x1);
        let y1 = self.y1.min(other.y1);
        (x1 > x0 + 1e-4 && y1 > y0 + 1e-4).then_some(Self { x0, y0, x1, y1 })
    }

    fn union(self, other: Self) -> Self {
        Self {
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
        }
    }
}

fn assert_bbox_near(actual: BBox, expected: BBox, label: &str) {
    assert!(
        (actual.x0 - expected.x0).abs() <= EPS
            && (actual.y0 - expected.y0).abs() <= EPS
            && (actual.x1 - expected.x1).abs() <= EPS
            && (actual.y1 - expected.y1).abs() <= EPS,
        "{label}: expected {expected:?} (w={:.2}, h={:.2}), got {actual:?} (w={:.2}, h={:.2})",
        expected.width(),
        expected.height(),
        actual.width(),
        actual.height(),
    );
}

#[derive(Debug, Clone, Copy)]
struct Painted {
    color: [u8; 3],
    bbox: BBox,
}

#[derive(Debug, Clone)]
struct State {
    ctm: [f32; 6],
    fill: [u8; 3],
    stroke: [u8; 3],
    clip: Option<BBox>,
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

fn num(obj: &Object) -> Option<f32> {
    match obj {
        Object::Real(n) => Some(*n),
        Object::Integer(n) => Some(*n as f32),
        _ => None,
    }
}

fn to_css_bbox(pts: &[(f32, f32)], page_h_pt: f32) -> Option<BBox> {
    if pts.is_empty() {
        return None;
    }
    let (mut x0, mut y0, mut x1, mut y1) = (
        f32::INFINITY,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::NEG_INFINITY,
    );
    for &(px_pt, py_pt) in pts {
        let x = px_pt * PT_TO_PX;
        let y = (page_h_pt - py_pt) * PT_TO_PX;
        x0 = x0.min(x);
        y0 = y0.min(y);
        x1 = x1.max(x);
        y1 = y1.max(y);
    }
    Some(BBox { x0, y0, x1, y1 })
}

struct PageGeometry {
    fills: Vec<Painted>,
    strokes: Vec<Painted>,
    images: Vec<BBox>,
    image_objects: usize,
}

impl PageGeometry {
    fn union_fill(&self, color: [u8; 3]) -> Option<BBox> {
        self.fills
            .iter()
            .filter(|p| color_near(p.color, color))
            .map(|p| p.bbox)
            .reduce(BBox::union)
    }

    fn all_fills(&self, color: [u8; 3]) -> Vec<BBox> {
        self.fills
            .iter()
            .filter(|p| color_near(p.color, color))
            .map(|p| p.bbox)
            .collect()
    }

    fn union_images(&self) -> Option<BBox> {
        self.images.iter().copied().reduce(BBox::union)
    }
}

fn color_near(a: [u8; 3], b: [u8; 3]) -> bool {
    a.iter().zip(b).all(|(x, y)| x.abs_diff(y) <= 2)
}

/// Parses one page (1-indexed) of a PDF and extracts painted fills, strokes and image boxes
/// in CSS pixels (origin top-left), honoring `q`/`Q`, `cm`, and rectangular clip intersections.
fn page_geometry(pdf: &[u8], page_number: u32) -> PageGeometry {
    let doc = Document::load_mem(pdf).expect("valid PDF");
    let pages = doc.get_pages();
    let &page_id = pages
        .get(&page_number)
        .unwrap_or_else(|| panic!("missing page {page_number} of {}", pages.len()));
    let page_dict = doc.get_dictionary(page_id).expect("page dict");
    let media_box = page_dict
        .get(b"MediaBox")
        .and_then(Object::as_array)
        .expect("MediaBox");
    let page_h_pt = num(&media_box[3]).expect("page height");

    let mut xobjects: HashMap<Vec<u8>, lopdf::ObjectId> = HashMap::new();
    if let Ok(resources) = page_dict
        .get(b"Resources")
        .and_then(|o| doc.dereference(o).map(|(_, v)| v))
        .and_then(Object::as_dict)
        && let Ok(xobj_dict) = resources
            .get(b"XObject")
            .and_then(|o| doc.dereference(o).map(|(_, v)| v))
            .and_then(Object::as_dict)
    {
        for (k, v) in xobj_dict.iter() {
            if let Ok(id) = v.as_reference() {
                xobjects.insert(k.clone(), id);
            }
        }
    }

    let content = doc.get_page_content(page_id);
    let ops = lopdf::content::Content::decode(&content)
        .expect("decode page content")
        .operations;

    let mut out = PageGeometry {
        fills: Vec::new(),
        strokes: Vec::new(),
        images: Vec::new(),
        image_objects: 0,
    };
    let mut state = State {
        ctm: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
        fill: [0, 0, 0],
        stroke: [0, 0, 0],
        clip: None,
    };
    let mut stack: Vec<State> = Vec::new();
    let mut path_pts: Vec<(f32, f32)> = Vec::new();
    let mut pending_clip = false;

    for op in &ops {
        let nums: Vec<f32> = op.operands.iter().filter_map(num).collect();
        match op.operator.as_str() {
            "q" => stack.push(state.clone()),
            "Q" => {
                if let Some(prev) = stack.pop() {
                    state = prev;
                }
            }
            "cm" if nums.len() == 6 => {
                let m = [nums[0], nums[1], nums[2], nums[3], nums[4], nums[5]];
                state.ctm = mul(state.ctm, m);
            }
            "rg" if nums.len() == 3 => {
                state.fill = [
                    (nums[0] * 255.0).round() as u8,
                    (nums[1] * 255.0).round() as u8,
                    (nums[2] * 255.0).round() as u8,
                ];
            }
            "RG" if nums.len() == 3 => {
                state.stroke = [
                    (nums[0] * 255.0).round() as u8,
                    (nums[1] * 255.0).round() as u8,
                    (nums[2] * 255.0).round() as u8,
                ];
            }
            "g" if nums.len() == 1 => {
                let v = (nums[0] * 255.0).round() as u8;
                state.fill = [v, v, v];
            }
            "G" if nums.len() == 1 => {
                let v = (nums[0] * 255.0).round() as u8;
                state.stroke = [v, v, v];
            }
            "re" if nums.len() == 4 => {
                let (x, y, w, h) = (nums[0], nums[1], nums[2], nums[3]);
                for (px, py) in [(x, y), (x + w, y), (x + w, y + h), (x, y + h)] {
                    path_pts.push(apply(state.ctm, px, py));
                }
            }
            "m" | "l" if nums.len() == 2 => {
                path_pts.push(apply(state.ctm, nums[0], nums[1]));
            }
            "c" if nums.len() == 6 => {
                for pair in [(nums[0], nums[1]), (nums[2], nums[3]), (nums[4], nums[5])] {
                    path_pts.push(apply(state.ctm, pair.0, pair.1));
                }
            }
            "v" | "y" if nums.len() == 4 => {
                for pair in [(nums[0], nums[1]), (nums[2], nums[3])] {
                    path_pts.push(apply(state.ctm, pair.0, pair.1));
                }
            }
            "W" | "W*" => {
                pending_clip = true;
            }
            "n" => {
                if pending_clip {
                    if let Some(cb) = to_css_bbox(&path_pts, page_h_pt) {
                        state.clip = Some(match state.clip {
                            Some(cur) => cur
                                .intersect(cb)
                                .unwrap_or(BBox::from_xywh(0.0, 0.0, 0.0, 0.0)),
                            None => cb,
                        });
                    }
                    pending_clip = false;
                }
                path_pts.clear();
            }
            "f" | "F" | "f*" => {
                if let Some(raw) = to_css_bbox(&path_pts, page_h_pt) {
                    let clipped = match state.clip {
                        Some(c) => raw.intersect(c),
                        None => Some(raw),
                    };
                    if let Some(bbox) = clipped {
                        out.fills.push(Painted {
                            color: state.fill,
                            bbox,
                        });
                    }
                }
                if pending_clip {
                    if let Some(cb) = to_css_bbox(&path_pts, page_h_pt) {
                        state.clip = Some(match state.clip {
                            Some(cur) => cur
                                .intersect(cb)
                                .unwrap_or(BBox::from_xywh(0.0, 0.0, 0.0, 0.0)),
                            None => cb,
                        });
                    }
                    pending_clip = false;
                }
                path_pts.clear();
            }
            "S" | "s" => {
                if let Some(raw) = to_css_bbox(&path_pts, page_h_pt) {
                    let clipped = match state.clip {
                        Some(c) => raw.intersect(c),
                        None => Some(raw),
                    };
                    if let Some(bbox) = clipped {
                        out.strokes.push(Painted {
                            color: state.stroke,
                            bbox,
                        });
                    }
                }
                path_pts.clear();
            }
            "B" | "B*" | "b" | "b*" => {
                if let Some(raw) = to_css_bbox(&path_pts, page_h_pt) {
                    let clipped = match state.clip {
                        Some(c) => raw.intersect(c),
                        None => Some(raw),
                    };
                    if let Some(bbox) = clipped {
                        out.fills.push(Painted {
                            color: state.fill,
                            bbox,
                        });
                        out.strokes.push(Painted {
                            color: state.stroke,
                            bbox,
                        });
                    }
                }
                path_pts.clear();
            }
            "Do" => {
                if let Some(Ok(name)) = op.operands.first().map(Object::as_name)
                    && let Some(&obj_id) = xobjects.get(name)
                    && let Ok(Object::Stream(stream)) = doc.get_object(obj_id)
                {
                    let subtype = stream.dict.get(b"Subtype").and_then(Object::as_name).ok();
                    if subtype == Some(b"Image") {
                        out.image_objects += 1;
                        let corners = [
                            apply(state.ctm, 0.0, 0.0),
                            apply(state.ctm, 1.0, 0.0),
                            apply(state.ctm, 1.0, 1.0),
                            apply(state.ctm, 0.0, 1.0),
                        ];
                        if let Some(raw) = to_css_bbox(&corners, page_h_pt) {
                            let clipped = match state.clip {
                                Some(c) => raw.intersect(c),
                                None => Some(raw),
                            };
                            if let Some(bbox) = clipped {
                                out.images.push(bbox);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Renders an SVG in all three embedding modes: file in `<img>`, `data:` URI in `<img>`,
/// and inline `<svg>`, wrapping each in the given HTML template (where `{}` is replaced).
fn render_three_modes(
    svg: &str,
    wrap_img: &str,
    wrap_inline: &str,
) -> Vec<(&'static str, rustyprint::Output)> {
    let file_html = page(&wrap_img.replace("{}", "test.svg"));
    let data_html = page(&wrap_img.replace("{}", &data_svg_uri(svg)));
    let inline_html = page(&wrap_inline.replace("{}", svg));
    vec![
        (
            "file",
            render_with_files(&file_html, &[("test.svg", svg.as_bytes().to_vec())]),
        ),
        ("data", render_with_files(&data_html, &[])),
        ("inline", render_with_files(&inline_html, &[])),
    ]
}

const RED: [u8; 3] = [255, 0, 0];
const GREEN: [u8; 3] = [0, 128, 0];
const BLUE: [u8; 3] = [0, 0, 255];
const YELLOW: [u8; 3] = [255, 255, 0];

// ---------------------------------------------------------------------------------------------
// 1. Absolute units
// ---------------------------------------------------------------------------------------------

#[test]
fn units_produce_distinct_intrinsic_sizes_and_painted_boxes() {
    // Each entry: (unit suffix, width value, height value, expected width px, expected height px).
    // Chosen so every unit produces a distinct size in CSS px at 96 dpi.
    let cases: &[(&str, &str, &str, f32, f32)] = &[
        ("unitless", "40", "20", 40.0, 20.0),
        ("px", "50px", "25px", 50.0, 25.0),
        ("pt", "60pt", "30pt", 80.0, 40.0), // 60 * 96 / 72 = 80
        ("pc", "6pc", "3pc", 96.0, 48.0),   // 6 * 16 = 96
        ("mm", "25.4mm", "12.7mm", 96.0, 48.0), // 1in = 96px
        ("cm", "3.81cm", "1.905cm", 144.0, 72.0), // 1.5in = 144px
        ("in", "2in", "1in", 192.0, 96.0),  // 2 * 96 = 192px
    ];

    let mut distinct_widths = Vec::new();
    for &(label, w, h, exp_w, exp_h) in cases {
        let svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='{w}' height='{h}' viewBox='0 0 100 50'>\
             <rect width='100' height='50' fill='#ff0000'/></svg>"
        );
        for (mode, out) in render_three_modes(&svg, "<img src='{}'>", "{}") {
            assert!(
                out.warnings.is_empty(),
                "{label} ({mode}): {:?}",
                out.warnings
            );
            let geom = page_geometry(&out.pdf, 1);
            assert_eq!(geom.image_objects, 0, "{label} ({mode}) must stay vector");
            let bbox = geom
                .union_fill(RED)
                .unwrap_or_else(|| panic!("{label} ({mode}): missing red fill"));
            assert_bbox_near(
                bbox,
                BBox::from_xywh(0.0, 0.0, exp_w, exp_h),
                &format!("{label} ({mode})"),
            );
            if mode == "file" {
                distinct_widths.push((label, bbox.width()));
            }
        }
    }
    // Check that different physical units with the same numeric value (e.g. 40 unitless vs
    // 60pt vs 3.81cm vs 2in) actually produce different boxes.
    let same_num: &[(&str, &str, f32)] = &[
        ("unitless", "10", 10.0),
        ("pt", "10pt", 10.0 * 96.0 / 72.0),
        ("pc", "10pc", 10.0 * 16.0),
        ("mm", "10mm", 10.0 * 96.0 / 25.4),
        ("cm", "10cm", 10.0 * 96.0 / 2.54),
        ("in", "2in", 192.0),
    ];
    let mut prev_widths: Vec<f32> = Vec::new();
    for &(label, dim, exp) in same_num {
        let svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='{dim}' height='20px' viewBox='0 0 100 50' preserveAspectRatio='none'>\
             <rect width='100' height='50' fill='#ff0000'/></svg>"
        );
        let out = render_with_files(
            &page("<img src='u.svg'>"),
            &[("u.svg", svg.as_bytes().to_vec())],
        );
        let bbox = page_geometry(&out.pdf, 1)
            .union_fill(RED)
            .expect("red fill");
        assert!(
            (bbox.width() - exp).abs() <= EPS,
            "{label}: expected width {exp}, got {}",
            bbox.width()
        );
        for &prev in &prev_widths {
            assert!(
                (bbox.width() - prev).abs() > 1.0,
                "{label} width {} collided with previous {prev}",
                bbox.width()
            );
        }
        prev_widths.push(bbox.width());
    }
}

// ---------------------------------------------------------------------------------------------
// 2. Root sizing, default object size, preserveAspectRatio, and overflow
// ---------------------------------------------------------------------------------------------

#[test]
fn root_intrinsic_sizing_and_viewbox_parity() {
    // Each row: label, SVG, `<img>` wrapper, inline wrapper, the red rectangle's box, and the
    // used height of the SVG's box, which places the blue marker that follows it.
    let marker = "<div style='width:10px;height:10px;background:#0000ff'></div>";
    let cases: &[(&str, &str, &str, &str, BBox, f32)] = &[
        (
            "size-only",
            "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='60'>\
             <rect x='10' y='5' width='100' height='50' fill='#ff0000'/></svg>",
            "<img src='{}'>",
            "{}",
            BBox::from_xywh(10.0, 5.0, 100.0, 50.0),
            60.0,
        ),
        (
            "viewbox-only",
            "<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 200 50'>\
             <rect width='200' height='50' fill='#ff0000'/></svg>",
            "<div style='width:400px'><img src='{}'></div>",
            "<div style='width:400px'>{}</div>",
            BBox::from_xywh(0.0, 0.0, 400.0, 100.0),
            100.0,
        ),
        (
            "mismatched-natural",
            "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='50' viewBox='0 0 100 100'>\
             <rect width='100' height='100' fill='#ff0000'/></svg>",
            "<img src='{}'>",
            "{}",
            BBox::from_xywh(75.0, 0.0, 50.0, 50.0),
            50.0,
        ),
        (
            "mismatched-100x100-css",
            "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='50' viewBox='0 0 100 100'>\
             <rect width='100' height='100' fill='#ff0000'/></svg>",
            "<img src='{}' style='width:100px;height:100px'>",
            "<style>svg { width: 100px; height: 100px; }</style>{}",
            BBox::from_xywh(0.0, 0.0, 100.0, 100.0),
            100.0,
        ),
        (
            "width-and-viewbox",
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' viewBox='0 0 200 100'>\
             <rect width='200' height='100' fill='#ff0000'/></svg>",
            "<img src='{}'>",
            "{}",
            BBox::from_xywh(0.0, 0.0, 100.0, 50.0),
            50.0,
        ),
        (
            // Width alone, no viewBox: no intrinsic height or ratio, so the height is the
            // default object height of 150 and user units stay CSS pixels.
            "width-only-no-viewbox",
            "<svg xmlns='http://www.w3.org/2000/svg' width='120'>\
             <rect x='10' y='5' width='100' height='50' fill='#ff0000'/></svg>",
            "<img src='{}'>",
            "{}",
            BBox::from_xywh(10.0, 5.0, 100.0, 50.0),
            150.0,
        ),
        (
            // A definite height with a viewBox and no width: the width follows the 2:1 ratio.
            "height-and-viewbox",
            "<svg xmlns='http://www.w3.org/2000/svg' height='50' viewBox='0 0 200 100'>\
             <rect width='200' height='100' fill='#ff0000'/></svg>",
            "<img src='{}'>",
            "{}",
            BBox::from_xywh(0.0, 0.0, 100.0, 50.0),
            50.0,
        ),
    ];

    for &(label, svg, wrap_img, wrap_inline, expected, used_height) in cases {
        let (wrap_img, wrap_inline) = (
            format!("{wrap_img}{marker}"),
            format!("{wrap_inline}{marker}"),
        );
        for (mode, out) in render_three_modes(svg, &wrap_img, &wrap_inline) {
            assert!(
                out.warnings.is_empty(),
                "{label} ({mode}): {:?}",
                out.warnings
            );
            let geom = page_geometry(&out.pdf, 1);
            assert_eq!(geom.image_objects, 0, "{label} ({mode}) must stay vector");
            let red = geom.union_fill(RED).expect("red");
            assert_bbox_near(red, expected, &format!("{label} ({mode})"));
            let blue = geom.union_fill(BLUE).expect("blue marker");
            assert_bbox_near(
                blue,
                BBox::from_xywh(0.0, used_height, 10.0, 10.0),
                &format!("{label} ({mode}) marker after the used box"),
            );
        }
    }
}

#[test]
fn root_default_object_size_when_neither_size_nor_viewbox() {
    // Neither size nor viewBox: default object size is 300×150 CSS px (not the 40×30 content
    // bbox), and the rect stays 40×30 at (10, 10). The following marker starts at y = 150.
    let neither = "<svg xmlns='http://www.w3.org/2000/svg'>\
                   <rect x='10' y='10' width='40' height='30' fill='#ff0000'/></svg>";
    let marker = "<div style='width:20px;height:20px;background:#0000ff'></div>";
    for (mode, out) in render_three_modes(
        neither,
        &format!("<img src='{{}}'>{marker}"),
        &format!("{{}}{marker}"),
    ) {
        assert!(
            out.warnings.is_empty(),
            "neither ({mode}): {:?}",
            out.warnings
        );
        let geom = page_geometry(&out.pdf, 1);
        assert_eq!(geom.image_objects, 0, "neither ({mode}) must stay vector");
        let red = geom.union_fill(RED).expect("red");
        let blue = geom.union_fill(BLUE).expect("blue marker");
        assert_bbox_near(
            red,
            BBox::from_xywh(10.0, 10.0, 40.0, 30.0),
            &format!("neither red ({mode})"),
        );
        assert_bbox_near(
            blue,
            BBox::from_xywh(0.0, 150.0, 20.0, 20.0),
            &format!("neither box height 150 ({mode})"),
        );
    }

    // Default object width is 300 in inline flow (sibling starts at x = 300).
    let inline_neither_html = page_inline_flow(
        "<img src='n.svg' style='display:inline-block'><span style='display:inline-block;width:20px;height:20px;background:#0000ff'></span>",
    );
    let out = render_with_files(
        &inline_neither_html,
        &[("n.svg", neither.as_bytes().to_vec())],
    );
    let blue = page_geometry(&out.pdf, 1)
        .union_fill(BLUE)
        .expect("blue marker");
    assert!(
        (blue.x0 - 300.0).abs() <= EPS,
        "neither default width should be 300, sibling at x={}",
        blue.x0
    );
}

#[test]
fn root_percentage_axes_and_css_override_of_zero_attr() {
    let marker = "<div style='width:20px;height:20px;background:#0000ff'></div>";

    // width=100, height=100%, viewBox 0 0 200 100: % height is not an intrinsic length,
    // so height comes from width + viewBox ratio -> 100×50.
    let w_pct_h_vb = "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100%' viewBox='0 0 200 100'>\
                      <rect width='200' height='100' fill='#ff0000'/></svg>";
    for (mode, out) in render_three_modes(w_pct_h_vb, "<img src='{}'>", "{}") {
        assert!(
            out.warnings.is_empty(),
            "w_pct_h_vb ({mode}): {:?}",
            out.warnings
        );
        let red = page_geometry(&out.pdf, 1).union_fill(RED).expect("red");
        assert_bbox_near(
            red,
            BBox::from_xywh(0.0, 0.0, 100.0, 50.0),
            &format!("w_pct_h_vb ({mode})"),
        );
    }

    // width=50%, height=80, viewBox 0 0 200 100:
    // - in <img>, % width is not intrinsic -> 160×80 at x=0;
    // - inline resolves 50% against containing block (600px -> 300×80), viewBox centered at x=70..230.
    let pct_w_h_vb = "<svg xmlns='http://www.w3.org/2000/svg' width='50%' height='80' viewBox='0 0 200 100'>\
                      <rect width='200' height='100' fill='#ff0000'/></svg>";
    for (mode, out) in render_three_modes(pct_w_h_vb, "<img src='{}'>", "{}") {
        assert!(
            out.warnings.is_empty(),
            "pct_w_h_vb ({mode}): {:?}",
            out.warnings
        );
        let expected = if mode == "inline" {
            BBox::from_xywh(70.0, 0.0, 160.0, 80.0)
        } else {
            BBox::from_xywh(0.0, 0.0, 160.0, 80.0)
        };
        let red = page_geometry(&out.pdf, 1).union_fill(RED).expect("red");
        assert_bbox_near(red, expected, &format!("pct_w_h_vb ({mode})"));
    }

    // width=100, height=50%, no viewBox in <img> -> intrinsic width 100, default height 150.
    let w_pct_h_novb = "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='50%'>\
                        <rect width='40' height='40' fill='#ff0000'/></svg>";
    let html = page(&format!("<img src='a.svg'>{marker}"));
    let out = render_with_files(&html, &[("a.svg", w_pct_h_novb.as_bytes().to_vec())]);
    let geom = page_geometry(&out.pdf, 1);
    assert_bbox_near(
        geom.union_fill(RED).expect("red"),
        BBox::from_xywh(0.0, 0.0, 40.0, 40.0),
        "w_pct_h_novb red",
    );
    assert_bbox_near(
        geom.union_fill(BLUE).expect("blue"),
        BBox::from_xywh(0.0, 150.0, 20.0, 20.0),
        "w_pct_h_novb box height 150",
    );

    // Inline `<svg width="0" height="40">` overridden by CSS `svg { width: 80px }` renders at 80×40.
    let css_over_zero = page(
        "<style>svg { width: 80px; }</style>\
         <svg width='0' height='40' viewBox='0 0 80 40'><rect width='80' height='40' fill='#ff0000'/></svg>",
    );
    let out = render_with_files(&css_over_zero, &[]);
    assert!(
        out.warnings.is_empty(),
        "css over width=0: {:?}",
        out.warnings
    );
    assert_bbox_near(
        page_geometry(&out.pdf, 1).union_fill(RED).expect("red"),
        BBox::from_xywh(0.0, 0.0, 80.0, 40.0),
        "css width overrides width=0 attr",
    );
}

#[test]
fn preserve_aspect_ratio_every_alignment_meet_slice_and_none() {
    // `none`: stretches 100×100 viewBox to 200×100.
    let none_svg = "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='100' \
                    viewBox='0 0 100 100' preserveAspectRatio='none'>\
                    <rect width='100' height='100' fill='#ff0000'/></svg>";
    for (mode, out) in render_three_modes(none_svg, "<img src='{}'>", "{}") {
        assert!(out.warnings.is_empty(), "none ({mode}): {:?}", out.warnings);
        let red = page_geometry(&out.pdf, 1).union_fill(RED).expect("red");
        assert_bbox_near(
            red,
            BBox::from_xywh(0.0, 0.0, 200.0, 100.0),
            &format!("par none ({mode})"),
        );
    }

    // All 9 alignments with `meet` in a 200×100 box (horizontal slack 100px) and in a
    // 100×200 box (vertical slack 100px), testing both X and Y alignments.
    let alignments = [("xMin", 0.0_f32), ("xMid", 0.5_f32), ("xMax", 1.0_f32)];
    let y_alignments = [("YMin", 0.0_f32), ("YMid", 0.5_f32), ("YMax", 1.0_f32)];
    for &(xname, xf) in &alignments {
        for &(yname, yf) in &y_alignments {
            let par = format!("{xname}{yname} meet");
            // Wide viewport 200×100 -> 100×100 square shifted along x by xf * 100.
            let wide = format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='100' \
                 viewBox='0 0 100 100' preserveAspectRatio='{par}'>\
                 <rect width='100' height='100' fill='#ff0000'/></svg>"
            );
            for (mode, out) in render_three_modes(&wide, "<img src='{}'>", "{}") {
                assert!(
                    out.warnings.is_empty(),
                    "{par} wide ({mode}): {:?}",
                    out.warnings
                );
                let red = page_geometry(&out.pdf, 1).union_fill(RED).expect("red");
                assert_bbox_near(
                    red,
                    BBox::from_xywh(xf * 100.0, 0.0, 100.0, 100.0),
                    &format!("{par} wide ({mode})"),
                );
            }
            // Tall viewport 100×200 -> 100×100 square shifted along y by yf * 100.
            let tall = format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='200' \
                 viewBox='0 0 100 100' preserveAspectRatio='{par}'>\
                 <rect width='100' height='100' fill='#ff0000'/></svg>"
            );
            let out = render_with_files(
                &page("<img src='t.svg'>"),
                &[("t.svg", tall.as_bytes().to_vec())],
            );
            let red = page_geometry(&out.pdf, 1).union_fill(RED).expect("red");
            assert_bbox_near(
                red,
                BBox::from_xywh(0.0, yf * 100.0, 100.0, 100.0),
                &format!("{par} tall"),
            );
        }
    }

    // `slice`: 100×100 viewBox in a 200×100 viewport scales by 2.0 (to 200×200), clipped to
    // 200×100. Place a 50×50 red marker at (25, 25) in viewBox coords (scaled to 100×100 at
    // (50, 50) in the 200×200 viewBox space) so YMin / YMid / YMax slice shift its visible y:
    // - YMin slice (y offset 0): marker is at y=50..150, clipped to y=50..100!
    // - YMid slice (y offset -50): marker is at y=0..100, wholly visible!
    // - YMax slice (y offset -100): marker is at y=-50..50, clipped to y=0..50!
    for &(par, exp) in &[
        ("xMinYMin slice", BBox::from_xywh(50.0, 50.0, 100.0, 50.0)),
        ("xMidYMid slice", BBox::from_xywh(50.0, 0.0, 100.0, 100.0)),
        ("xMaxYMax slice", BBox::from_xywh(50.0, 0.0, 100.0, 50.0)),
    ] {
        let svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='100' \
             viewBox='0 0 100 100' preserveAspectRatio='{par}'>\
             <rect x='25' y='25' width='50' height='50' fill='#ff0000'/></svg>"
        );
        for (mode, out) in render_three_modes(&svg, "<img src='{}'>", "{}") {
            assert!(
                out.warnings.is_empty(),
                "{par} ({mode}): {:?}",
                out.warnings
            );
            let red = page_geometry(&out.pdf, 1).union_fill(RED).expect("red");
            assert_bbox_near(red, exp, &format!("{par} ({mode})"));
        }
    }
}

#[test]
fn overflow_visible_versus_clipped() {
    // Inline <svg> defaults to clipped (overflow: hidden per SVG 2), and unclips when
    // `overflow="visible"`, `style="overflow: visible"`, or CSS `svg { overflow: visible }`.
    let inner = "<rect x='80' y='10' width='60' height='40' fill='#ff0000'/>";

    // Default inline: clipped to 100×100 -> red visible at x=80..100.
    let clipped_html = page(&format!("<svg width='100' height='100'>{inner}</svg>"));
    let out = render_with_files(&clipped_html, &[]);
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    let red = page_geometry(&out.pdf, 1).union_fill(RED).expect("red");
    assert_bbox_near(
        red,
        BBox::from_xywh(80.0, 10.0, 20.0, 40.0),
        "inline default clipped",
    );

    // Inline with overflow="visible", style="overflow: visible", or CSS rule: NOT clipped -> x=80..140.
    for (label, html) in [
        (
            "attr",
            page(&format!(
                "<svg width='100' height='100' overflow='visible'>{inner}</svg>"
            )),
        ),
        (
            "style",
            page(&format!(
                "<svg width='100' height='100' style='overflow:visible'>{inner}</svg>"
            )),
        ),
        (
            "css",
            page(&format!(
                "<style>svg {{ overflow: visible; }}</style><svg width='100' height='100'>{inner}</svg>"
            )),
        ),
    ] {
        let out = render_with_files(&html, &[]);
        assert!(
            out.warnings.is_empty(),
            "inline overflow visible ({label}): {:?}",
            out.warnings
        );
        let red = page_geometry(&out.pdf, 1).union_fill(RED).expect("red");
        assert_bbox_near(
            red,
            BBox::from_xywh(80.0, 10.0, 60.0, 40.0),
            &format!("inline overflow visible ({label})"),
        );
    }

    // Nested <svg>: clipped by default, unclipped with overflow="visible" in all 3 modes.
    let nested_clipped = "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='100'>\
        <svg x='10' y='10' width='50' height='50'>\
            <rect x='30' y='0' width='60' height='40' fill='#ff0000'/>\
        </svg></svg>";
    let nested_visible = "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='100'>\
        <svg x='10' y='10' width='50' height='50' overflow='visible'>\
            <rect x='30' y='0' width='60' height='40' fill='#ff0000'/>\
        </svg></svg>";
    for (mode, out) in render_three_modes(nested_clipped, "<img src='{}'>", "{}") {
        let red = page_geometry(&out.pdf, 1).union_fill(RED).expect("red");
        assert_bbox_near(
            red,
            BBox::from_xywh(40.0, 10.0, 20.0, 40.0),
            &format!("nested clipped ({mode})"),
        );
    }
    for (mode, out) in render_three_modes(nested_visible, "<img src='{}'>", "{}") {
        let red = page_geometry(&out.pdf, 1).union_fill(RED).expect("red");
        assert_bbox_near(
            red,
            BBox::from_xywh(40.0, 10.0, 60.0, 40.0),
            &format!("nested visible ({mode})"),
        );
    }
}

// ---------------------------------------------------------------------------------------------
// 3. Raster parity: object-fit, object-position, min/max, aspect-ratio, HTML width/height
// ---------------------------------------------------------------------------------------------

#[test]
fn svg_matches_raster_box_across_object_fit_position_min_max_aspect_ratio_and_html_attrs() {
    let png = solid_png(100, 50, RED);
    // Intrinsic 100×50 SVG with preserveAspectRatio='none' matches a 100×50 raster even under
    // object-fit: fill; also test default preserveAspectRatio on contain/cover/none/scale-down.
    let svg_stretch = "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='50' \
                       viewBox='0 0 100 50' preserveAspectRatio='none'>\
                       <rect width='100' height='50' fill='#ff0000'/></svg>";
    let svg_meet = "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='50' \
                    viewBox='0 0 100 50'>\
                    <rect width='100' height='50' fill='#ff0000'/></svg>";

    let cases: &[(&str, &str, bool)] = &[
        // (name, img attributes, also_test_meet)
        (
            "object-fit: fill",
            "style='width:200px;height:200px;object-fit:fill'",
            false,
        ),
        (
            "object-fit: contain",
            "style='width:200px;height:200px;object-fit:contain'",
            true,
        ),
        (
            "object-fit: cover",
            "style='width:200px;height:200px;object-fit:cover'",
            true,
        ),
        (
            "object-fit: none",
            "style='width:200px;height:200px;object-fit:none'",
            true,
        ),
        (
            "object-fit: scale-down (larger)",
            "style='width:200px;height:200px;object-fit:scale-down'",
            true,
        ),
        (
            "object-fit: scale-down (smaller)",
            "style='width:80px;height:80px;object-fit:scale-down'",
            true,
        ),
        (
            "object-position: 0% 0%",
            "style='width:200px;height:200px;object-fit:none;object-position:0% 0%'",
            true,
        ),
        (
            "object-position: 100% 100%",
            "style='width:200px;height:200px;object-fit:none;object-position:100% 100%'",
            true,
        ),
        (
            "object-position: 25% 75%",
            "style='width:200px;height:200px;object-fit:contain;object-position:25% 75%'",
            true,
        ),
        (
            "object-position: 10px 15px",
            "style='width:200px;height:200px;object-fit:none;object-position:10px 15px'",
            true,
        ),
        ("min-width", "style='min-width:200px'", true),
        ("max-width", "style='max-width:60px'", true),
        ("min-height", "style='min-height:100px'", true),
        ("max-height", "style='max-height:25px'", true),
        (
            "aspect-ratio",
            "style='width:120px;aspect-ratio:1/1'",
            false,
        ),
        ("html width attr", "width='200'", true),
        ("html height attr", "height='100'", true),
        ("html width+height attrs", "width='160' height='40'", false),
    ];

    for &(label, attrs, test_meet) in cases {
        let png_out = render_with_files(
            &page(&format!("<img src='r.png' {attrs}>")),
            &[("r.png", png.clone())],
        );
        let raster_box = page_geometry(&png_out.pdf, 1)
            .union_images()
            .unwrap_or_else(|| panic!("{label}: missing raster image"));

        let svg_out = render_with_files(
            &page(&format!("<img src='s.svg' {attrs}>")),
            &[("s.svg", svg_stretch.as_bytes().to_vec())],
        );
        assert!(
            svg_out.warnings.is_empty(),
            "{label} svg: {:?}",
            svg_out.warnings
        );
        let svg_box = page_geometry(&svg_out.pdf, 1)
            .union_fill(RED)
            .unwrap_or_else(|| panic!("{label}: missing svg fill"));
        assert_bbox_near(svg_box, raster_box, &format!("raster parity: {label}"));

        if test_meet {
            let meet_out = render_with_files(
                &page(&format!("<img src='m.svg' {attrs}>")),
                &[("m.svg", svg_meet.as_bytes().to_vec())],
            );
            assert!(
                meet_out.warnings.is_empty(),
                "{label} meet: {:?}",
                meet_out.warnings
            );
            let meet_box = page_geometry(&meet_out.pdf, 1)
                .union_fill(RED)
                .unwrap_or_else(|| panic!("{label}: missing meet fill"));
            assert_bbox_near(
                meet_box,
                raster_box,
                &format!("raster parity (meet): {label}"),
            );
        }
    }
}

// ---------------------------------------------------------------------------------------------
// 4. CSS image sources: asymmetric drawings across background, list, border, and content
// ---------------------------------------------------------------------------------------------

const QUAD_SIZED_SVG: &str = "<svg xmlns='http://www.w3.org/2000/svg' width='60' height='60' viewBox='0 0 60 60'>\
     <rect x='0' y='0' width='30' height='30' fill='#ff0000'/>\
     <rect x='30' y='0' width='30' height='30' fill='#008000'/>\
     <rect x='0' y='30' width='30' height='30' fill='#0000ff'/>\
     <rect x='30' y='30' width='30' height='30' fill='#ffff00'/></svg>";

const VB_ONLY_SVG: &str = "<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 60 30'>\
     <rect x='0' y='0' width='30' height='30' fill='#ff0000'/>\
     <rect x='30' y='0' width='30' height='30' fill='#008000'/></svg>";

const NEITHER_SVG: &str = "<svg xmlns='http://www.w3.org/2000/svg'>\
     <rect x='0' y='0' width='20' height='15' fill='#ff0000'/>\
     <rect x='20' y='0' width='20' height='15' fill='#008000'/></svg>";

#[test]
fn css_background_image_sizes_and_places_asymmetric_svg() {
    let bg_html = page(
        "<div style='width:120px;height:120px;background-image:url(q.svg);background-repeat:no-repeat;background-position:20px 10px'></div>",
    );
    let out = render_with_files(&bg_html, &[("q.svg", QUAD_SIZED_SVG.as_bytes().to_vec())]);
    assert!(out.warnings.is_empty(), "bg sized: {:?}", out.warnings);
    let g = page_geometry(&out.pdf, 1);
    assert_bbox_near(
        g.union_fill(RED).expect("TL"),
        BBox::from_xywh(20.0, 10.0, 30.0, 30.0),
        "bg TL red",
    );
    assert_bbox_near(
        g.union_fill(GREEN).expect("TR"),
        BBox::from_xywh(50.0, 10.0, 30.0, 30.0),
        "bg TR green",
    );
    assert_bbox_near(
        g.union_fill(BLUE).expect("BL"),
        BBox::from_xywh(20.0, 40.0, 30.0, 30.0),
        "bg BL blue",
    );
    assert_bbox_near(
        g.union_fill(YELLOW).expect("BR"),
        BBox::from_xywh(50.0, 40.0, 30.0, 30.0),
        "bg BR yellow",
    );

    // viewBox-only (2:1 ratio) in 120×100 box -> fits 120×60.
    let bg_vb_html = page(
        "<div style='width:120px;height:100px;background-image:url(vb.svg);background-repeat:no-repeat'></div>",
    );
    let out = render_with_files(&bg_vb_html, &[("vb.svg", VB_ONLY_SVG.as_bytes().to_vec())]);
    assert!(out.warnings.is_empty(), "bg vb: {:?}", out.warnings);
    let g = page_geometry(&out.pdf, 1);
    assert_bbox_near(
        g.union_fill(RED).expect("L"),
        BBox::from_xywh(0.0, 0.0, 60.0, 60.0),
        "bg vb L",
    );
    assert_bbox_near(
        g.union_fill(GREEN).expect("R"),
        BBox::from_xywh(60.0, 0.0, 60.0, 60.0),
        "bg vb R",
    );

    // Neither size nor viewBox in 100×60 box -> fills positioning area (100×60), 1:1 coords.
    let bg_neither_html = page(
        "<div style='width:100px;height:60px;background-image:url(n.svg);background-repeat:no-repeat'></div>",
    );
    let out = render_with_files(
        &bg_neither_html,
        &[("n.svg", NEITHER_SVG.as_bytes().to_vec())],
    );
    assert!(out.warnings.is_empty(), "bg neither: {:?}", out.warnings);
    let g = page_geometry(&out.pdf, 1);
    assert_bbox_near(
        g.union_fill(RED).expect("L"),
        BBox::from_xywh(0.0, 0.0, 20.0, 15.0),
        "bg neither L",
    );
    assert_bbox_near(
        g.union_fill(GREEN).expect("R"),
        BBox::from_xywh(20.0, 0.0, 20.0, 15.0),
        "bg neither R",
    );
}

#[test]
fn css_list_style_image_sizes_and_places_asymmetric_svg() {
    let list_sized = "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20' viewBox='0 0 20 20'>\
                      <rect x='0' y='0' width='10' height='20' fill='#ff0000'/>\
                      <rect x='10' y='0' width='10' height='20' fill='#008000'/></svg>";
    let list_html = page_inline_flow(
        "<ul style='margin:0;padding-left:40px;font-size:20px;list-style-image:url(m.svg)'><li>item</li></ul>",
    );
    let out = render_with_files(&list_html, &[("m.svg", list_sized.as_bytes().to_vec())]);
    assert!(out.warnings.is_empty(), "list sized: {:?}", out.warnings);
    let g = page_geometry(&out.pdf, 1);
    let red = g.union_fill(RED).expect("list red");
    let green = g.union_fill(GREEN).expect("list green");
    assert!(
        (red.width() - 10.0).abs() <= EPS && (red.height() - 20.0).abs() <= EPS,
        "list red {red:?}"
    );
    assert!(
        (green.x0 - red.x1).abs() <= EPS && (green.width() - 10.0).abs() <= EPS,
        "list green {green:?}"
    );

    let out_vb = render_with_files(&list_html, &[("m.svg", VB_ONLY_SVG.as_bytes().to_vec())]);
    assert!(out_vb.warnings.is_empty(), "list vb: {:?}", out_vb.warnings);
    let g = page_geometry(&out_vb.pdf, 1);
    let red = g.union_fill(RED).expect("list vb red");
    let green = g.union_fill(GREEN).expect("list vb green");
    assert!(
        (red.width() - 10.0).abs() <= EPS && (red.height() - 10.0).abs() <= EPS,
        "list vb red {red:?}"
    );
    assert!(
        (green.width() - 10.0).abs() <= EPS && (green.height() - 10.0).abs() <= EPS,
        "list vb green {green:?}"
    );

    let out_neither_list =
        render_with_files(&list_html, &[("m.svg", NEITHER_SVG.as_bytes().to_vec())]);
    assert!(
        out_neither_list.warnings.is_empty(),
        "list neither: {:?}",
        out_neither_list.warnings
    );
    let g = page_geometry(&out_neither_list.pdf, 1);
    let red = g.union_fill(RED).expect("list neither red");
    assert!(
        (red.width() - 20.0).abs() <= EPS && (red.height() - 15.0).abs() <= EPS,
        "list neither red {red:?}"
    );
}

#[test]
fn css_border_image_source_slices_and_repeats_asymmetric_svg() {
    let border_svg = "<svg xmlns='http://www.w3.org/2000/svg' width='60' height='60' viewBox='0 0 60 60'>\
        <rect x='0' y='0' width='20' height='20' fill='#0000ff'/>\
        <rect x='40' y='0' width='20' height='20' fill='#0000ff'/>\
        <rect x='0' y='40' width='20' height='20' fill='#0000ff'/>\
        <rect x='40' y='40' width='20' height='20' fill='#0000ff'/>\
        <rect x='20' y='0' width='20' height='20' fill='#ff0000'/>\
        <rect x='20' y='40' width='20' height='20' fill='#ff0000'/>\
        <rect x='0' y='20' width='20' height='20' fill='#008000'/>\
        <rect x='40' y='20' width='20' height='20' fill='#008000'/>\
        <rect x='20' y='20' width='20' height='20' fill='#ffff00'/></svg>";

    let border_stretch_html = page(
        "<div style='box-sizing:border-box;width:200px;height:100px;border:20px solid transparent;\
         border-image-source:url(b.svg);border-image-slice:20;border-image-repeat:stretch'></div>",
    );
    let out = render_with_files(
        &border_stretch_html,
        &[("b.svg", border_svg.as_bytes().to_vec())],
    );
    assert!(
        out.warnings.is_empty(),
        "border stretch: {:?}",
        out.warnings
    );
    let g = page_geometry(&out.pdf, 1);
    let top_red = g
        .all_fills(RED)
        .into_iter()
        .filter(|b| b.y1 <= 21.0)
        .reduce(BBox::union)
        .expect("top red edge");
    assert_bbox_near(
        top_red,
        BBox::from_xywh(20.0, 0.0, 160.0, 20.0),
        "border-image stretched top edge",
    );
    let left_green = g
        .all_fills(GREEN)
        .into_iter()
        .filter(|b| b.x1 <= 21.0)
        .reduce(BBox::union)
        .expect("left green edge");
    assert_bbox_near(
        left_green,
        BBox::from_xywh(0.0, 20.0, 20.0, 60.0),
        "border-image stretched left edge",
    );

    // Repeated border-image centers one tile at the middle of the 160px edge:
    // 7 whole 20px tiles plus 2 clipped 10px edge tiles = 9.
    let border_repeat_html = page(
        "<div style='box-sizing:border-box;width:200px;height:100px;border:20px solid transparent;\
         border-image-source:url(b.svg);border-image-slice:20;border-image-repeat:repeat'></div>",
    );
    let out = render_with_files(
        &border_repeat_html,
        &[("b.svg", border_svg.as_bytes().to_vec())],
    );
    assert!(out.warnings.is_empty(), "border repeat: {:?}", out.warnings);
    let g = page_geometry(&out.pdf, 1);
    let top_tiles: Vec<BBox> = g
        .all_fills(RED)
        .into_iter()
        .filter(|b| b.y1 <= 21.0)
        .collect();
    assert_eq!(
        top_tiles.len(),
        9,
        "expected 9 centered repeated tiles across 160px, got {top_tiles:?}"
    );
    let top_span = top_tiles.into_iter().reduce(BBox::union).expect("span");
    assert_bbox_near(
        top_span,
        BBox::from_xywh(20.0, 0.0, 160.0, 20.0),
        "border-image repeated top span",
    );

    let border_vb_html = page(
        "<div style='box-sizing:border-box;width:200px;height:100px;border:20px solid transparent;\
         border-image-source:url(vb.svg);border-image-slice:33%;border-image-repeat:stretch'></div>",
    );
    let out_bvb = render_with_files(
        &border_vb_html,
        &[("vb.svg", VB_ONLY_SVG.as_bytes().to_vec())],
    );
    assert!(
        out_bvb.warnings.is_empty(),
        "border vb: {:?}",
        out_bvb.warnings
    );
    let g = page_geometry(&out_bvb.pdf, 1);
    let red = g.union_fill(RED).expect("border vb red");
    let green = g.union_fill(GREEN).expect("border vb green");
    assert!(
        red.x0 <= 1.0 && green.x1 >= 199.0,
        "border vb should span left red to right green: red={red:?}, green={green:?}"
    );

    let out_bn = render_with_files(
        &border_vb_html,
        &[("vb.svg", NEITHER_SVG.as_bytes().to_vec())],
    );
    assert!(
        out_bn.warnings.is_empty(),
        "border neither: {:?}",
        out_bn.warnings
    );
    assert!(
        page_geometry(&out_bn.pdf, 1).union_fill(RED).is_some(),
        "border neither must paint cleanly"
    );
}

#[test]
fn css_generated_content_sizes_and_places_asymmetric_svg() {
    let content_html = page_inline_flow(
        "<style>.c::before { content: url(q.svg); }</style><div style='width:200px'><span class='c'></span></div>",
    );
    let out = render_with_files(
        &content_html,
        &[("q.svg", QUAD_SIZED_SVG.as_bytes().to_vec())],
    );
    assert!(out.warnings.is_empty(), "content sized: {:?}", out.warnings);
    let g = page_geometry(&out.pdf, 1);
    assert_bbox_near(
        g.union_fill(RED).expect("TL"),
        BBox::from_xywh(0.0, 0.0, 30.0, 30.0),
        "content TL",
    );
    assert_bbox_near(
        g.union_fill(YELLOW).expect("BR"),
        BBox::from_xywh(30.0, 30.0, 30.0, 30.0),
        "content BR",
    );

    let out_vb = render_with_files(&content_html, &[("q.svg", VB_ONLY_SVG.as_bytes().to_vec())]);
    assert!(
        out_vb.warnings.is_empty(),
        "content vb: {:?}",
        out_vb.warnings
    );
    let g = page_geometry(&out_vb.pdf, 1);
    assert_bbox_near(
        g.union_fill(RED).expect("L"),
        BBox::from_xywh(0.0, 0.0, 100.0, 100.0),
        "content vb L",
    );
    assert_bbox_near(
        g.union_fill(GREEN).expect("R"),
        BBox::from_xywh(100.0, 0.0, 100.0, 100.0),
        "content vb R",
    );

    let content_neither_html = page_inline_flow(
        "<style>.c::before { content: url(q.svg); }</style>\
         <div style='line-height:0'><span class='c'></span></div>\
         <div style='width:20px;height:20px;background:#0000ff'></div>",
    );
    let out_cn = render_with_files(
        &content_neither_html,
        &[("q.svg", NEITHER_SVG.as_bytes().to_vec())],
    );
    assert!(
        out_cn.warnings.is_empty(),
        "content neither: {:?}",
        out_cn.warnings
    );
    let g = page_geometry(&out_cn.pdf, 1);
    assert_bbox_near(
        g.union_fill(RED).expect("content neither L"),
        BBox::from_xywh(0.0, 0.0, 20.0, 15.0),
        "content neither L",
    );
    assert_bbox_near(
        g.union_fill(GREEN).expect("content neither R"),
        BBox::from_xywh(20.0, 0.0, 20.0, 15.0),
        "content neither R",
    );
    assert_bbox_near(
        g.union_fill(BLUE).expect("content neither 150px marker"),
        BBox::from_xywh(0.0, 150.0, 20.0, 20.0),
        "content neither default 150px height",
    );
}

#[test]
fn embed_element_draws_svg_as_vectors_in_place() {
    for (mode, src, files) in [
        (
            "file",
            "q.svg".to_owned(),
            vec![("q.svg", QUAD_SIZED_SVG.as_bytes().to_vec())],
        ),
        ("data", data_svg_uri(QUAD_SIZED_SVG), vec![]),
    ] {
        let html = page(&format!(
            "<embed src='{src}' type='image/svg+xml' style='display:block'>\
             <div style='width:20px;height:20px;background:#123456'></div>"
        ));
        let out = render_with_files(&html, &files);
        assert!(
            out.warnings.is_empty(),
            "embed ({mode}): {:?}",
            out.warnings
        );
        let g = page_geometry(&out.pdf, 1);
        assert_eq!(g.image_objects, 0, "embed ({mode}) must stay vector");
        for (color, expected, label) in [
            (RED, BBox::from_xywh(0.0, 0.0, 30.0, 30.0), "TL red"),
            (GREEN, BBox::from_xywh(30.0, 0.0, 30.0, 30.0), "TR green"),
            (BLUE, BBox::from_xywh(0.0, 30.0, 30.0, 30.0), "BL blue"),
            (YELLOW, BBox::from_xywh(30.0, 30.0, 30.0, 30.0), "BR yellow"),
            (
                [0x12, 0x34, 0x56],
                BBox::from_xywh(0.0, 60.0, 20.0, 20.0),
                "box after the 60px embed",
            ),
        ] {
            assert_bbox_near(
                g.union_fill(color)
                    .unwrap_or_else(|| panic!("embed ({mode}): missing {label}")),
                expected,
                &format!("embed ({mode}) {label}"),
            );
        }
    }
}

/// The 8-bit gray image of the page's one luminosity soft mask (the mask a CSS `mask-image`
/// or `mask-border-source` becomes), as `(width, height, samples)`.
fn page_soft_mask_gray(pdf: &[u8]) -> (usize, usize, Vec<u8>) {
    let doc = Document::load_mem(pdf).expect("valid PDF");
    let deref = |obj: &Object| -> Object {
        doc.dereference(obj)
            .expect("resolvable reference")
            .1
            .clone()
    };
    let &page_id = doc.get_pages().get(&1).expect("page 1");
    let page = doc.get_dictionary(page_id).expect("page dict");
    let resources = deref(page.get(b"Resources").expect("page resources"));
    let states = deref(
        resources
            .as_dict()
            .expect("resources dict")
            .get(b"ExtGState")
            .expect("page graphics states"),
    );
    let masks: Vec<Object> = states
        .as_dict()
        .expect("graphics states dict")
        .iter()
        .filter_map(|(_, state)| {
            let state = deref(state);
            let mask = state.as_dict().ok()?.get(b"SMask").ok()?.clone();
            Some(deref(&mask))
        })
        .collect();
    assert_eq!(masks.len(), 1, "one soft mask on the page");
    let mask = masks[0].as_dict().expect("soft mask dict");
    assert_eq!(
        mask.get(b"S").and_then(Object::as_name).expect("mask kind"),
        b"Luminosity"
    );
    let group = deref(mask.get(b"G").expect("mask group"));
    let group = group.as_stream().expect("mask group form");
    let group_res = deref(group.dict.get(b"Resources").expect("group resources"));
    let xobjects = deref(
        group_res
            .as_dict()
            .expect("group resources dict")
            .get(b"XObject")
            .expect("group images"),
    );
    let images: Vec<Object> = xobjects
        .as_dict()
        .expect("group images dict")
        .iter()
        .map(|(_, image)| deref(image))
        .collect();
    assert_eq!(images.len(), 1, "the mask group draws one image");
    let mut image = images[0].as_stream().expect("mask image").clone();
    assert_eq!(
        image
            .dict
            .get(b"ColorSpace")
            .and_then(Object::as_name)
            .expect("color space"),
        b"DeviceGray"
    );
    let dim = |key: &[u8]| {
        usize::try_from(
            image
                .dict
                .get(key)
                .and_then(Object::as_i64)
                .expect("dimension"),
        )
        .expect("positive dimension")
    };
    let (width, height) = (dim(b"Width"), dim(b"Height"));
    image.decompress().expect("mask image decodes");
    assert_eq!(image.content.len(), width * height, "8-bit gray samples");
    (width, height, image.content)
}

/// Whether a Form XObject of the PDF fills with `color`.
fn some_form_fills(pdf: &[u8], color: [u8; 3]) -> bool {
    let doc = Document::load_mem(pdf).expect("valid PDF");
    doc.objects
        .values()
        .filter_map(|o| o.as_stream().ok())
        .any(|stream| {
            stream.dict.get(b"Subtype").and_then(Object::as_name).ok() == Some(b"Form")
                && lopdf::content::Content::decode(
                    &stream
                        .decompressed_content()
                        .unwrap_or_else(|_| stream.content.clone()),
                )
                .expect("form content decodes")
                .operations
                .iter()
                .any(|op| {
                    let rgb: Vec<u8> = op
                        .operands
                        .iter()
                        .map(|v| (num(v).expect("numeric color") * 255.0).round() as u8)
                        .collect();
                    op.operator == "rg" && color_near([rgb[0], rgb[1], rgb[2]], color)
                })
        })
}

#[test]
fn css_mask_image_and_mask_border_source_use_svg_alpha() {
    // Opaque left half, transparent right half: the mask keeps the left of the green box only.
    let half = "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
                <rect width='20' height='20' fill='#000'/></svg>";
    let green = [0x20, 0xA0, 0x30];
    let cases = [
        (
            "mask-image",
            "width:40px;height:20px;mask-image:url(m.svg);mask-repeat:no-repeat",
            // (x, y) as fractions of the mask, and whether it lets the box through there.
            &[((0.25, 0.5), true), ((0.75, 0.5), false)][..],
        ),
        (
            "mask-border-source",
            "width:40px;height:40px;mask-border-source:url(m.svg);mask-border-slice:10 fill;\
             mask-border-width:10px",
            &[
                ((0.1, 0.1), true),
                ((0.9, 0.1), false),
                ((0.1, 0.9), true),
                ((0.9, 0.9), false),
                ((0.5, 0.5), false),
            ][..],
        ),
    ];
    for (label, style, samples) in cases {
        let html = page(&format!("<div style='background:#20a030;{style}'></div>"));
        let out = render_with_files(&html, &[("m.svg", half.as_bytes().to_vec())]);
        assert!(out.warnings.is_empty(), "{label}: {:?}", out.warnings);
        assert!(
            some_form_fills(&out.pdf, green),
            "{label}: the masked box is painted green"
        );
        let (width, height, gray) = page_soft_mask_gray(&out.pdf);
        let box_height = if label == "mask-image" { 20 } else { 40 };
        assert_eq!(
            width * box_height,
            height * 40,
            "{label}: mask covers the box ({width}x{height})"
        );
        for &((fx, fy), shown) in samples {
            let x = ((fx * width as f32) as usize).min(width - 1);
            let y = ((fy * height as f32) as usize).min(height - 1);
            let value = gray[y * width + x];
            assert!(
                if shown { value >= 250 } else { value <= 5 },
                "{label}: mask at ({fx}, {fy}) is {value}, expected {}",
                if shown { "opaque" } else { "transparent" }
            );
        }
    }
}

// ---------------------------------------------------------------------------------------------
// 5. Pagination atomicity
// ---------------------------------------------------------------------------------------------

#[test]
fn svg_image_moves_whole_to_next_page_when_near_page_end() {
    // Page height 200px; spacer 150px leaves 50px; SVG is 80px tall -> must move whole to page 2.
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='80' viewBox='0 0 100 80'>\
               <rect width='100' height='80' fill='#ff0000'/></svg>";
    let make_html = |elem: &str| {
        format!(
            "<!doctype html><html><head><style>\
             @page {{ size: 300px 200px; margin: 0; }}\
             html, body {{ margin: 0; padding: 0; }}\
             img, svg {{ display: block; }}\
             </style></head><body>\
             <div style='width:100px;height:150px;background:#0000ff'></div>\
             {elem}</body></html>"
        )
    };
    let modes = [
        (
            "file",
            render_with_files(
                &make_html("<img src='p.svg'>"),
                &[("p.svg", svg.as_bytes().to_vec())],
            ),
        ),
        (
            "data",
            render_with_files(
                &make_html(&format!("<img src='{}'>", data_svg_uri(svg))),
                &[],
            ),
        ),
        ("inline", render_with_files(&make_html(svg), &[])),
    ];
    for (mode, out) in modes {
        assert!(
            out.warnings.is_empty(),
            "pagination ({mode}): {:?}",
            out.warnings
        );
        assert_eq!(
            page_count(&out.pdf),
            2,
            "pagination ({mode}) should produce 2 pages"
        );
        let p1 = page_geometry(&out.pdf, 1);
        let p2 = page_geometry(&out.pdf, 2);
        assert!(p1.union_fill(BLUE).is_some(), "page 1 has spacer ({mode})");
        assert!(
            p1.union_fill(RED).is_none(),
            "page 1 must not split SVG ({mode})"
        );
        let red2 = p2.union_fill(RED).expect("page 2 has whole SVG");
        assert_bbox_near(
            red2,
            BBox::from_xywh(0.0, 0.0, 100.0, 80.0),
            &format!("page 2 whole SVG ({mode})"),
        );
    }

    // Inline SVG with both shapes and searchable text moves whole to page 2 with following text.
    let chart_html = "<!doctype html><style>@page{size:300px 200px;margin:0}body{margin:0}svg{display:block}</style>\
        <p style='margin:0'>first</p><div style='height:130px'></div>\
        <svg width='120' height='80' viewBox='0 0 120 80'>\
          <rect width='60' height='40' fill='#ff0000'/>\
          <text x='10' y='65' font-size='12'>January</text>\
        </svg><p style='margin:0'>last</p>";
    let chart_out = render_with_files(chart_html, &[]);
    assert!(
        chart_out.warnings.is_empty(),
        "inline chart pagination: {:?}",
        chart_out.warnings
    );
    assert_eq!(page_count(&chart_out.pdf), 2);
    let doc = Document::load_mem(&chart_out.pdf).expect("valid PDF");
    let t1 = doc.extract_text(&[1]).expect("page 1 text");
    let t2 = doc.extract_text(&[2]).expect("page 2 text");
    assert!(t1.contains("first") && !t1.contains("January"), "p1={t1:?}");
    assert!(t2.contains("January") && t2.contains("last"), "p2={t2:?}");
    assert!(page_geometry(&chart_out.pdf, 1).union_fill(RED).is_none());
    assert!(page_geometry(&chart_out.pdf, 2).union_fill(RED).is_some());
}

// ---------------------------------------------------------------------------------------------
// 6. Inline <svg> style cascade
// ---------------------------------------------------------------------------------------------

const BLACK: [u8; 3] = [0, 0, 0];
const ORANGE: [u8; 3] = [255, 165, 0];
const PURPLE: [u8; 3] = [128, 0, 128];

fn all_pdf_ops(pdf: &[u8]) -> (Vec<lopdf::content::Operation>, Vec<lopdf::Dictionary>) {
    let doc = Document::load_mem(pdf).expect("valid PDF");
    let mut ops = Vec::new();
    for page in doc.get_pages().values() {
        let content = doc.get_page_content(*page);
        ops.extend(
            lopdf::content::Content::decode(&content)
                .expect("decode page ops")
                .operations,
        );
    }
    let mut states = Vec::new();
    for object in doc.objects.values() {
        let dict = match object {
            Object::Dictionary(d) => d,
            Object::Stream(stream) => {
                if stream.dict.get(b"Subtype").and_then(Object::as_name).ok() == Some(b"Form") {
                    let bytes = stream
                        .decompressed_content()
                        .unwrap_or_else(|_| stream.content.clone());
                    if let Ok(decoded) = lopdf::content::Content::decode(&bytes) {
                        ops.extend(decoded.operations);
                    }
                }
                &stream.dict
            }
            _ => continue,
        };
        if dict.has(b"BM") || dict.has(b"ca") || dict.has(b"CA") {
            states.push(dict.clone());
        }
    }
    (ops, states)
}

#[test]
fn inline_cascade_specificity_importance_source_order_and_presentation_attributes() {
    // Named priority table: `(label, body_html, winning_color, losing_color)`
    let cases = [
        (
            "host-rule-on-inline-descendant",
            "<style>.host-target { fill: #008000; }</style>\
             <svg width='40' height='40'><rect class='host-target' width='40' height='40'/></svg>",
            GREEN,
            Some(BLACK),
        ),
        (
            "svg-local-style-beats-presentation-attr",
            "<svg width='40' height='40'>\
               <style>.s { fill: #0000ff; }</style>\
               <rect class='s' fill='#ff0000' width='40' height='40'/>\
             </svg>",
            BLUE,
            Some(RED),
        ),
        (
            "higher-specificity-svg-local-beats-host",
            "<style>svg rect { fill: #ff0000; }</style>\
             <svg width='40' height='40'>\
               <style>#hi { fill: #0000ff; }</style>\
               <rect id='hi' width='40' height='40'/>\
             </svg>",
            BLUE,
            Some(RED),
        ),
        (
            "higher-specificity-host-beats-svg-local",
            "<style>#wrap #hi { fill: #008000; }</style>\
             <div id='wrap'><svg width='40' height='40'>\
               <style>.cls { fill: #ff0000; }</style>\
               <rect id='hi' class='cls' width='40' height='40'/>\
             </svg></div>",
            GREEN,
            Some(RED),
        ),
        (
            "host-important-beats-svg-local",
            "<style>rect { fill: #008000 !important; }</style>\
             <svg width='40' height='40'>\
               <style>#hi { fill: #ff0000; }</style>\
               <rect id='hi' width='40' height='40'/>\
             </svg>",
            GREEN,
            Some(RED),
        ),
        (
            "svg-local-important-beats-host",
            "<style>#wrap #hi { fill: #ff0000; }</style>\
             <div id='wrap'><svg width='40' height='40'>\
               <style>rect { fill: #0000ff !important; }</style>\
               <rect id='hi' width='40' height='40'/>\
             </svg></div>",
            BLUE,
            Some(RED),
        ),
        (
            "higher-specificity-host-important-beats-svg-local-important",
            "<svg width='40' height='40'>\
               <style>rect { fill: #ff0000 !important; }</style>\
               <rect id='hi' width='40' height='40'/>\
             </svg>\
             <style>#hi { fill: #008000 !important; }</style>",
            GREEN,
            Some(RED),
        ),
        (
            "host-important-beats-svg-local-important-after-nested-rule",
            "<svg width='40' height='40'>\
               <style>g { & .unused { fill: #ff0000; } fill: #ff0000 !important; }</style>\
               <g id='hi'><rect width='40' height='40'/></g>\
             </svg>\
             <style>#hi { fill: #008000 !important; }</style>",
            GREEN,
            Some(RED),
        ),
        (
            "source-order-later-svg-local-wins",
            "<style>.tie { fill: #ff0000; }</style>\
             <svg width='40' height='40'>\
               <style>.tie { fill: #0000ff; }</style>\
               <rect class='tie' width='40' height='40'/>\
             </svg>",
            BLUE,
            Some(RED),
        ),
        (
            "source-order-later-host-wins",
            "<svg width='40' height='40'>\
               <style>.tie { fill: #ff0000; }</style>\
               <rect class='tie' width='40' height='40'/>\
             </svg>\
             <style>.tie { fill: #008000; }</style>",
            GREEN,
            Some(RED),
        ),
    ];

    for (label, body, winner, loser) in cases {
        let out = render_with_files(&page(body), &[]);
        assert!(out.warnings.is_empty(), "{label}: {:?}", out.warnings);
        let g = page_geometry(&out.pdf, 1);
        assert!(
            g.union_fill(winner).is_some(),
            "{label}: expected winning fill {winner:?}"
        );
        if let Some(loser_color) = loser {
            assert!(
                g.union_fill(loser_color).is_none(),
                "{label}: losing fill {loser_color:?} must not paint"
            );
        }
    }

    // Presentation attribute loses to host rule, and beats inherited value.
    let attr_html = page(
        "<style>rect.over { fill: #008000; }</style>\
         <svg width='80' height='40'>\
           <g fill='#0000ff'>\
             <rect class='over' x='0' width='40' height='40' fill='#ff0000'/>\
             <rect x='40' width='40' height='40' fill='#ffa500'/>\
           </g>\
         </svg>",
    );
    let out = render_with_files(&attr_html, &[]);
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    let g = page_geometry(&out.pdf, 1);
    assert_bbox_near(
        g.union_fill(GREEN).expect("host rule beats attr"),
        BBox::from_xywh(0.0, 0.0, 40.0, 40.0),
        "host rule over attr",
    );
    assert_bbox_near(
        g.union_fill(ORANGE).expect("attr beats inherited"),
        BBox::from_xywh(40.0, 0.0, 40.0, 40.0),
        "attr over inherited",
    );
    assert!(
        g.union_fill(RED).is_none(),
        "overridden attr must not paint"
    );
    assert!(
        g.union_fill(BLUE).is_none(),
        "overridden inherited fill must not paint"
    );

    // Unstyled element keeps SVG default (black) and still inherits (including through <use>).
    let unstyled = page(
        "<svg width='120' height='40'>\
           <defs><rect id='u' width='40' height='40'/></defs>\
           <rect x='0' width='40' height='40'/>\
           <g fill='#008000'><rect x='40' width='40' height='40'/></g>\
           <g fill='#0000ff'><use href='#u' x='80'/></g>\
         </svg>",
    );
    let out = render_with_files(&unstyled, &[]);
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    let g = page_geometry(&out.pdf, 1);
    assert_bbox_near(
        g.union_fill(BLACK).expect("unstyled default black"),
        BBox::from_xywh(0.0, 0.0, 40.0, 40.0),
        "unstyled default black",
    );
    assert_bbox_near(
        g.union_fill(GREEN).expect("inherited green"),
        BBox::from_xywh(40.0, 0.0, 40.0, 40.0),
        "inherited green",
    );
    assert_bbox_near(
        g.union_fill(BLUE).expect("inherited blue via <use>"),
        BBox::from_xywh(80.0, 0.0, 40.0, 40.0),
        "inherited blue via <use>",
    );

    // File and data: URI forms stay isolated from host styles while inline receives them.
    let ext_svg = "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40'>\
                   <rect class='box' width='40' height='40' fill='#ff0000'/></svg>";
    let ext_html = page(&format!(
        "<style>.box, rect {{ fill: #008000 !important; }}</style>\
         <img src='e.svg'><img src='{}'>{ext_svg}",
        data_svg_uri(ext_svg)
    ));
    let out = render_with_files(&ext_html, &[("e.svg", ext_svg.as_bytes().to_vec())]);
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    let g = page_geometry(&out.pdf, 1);
    assert_eq!(g.all_fills(RED).len(), 2, "both file and data: stay red");
    assert_eq!(
        g.all_fills(GREEN).len(),
        1,
        "only the inline <svg> receives the host rule"
    );
}

#[test]
fn inline_cascade_carries_newly_supported_svg_properties() {
    // Exercise all 7 properties via host CSS rules on inline <svg> descendants:
    // mix-blend-mode, fill-rule, clip-rule, stroke-miterlimit, stroke-dashoffset, paint-order, overflow.
    let html = page(
        "<style>\
           .blend { mix-blend-mode: multiply; }\
           .eo { fill-rule: evenodd; }\
           .cr { clip-rule: evenodd; }\
           .miter { stroke-miterlimit: 12; stroke-dasharray: 6 4; stroke-dashoffset: 3; }\
           .order { paint-order: stroke fill; }\
           .nested-vis { overflow: visible; }\
         </style>\
         <svg width='200' height='120'>\
           <defs>\
             <clipPath id='cp'><path class='cr' d='M0 0 H40 V40 H0 Z M10 10 H30 V30 H10 Z'/></clipPath>\
           </defs>\
           <rect class='blend' x='0' y='0' width='20' height='20' fill='#ff0000'/>\
           <path class='eo' d='M30 0 H70 V40 H30 Z M40 10 H60 V30 H40 Z' fill='#008000'/>\
           <rect x='0' y='0' width='40' height='40' fill='#0000ff' clip-path='url(#cp)'/>\
           <path class='miter' d='M80 10 L110 20 L80 30' fill='none' stroke='#ffa500' stroke-width='4'/>\
           <rect class='order' x='120' y='10' width='30' height='30' fill='#800080' stroke='#ff0000' stroke-width='6'/>\
           <svg class='nested-vis' x='10' y='60' width='20' height='20'>\
             <rect x='10' y='0' width='40' height='20' fill='#ffff00'/>\
           </svg>\
         </svg>",
    );
    let out = render_with_files(&html, &[]);
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    let (ops, states) = all_pdf_ops(&out.pdf);

    // 1. mix-blend-mode: multiply -> ExtGState BM /Multiply.
    assert!(
        states
            .iter()
            .any(|s| s.get(b"BM").and_then(Object::as_name).ok() == Some(b"Multiply")),
        "expected /BM /Multiply in PDF ExtGState"
    );
    // 2. fill-rule: evenodd -> `f*` operator.
    assert!(
        ops.iter().any(|op| op.operator == "f*"),
        "expected even-odd fill operator `f*`"
    );
    // 3. clip-rule: evenodd -> `W*` operator.
    assert!(
        ops.iter().any(|op| op.operator == "W*"),
        "expected even-odd clip operator `W*`"
    );
    // 4. stroke-miterlimit: 12 -> `M` operator with operand ~12.
    assert!(
        ops.iter().any(|op| op.operator == "M"
            && op
                .operands
                .first()
                .and_then(num)
                .is_some_and(|m| (m - 12.0).abs() < 0.1)),
        "expected miter limit 12 in PDF `M` operator"
    );
    // 5. stroke-dashoffset: 3 -> `d` operator with phase ~2.25 pt (3 * 0.75).
    assert!(
        ops.iter().any(|op| op.operator == "d"
            && op
                .operands
                .get(1)
                .and_then(num)
                .is_some_and(|p| (p - 2.25).abs() < 0.1)),
        "expected dash offset 3px (2.25pt) in PDF `d` operator"
    );
    // 6. paint-order: stroke fill -> stroke (`S`) precedes purple fill (`f`).
    let purple_fill_pos = ops.iter().position(|op| {
        op.operator == "rg"
            && op.operands.len() == 3
            && color_near(
                [
                    (num(&op.operands[0]).unwrap_or(0.0) * 255.0).round() as u8,
                    (num(&op.operands[1]).unwrap_or(0.0) * 255.0).round() as u8,
                    (num(&op.operands[2]).unwrap_or(0.0) * 255.0).round() as u8,
                ],
                PURPLE,
            )
    });
    let red_stroke_pos = ops.iter().position(|op| {
        op.operator == "RG"
            && op.operands.len() == 3
            && color_near(
                [
                    (num(&op.operands[0]).unwrap_or(0.0) * 255.0).round() as u8,
                    (num(&op.operands[1]).unwrap_or(0.0) * 255.0).round() as u8,
                    (num(&op.operands[2]).unwrap_or(0.0) * 255.0).round() as u8,
                ],
                RED,
            )
    });
    assert!(
        matches!((red_stroke_pos, purple_fill_pos), (Some(s), Some(f)) if s < f),
        "paint-order: stroke fill should stroke red before filling purple (s={red_stroke_pos:?}, f={purple_fill_pos:?})"
    );
    // 7. overflow: visible on nested <svg> via host CSS -> yellow rect extends past x=30 to x=60.
    let yellow = page_geometry(&out.pdf, 1)
        .union_fill(YELLOW)
        .expect("yellow nested rect");
    assert_bbox_near(
        yellow,
        BBox::from_xywh(20.0, 60.0, 40.0, 20.0),
        "nested svg overflow:visible via host CSS",
    );
}

#[test]
fn styling_methods_in_all_three_forms() {
    // Presentation attributes, style attributes, and internal <style> with element, class,
    // and id selectors must paint identical colours with 0 warnings across all three forms.
    let styled = "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='40' viewBox='0 0 200 40'>\
        <style>\
          rect { fill: #008000; }\
          .cls { fill: #0000ff; }\
          #uid { fill: #800080; }\
        </style>\
        <rect x='0' y='0' width='40' height='40' fill='#ff0000'/>\
        <rect class='cls' x='40' y='0' width='40' height='40' fill='#ff0000'/>\
        <rect id='uid' class='cls' x='80' y='0' width='40' height='40' fill='#ff0000'/>\
        <rect id='uid2' class='cls' x='120' y='0' width='40' height='40' style='fill:#ffa500'/>\
        <circle cx='180' cy='20' r='15' fill='#ff0000'/>\
      </svg>";

    for (mode, out) in render_three_modes(styled, "<img src='{}'>", "{}") {
        assert!(
            out.warnings.is_empty(),
            "style sources ({mode}): {:?}",
            out.warnings
        );
        let g = page_geometry(&out.pdf, 1);
        assert_eq!(
            g.image_objects, 0,
            "style sources ({mode}) must stay vector"
        );
        // Rect 1: element selector `rect` beats presentation attribute fill=#ff0000 -> GREEN.
        assert_bbox_near(
            g.union_fill(GREEN).expect("element selector green"),
            BBox::from_xywh(0.0, 0.0, 40.0, 40.0),
            &format!("element selector ({mode})"),
        );
        // Rect 2: class selector `.cls` beats `rect` and presentation attr -> BLUE.
        assert_bbox_near(
            g.union_fill(BLUE).expect("class selector blue"),
            BBox::from_xywh(40.0, 0.0, 40.0, 40.0),
            &format!("class selector ({mode})"),
        );
        // Rect 3: id selector `#uid` beats `.cls` -> PURPLE.
        assert_bbox_near(
            g.union_fill(PURPLE).expect("id selector purple"),
            BBox::from_xywh(80.0, 0.0, 40.0, 40.0),
            &format!("id selector ({mode})"),
        );
        // Rect 4: inline `style` attribute beats `.cls` -> ORANGE.
        assert_bbox_near(
            g.union_fill(ORANGE).expect("style attr orange"),
            BBox::from_xywh(120.0, 0.0, 40.0, 40.0),
            &format!("style attr ({mode})"),
        );
        // Circle 5: only presentation attribute -> RED.
        assert_bbox_near(
            g.union_fill(RED).expect("presentation attr red"),
            BBox::from_xywh(165.0, 5.0, 30.0, 30.0),
            &format!("presentation attr ({mode})"),
        );
    }
}

#[test]
fn inline_cascade_warnings_stay_in_step_with_what_is_applied() {
    // A rule in inline <svg> <style> that the unified cascade NOW applies (`:not()`, `@media print`)
    // must draw its colour and emit NO "not applied" warning inline, while still warning in file mode.
    let applied_svg = "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40'>\
        <style>@media print { rect:not(.x) { fill: #0000ff; } }</style>\
        <rect width='40' height='40' fill='#ff0000'/></svg>";
    let inline_out = render_with_files(&page(applied_svg), &[]);
    assert!(
        inline_out.warnings.is_empty(),
        "inline cascade applied the rule so no warning expected: {:?}",
        inline_out.warnings
    );
    assert!(
        page_geometry(&inline_out.pdf, 1).union_fill(BLUE).is_some(),
        "inline cascade must actually draw blue"
    );
    let file_out = render_with_files(
        &page("<img src='a.svg'>"),
        &[("a.svg", applied_svg.as_bytes().to_vec())],
    );
    assert!(
        file_out
            .warnings
            .iter()
            .any(|w| w.contains("a style rule in an SVG was not applied")),
        "file mode must still warn: {:?}",
        file_out.warnings
    );

    // A rule that is STILL not applied inline (e.g. unevaluable vendor media feature, or `:not()`
    // setting a non-carried property like `clip-path`) must still warn inline.
    let unapplied_vendor = "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40'>\
        <style>@media print and (-webkit-min-device-pixel-ratio: 1) { rect { fill: #0000ff; } }</style>\
        <rect width='40' height='40' fill='#ff0000'/></svg>";
    let out = render_with_files(&page(unapplied_vendor), &[]);
    assert!(
        out.warnings
            .iter()
            .any(|w| w.contains("a style rule in an SVG was not applied")),
        "unevaluable vendor media query must still warn inline: {:?}",
        out.warnings
    );

    let unapplied_prop = "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40'>\
        <defs><clipPath id='c'><rect width='20' height='20'/></clipPath></defs>\
        <style>rect:not(.x) { clip-path: url(#c); }</style>\
        <rect width='40' height='40' fill='#ff0000'/></svg>";
    let out = render_with_files(&page(unapplied_prop), &[]);
    assert!(
        out.warnings
            .iter()
            .any(|w| w.contains("a style rule in an SVG was not applied")),
        "non-carried property in skipped selector must still warn inline: {:?}",
        out.warnings
    );

    // Animation and @font-face warnings for inline SVG stay unchanged.
    let anim_font = "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40'>\
        <style>@keyframes k { from { opacity: 0 } to { opacity: 1 } } @font-face { font-family: F; src: url(data:font/ttf;base64,AA==); }</style>\
        <rect width='40' height='40' fill='#ff0000'/></svg>";
    let out = render_with_files(&page(anim_font), &[]);
    assert!(
        out.warnings
            .iter()
            .any(|w| w.contains("animation in an SVG")),
        "animation warning must remain inline: {:?}",
        out.warnings
    );
    assert!(
        out.warnings.iter().any(|w| w.contains("@font-face")),
        "@font-face warning must remain inline: {:?}",
        out.warnings
    );
}

// ---------------------------------------------------------------------------------------------
// 7. Degenerate numbers: root size, viewBox, preserveAspectRatio, and transforms
// ---------------------------------------------------------------------------------------------

const MARKER_HTML: &str = "<div style='width:20px;height:20px;background:#0000ff'></div>";

fn assert_valid_pdf_finite_with_marker(pdf: &[u8], context: &str) {
    let doc = Document::load_mem(pdf).unwrap_or_else(|e| panic!("{context}: invalid PDF: {e}"));
    let check_ops = |ops: &[lopdf::content::Operation], where_in: &str| {
        for op in ops {
            for operand in &op.operands {
                if let Object::Real(v) = operand {
                    assert!(
                        v.is_finite(),
                        "{context}: non-finite operand {v} in `{}` ({where_in})",
                        op.operator
                    );
                }
            }
        }
    };
    for (&page_num, &page_id) in &doc.get_pages() {
        let bytes = doc.get_page_content(page_id);
        let decoded = lopdf::content::Content::decode(&bytes)
            .unwrap_or_else(|e| panic!("{context}: bad page {page_num} stream: {e}"));
        check_ops(&decoded.operations, &format!("page {page_num}"));
    }
    for (id, object) in &doc.objects {
        if let Object::Stream(stream) = object
            && stream.dict.get(b"Subtype").and_then(Object::as_name).ok() == Some(b"Form")
        {
            let bytes = stream
                .decompressed_content()
                .unwrap_or_else(|_| stream.content.clone());
            if let Ok(decoded) = lopdf::content::Content::decode(&bytes) {
                check_ops(&decoded.operations, &format!("form {id:?}"));
            }
        }
    }
    let pages = page_count(pdf);
    assert!(
        pages <= 2,
        "{context}: degenerate SVG must not explode page count (got {pages})"
    );
    let mut marker_found = false;
    for p in 1..=(pages as u32) {
        if page_geometry(pdf, p).union_fill(BLUE).is_some() {
            marker_found = true;
            break;
        }
    }
    assert!(marker_found, "{context}: HTML blue marker was not painted");
}

fn render_degenerate_three_modes(svg: &str) -> Vec<(&'static str, rustyprint::Output)> {
    render_three_modes(
        svg,
        &format!("<img src='{{}}'>{MARKER_HTML}"),
        &format!("{{}}{MARKER_HTML}"),
    )
}

#[test]
fn degenerate_root_size_zero() {
    for (label, svg, expected_marker_y) in [
        (
            "width=0",
            "<svg xmlns='http://www.w3.org/2000/svg' width='0' height='40'>\
             <rect width='40' height='40' fill='#ff0000'/></svg>",
            40.0_f32,
        ),
        (
            "height=0",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='0'>\
             <rect width='40' height='40' fill='#ff0000'/></svg>",
            0.0_f32,
        ),
        (
            "width=0 height=0",
            "<svg xmlns='http://www.w3.org/2000/svg' width='0' height='0'>\
             <rect width='40' height='40' fill='#ff0000'/></svg>",
            0.0_f32,
        ),
    ] {
        for (mode, out) in render_degenerate_three_modes(svg) {
            let ctx = format!("root {label} ({mode})");
            assert!(out.warnings.is_empty(), "{ctx}: {:?}", out.warnings);
            assert_valid_pdf_finite_with_marker(&out.pdf, &ctx);
            let g = page_geometry(&out.pdf, 1);
            assert!(
                g.union_fill(RED).is_none(),
                "{ctx}: zero-sized SVG must not paint"
            );
            let blue = g.union_fill(BLUE).expect("blue marker");
            assert!(
                (blue.y0 - expected_marker_y).abs() <= EPS,
                "{ctx}: expected marker at y={expected_marker_y}, got y={}",
                blue.y0
            );
        }
    }
}

#[test]
fn degenerate_root_size_invalid_and_overflow() {
    // `(label, svg, expected_warning_substr, expect_red_painted)`
    let cases: &[(&str, &str, &str, bool)] = &[
        (
            "negative-width",
            "<svg xmlns='http://www.w3.org/2000/svg' width='-40' height='40'>\
             <rect width='40' height='40' fill='#ff0000'/></svg>",
            "could not be read",
            false,
        ),
        (
            "nan-width",
            "<svg xmlns='http://www.w3.org/2000/svg' width='NaN' height='40'>\
             <rect width='40' height='40' fill='#ff0000'/></svg>",
            "could not be read",
            false,
        ),
        (
            "infinity-width",
            "<svg xmlns='http://www.w3.org/2000/svg' width='Infinity' height='40'>\
             <rect width='40' height='40' fill='#ff0000'/></svg>",
            "could not be read",
            false,
        ),
        (
            "width-1e30",
            "<svg xmlns='http://www.w3.org/2000/svg' width='1e30' height='40'>\
             <rect width='40' height='40' fill='#ff0000'/></svg>",
            "too large to draw",
            false,
        ),
        (
            "height-1e30",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='1e30'>\
             <rect width='40' height='40' fill='#ff0000'/></svg>",
            "too large to draw",
            false,
        ),
        (
            "width-1e400",
            "<svg xmlns='http://www.w3.org/2000/svg' width='1e400' height='40'>\
             <rect width='40' height='40' fill='#ff0000'/></svg>",
            "too large to draw",
            false,
        ),
    ];

    for &(label, svg, expected_warn, expect_painted) in cases {
        for (mode, out) in render_degenerate_three_modes(svg) {
            let ctx = format!("root {label} ({mode})");
            assert!(
                out.warnings.iter().any(|w| w.contains(expected_warn)),
                "{ctx}: expected warning containing {expected_warn:?}, got {:?}",
                out.warnings
            );
            assert_valid_pdf_finite_with_marker(&out.pdf, &ctx);
            let painted = page_geometry(&out.pdf, 1).union_fill(RED).is_some();
            assert_eq!(
                painted, expect_painted,
                "{ctx}: unexpected SVG paint state (painted={painted})"
            );
        }
    }
}

#[test]
fn degenerate_viewbox_zero() {
    for (label, vb) in [("w=0", "0 0 0 40"), ("h=0", "0 0 40 0")] {
        let svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40' viewBox='{vb}'>\
             <rect width='40' height='40' fill='#ff0000'/></svg>"
        );
        for (mode, out) in render_degenerate_three_modes(&svg) {
            let ctx = format!("viewBox {label} ({mode})");
            assert!(out.warnings.is_empty(), "{ctx}: {:?}", out.warnings);
            assert_valid_pdf_finite_with_marker(&out.pdf, &ctx);
            assert!(
                page_geometry(&out.pdf, 1).union_fill(RED).is_none(),
                "{ctx}: zero viewBox must not paint"
            );
        }
    }
}

#[test]
fn degenerate_viewbox_invalid_and_overflow() {
    // `(label, viewBox, expected_warning_substr, expect_painted_box)`
    // Invalid viewBox attributes (negative/NaN/Infinity) are ignored per SVG, so the 40×40
    // SVG paints its 40×40 rect at 1:1 while warning. An out-of-range viewBox (`1e30`) warns
    // `too large to draw` and scales the 40×40 rect down to sub-pixel / blank.
    let cases: &[(&str, &str, &str, Option<BBox>)] = &[
        (
            "negative",
            "0 0 -40 40",
            "could not be read",
            Some(BBox::from_xywh(0.0, 0.0, 40.0, 40.0)),
        ),
        (
            "NaN",
            "0 0 NaN 40",
            "could not be read",
            Some(BBox::from_xywh(0.0, 0.0, 40.0, 40.0)),
        ),
        (
            "Infinity",
            "0 0 Infinity 40",
            "could not be read",
            Some(BBox::from_xywh(0.0, 0.0, 40.0, 40.0)),
        ),
        ("huge-1e30", "0 0 1e30 40", "too large to draw", None),
    ];

    for &(label, vb, expected_warn, expected_box) in cases {
        let svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40' viewBox='{vb}'>\
             <rect width='40' height='40' fill='#ff0000'/></svg>"
        );
        for (mode, out) in render_degenerate_three_modes(&svg) {
            let ctx = format!("viewBox {label} ({mode})");
            assert!(
                out.warnings.iter().any(|w| w.contains(expected_warn)),
                "{ctx}: expected warning containing {expected_warn:?}, got {:?}",
                out.warnings
            );
            assert_valid_pdf_finite_with_marker(&out.pdf, &ctx);
            let got = page_geometry(&out.pdf, 1).union_fill(RED);
            match expected_box {
                Some(exp) => {
                    let red = got.unwrap_or_else(|| panic!("{ctx}: expected fallback paint"));
                    assert_bbox_near(red, exp, &ctx);
                }
                None => {
                    assert!(
                        got.is_none() || got.is_some_and(|b| b.width() < 0.01),
                        "{ctx}: huge viewBox must not paint a full rect, got {got:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn degenerate_preserve_aspect_ratio_invalid() {
    // An invalid `preserveAspectRatio` warns and falls back to default `xMidYMid meet`:
    // in an 80×40 viewport with 40×40 viewBox, the asymmetric red/green halves center at x=20..60.
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='80' height='40' \
               viewBox='0 0 40 40' preserveAspectRatio='bogusValue'>\
               <rect x='0' y='0' width='20' height='40' fill='#ff0000'/>\
               <rect x='20' y='0' width='20' height='40' fill='#008000'/></svg>";
    for (mode, out) in render_degenerate_three_modes(svg) {
        let ctx = format!("preserveAspectRatio invalid ({mode})");
        assert!(
            out.warnings.iter().any(|w| w.contains("could not be read")),
            "{ctx}: expected unreadable value warning, got {:?}",
            out.warnings
        );
        assert_valid_pdf_finite_with_marker(&out.pdf, &ctx);
        let g = page_geometry(&out.pdf, 1);
        assert_bbox_near(
            g.union_fill(RED).expect("left half red"),
            BBox::from_xywh(20.0, 0.0, 20.0, 40.0),
            &format!("{ctx} default xMidYMid red half"),
        );
        assert_bbox_near(
            g.union_fill(GREEN).expect("right half green"),
            BBox::from_xywh(40.0, 0.0, 20.0, 40.0),
            &format!("{ctx} default xMidYMid green half"),
        );
    }
}

#[test]
fn degenerate_transform_zero() {
    for (label, tf) in [
        ("scale(0)", "scale(0)"),
        ("matrix(0)", "matrix(0 0 0 0 0 0)"),
    ] {
        let svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40'>\
             <rect width='40' height='40' fill='#ff0000' transform='{tf}'/></svg>"
        );
        for (mode, out) in render_degenerate_three_modes(&svg) {
            let ctx = format!("transform {label} ({mode})");
            assert!(out.warnings.is_empty(), "{ctx}: {:?}", out.warnings);
            assert_valid_pdf_finite_with_marker(&out.pdf, &ctx);
            assert!(
                page_geometry(&out.pdf, 1).union_fill(RED).is_none(),
                "{ctx}: singular transform must not paint"
            );
        }
    }
}

#[test]
fn degenerate_transform_negative() {
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40'>\
               <rect x='-30' y='5' width='20' height='20' fill='#ff0000' transform='scale(-1, 1)'/></svg>";
    for (mode, out) in render_degenerate_three_modes(svg) {
        let ctx = format!("transform negative ({mode})");
        assert!(out.warnings.is_empty(), "{ctx}: {:?}", out.warnings);
        assert_valid_pdf_finite_with_marker(&out.pdf, &ctx);
        let red = page_geometry(&out.pdf, 1)
            .union_fill(RED)
            .unwrap_or_else(|| panic!("{ctx}: reflected rect must paint"));
        assert_bbox_near(red, BBox::from_xywh(10.0, 5.0, 20.0, 20.0), &ctx);
    }
}

#[test]
fn degenerate_transform_non_finite_and_huge() {
    // `(label, transform, warning, whether the rectangle is left out)` on a 40×40 rectangle
    // given as a file, a `data:` URI and inline, each followed by the HTML marker.
    for (label, tf, warning, left_out) in [
        ("NaN", "translate(NaN, 10)", "could not be read", false),
        ("Infinity", "scale(Infinity)", "could not be read", false),
        (
            "translate(1e30, 0)",
            "translate(1e30, 0)",
            "too large to draw",
            true,
        ),
        ("scale(1e30)", "scale(1e30)", "too large to draw", true),
    ] {
        let svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40'>\
             <rect width='40' height='40' fill='#ff0000' transform='{tf}'/></svg>"
        );
        for (mode, out) in render_degenerate_three_modes(&svg) {
            let ctx = format!("transform {label} ({mode})");
            assert!(
                out.warnings.iter().any(|w| w.contains(warning)),
                "{ctx}: expected a warning containing {warning:?}, got {:?}",
                out.warnings
            );
            assert_valid_pdf_finite_with_marker(&out.pdf, &ctx);
            if left_out {
                assert!(
                    page_geometry(&out.pdf, 1).union_fill(RED).is_none(),
                    "{ctx}: the rectangle too large to draw is left out"
                );
            }
        }
    }
}

#[test]
fn inline_svg_zero_attribute_or_width_overridden_by_percentage_or_min_width_draws() {
    // CSS percentage width overriding `width="0"` presentation attribute on a 300px page -> 150×40.
    let percent_html = "<!doctype html><style>@page { size: 300px 200px; margin: 0; } \
         body { margin: 0; } svg { display: block; width: 50%; height: 40px; }</style>\
         <svg width='0' height='40' viewBox='0 0 150 40'>\
         <rect width='150' height='40' fill='#ff0000'/></svg>\
         <div style='width:12px;height:12px;background:#0000ff'></div>";
    let out = render_with_files(percent_html, &[]);
    assert!(out.warnings.is_empty(), "percent: {:?}", out.warnings);
    let geom = page_geometry(&out.pdf, 1);
    let red = geom
        .union_fill(RED)
        .expect("percent: inline svg must paint");
    assert_bbox_near(red, BBox::from_xywh(0.0, 0.0, 150.0, 40.0), "percent red");
    let blue = geom.union_fill(BLUE).expect("percent: marker must paint");
    assert_bbox_near(
        blue,
        BBox::from_xywh(0.0, 40.0, 12.0, 12.0),
        "percent marker",
    );

    // `width: 0; min-width: 30px` raises the used box to 30×40, matching an 80×40 raster control.
    let png = solid_png(80, 40, RED);
    let raster_html = "<!doctype html><style>@page { size: 300px 200px; margin: 0; } \
         body { margin: 0; } img { display: block; }</style>\
         <img style='width:0;height:40px;min-width:30px' src='min.png'>";
    let raster_out = render_with_files(raster_html, &[("min.png", png)]);
    let raster_box = page_geometry(&raster_out.pdf, 1)
        .union_images()
        .expect("raster min-width control");
    assert_bbox_near(
        raster_box,
        BBox::from_xywh(0.0, 0.0, 30.0, 40.0),
        "raster min-width",
    );

    let svg_html = "<!doctype html><style>@page { size: 300px 200px; margin: 0; } \
         body { margin: 0; } svg { display: block; }</style>\
         <svg style='width:0;height:40px;min-width:30px' xmlns='http://www.w3.org/2000/svg' \
         width='80' height='40'><rect width='80' height='40' fill='#ff0000'/></svg>";
    let svg_out = render_with_files(svg_html, &[]);
    assert!(
        svg_out.warnings.is_empty(),
        "min-width: {:?}",
        svg_out.warnings
    );
    let svg_red = page_geometry(&svg_out.pdf, 1)
        .union_fill(RED)
        .expect("min-width: inline svg must paint");
    assert_bbox_near(svg_red, raster_box, "inline svg min-width matches raster");

    // When the used box is genuinely zero (no CSS override and no min-width), nothing paints.
    let empty_html = "<!doctype html><style>@page { size: 300px 200px; margin: 0; } \
         body { margin: 0; }</style>\
         <svg width='0' height='40' viewBox='0 0 150 40'>\
         <rect width='150' height='40' fill='#ff0000'/></svg>";
    let empty_out = render_with_files(empty_html, &[]);
    assert!(
        empty_out.warnings.is_empty(),
        "used-zero: {:?}",
        empty_out.warnings
    );
    assert!(
        page_geometry(&empty_out.pdf, 1).union_fill(RED).is_none(),
        "used-zero inline svg must not paint"
    );
}

#[test]
fn inline_svg_without_viewbox_resolves_percentages_against_used_viewport_at_1to1() {
    // Inline `<svg>` without `viewBox` laid out at 50% of 300px × 40px = 150×40:
    // `<rect width="100%" height="100%"/>` must paint across the entire 150×40 viewport.
    let viewport_html = "<!doctype html><style>@page { size: 300px 200px; margin: 0; } \
         body { margin: 0; } svg { display: block; width: 50%; height: 40px; }</style>\
         <svg><rect width='100%' height='100%' fill='#ff0000'/></svg>\
         <div style='width:12px;height:12px;background:#0000ff'></div>";
    let out = render_with_files(viewport_html, &[]);
    assert!(out.warnings.is_empty(), "viewport: {:?}", out.warnings);
    let geom = page_geometry(&out.pdf, 1);
    assert_bbox_near(
        geom.union_fill(RED).expect("viewport red"),
        BBox::from_xywh(0.0, 0.0, 150.0, 40.0),
        "inline svg without viewBox 100% rect",
    );
    assert_bbox_near(
        geom.union_fill(BLUE).expect("viewport marker"),
        BBox::from_xywh(0.0, 40.0, 12.0, 12.0),
        "inline svg without viewBox marker",
    );

    // An inline `<svg>` with an invalid `viewBox` (ignored per SVG 2, with `UnreadableValue`
    // warning) also resolves percentage geometry against its used 150×40 viewport.
    let invalid_vb_html = "<!doctype html><style>@page { size: 300px 200px; margin: 0; } \
         body { margin: 0; } svg { display: block; width: 50%; height: 40px; }</style>\
         <svg viewBox='bogus'><rect width='100%' height='100%' fill='#ff0000'/></svg>";
    let out = render_with_files(invalid_vb_html, &[]);
    assert!(
        out.warnings.iter().any(|w| w.contains("could not be read")),
        "invalid viewBox should warn: {:?}",
        out.warnings
    );
    assert_bbox_near(
        page_geometry(&out.pdf, 1)
            .union_fill(RED)
            .expect("invalid viewBox red"),
        BBox::from_xywh(0.0, 0.0, 150.0, 40.0),
        "inline svg with invalid viewBox resolves 100% against used viewport",
    );

    // Inline `<svg width="40" height="20">` WITHOUT `viewBox` in an 80×80 box (even with
    // `object-fit: none` or `fill`): user units stay 1:1 CSS px (not scaled), while
    // percentage shapes resolve against 80×80.
    let unscaled_html = "<!doctype html><style>@page { size: 300px 200px; margin: 0; } \
         body { margin: 0; } svg { display: block; }</style>\
         <svg style='width:80px;height:80px;object-fit:none' width='40' height='20'>\
         <rect width='40' height='20' fill='#ff0000'/></svg>";
    let out = render_with_files(unscaled_html, &[]);
    assert!(out.warnings.is_empty(), "unscaled: {:?}", out.warnings);
    assert_bbox_near(
        page_geometry(&out.pdf, 1)
            .union_fill(RED)
            .expect("unscaled red"),
        BBox::from_xywh(0.0, 0.0, 40.0, 20.0),
        "inline svg without viewBox stays 1:1 in 80x80 box",
    );

    let pct_in_80_html = "<!doctype html><style>@page { size: 300px 200px; margin: 0; } \
         body { margin: 0; } svg { display: block; }</style>\
         <svg style='width:80px;height:80px;object-fit:none' width='40' height='20'>\
         <rect width='100%' height='100%' fill='#ff0000'/></svg>";
    let out = render_with_files(pct_in_80_html, &[]);
    assert!(out.warnings.is_empty(), "pct 80x80: {:?}", out.warnings);
    assert_bbox_near(
        page_geometry(&out.pdf, 1)
            .union_fill(RED)
            .expect("pct 80x80 red"),
        BBox::from_xywh(0.0, 0.0, 80.0, 80.0),
        "inline svg without viewBox resolves 100% against 80x80 box",
    );

    // Inline `<svg>` WITH `viewBox="0 0 40 20"` in an 80×80 box with `object-fit: none`:
    // `object-fit` does not apply to inline `<svg>`, so `viewBox` + default `xMidYMid meet`
    // places 40×20 at (0, 20) sized 80×40.
    let geom_inline_2 = "<!doctype html><style>@page { size: 300px 200px; margin: 0; } \
         body { margin: 0; } svg { display: block; }</style>\
         <svg style='width:80px;height:80px;object-fit:none' width='40' height='20' \
         viewBox='0 0 40 20'><rect width='40' height='20' fill='#ff0000'/></svg>";
    let out = render_with_files(geom_inline_2, &[]);
    assert!(out.warnings.is_empty(), "geom-inline-2: {:?}", out.warnings);
    assert_bbox_near(
        page_geometry(&out.pdf, 1)
            .union_fill(RED)
            .expect("geom-inline-2 red"),
        BBox::from_xywh(0.0, 20.0, 80.0, 40.0),
        "inline svg with viewBox ignores object-fit and uses preserveAspectRatio",
    );

    // SVG file and `data:` URI in `<img>` without `viewBox` whose box differs from its
    // intrinsic 100×50 size: percentage geometry resolves against the image's own 100×50
    // viewport, and CSS `object-fit` sizes/places the 100×50 image in the `<img>` box.
    let img_novb = "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='50'>\
                    <rect width='100%' height='100%' fill='#ff0000'/></svg>";
    let data_url = data_svg_uri(img_novb);
    for (mode, src, files) in [
        (
            "file",
            "novb.svg",
            vec![("novb.svg", img_novb.as_bytes().to_vec())],
        ),
        ("data", data_url.as_str(), vec![]),
    ] {
        // Default `object-fit: fill` stretches the 100×50 image to the 200×100 `<img>` box.
        let fill_html = page(&format!(
            "<img style='width:200px;height:100px' src='{src}'>"
        ));
        let out = render_with_files(&fill_html, &files);
        assert!(
            out.warnings.is_empty(),
            "img fill ({mode}): {:?}",
            out.warnings
        );
        assert_bbox_near(
            page_geometry(&out.pdf, 1)
                .union_fill(RED)
                .expect("img fill red"),
            BBox::from_xywh(0.0, 0.0, 200.0, 100.0),
            &format!("img without viewBox fill ({mode})"),
        );

        // `object-fit: none` centres the 100×50 image inside the 200×100 `<img>` box at (50, 25).
        let none_html = page(&format!(
            "<img style='width:200px;height:100px;object-fit:none' src='{src}'>"
        ));
        let out = render_with_files(&none_html, &files);
        assert!(
            out.warnings.is_empty(),
            "img none ({mode}): {:?}",
            out.warnings
        );
        assert_bbox_near(
            page_geometry(&out.pdf, 1)
                .union_fill(RED)
                .expect("img none red"),
            BBox::from_xywh(50.0, 25.0, 100.0, 50.0),
            &format!("img without viewBox object-fit:none ({mode})"),
        );
    }
}

#[test]
fn inline_svg_style_element_applies_document_wide_in_document_order() {
    // `<style>` inside the first inline `<svg>` applies to its own `<svg>`, a sibling
    // `<svg>`, and host HTML content in document order (SVG 2 § 6.4).
    let scope_html = "<!doctype html><style>@page { size: 300px 160px; margin: 0; } \
         body { margin: 0; } svg { display: block; } \
         .swatch { width: 40px; height: 20px; background: #ff0000; }</style>\
         <svg width='60' height='30' viewBox='0 0 60 30'>\
           <style>.tone { fill: #0000ff; } .swatch { background: #0000ff; }</style>\
           <rect class='tone' fill='#ff0000' width='60' height='30'/>\
         </svg>\
         <svg width='60' height='30' viewBox='0 0 60 30'>\
           <rect class='tone' fill='#ff0000' width='60' height='30'/>\
         </svg>\
         <div class='swatch'></div>";
    let out = render_with_files(scope_html, &[]);
    assert!(out.warnings.is_empty(), "scope: {:?}", out.warnings);
    let geom = page_geometry(&out.pdf, 1);
    assert!(
        geom.union_fill(RED).is_none(),
        "scope: no red should remain when SVG <style> applies document-wide"
    );
    let blue = geom
        .union_fill(BLUE)
        .expect("scope: blue shapes and swatch");
    assert_bbox_near(
        blue,
        BBox::from_xywh(0.0, 0.0, 60.0, 80.0),
        "scope: both SVGs and HTML swatch painted blue",
    );

    // Document order: a later host `<style>` overrides an earlier inline SVG `<style>` of
    // equal specificity.
    let order_html = "<!doctype html><style>@page { size: 300px 160px; margin: 0; } \
         body { margin: 0; } svg { display: block; }</style>\
         <svg width='40' height='20' viewBox='0 0 40 20'>\
           <style>.swatch { background: #ff0000; }</style>\
           <rect width='40' height='20' fill='#0000ff'/>\
         </svg>\
         <style>.swatch { width: 40px; height: 20px; background: #008000; }</style>\
         <div class='swatch'></div>";
    let out = render_with_files(order_html, &[]);
    assert!(out.warnings.is_empty(), "order: {:?}", out.warnings);
    let geom = page_geometry(&out.pdf, 1);
    assert!(
        geom.union_fill(RED).is_none(),
        "order: later host sheet beats earlier SVG sheet"
    );
    assert_bbox_near(
        geom.union_fill(GREEN).expect("order: green swatch"),
        BBox::from_xywh(0.0, 20.0, 40.0, 20.0),
        "order: HTML swatch is green",
    );

    // An external file or `data:` SVG still neither receives host styles nor exports its
    // own `<style>` to the host document.
    let external_svg = "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20' \
                        viewBox='0 0 40 20'>\
                        <style>.swatch { background: #ff0000; }</style>\
                        <rect class='host-only' width='40' height='20' fill='#008000'/></svg>";
    let data_url = data_svg_uri(external_svg);
    for (mode, src, files) in [
        (
            "file",
            "ext.svg",
            vec![("ext.svg", external_svg.as_bytes().to_vec())],
        ),
        ("data", data_url.as_str(), vec![]),
    ] {
        let html = format!(
            "<!doctype html><style>@page {{ size: 300px 160px; margin: 0; }} \
             body {{ margin: 0; }} img {{ display: block; }} \
             .host-only {{ fill: #ff0000; }} \
             .swatch {{ width: 40px; height: 20px; background: #0000ff; }}</style>\
             <svg width='1' height='1'></svg><img src='{src}'><div class='swatch'></div>"
        );
        let out = render_with_files(&html, &files);
        assert!(
            out.warnings.is_empty(),
            "isolated ({mode}): {:?}",
            out.warnings
        );
        let geom = page_geometry(&out.pdf, 1);
        assert!(
            geom.union_fill(RED).is_none(),
            "isolated ({mode}): external SVG and host must not cross-style"
        );
        assert!(
            geom.union_fill(GREEN).is_some(),
            "isolated ({mode}): svg green"
        );
        assert!(
            geom.union_fill(BLUE).is_some(),
            "isolated ({mode}): host blue"
        );
    }
}

#[test]
fn inline_svg_style_attr_with_custom_unknown_vendor_or_invalid_decl_keeps_computed_paint() {
    const LIME: [u8; 3] = [0, 255, 0];
    const PURPLE: [u8; 3] = [128, 0, 128];

    // Custom property on inline `style` alongside a stylesheet rule (`var-custom-plus-attr-inline`).
    let custom_plus_sheet = "<!doctype html><style>@page { size: 300px 200px; margin: 0; } \
         body { margin: 0; } svg { display: block; }</style>\
         <svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>\
           <style>rect { fill: lime; }</style>\
           <rect style='--ink: lime' width='100' height='100'/>\
         </svg>";
    let out = render_with_files(custom_plus_sheet, &[]);
    assert!(out.warnings.is_empty(), "custom+sheet: {:?}", out.warnings);
    assert_bbox_near(
        page_geometry(&out.pdf, 1)
            .union_fill(LIME)
            .expect("custom+sheet must paint lime"),
        BBox::from_xywh(0.0, 0.0, 100.0, 100.0),
        "custom property on inline style preserves stylesheet fill",
    );

    // Custom property used via `var()` inside `@media print` (`nested.html`).
    let var_print = "<!doctype html><style>@page { size: 200px 200px; margin: 0; } \
         body { margin: 0; }</style>\
         <svg width='100' height='100' viewBox='0 0 100 100'>\
           <style>\
             .glyph { fill: blue; }\
             @media print { .glyph { fill: var(--ink, green); } }\
           </style>\
           <rect class='glyph' style='--ink: purple' width='100' height='100'/>\
         </svg>";
    let out = render_with_files(var_print, &[]);
    assert!(out.warnings.is_empty(), "var print: {:?}", out.warnings);
    assert_bbox_near(
        page_geometry(&out.pdf, 1)
            .union_fill(PURPLE)
            .expect("var print must paint purple"),
        BBox::from_xywh(0.0, 0.0, 100.0, 100.0),
        "var() in @media print with inline --ink paints purple",
    );

    // A `style` attribute containing, before a carried property: a custom property,
    // an unknown property, a vendor-prefixed property, and a declaration with an invalid value
    // must never cut short the carried property (or a valid uncarried SVG property after it).
    for (label, prefix) in [
        ("custom property", "--ink: red"),
        ("unknown property", "not-a-real-prop: 1 / 2"),
        ("vendor-prefixed property", "-webkit-custom-prop: foo / bar"),
        ("invalid empty value", "clip-path: "),
        ("invalid token value", "clip-path: @bogus"),
        ("invalid slash value", "stop-color: 1 / 2"),
    ] {
        let html = format!(
            "<!doctype html><style>@page {{ size: 200px 200px; margin: 0; }} \
             body {{ margin: 0; }}</style>\
             <svg width='100' height='100' viewBox='0 0 100 100'>\
               <defs><clipPath id='half'><rect x='0' y='0' width='50' height='100'/></clipPath></defs>\
               <rect style='{prefix}; fill: lime; clip-path: url(#half)' width='100' height='100'/>\
             </svg>"
        );
        let out = render_with_files(&html, &[]);
        let lime = page_geometry(&out.pdf, 1)
            .union_fill(LIME)
            .unwrap_or_else(|| panic!("{label}: rect must paint lime"));
        assert_bbox_near(
            lime,
            BBox::from_xywh(0.0, 0.0, 50.0, 100.0),
            &format!("{label}: carried fill and uncarried clip-path both apply"),
        );
    }
}

#[test]
fn fallback_svg_cache_hits_across_fractional_offsets_without_recharging() {
    let fallback_svg = "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40' \
                        viewBox='0 0 40 39'>\
                        <defs><linearGradient id='g' spreadMethod='repeat'>\
                          <stop stop-color='red'/><stop offset='1' stop-color='red'/>\
                        </linearGradient></defs>\
                        <rect width='40' height='39' fill='url(#g)'/></svg>";
    let html = "<!doctype html><style>@page { size: 200px 340px; margin: 0; } body { margin: 0; } \
         div { width: 120px; height: 40px; background: url(fallback.svg) repeat-x 0 0 / 41px 40px; }\
         </style><div></div><div style='margin-top: 200.3px'></div>";
    let mut assets = Assets::default();
    assets
        .files
        .insert("fallback.svg".to_owned(), fallback_svg.as_bytes().to_vec());
    let mut opts = RenderOptions {
        assets,
        ..RenderOptions::default()
    };
    opts.limits.max_svg_pixels = 26_240;
    let out = render(html, &opts).expect("render");
    assert!(
        out.warnings.is_empty(),
        "fractional offset cache hit must not exceed max_svg_pixels: {:?}",
        out.warnings
    );
    let geom = page_geometry(&out.pdf, 1);
    let images = geom.union_images().expect("both tiled backgrounds painted");
    assert!(
        images.y0 <= 1.0 && images.y1 >= 279.0,
        "expected both backgrounds painted from y=0 to y=280.3, got {images:?}"
    );

    // Stretched draw and fitted draw of the same pixel size must remain distinct cache entries.
    let rect_svg = "<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 40 20'>\
                    <defs><linearGradient id='g' spreadMethod='repeat'>\
                      <stop stop-color='red'/><stop offset='1' stop-color='red'/>\
                    </linearGradient></defs>\
                    <rect width='40' height='20' fill='url(#g)'/></svg>";
    // Both boxes paint the SVG at 40×40 CSS px (160×160 = 25,600 px each): the first fitted
    // (background-size: 40px 40px, letterboxed 40×20) and the second stretched (border-image
    // corner 40×40). With a 25,600 pixel budget, the distinct stretched draw must NOT reuse
    // the fitted entry.
    let distinct_html = "<!doctype html><style>@page { size: 200px 200px; margin: 0; } \
         body { margin: 0; } \
         .fit { width: 40px; height: 40px; background: url(r.svg) no-repeat 0 0 / 40px 40px; } \
         .stretch { box-sizing: border-box; width: 40px; height: 40px; border: 20px solid transparent; \
                    border-image: url(r.svg) 50% / 20px / 0 stretch; }</style>\
         <div class='fit'></div><div class='stretch'></div>";
    let mut assets = Assets::default();
    assets
        .files
        .insert("r.svg".to_owned(), rect_svg.as_bytes().to_vec());
    let mut opts_one = RenderOptions {
        assets,
        ..RenderOptions::default()
    };
    opts_one.limits.max_svg_pixels = 25_600;
    let out_one = render(distinct_html, &opts_one).expect("render");
    assert!(
        out_one
            .warnings
            .iter()
            .any(|w| w.contains("max_svg_pixels")),
        "stretched and fitted draws at the same pixel size must not collide in cache: {:?}",
        out_one.warnings
    );
}

#[test]
fn border_image_unsized_viewboxless_svg_slices_and_scales_like_raster() {
    let svg = "<svg xmlns='http://www.w3.org/2000/svg'>\
               <rect x='20' y='0' width='30' height='20' fill='#ff0000'/></svg>";
    let data_url = data_svg_uri(svg);
    // Expected top-strip red bounding box in a 100×100 box with `border: 10px; slice: 20`:
    // - stretch: slice [20..80] (w=60) maps to [10..90] (w=80, sx=4/3); rect [20..50] -> [10..50]×[0..10]
    // - repeat: tile_w = 60 * 0.5 = 30, centered over [10..90] -> tiles at [5..35], [35..65], [65..95];
    //   rect occupies the left half [0..15] of each tile -> clipped union [10..80]×[0..10]
    // - round: count = round(80/30) = 3, tile_w = 80/3, tiles at [10, 36.67, 63.33];
    //   rect occupies the left half (13.33) of each tile -> union [10..76.67]×[0..10]
    let cases: &[(&str, BBox)] = &[
        ("stretch", BBox::from_xywh(10.0, 0.0, 40.0, 10.0)),
        ("repeat", BBox::from_xywh(10.0, 0.0, 70.0, 10.0)),
        ("round", BBox::from_xywh(10.0, 0.0, 66.67, 10.0)),
    ];
    for (source_kind, src, files) in [
        (
            "file",
            "border-unsized.svg",
            vec![("border-unsized.svg", svg.as_bytes().to_vec())],
        ),
        ("data", data_url.as_str(), vec![]),
    ] {
        for &(mode, expected) in cases {
            let html = format!(
                "<!doctype html><style>@page {{ size: 120px 120px; margin: 0; }} \
                 body {{ margin: 0; }} \
                 div {{ box-sizing: border-box; width: 100px; height: 100px; \
                        border: 10px solid transparent; \
                        border-image: url({src}) 20 / 10px / 0 {mode}; }}</style><div></div>"
            );
            let out = render_with_files(&html, &files);
            assert!(
                out.warnings.is_empty(),
                "border-unsized ({source_kind}, {mode}): {:?}",
                out.warnings
            );
            let red = page_geometry(&out.pdf, 1)
                .union_fill(RED)
                .unwrap_or_else(|| panic!("border-unsized ({source_kind}, {mode}): missing red"));
            assert_bbox_near(
                red,
                expected,
                &format!("border-unsized ({source_kind}, {mode})"),
            );
        }
    }
}

#[test]
fn inline_svg_inherited_currentcolor_resolves_against_each_elements_color() {
    const LIME: [u8; 3] = [0, 255, 0];
    const TEAL: [u8; 3] = [0, 128, 128];

    // 1. Inherited `fill: currentColor` from an ancestor `<g>` resolves against the `<rect>`'s
    // own `color: lime`.
    let from_group = page(
        r#"<svg width="80" height="40" viewBox="0 0 80 40">
             <g style="color:red;fill:currentColor">
               <rect width="80" height="40" style="color:lime"/>
             </g>
           </svg>"#,
    );
    let out = render(&from_group, &RenderOptions::default()).expect("render succeeds");
    assert!(out.warnings.is_empty(), "from_group: {:?}", out.warnings);
    let geom = page_geometry(&out.pdf, 1);
    assert!(
        geom.union_fill(RED).is_none(),
        "from_group must not freeze ancestor red"
    );
    let lime = geom
        .union_fill(LIME)
        .expect("from_group must paint lime fill");
    assert_bbox_near(lime, BBox::from_xywh(0.0, 0.0, 80.0, 40.0), "from_group");

    // 2. Inherited `fill: currentColor` from the root `<svg>` resolves against the `<rect>`'s
    // own `color: lime`.
    let from_root = page(
        r#"<svg width="80" height="40" viewBox="0 0 80 40" style="color:red;fill:currentColor">
             <rect width="80" height="40" style="color:lime"/>
           </svg>"#,
    );
    let out = render(&from_root, &RenderOptions::default()).expect("render succeeds");
    assert!(out.warnings.is_empty(), "from_root: {:?}", out.warnings);
    let geom = page_geometry(&out.pdf, 1);
    assert!(
        geom.union_fill(RED).is_none(),
        "from_root must not freeze root red"
    );
    let lime = geom
        .union_fill(LIME)
        .expect("from_root must paint lime fill");
    assert_bbox_near(lime, BBox::from_xywh(0.0, 0.0, 80.0, 40.0), "from_root");

    // 3. Inherited `stroke: currentColor` resolves against the inheriting shape's `color`.
    let stroke_case = page(
        r#"<svg width="80" height="40" viewBox="0 0 80 40">
             <g style="color:red;stroke:currentColor;stroke-width:8;fill:none">
               <rect x="10" y="10" width="60" height="20" style="color:lime"/>
             </g>
           </svg>"#,
    );
    let out = render(&stroke_case, &RenderOptions::default()).expect("render succeeds");
    assert!(out.warnings.is_empty(), "stroke_case: {:?}", out.warnings);
    let geom = page_geometry(&out.pdf, 1);
    assert!(
        geom.strokes.iter().all(|s| !color_near(s.color, RED)),
        "stroke_case must not freeze ancestor red"
    );
    assert!(
        geom.strokes.iter().any(|s| color_near(s.color, LIME)),
        "stroke_case must stroke in lime, got {:?}",
        geom.strokes
    );

    // 4. Inherited paint `url()` fallback `currentColor` for fill and stroke resolves against
    // the inheriting shape's `color`.
    let url_fallback_fill = page(
        r#"<svg width="80" height="40" viewBox="0 0 80 40">
             <g style="color:red;fill:url(#missing) currentColor">
               <rect width="80" height="40" style="color:lime"/>
             </g>
           </svg>"#,
    );
    let out = render(&url_fallback_fill, &RenderOptions::default()).expect("render succeeds");
    let geom = page_geometry(&out.pdf, 1);
    assert!(
        geom.union_fill(RED).is_none(),
        "url_fallback_fill must not freeze ancestor red"
    );
    let lime = geom
        .union_fill(LIME)
        .expect("url_fallback_fill must paint lime fallback");
    assert_bbox_near(
        lime,
        BBox::from_xywh(0.0, 0.0, 80.0, 40.0),
        "url_fallback_fill",
    );

    let url_fallback_stroke = page(
        r#"<svg width="80" height="40" viewBox="0 0 80 40">
             <g style="color:red;fill:none;stroke:url(#missing) currentColor;stroke-width:8">
               <rect x="10" y="10" width="60" height="20" style="color:lime"/>
             </g>
           </svg>"#,
    );
    let out = render(&url_fallback_stroke, &RenderOptions::default()).expect("render succeeds");
    let geom = page_geometry(&out.pdf, 1);
    assert!(
        geom.strokes.iter().all(|s| !color_near(s.color, RED)),
        "url_fallback_stroke must not freeze ancestor red"
    );
    assert!(
        geom.strokes.iter().any(|s| color_near(s.color, LIME)),
        "url_fallback_stroke must stroke lime fallback, got {:?}",
        geom.strokes
    );

    // 5. Inherited `color-mix()` referencing `currentColor` resolves against the descendant's
    // `color` (lime + blue = teal), not the ancestor's (red + blue = purple).
    let deferred_mix = page(
        r#"<svg width="80" height="40" viewBox="0 0 80 40">
             <g style="color:red;fill:color-mix(in srgb, currentcolor, blue)">
               <rect width="80" height="40" style="color:lime"/>
             </g>
           </svg>"#,
    );
    let out = render(&deferred_mix, &RenderOptions::default()).expect("render succeeds");
    assert!(out.warnings.is_empty(), "deferred_mix: {:?}", out.warnings);
    let geom = page_geometry(&out.pdf, 1);
    assert!(
        geom.union_fill(PURPLE).is_none(),
        "deferred_mix must not freeze ancestor purple"
    );
    let teal = geom
        .union_fill(TEAL)
        .expect("deferred_mix must paint teal from descendant color");
    assert_bbox_near(teal, BBox::from_xywh(0.0, 0.0, 80.0, 40.0), "deferred_mix");
}

#[test]
fn inline_svg_retains_local_clip_on_root_style_and_after_custom_property_in_sheet() {
    // 1. Root inline `<svg style="clip-path:url(#c)">` must keep the uncarried SVG clip-path
    // and clip the 80×40 rect to 20×40.
    let clip_root = page(
        r#"<svg width="80" height="40" viewBox="0 0 80 40" style="clip-path:url(#c)">
             <defs><clipPath id="c"><rect x="0" y="0" width="20" height="40"/></clipPath></defs>
             <rect width="100%" height="100%" fill="red"/>
           </svg>"#,
    );
    let out = render(&clip_root, &RenderOptions::default()).expect("render succeeds");
    assert!(out.warnings.is_empty(), "clip_root: {:?}", out.warnings);
    let red = page_geometry(&out.pdf, 1)
        .union_fill(RED)
        .expect("clip_root paints red");
    assert_bbox_near(red, BBox::from_xywh(0.0, 0.0, 20.0, 40.0), "clip_root");

    // 2. Inline `<style>` rule starting with a custom property before `clip-path: url(#c)`
    // must still reach the SVG library and clip to 20×40 while applying `fill: var(--ink)`.
    let clip_custom_sheet = page(
        r#"<svg width="80" height="40" viewBox="0 0 80 40">
             <defs><clipPath id="c"><rect width="20" height="40"/></clipPath></defs>
             <style>.panel { --ink: red; clip-path: url(#c); fill: var(--ink); }</style>
             <rect class="panel" width="80" height="40"/>
           </svg>"#,
    );
    let out = render(&clip_custom_sheet, &RenderOptions::default()).expect("render succeeds");
    assert!(
        out.warnings.is_empty(),
        "clip_custom_sheet: {:?}",
        out.warnings
    );
    let red = page_geometry(&out.pdf, 1)
        .union_fill(RED)
        .expect("clip_custom_sheet paints red");
    assert_bbox_near(
        red,
        BBox::from_xywh(0.0, 0.0, 20.0, 40.0),
        "clip_custom_sheet",
    );

    // 3. Inline `<style>` rule with unknown and vendor-prefixed declarations before
    // `clip-path: url(#c)` must also clip to 20×40.
    let clip_unknown_sheet = page(
        r#"<svg width="80" height="40" viewBox="0 0 80 40">
             <defs><clipPath id="c"><rect width="20" height="40"/></clipPath></defs>
             <style>.panel { -webkit-tap-highlight-color: transparent; bogus-prop: 1; clip-path: url(#c); fill: red; }</style>
             <rect class="panel" width="80" height="40"/>
           </svg>"#,
    );
    let out = render(&clip_unknown_sheet, &RenderOptions::default()).expect("render succeeds");
    assert!(
        out.warnings.is_empty(),
        "clip_unknown_sheet: {:?}",
        out.warnings
    );
    let red = page_geometry(&out.pdf, 1)
        .union_fill(RED)
        .expect("clip_unknown_sheet paints red");
    assert_bbox_near(
        red,
        BBox::from_xywh(0.0, 0.0, 20.0, 40.0),
        "clip_unknown_sheet",
    );

    // 4. Root `<svg style="clip-path: inset(10px 60px 0 0)">` is implemented by the HTML box
    // itself and must clip to 20×30 without emitting an SVG unreadable-value warning.
    let clip_root_shape = page(
        r#"<svg width="80" height="40" viewBox="0 0 80 40" style="clip-path:inset(10px 60px 0 0)">
             <rect width="100%" height="100%" fill="red"/>
           </svg>"#,
    );
    let out = render(&clip_root_shape, &RenderOptions::default()).expect("render succeeds");
    assert!(
        out.warnings.is_empty(),
        "clip_root_shape: {:?}",
        out.warnings
    );
    let red = page_geometry(&out.pdf, 1)
        .union_fill(RED)
        .expect("clip_root_shape paints red");
    assert_bbox_near(
        red,
        BBox::from_xywh(0.0, 10.0, 20.0, 30.0),
        "clip_root_shape",
    );

    // 5. Custom property `{...}` block or nested rule before `clip-path: url(#c)` in inline
    // `<style>` must not hide `clip-path: url(#c)`.
    for (label, style_rule, expect_clean) in [
        (
            "custom block before clip-path",
            ".panel { --tok: { a: 1 }; clip-path: url(#c); fill: red; }",
            true,
        ),
        (
            "nested rule before clip-path",
            ".panel { & .unused { fill: blue; } clip-path: url(#c); fill: red; }",
            false,
        ),
    ] {
        let html = page(&format!(
            r#"<svg width="80" height="40" viewBox="0 0 80 40">
                 <defs><clipPath id="c"><rect width="20" height="40"/></clipPath></defs>
                 <style>{style_rule}</style>
                 <rect class="panel" width="80" height="40"/>
               </svg>"#
        ));
        let out = render(&html, &RenderOptions::default()).expect("render succeeds");
        if expect_clean {
            assert!(out.warnings.is_empty(), "{label}: {:?}", out.warnings);
        }
        let red = page_geometry(&out.pdf, 1)
            .union_fill(RED)
            .unwrap_or_else(|| panic!("{label}: must paint red"));
        assert_bbox_near(red, BBox::from_xywh(0.0, 0.0, 20.0, 40.0), label);
    }

    // 6. Root `<svg clip-path="url(#c)" style="clip-path: inset(0 40px 0 0)">`: CSS shape
    // wins over the `clip-path` presentation attribute, so the losing `#c` (20px) does not apply.
    let root_attr_overridden = page(
        r#"<svg width="80" height="40" viewBox="0 0 80 40" clip-path="url(#c)" style="clip-path:inset(0 40px 0 0)">
             <defs><clipPath id="c"><rect width="20" height="40"/></clipPath></defs>
             <rect width="100%" height="100%" fill="red"/>
           </svg>"#,
    );
    let out = render(&root_attr_overridden, &RenderOptions::default()).expect("render succeeds");
    assert!(
        out.warnings.is_empty(),
        "root_attr_overridden: {:?}",
        out.warnings
    );
    let red = page_geometry(&out.pdf, 1)
        .union_fill(RED)
        .expect("root_attr_overridden paints red");
    assert_bbox_near(
        red,
        BBox::from_xywh(0.0, 0.0, 40.0, 40.0),
        "root_attr_overridden",
    );
}

#[test]
fn unsized_viewboxless_external_svg_resolves_percentages_against_concrete_viewport() {
    let svg = r#"<svg xmlns="http://www.w3.org/2000/svg"><rect width="100%" height="100%" fill="red"/></svg>"#;
    let files = [("percent-shape.svg", svg.as_bytes().to_vec())];
    let data_url = data_svg_uri(svg);

    // 1. `<img src="percent-shape.svg">`: default object size 300×150.
    let img_html = page(r#"<img src="percent-shape.svg">"#);
    let out = render_with_files(&img_html, &files);
    assert!(out.warnings.is_empty(), "img-viewport: {:?}", out.warnings);
    let red = page_geometry(&out.pdf, 1)
        .union_fill(RED)
        .expect("img-viewport paints red");
    assert_bbox_near(red, BBox::from_xywh(0.0, 0.0, 300.0, 150.0), "img-viewport");

    // 2. `<img src="data:...">`: default object size 300×150.
    let data_html = page(&format!(r#"<img src="{data_url}">"#));
    let out = render(&data_html, &RenderOptions::default()).expect("render succeeds");
    assert!(out.warnings.is_empty(), "data-viewport: {:?}", out.warnings);
    let red = page_geometry(&out.pdf, 1)
        .union_fill(RED)
        .expect("data-viewport paints red");
    assert_bbox_near(
        red,
        BBox::from_xywh(0.0, 0.0, 300.0, 150.0),
        "data-viewport",
    );

    // 3. `content: url(percent-shape.svg)`: default object size 300×150.
    let gen_html = "<!doctype html><style>@page{size:520px 320px;margin:0}html,body,p{margin:0}\
                    p::before{content:url(percent-shape.svg)}</style><p></p>";
    let out = render_with_files(gen_html, &files);
    assert!(
        out.warnings.is_empty(),
        "generated-viewport: {:?}",
        out.warnings
    );
    let red = page_geometry(&out.pdf, 1)
        .union_fill(RED)
        .expect("generated-viewport paints red");
    assert!(
        (red.width() - 300.0).abs() <= EPS && (red.height() - 150.0).abs() <= EPS,
        "generated-viewport: expected 300x150, got {red:?}"
    );

    // 4. `background-image` on a 200×100 box.
    let bg_html = "<!doctype html><style>@page{size:520px 320px;margin:0}html,body{margin:0}\
                   div{width:200px;height:100px;\
                   background:url(percent-shape.svg) 0 0/100% 100% no-repeat}</style><div></div>";
    let out = render_with_files(bg_html, &files);
    assert!(out.warnings.is_empty(), "bg-viewport: {:?}", out.warnings);
    let red = page_geometry(&out.pdf, 1)
        .union_fill(RED)
        .expect("bg-viewport paints red");
    assert_bbox_near(red, BBox::from_xywh(0.0, 0.0, 200.0, 100.0), "bg-viewport");

    // 5. `border-image-source` on a 140×100 border-image area with `10 fill stretch`.
    let border_html = "<!doctype html><style>@page{size:520px 320px;margin:0}html,body{margin:0}\
         div{width:100px;height:60px;border:20px solid transparent;\
         border-image:url(percent-shape.svg) 10 fill stretch}</style><div></div>";
    let out = render_with_files(border_html, &files);
    assert!(
        out.warnings.is_empty(),
        "border-viewport: {:?}",
        out.warnings
    );
    let red = page_geometry(&out.pdf, 1)
        .union_fill(RED)
        .expect("border-viewport paints red");
    assert_bbox_near(
        red,
        BBox::from_xywh(0.0, 0.0, 140.0, 100.0),
        "border-viewport",
    );

    // 6. `list-style-image` marker sized to 1em × 1em (24×24).
    let list_html = "<!doctype html><style>@page{size:520px 320px;margin:0}html,body{margin:0}\
         ul{margin:0;padding-left:40px}li{font-size:24px;list-style-image:url(percent-shape.svg)}\
         </style><ul><li>x</li></ul>";
    let out = render_with_files(list_html, &files);
    assert!(out.warnings.is_empty(), "list-viewport: {:?}", out.warnings);
    let red = page_geometry(&out.pdf, 1)
        .union_fill(RED)
        .expect("list-viewport paints red");
    assert!(
        (red.width() - 24.0).abs() <= EPS && (red.height() - 24.0).abs() <= EPS,
        "list-viewport: expected 24x24, got {red:?}"
    );

    // 7. Same viewport size is cached and charged once; a second distinct viewport size charges
    // again against `max_svg_elements`.
    let same_size_html = "<!doctype html><style>@page{size:520px 320px;margin:0}html,body{margin:0}\
         div{width:200px;height:100px;background:url(percent-shape.svg) 0 0/100% 100% no-repeat}\
         </style><div></div><div></div>";
    let mut assets = Assets::default();
    assets
        .files
        .insert("percent-shape.svg".to_owned(), svg.as_bytes().to_vec());
    let mut opts = RenderOptions {
        assets: assets.clone(),
        ..RenderOptions::default()
    };
    opts.limits.max_svg_elements = 2;
    let out = render(same_size_html, &opts).expect("render succeeds");
    assert!(
        out.warnings.is_empty(),
        "same viewport size must be cached and charged once: {:?}",
        out.warnings
    );
    let red = page_geometry(&out.pdf, 1)
        .union_fill(RED)
        .expect("same-size cached pair paints both divs");
    assert_bbox_near(
        red,
        BBox::from_xywh(0.0, 0.0, 200.0, 200.0),
        "same-size cached pair",
    );

    let diff_size_html = "<!doctype html><style>@page{size:520px 320px;margin:0}html,body{margin:0}\
         .a{width:200px;height:100px;background:url(percent-shape.svg) 0 0/100% 100% no-repeat}\
         .b{width:120px;height:80px;background:url(percent-shape.svg) 0 0/100% 100% no-repeat}\
         </style><div class=a></div><div class=b></div>";
    let out = render(diff_size_html, &opts).expect("render succeeds");
    assert!(
        out.warnings.iter().any(|w| w.contains("max_svg_elements")),
        "different viewport size must charge again against max_svg_elements: {:?}",
        out.warnings
    );
}

#[test]
fn inline_svg_invalid_or_huge_size_attr_overridden_by_css_draws_without_warning() {
    for (label, svg) in [
        (
            "negative width overridden",
            r#"<svg width="-1" height="40" style="width:80px"><rect width="100%" height="100%" fill="red"/></svg>"#,
        ),
        (
            "unreadable width overridden",
            r#"<svg width="bogus" height="40" style="width:80px"><rect width="100%" height="100%" fill="red"/></svg>"#,
        ),
        (
            "huge width overridden",
            r#"<svg width="1e30" height="40" style="width:80px"><rect width="100%" height="100%" fill="red"/></svg>"#,
        ),
        (
            "negative height overridden",
            r#"<svg width="80" height="-1" style="height:40px"><rect width="100%" height="100%" fill="red"/></svg>"#,
        ),
        (
            "logical inline-size and block-size override",
            r#"<svg width="-1" height="-1" style="inline-size:80px;block-size:40px"><rect width="100%" height="100%" fill="red"/></svg>"#,
        ),
    ] {
        let html = page(svg);
        let out = render(&html, &RenderOptions::default()).expect("render succeeds");
        assert!(out.warnings.is_empty(), "{label}: {:?}", out.warnings);
        let red = page_geometry(&out.pdf, 1)
            .union_fill(RED)
            .unwrap_or_else(|| panic!("{label}: must paint red"));
        assert_bbox_near(red, BBox::from_xywh(0.0, 0.0, 80.0, 40.0), label);
    }

    // Control: when no CSS declaration overrides the invalid attribute, keep the warning and blank.
    let unoverridden =
        page(r#"<svg width="-1" height="40"><rect width="100%" height="100%" fill="red"/></svg>"#);
    let out = render(&unoverridden, &RenderOptions::default()).expect("render succeeds");
    assert!(
        out.warnings.iter().any(|w| w.contains("could not be read")),
        "unoverridden negative width must still warn: {:?}",
        out.warnings
    );
    assert!(
        page_geometry(&out.pdf, 1).union_fill(RED).is_none(),
        "unoverridden negative width must stay blank"
    );
}

#[test]
fn inline_svg_tiny_viewbox_placement_overflow_warns_once_and_zero_viewport_stays_silent() {
    let tiny = page(
        r#"<svg width="80" height="80" viewBox="0 0 0.00000000000001 0.00000000000001">
             <rect width="100%" height="100%" fill="red"/>
           </svg>
           <div style="background:blue;width:20px;height:10px"></div>"#,
    );
    let out = render(&tiny, &RenderOptions::default()).expect("render succeeds");
    let coord_warnings: Vec<&String> = out
        .warnings
        .iter()
        .filter(|w| w.contains("part of an SVG was left out") && w.contains("coordinate"))
        .collect();
    assert_eq!(
        coord_warnings.len(),
        1,
        "tiny inline viewBox must emit one coordinate warning: {:?}",
        out.warnings
    );
    let geom = page_geometry(&out.pdf, 1);
    assert!(
        geom.union_fill(RED).is_none(),
        "overflowed tiny viewBox must drop the shape"
    );
    let blue = geom
        .union_fill(BLUE)
        .expect("blue marker after tiny viewBox must still paint");
    assert_bbox_near(
        blue,
        BBox::from_xywh(0.0, 80.0, 20.0, 10.0),
        "marker after tiny inline viewBox",
    );

    // Zero viewport with the same tiny viewBox must emit no warning.
    let zero_viewport = page(
        r#"<svg width="0" height="80" viewBox="0 0 0.00000000000001 0.00000000000001">
             <rect width="100%" height="100%" fill="red"/>
           </svg>"#,
    );
    let out = render(&zero_viewport, &RenderOptions::default()).expect("render succeeds");
    assert!(
        out.warnings.is_empty(),
        "zero viewport must still emit no warning: {:?}",
        out.warnings
    );
}

#[test]
fn byte_identical_deferred_svg_urls_at_same_viewport_convert_once() {
    let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" ><rect width="100%" height="100%" fill="red"/></svg>"#;
    let mut assets = Assets::default();
    assets
        .files
        .insert("percent-shape.svg".to_owned(), svg.as_bytes().to_vec());
    assets
        .files
        .insert("percent-copy.svg".to_owned(), svg.as_bytes().to_vec());
    let mut opts = RenderOptions {
        assets,
        ..RenderOptions::default()
    };
    // Exact budget for a single preparation (92 bytes, 2 elements).
    opts.limits.max_svg_bytes = svg.len();
    opts.limits.max_svg_elements = 2;

    // Background placements: second URL is acquired after the first has already been painted and
    // spent the byte budget. Identical bytes at the same 40×30 viewport must hit the cache and
    // draw both placements with no warning.
    let bg_html = "<!doctype html><style>@page{size:520px 320px;margin:0}html,body{margin:0}\
                   div{width:40px;height:30px}\
                   .a{background:url(percent-shape.svg) 0 0 / 100% 100% no-repeat}\
                   .b{background:url(percent-copy.svg) 0 0 / 100% 100% no-repeat}\
                   </style><div class=a></div><div class=b></div>";
    let out = render(bg_html, &opts).expect("render succeeds");
    assert!(
        out.warnings.is_empty(),
        "aliased background URLs at same viewport must not warn: {:?}",
        out.warnings
    );
    let red = page_geometry(&out.pdf, 1)
        .union_fill(RED)
        .expect("aliased background URLs must both paint red");
    assert_bbox_near(
        red,
        BBox::from_xywh(0.0, 0.0, 40.0, 60.0),
        "aliased background URLs at same viewport",
    );

    // `<img>` placements: both URLs are acquired during layout before either paints. Identical
    // bytes at the same 40×30 viewport must still convert and charge once.
    let img_html = "<!doctype html><style>@page{size:520px 320px;margin:0}html,body{margin:0}\
                    img{display:block;width:40px;height:30px}</style>\
                    <img src='percent-shape.svg'><img src='percent-copy.svg'>";
    let out = render(img_html, &opts).expect("render succeeds");
    assert!(
        out.warnings.is_empty(),
        "aliased img URLs at same viewport must not warn: {:?}",
        out.warnings
    );
    let red = page_geometry(&out.pdf, 1)
        .union_fill(RED)
        .expect("aliased img URLs must both paint red");
    assert_bbox_near(
        red,
        BBox::from_xywh(0.0, 0.0, 40.0, 60.0),
        "aliased img URLs at same viewport",
    );

    // Control: a second, different viewport size of the same bytes must still miss the viewport
    // cache and respect `max_svg_bytes`, leaving only the first tile painted and warning on the
    // second URL.
    let diff_html = "<!doctype html><style>@page{size:520px 320px;margin:0}html,body{margin:0}\
                     .a{width:40px;height:30px;background:url(percent-shape.svg) 0 0 / 100% 100% no-repeat}\
                     .b{width:60px;height:30px;background:url(percent-copy.svg) 0 0 / 100% 100% no-repeat}\
                     </style><div class=a></div><div class=b></div>";
    let out = render(diff_html, &opts).expect("render succeeds");
    assert!(
        out.warnings
            .iter()
            .any(|w| w.contains("percent-copy.svg") && w.contains("max_svg_bytes")),
        "different viewport size of aliased URL must charge against max_svg_bytes: {:?}",
        out.warnings
    );
    let red = page_geometry(&out.pdf, 1)
        .union_fill(RED)
        .expect("first tile must still paint red");
    assert_bbox_near(
        red,
        BBox::from_xywh(0.0, 0.0, 40.0, 30.0),
        "different viewport size paints only first tile",
    );
}

#[test]
fn deferred_svg_file_bytes_are_charged_when_admitted_even_if_never_converted() {
    let hidden = r##"<svg xmlns="http://www.w3.org/2000/svg"><rect width="100%" height="100%" fill="#ff0000"/></svg>"##;
    let shown = r##"<svg xmlns="http://www.w3.org/2000/svg"><rect width="100%" height="100%" fill="#008000"/></svg>"##;
    assert_eq!(hidden.len(), shown.len());
    let files = |names: &[(&str, &str)]| {
        let mut assets = Assets::default();
        for (name, svg) in names {
            assets
                .files
                .insert((*name).to_owned(), svg.as_bytes().to_vec());
        }
        assets
    };
    let html = |first: &str, second: &str, second_style: &str| {
        format!(
            "<!doctype html><style>@page{{size:520px 320px;margin:0}}html,body{{margin:0}}\
             img{{display:block}}</style>\
             <img src='{first}' style='width:40px;height:30px;visibility:hidden'>\
             <img src='{second}' style='{second_style}'>\
             <div style='background:blue;width:20px;height:10px'></div>"
        )
    };

    // A hidden deferred file is admitted but never converted. Its bytes still count against
    // the document's allowance, so a different file that no longer fits is refused with one
    // warning naming the limit and is not drawn (an image that cannot be drawn takes no
    // room, as before), and the content after it is drawn.
    let mut opts = RenderOptions {
        assets: files(&[("hidden.svg", hidden), ("shown.svg", shown)]),
        ..RenderOptions::default()
    };
    opts.limits.max_svg_bytes = hidden.len();
    let out = render(
        &html("hidden.svg", "shown.svg", "width:40px;height:30px"),
        &opts,
    )
    .expect("render succeeds");
    let byte_warnings: Vec<_> = out
        .warnings
        .iter()
        .filter(|w| w.contains("max_svg_bytes"))
        .collect();
    assert_eq!(
        byte_warnings.len(),
        1,
        "one max_svg_bytes warning expected: {:?}",
        out.warnings
    );
    assert!(
        byte_warnings[0].contains("shown.svg"),
        "the warning must name the refused file: {:?}",
        out.warnings
    );
    let geometry = page_geometry(&out.pdf, 1);
    assert!(
        geometry.union_fill(GREEN).is_none(),
        "the refused file must not be drawn"
    );
    assert!(
        geometry.union_fill(RED).is_none(),
        "the hidden file must not be drawn"
    );
    let blue = geometry
        .union_fill(BLUE)
        .expect("the marker after the refused image is drawn");
    assert_bbox_near(
        blue,
        BBox::from_xywh(0.0, 30.0, 20.0, 10.0),
        "marker after refused deferred file",
    );

    // The same bytes under another URL are the same source, charged once: drawn, no warning.
    let opts = RenderOptions {
        assets: files(&[("hidden.svg", hidden), ("alias.svg", hidden)]),
        limits: opts.limits.clone(),
        ..RenderOptions::default()
    };
    let out = render(
        &html("hidden.svg", "alias.svg", "width:40px;height:30px"),
        &opts,
    )
    .expect("render succeeds");
    assert!(
        out.warnings.is_empty(),
        "identical bytes at another URL must not warn: {:?}",
        out.warnings
    );
    let red = page_geometry(&out.pdf, 1)
        .union_fill(RED)
        .expect("the aliased URL is drawn");
    assert_bbox_near(
        red,
        BBox::from_xywh(0.0, 30.0, 40.0, 30.0),
        "aliased URL after hidden deferred file",
    );

    // One source drawn at two sizes: the bytes charged when it was admitted are those of its
    // first conversion, and only the second size charges them again. An allowance of twice
    // the file fits both sizes.
    let mut opts = RenderOptions {
        assets: files(&[("shown.svg", shown)]),
        ..RenderOptions::default()
    };
    opts.limits.max_svg_bytes = 2 * shown.len();
    let two_sizes = "<!doctype html><style>@page{size:520px 320px;margin:0}html,body{margin:0}\
                     img{display:block}</style>\
                     <img src='shown.svg' style='width:40px;height:30px'>\
                     <img src='shown.svg' style='width:60px;height:30px'>";
    let out = render(two_sizes, &opts).expect("render succeeds");
    assert!(
        out.warnings.is_empty(),
        "two sizes within twice the file's bytes must not warn: {:?}",
        out.warnings
    );
    let green = page_geometry(&out.pdf, 1)
        .union_fill(GREEN)
        .expect("both sizes are drawn");
    assert_bbox_near(
        green,
        BBox::from_xywh(0.0, 0.0, 60.0, 60.0),
        "one deferred file at two sizes",
    );

    // An allowance of exactly the file still fits its first size; the second size is
    // refused, as before.
    opts.limits.max_svg_bytes = shown.len();
    let out = render(two_sizes, &opts).expect("render succeeds");
    assert!(
        out.warnings
            .iter()
            .any(|w| w.contains("shown.svg") && w.contains("max_svg_bytes")),
        "the second size must be refused for max_svg_bytes: {:?}",
        out.warnings
    );
    let green = page_geometry(&out.pdf, 1)
        .union_fill(GREEN)
        .expect("the first size is drawn");
    assert_bbox_near(
        green,
        BBox::from_xywh(0.0, 0.0, 40.0, 30.0),
        "one deferred file, second size refused",
    );

    // An unsized, viewBox-less SVG file that exceeds `max_svg_elements` is rejected at
    // image-load time so CSS `image(url(...), red)` falls back to `red`.
    let over_limit_svg = r#"<svg xmlns="http://www.w3.org/2000/svg"><g><g><rect width="100%" height="100%" fill="blue"/></g></g></svg>"#;
    let fallback_html = "<!doctype html><style>@page{size:200px 200px;margin:0}html,body{margin:0}\
                         div{width:80px;height:40px;background:image(url(over.svg), red)}\
                         </style><div></div>";
    let mut opts = RenderOptions {
        assets: files(&[("over.svg", over_limit_svg)]),
        ..RenderOptions::default()
    };
    opts.limits.max_svg_elements = 2;
    let out = render(fallback_html, &opts).expect("render succeeds");
    assert!(
        out.warnings.iter().any(|w| w.contains("max_svg_elements")),
        "over-limit deferred SVG must emit max_svg_elements warning: {:?}",
        out.warnings
    );
    let red = page_geometry(&out.pdf, 1)
        .union_fill(RED)
        .expect("image() fallback color red must paint when deferred SVG exceeds element limit");
    assert_bbox_near(
        red,
        BBox::from_xywh(0.0, 0.0, 80.0, 40.0),
        "deferred guard image() fallback",
    );
}

/// Computes the CSS-pixel `[start_x, end_x]` of the first painted dash on a stroked horizontal
/// path in `pdf`, from the active PDF `d` operator (`[dash, gap] phase`) and path coordinates.
fn first_horizontal_dash_css_px(pdf: &[u8]) -> (f32, f32) {
    type Dash = (f32, f32, f32);
    let (ops, _) = all_pdf_ops(pdf);
    let mut ctm = [1.0_f32, 0.0, 0.0, 1.0, 0.0, 0.0];
    let mut dash: Option<Dash> = None;
    let mut stack: Vec<([f32; 6], Option<Dash>)> = Vec::new();
    let mut start: Option<(f32, f32)> = None;
    let mut end: Option<(f32, f32)> = None;
    for op in &ops {
        match op.operator.as_str() {
            "q" => stack.push((ctm, dash)),
            "Q" => {
                if let Some((saved_ctm, saved_dash)) = stack.pop() {
                    ctm = saved_ctm;
                    dash = saved_dash;
                }
            }
            "cm" if op.operands.len() == 6 => {
                let m = [
                    num(&op.operands[0]).unwrap_or(1.0),
                    num(&op.operands[1]).unwrap_or(0.0),
                    num(&op.operands[2]).unwrap_or(0.0),
                    num(&op.operands[3]).unwrap_or(1.0),
                    num(&op.operands[4]).unwrap_or(0.0),
                    num(&op.operands[5]).unwrap_or(0.0),
                ];
                ctm = [
                    ctm[0] * m[0] + ctm[2] * m[1],
                    ctm[1] * m[0] + ctm[3] * m[1],
                    ctm[0] * m[2] + ctm[2] * m[3],
                    ctm[1] * m[2] + ctm[3] * m[3],
                    ctm[0] * m[4] + ctm[2] * m[5] + ctm[4],
                    ctm[1] * m[4] + ctm[3] * m[5] + ctm[5],
                ];
            }
            "d" if op.operands.len() == 2 => {
                if let (Ok(arr), Some(phase)) = (op.operands[0].as_array(), num(&op.operands[1]))
                    && arr.len() >= 2
                {
                    let d0 = num(&arr[0]).unwrap_or(0.0);
                    let d1 = num(&arr[1]).unwrap_or(0.0);
                    dash = Some((d0, d1, phase));
                }
            }
            "m" if op.operands.len() == 2 => {
                let x = num(&op.operands[0]).unwrap_or(0.0);
                let y = num(&op.operands[1]).unwrap_or(0.0);
                start = Some((
                    ctm[0] * x + ctm[2] * y + ctm[4],
                    ctm[1] * x + ctm[3] * y + ctm[5],
                ));
                end = None;
            }
            "l" if op.operands.len() == 2 => {
                let x = num(&op.operands[0]).unwrap_or(0.0);
                let y = num(&op.operands[1]).unwrap_or(0.0);
                end = Some((
                    ctm[0] * x + ctm[2] * y + ctm[4],
                    ctm[1] * x + ctm[3] * y + ctm[5],
                ));
            }
            "S" | "s" | "B" | "B*" | "b" | "b*" => {
                if let (Some((x0_pt, y0_pt)), Some((x1_pt, y1_pt)), Some((d0_pt, d1_pt, ph_pt))) =
                    (start, end, dash)
                    && (y0_pt - y1_pt).abs() < 0.1
                    && x1_pt > x0_pt
                {
                    let to_px = 96.0 / 72.0;
                    let x0 = x0_pt * to_px;
                    let x1 = x1_pt * to_px;
                    let scale = (ctm[0] * ctm[0] + ctm[1] * ctm[1]).sqrt();
                    let dash_px = d0_pt * scale * to_px;
                    let gap_px = d1_pt * scale * to_px;
                    let phase_px = ph_pt * scale * to_px;
                    let period = dash_px + gap_px;
                    let p = phase_px.rem_euclid(period);
                    return if p < dash_px {
                        (x0, (x0 + dash_px - p).min(x1))
                    } else {
                        let s = x0 + (period - p);
                        (s, (s + dash_px).min(x1))
                    };
                }
                start = None;
                end = None;
            }
            "n" | "f" | "f*" | "F" => {
                start = None;
                end = None;
            }
            _ => {}
        }
    }
    panic!("no dashed horizontal stroke found in PDF");
}

#[test]
fn signed_stroke_dashoffset_matches_file_across_inline_sources() {
    let assert_dash_near = |actual: (f32, f32), expected: (f32, f32), label: &str| {
        assert!(
            (actual.0 - expected.0).abs() <= 0.5 && (actual.1 - expected.1).abs() <= 0.5,
            "{label}: first dash {actual:?} != expected {expected:?}"
        );
    };

    for (val, expected) in [
        ("-10px", (20.0_f32, 50.0_f32)),
        ("-10", (20.0_f32, 50.0_f32)),
        ("10px", (10.0_f32, 30.0_f32)),
        ("10", (10.0_f32, 30.0_f32)),
    ] {
        // 1. SVG file control.
        let file_svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="40" viewBox="0 0 200 40">
                 <path d="M10 20h180" stroke="blue" stroke-width="4" stroke-dasharray="30 30" stroke-dashoffset="{val}"/>
               </svg>"#
        );
        let file_out = render_with_files(
            &page("<img src='dash.svg'>"),
            &[("dash.svg", file_svg.as_bytes().to_vec())],
        );
        assert!(
            file_out.warnings.is_empty(),
            "file {val}: {:?}",
            file_out.warnings
        );
        let file_dash = first_horizontal_dash_css_px(&file_out.pdf);
        assert_dash_near(file_dash, expected, &format!("file {val}"));

        // 2. Inline presentation attribute.
        let attr_out = render_with_files(&page(&file_svg), &[]);
        assert!(
            attr_out.warnings.is_empty(),
            "inline attr {val}: {:?}",
            attr_out.warnings
        );
        assert_dash_near(
            first_horizontal_dash_css_px(&attr_out.pdf),
            file_dash,
            &format!("inline attr {val}"),
        );

        // 3. Inline `style` attribute.
        let style_html = page(&format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="40" viewBox="0 0 200 40">
                 <path d="M10 20h180" style="stroke:blue;stroke-width:4;stroke-dasharray:30 30;stroke-dashoffset:{val}"/>
               </svg>"#
        ));
        let style_out = render_with_files(&style_html, &[]);
        assert!(
            style_out.warnings.is_empty(),
            "inline style {val}: {:?}",
            style_out.warnings
        );
        assert_dash_near(
            first_horizontal_dash_css_px(&style_out.pdf),
            file_dash,
            &format!("inline style {val}"),
        );

        // 4. Inline host CSS rule.
        let rule_html = page(&format!(
            r#"<style>path {{ stroke-dashoffset: {val}; }}</style>
               <svg xmlns="http://www.w3.org/2000/svg" width="200" height="40" viewBox="0 0 200 40">
                 <path d="M10 20h180" stroke="blue" stroke-width="4" stroke-dasharray="30 30"/>
               </svg>"#
        ));
        let rule_out = render_with_files(&rule_html, &[]);
        assert!(
            rule_out.warnings.is_empty(),
            "inline rule {val}: {:?}",
            rule_out.warnings
        );
        assert_dash_near(
            first_horizontal_dash_css_px(&rule_out.pdf),
            file_dash,
            &format!("inline rule {val}"),
        );
    }

    // Signed `calc(-10px)` must not be clamped to 0.
    let calc_html = page(
        r#"<style>path { stroke-dashoffset: calc(-10px); }</style>
           <svg xmlns="http://www.w3.org/2000/svg" width="200" height="40" viewBox="0 0 200 40">
             <path d="M10 20h180" stroke="blue" stroke-width="4" stroke-dasharray="30 30"/>
           </svg>"#,
    );
    let calc_out = render_with_files(&calc_html, &[]);
    assert!(
        calc_out.warnings.is_empty(),
        "inline rule calc(-10px): {:?}",
        calc_out.warnings
    );
    assert_dash_near(
        first_horizontal_dash_css_px(&calc_out.pdf),
        (20.0, 50.0),
        "inline rule calc(-10px)",
    );
}
