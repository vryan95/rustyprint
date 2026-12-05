//! SVG text as real, searchable PDF text, outlined/fallback text, bidi, and glyph bounds.

mod common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::image_count;
use rustyprint::{Output, RenderOptions, render};

const SIMPLE_TTF: &[u8] = include_bytes!("../../../tests/fixtures/css-at-rules/assets/simple.ttf");
const NARROW_TTF: &[u8] = include_bytes!("../../../tests/fixtures/css-at-rules/assets/narrow.ttf");
const NOTO_SANS_REGULAR_TTF: &[u8] = include_bytes!("../../../fonts/NotoSans-Regular.ttf");
const NOTO_SANS_BOLD_TTF: &[u8] = include_bytes!("../../../fonts/NotoSans-Bold.ttf");

fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn data_uri(mime: &str, bytes: &[u8]) -> String {
    format!("data:{mime};base64,{}", base64(bytes))
}

fn render_inline(svg: &str, options: &RenderOptions) -> Output {
    let html = format!("<!DOCTYPE html><meta charset='utf-8'><body>{svg}</body>");
    render(&html, options).expect("inline SVG renders")
}

fn render_file(svg: &str, options: &RenderOptions) -> Output {
    let mut opts = options.clone();
    opts.assets
        .files
        .insert("test.svg".into(), svg.as_bytes().to_vec());
    let html = "<!DOCTYPE html><meta charset='utf-8'><body><img src='test.svg'></body>";
    render(html, &opts).expect("file SVG renders")
}

fn render_data(svg: &str, options: &RenderOptions) -> Output {
    let uri = data_uri("image/svg+xml", svg.as_bytes());
    let html = format!("<!DOCTYPE html><meta charset='utf-8'><body><img src='{uri}'></body>");
    render(&html, options).expect("data URI SVG renders")
}

/// Decoded text runs, styles, and vector path geometry extracted structurally from page 1
/// (recursing into Form XObjects), checking that every text object paints visibly.
#[derive(Debug)]
struct PdfTextInfo {
    /// Text runs in content stream order, each with `(text, x_pt, y_pt, tr_mode)`.
    runs: Vec<(String, f32, f32, i64)>,
    /// Per-run style info in content stream order: `(text, base_font, eff_font_size_pt, fill_alpha)`.
    run_styles: Vec<(String, String, f32, f32)>,
    /// Underlying glyph-level text decoded purely from `ToUnicode` (ignoring `/ActualText`),
    /// each with `(glyph_text, effective_matrix)`.
    glyph_runs: Vec<(String, [f32; 6])>,
    /// Text shown by each `Tj`/`TJ`, decoded from `ToUnicode`, with the `BaseFont` it is
    /// shown in, in content stream order.
    shown_in_font: Vec<(String, String)>,
    /// Number of filled path operators (`f` / `f*` / `F` / `B` / `B*` / `b` / `b*`) outside clip paths.
    path_fills: usize,
    /// Number of stroked path operators (`S` / `s` / `B` / `B*` / `b` / `b*`).
    path_strokes: usize,
    /// Transformed bounding box `(min_x, min_y, max_x, max_y)` in PDF points of non-white painted paths.
    path_bbox: Option<(f32, f32, f32, f32)>,
    /// Non-white RGB fill colors emitted on painted paths.
    fill_colors: Vec<[u8; 3]>,
    /// RGB stroke colors emitted on stroked paths.
    stroke_colors: Vec<[u8; 3]>,
    /// Embedded font descriptor names (subset fonts have a 6-letter `XXXXXX+` prefix).
    embedded_fonts: Vec<(String, bool)>,
    /// Number of Image XObjects (`/Subtype /Image`) in the PDF.
    image_count: usize,
    /// Whether any RGB Image XObject contains at least one non-white pixel.
    has_non_white_image: bool,
}

fn inspect_pdf_text(pdf_bytes: &[u8]) -> PdfTextInfo {
    use lopdf::content::Content;
    use lopdf::{Document, Object, ObjectId};

    let pdf = Document::load_mem(pdf_bytes).expect("valid PDF");
    let page_id = pdf.get_pages()[&1];

    let utf16 = |bytes: &[u8]| -> String {
        let units: Vec<u16> = bytes
            .chunks(2)
            .filter(|pair| pair.len() == 2)
            .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    };

    let parse_to_unicode = |font_dict: &lopdf::Dictionary| -> HashMap<u16, String> {
        let mut map = HashMap::new();
        let Ok(tu_ref) = font_dict.get(b"ToUnicode").and_then(Object::as_reference) else {
            return map;
        };
        let Ok(stream) = pdf.get_object(tu_ref).and_then(Object::as_stream) else {
            return map;
        };
        let Ok(raw) = stream.decompressed_content() else {
            return map;
        };
        let Ok(cmap) = String::from_utf8(raw) else {
            return map;
        };
        let hex = |h: &str| -> Vec<u8> {
            (0..h.len())
                .step_by(2)
                .filter_map(|i| u8::from_str_radix(&h[i..i + 2], 16).ok())
                .collect()
        };
        for line in cmap.lines() {
            let parts: Vec<&str> = line
                .split(['<', '>', ' '])
                .filter(|p| !p.is_empty())
                .collect();
            if let [cid, text] = parts[..]
                && cid.len() == 4
                && cid.bytes().all(|b| b.is_ascii_hexdigit())
                && let Ok(cid) = u16::from_str_radix(cid, 16)
            {
                map.insert(cid, utf16(&hex(text)));
            }
        }
        map
    };

    #[derive(Clone)]
    struct GState {
        ctm: [f32; 6],
        fill_rgb: [u8; 3],
        stroke_rgb: [u8; 3],
        fill_alpha: f32,
    }

    struct WalkState {
        runs: Vec<(String, f32, f32, i64)>,
        run_styles: Vec<(String, String, f32, f32)>,
        glyph_runs: Vec<(String, [f32; 6])>,
        shown_in_font: Vec<(String, String)>,
        path_fills: usize,
        path_strokes: usize,
        path_bbox: Option<(f32, f32, f32, f32)>,
        fill_colors: Vec<[u8; 3]>,
        stroke_colors: Vec<[u8; 3]>,
    }

    fn extend_bbox(bbox: &mut Option<(f32, f32, f32, f32)>, pt: (f32, f32)) {
        *bbox = Some(match *bbox {
            Some((x0, y0, x1, y1)) => (x0.min(pt.0), y0.min(pt.1), x1.max(pt.0), y1.max(pt.1)),
            None => (pt.0, pt.1, pt.0, pt.1),
        });
    }

    fn walk_stream(
        pdf: &Document,
        content_bytes: &[u8],
        resources: &lopdf::Dictionary,
        parse_to_unicode: &dyn Fn(&lopdf::Dictionary) -> HashMap<u16, String>,
        utf16: &dyn Fn(&[u8]) -> String,
        initial: GState,
        state: &mut WalkState,
    ) {
        let content = Content::decode(content_bytes).expect("valid PDF content stream");
        fn resolve_dict<'a>(pdf: &'a Document, obj: &'a Object) -> Option<&'a lopdf::Dictionary> {
            match obj {
                Object::Dictionary(d) => Some(d),
                Object::Reference(id) => pdf.get_object(*id).ok()?.as_dict().ok(),
                _ => None,
            }
        }
        let font_dict_of = |name: &[u8]| -> Option<&lopdf::Dictionary> {
            let fonts = resolve_dict(pdf, resources.get(b"Font").ok()?)?;
            resolve_dict(pdf, fonts.get(name).ok()?)
        };
        let extgstate_of = |name: &[u8]| -> Option<&lopdf::Dictionary> {
            let gs = resolve_dict(pdf, resources.get(b"ExtGState").ok()?)?;
            resolve_dict(pdf, gs.get(name).ok()?)
        };
        let xobject_of = |name: &[u8]| -> Option<(ObjectId, &lopdf::Stream)> {
            let xobjs = resolve_dict(pdf, resources.get(b"XObject").ok()?)?;
            let id = xobjs.get(name).ok()?.as_reference().ok()?;
            let stream = pdf.get_object(id).ok()?.as_stream().ok()?;
            Some((id, stream))
        };
        let num = |obj: &Object| -> f32 {
            match obj {
                Object::Real(r) => *r,
                Object::Integer(i) => *i as f32,
                _ => 0.0,
            }
        };
        let mul = |m: [f32; 6], n: [f32; 6]| -> [f32; 6] {
            [
                m[0] * n[0] + m[2] * n[1],
                m[1] * n[0] + m[3] * n[1],
                m[0] * n[2] + m[2] * n[3],
                m[1] * n[2] + m[3] * n[3],
                m[0] * n[4] + m[2] * n[5] + m[4],
                m[1] * n[4] + m[3] * n[5] + m[5],
            ]
        };
        let apply = |m: [f32; 6], x: f32, y: f32| -> (f32, f32) {
            (m[0] * x + m[2] * y + m[4], m[1] * x + m[3] * y + m[5])
        };

        let mut stack: Vec<GState> = Vec::new();
        let mut gs = initial;
        let mut cur_map: HashMap<u16, String> = HashMap::new();
        let mut cur_font_name = String::new();
        let mut cur_font_size = 0.0_f32;
        let mut in_text = false;
        let mut tr_mode: i64 = 0;
        let mut tm = [1.0f32, 0.0, 0.0, 1.0, 0.0, 0.0];
        let mut run_text = String::new();
        let mut raw_glyph_text = String::new();
        let mut actual_text_depth = 0usize;
        let mut outer_actual_depth = 0usize;
        let mut outer_actual_text: Option<String> = None;
        let mut outer_first_pos: Option<(f32, f32, i64, String, f32, f32)> = None;
        let mut cur_path_pts: Vec<(f32, f32)> = Vec::new();

        for op in &content.operations {
            match op.operator.as_str() {
                "q" => stack.push(gs.clone()),
                "Q" => {
                    if let Some(prev) = stack.pop() {
                        gs = prev;
                    }
                }
                "cm" if op.operands.len() == 6 => {
                    let m = [
                        num(&op.operands[0]),
                        num(&op.operands[1]),
                        num(&op.operands[2]),
                        num(&op.operands[3]),
                        num(&op.operands[4]),
                        num(&op.operands[5]),
                    ];
                    gs.ctm = mul(gs.ctm, m);
                }
                "rg" if op.operands.len() == 3 => {
                    gs.fill_rgb = [
                        (num(&op.operands[0]) * 255.0).round() as u8,
                        (num(&op.operands[1]) * 255.0).round() as u8,
                        (num(&op.operands[2]) * 255.0).round() as u8,
                    ];
                }
                "RG" if op.operands.len() == 3 => {
                    gs.stroke_rgb = [
                        (num(&op.operands[0]) * 255.0).round() as u8,
                        (num(&op.operands[1]) * 255.0).round() as u8,
                        (num(&op.operands[2]) * 255.0).round() as u8,
                    ];
                }
                "g" if op.operands.len() == 1 => {
                    let v = (num(&op.operands[0]) * 255.0).round() as u8;
                    gs.fill_rgb = [v, v, v];
                }
                "G" if op.operands.len() == 1 => {
                    let v = (num(&op.operands[0]) * 255.0).round() as u8;
                    gs.stroke_rgb = [v, v, v];
                }
                "gs" => {
                    if let Some(name) = op.operands.first().and_then(|o| o.as_name().ok())
                        && let Some(dict) = extgstate_of(name)
                        && let Ok(ca) = dict.get(b"ca")
                    {
                        gs.fill_alpha = num(ca);
                    }
                }
                "m" | "l" if op.operands.len() == 2 => {
                    cur_path_pts.push((num(&op.operands[0]), num(&op.operands[1])));
                }
                "c" if op.operands.len() == 6 => {
                    cur_path_pts.push((num(&op.operands[0]), num(&op.operands[1])));
                    cur_path_pts.push((num(&op.operands[2]), num(&op.operands[3])));
                    cur_path_pts.push((num(&op.operands[4]), num(&op.operands[5])));
                }
                "v" | "y" if op.operands.len() == 4 => {
                    cur_path_pts.push((num(&op.operands[0]), num(&op.operands[1])));
                    cur_path_pts.push((num(&op.operands[2]), num(&op.operands[3])));
                }
                "re" if op.operands.len() == 4 => {
                    let x = num(&op.operands[0]);
                    let y = num(&op.operands[1]);
                    let w = num(&op.operands[2]);
                    let h = num(&op.operands[3]);
                    cur_path_pts.push((x, y));
                    cur_path_pts.push((x + w, y));
                    cur_path_pts.push((x + w, y + h));
                    cur_path_pts.push((x, y + h));
                }
                "n" => cur_path_pts.clear(),
                "f" | "f*" | "F" => {
                    state.path_fills += 1;
                    if gs.fill_rgb != [255, 255, 255] {
                        state.fill_colors.push(gs.fill_rgb);
                        for &(x, y) in &cur_path_pts {
                            extend_bbox(&mut state.path_bbox, apply(gs.ctm, x, y));
                        }
                    }
                    cur_path_pts.clear();
                }
                "S" | "s" => {
                    state.path_strokes += 1;
                    state.stroke_colors.push(gs.stroke_rgb);
                    for &(x, y) in &cur_path_pts {
                        extend_bbox(&mut state.path_bbox, apply(gs.ctm, x, y));
                    }
                    cur_path_pts.clear();
                }
                "B" | "B*" | "b" | "b*" => {
                    state.path_fills += 1;
                    state.path_strokes += 1;
                    if gs.fill_rgb != [255, 255, 255] {
                        state.fill_colors.push(gs.fill_rgb);
                    }
                    state.stroke_colors.push(gs.stroke_rgb);
                    for &(x, y) in &cur_path_pts {
                        extend_bbox(&mut state.path_bbox, apply(gs.ctm, x, y));
                    }
                    cur_path_pts.clear();
                }
                "Do" => {
                    if let Some(name) = op.operands.first().and_then(|o| o.as_name().ok())
                        && let Some((_, stream)) = xobject_of(name)
                        && stream
                            .dict
                            .get(b"Subtype")
                            .and_then(Object::as_name)
                            .is_ok_and(|s| s == b"Form")
                    {
                        let inner_res = stream
                            .dict
                            .get(b"Resources")
                            .ok()
                            .and_then(|o| resolve_dict(pdf, o))
                            .unwrap_or(resources);
                        let inner_bytes = stream
                            .decompressed_content()
                            .unwrap_or_else(|_| stream.content.clone());
                        let mut form_gs = gs.clone();
                        if let Ok(m_arr) = stream.dict.get(b"Matrix").and_then(Object::as_array)
                            && m_arr.len() == 6
                        {
                            let fm = [
                                num(&m_arr[0]),
                                num(&m_arr[1]),
                                num(&m_arr[2]),
                                num(&m_arr[3]),
                                num(&m_arr[4]),
                                num(&m_arr[5]),
                            ];
                            form_gs.ctm = mul(form_gs.ctm, fm);
                        }
                        walk_stream(
                            pdf,
                            &inner_bytes,
                            inner_res,
                            parse_to_unicode,
                            utf16,
                            form_gs,
                            state,
                        );
                    }
                }
                "BT" => {
                    in_text = true;
                    tm = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
                    run_text.clear();
                    raw_glyph_text.clear();
                    actual_text_depth = 0;
                }
                "ET" => {
                    if in_text {
                        let eff = mul(gs.ctm, tm);
                        let px = eff[4];
                        let py = eff[5];
                        let scale = eff[0].hypot(eff[1]);
                        let eff_size = cur_font_size * scale;
                        if !raw_glyph_text.is_empty() {
                            state
                                .glyph_runs
                                .push((std::mem::take(&mut raw_glyph_text), eff));
                        }
                        if outer_actual_depth > 0 {
                            if outer_first_pos.is_none() {
                                outer_first_pos = Some((
                                    px,
                                    py,
                                    tr_mode,
                                    cur_font_name.clone(),
                                    eff_size,
                                    gs.fill_alpha,
                                ));
                            }
                        } else if !run_text.is_empty() {
                            let text = std::mem::take(&mut run_text);
                            state.run_styles.push((
                                text.clone(),
                                cur_font_name.clone(),
                                eff_size,
                                gs.fill_alpha,
                            ));
                            state.runs.push((text, px, py, tr_mode));
                        }
                    }
                    in_text = false;
                }
                "Tr" => {
                    if let Some(Object::Integer(mode)) = op.operands.first() {
                        tr_mode = *mode;
                    }
                }
                "Tf" => {
                    if let Some(name) = op.operands.first().and_then(|o| o.as_name().ok())
                        && let Some(dict) = font_dict_of(name)
                    {
                        cur_map = parse_to_unicode(dict);
                        cur_font_name = dict
                            .get(b"BaseFont")
                            .and_then(Object::as_name)
                            .map(|n| String::from_utf8_lossy(n).into_owned())
                            .unwrap_or_default();
                    }
                    if let Some(size_obj) = op.operands.get(1) {
                        cur_font_size = num(size_obj);
                    }
                }
                "Tm" if op.operands.len() == 6 => {
                    tm = [
                        num(&op.operands[0]),
                        num(&op.operands[1]),
                        num(&op.operands[2]),
                        num(&op.operands[3]),
                        num(&op.operands[4]),
                        num(&op.operands[5]),
                    ];
                }
                "BDC" => {
                    let actual = op.operands.get(1).and_then(|o| {
                        let d = o.as_dict().ok()?;
                        d.get(b"ActualText").ok()
                    });
                    if !in_text {
                        if let Some(Object::String(bytes, _)) = actual {
                            let decoded = if bytes.starts_with(&[0xFE, 0xFF]) {
                                utf16(&bytes[2..])
                            } else {
                                String::from_utf8_lossy(bytes).into_owned()
                            };
                            if outer_actual_depth == 0 {
                                outer_actual_text = Some(decoded);
                                outer_first_pos = None;
                            }
                            outer_actual_depth += 1;
                        } else if outer_actual_depth > 0 {
                            outer_actual_depth += 1;
                        }
                    } else if let Some(Object::String(bytes, _)) = actual {
                        let decoded = if bytes.starts_with(&[0xFE, 0xFF]) {
                            utf16(&bytes[2..])
                        } else {
                            String::from_utf8_lossy(bytes).into_owned()
                        };
                        if outer_actual_depth == 0 {
                            run_text.push_str(&decoded);
                        }
                        actual_text_depth += 1;
                    } else if actual_text_depth > 0 {
                        actual_text_depth += 1;
                    }
                }
                "EMC" => {
                    if in_text && actual_text_depth > 0 {
                        actual_text_depth -= 1;
                    } else if !in_text && outer_actual_depth > 0 {
                        outer_actual_depth -= 1;
                        if outer_actual_depth == 0
                            && let Some(text) = outer_actual_text.take()
                            && !text.is_empty()
                        {
                            let (px, py, tr, fname, fsize, falpha) = outer_first_pos
                                .take()
                                .unwrap_or((0.0, 0.0, 0, String::new(), 0.0, 1.0));
                            state.run_styles.push((text.clone(), fname, fsize, falpha));
                            state.runs.push((text, px, py, tr));
                        }
                    }
                }
                "TJ" | "Tj" => {
                    let mut shown = String::new();
                    if let Some(arg) = op.operands.first() {
                        let strings: Vec<&Object> = match arg {
                            Object::Array(items) => items.iter().collect(),
                            other => vec![other],
                        };
                        for string in strings {
                            if let Object::String(bytes, _) = string {
                                for pair in bytes.chunks(2) {
                                    if pair.len() == 2 {
                                        let cid = u16::from_be_bytes([pair[0], pair[1]]);
                                        if let Some(t) = cur_map.get(&cid) {
                                            shown.push_str(t);
                                            raw_glyph_text.push_str(t);
                                            if actual_text_depth == 0 && outer_actual_depth == 0 {
                                                run_text.push_str(t);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    state.shown_in_font.push((cur_font_name.clone(), shown));
                }
                _ => {}
            }
        }
    }

    let page_dict = pdf
        .get_object(page_id)
        .and_then(Object::as_dict)
        .expect("page dict");
    let resources = match page_dict.get(b"Resources").expect("page resources") {
        Object::Dictionary(d) => d,
        Object::Reference(id) => pdf
            .get_object(*id)
            .and_then(Object::as_dict)
            .expect("resources dict"),
        other => panic!("unexpected resources: {other:?}"),
    };
    let content = pdf.get_page_content(page_id);
    let mut state = WalkState {
        runs: Vec::new(),
        run_styles: Vec::new(),
        glyph_runs: Vec::new(),
        shown_in_font: Vec::new(),
        path_fills: 0,
        path_strokes: 0,
        path_bbox: None,
        fill_colors: Vec::new(),
        stroke_colors: Vec::new(),
    };
    walk_stream(
        &pdf,
        &content,
        resources,
        &parse_to_unicode,
        &utf16,
        GState {
            ctm: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            fill_rgb: [0, 0, 0],
            stroke_rgb: [0, 0, 0],
            fill_alpha: 1.0,
        },
        &mut state,
    );
    let WalkState {
        runs,
        run_styles,
        glyph_runs,
        shown_in_font,
        path_fills,
        path_strokes,
        path_bbox,
        fill_colors,
        stroke_colors,
    } = state;

    let embedded_fonts = pdf
        .objects
        .values()
        .filter_map(|obj| {
            let dict = obj.as_dict().ok()?;
            if dict.get(b"Type").ok()?.as_name().ok()? != b"FontDescriptor" {
                return None;
            }
            let name =
                String::from_utf8_lossy(dict.get(b"FontName").ok()?.as_name().ok()?).into_owned();
            let has_file = dict.has(b"FontFile2") || dict.has(b"FontFile3");
            Some((name, has_file))
        })
        .collect();

    let mut image_count = 0usize;
    let mut has_non_white_image = false;
    for obj in pdf.objects.values() {
        let Ok(stream) = obj.as_stream() else {
            continue;
        };
        let is_img = stream
            .dict
            .get(b"Subtype")
            .ok()
            .and_then(|v| v.as_name().ok())
            == Some(b"Image");
        if !is_img {
            continue;
        }
        image_count += 1;
        let is_rgb = stream
            .dict
            .get(b"ColorSpace")
            .ok()
            .and_then(|v| v.as_name().ok())
            == Some(b"DeviceRGB");
        if is_rgb
            && let Ok(bytes) = stream.decompressed_content()
            && bytes
                .as_chunks::<3>()
                .0
                .iter()
                .any(|px| *px != [255, 255, 255])
        {
            has_non_white_image = true;
        }
    }

    PdfTextInfo {
        runs,
        run_styles,
        glyph_runs,
        shown_in_font,
        path_fills,
        path_strokes,
        path_bbox,
        fill_colors,
        stroke_colors,
        embedded_fonts,
        image_count,
        has_non_white_image,
    }
}

struct ScopedTempDir(PathBuf);

impl ScopedTempDir {
    fn new(tag: &str) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("rp-svg-text-{tag}-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScopedTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Optional Poppler rasteriser at 96 dpi (1 pixel = 1 CSS pixel). Returns `None` (printing
/// a single skip notice) only when `pdftoppm` is absent from PATH; any invocation or decode
/// error panics.
fn rasterise_pdf_96dpi(pdf_bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    static SKIP_NOTICE: std::sync::Once = std::sync::Once::new();
    let dir = ScopedTempDir::new("ppm");
    let pdf_path = dir.path().join("page.pdf");
    let prefix = dir.path().join("img");
    std::fs::write(&pdf_path, pdf_bytes).expect("write temp PDF");
    let output = match Command::new("pdftoppm")
        .args(["-png", "-r", "96", "-f", "1", "-l", "1"])
        .arg(&pdf_path)
        .arg(&prefix)
        .output()
    {
        Ok(out) => out,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            SKIP_NOTICE.call_once(|| {
                eprintln!(
                    "note: skipping pdftoppm pixel comparison because `pdftoppm` is not on PATH"
                );
            });
            return None;
        }
        Err(e) => panic!("failed to run pdftoppm: {e}"),
    };
    assert!(
        output.status.success(),
        "pdftoppm failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let png = [
        dir.path().join("img-1.png"),
        dir.path().join("img-01.png"),
        dir.path().join("img-001.png"),
    ]
    .into_iter()
    .find(|p| p.exists())
    .expect("pdftoppm output PNG");
    Some(decode_png_rgb(&png).expect("decode pdftoppm PNG"))
}

fn decode_png_rgb(path: &Path) -> Option<(u32, u32, Vec<u8>)> {
    let bytes = std::fs::read(path).ok()?;
    let decoded = rustyprint_layout::Image::decode(&bytes).ok()?;
    let w = decoded.width;
    let h = decoded.height;
    let rgb = match decoded.data {
        rustyprint_layout::ImageData::Pixels {
            samples,
            gray: false,
            ..
        } => samples,
        rustyprint_layout::ImageData::Pixels {
            samples,
            gray: true,
            ..
        } => samples.into_iter().flat_map(|g| [g, g, g]).collect(),
        rustyprint_layout::ImageData::Jpeg { .. } => return None,
    };
    Some((w, h, rgb))
}

/// Bounding box `(min_x, min_y, max_x, max_y)` of non-white pixels (`r<240 || g<240 || b<240`).
fn ink_bbox(w: u32, h: u32, rgb: &[u8]) -> Option<(u32, u32, u32, u32)> {
    let mut min_x = u32::MAX;
    let mut min_y = u32::MAX;
    let mut max_x = 0u32;
    let mut max_y = 0u32;
    for y in 0..h {
        for x in 0..w {
            let idx = ((y * w + x) * 3) as usize;
            if rgb[idx] < 240 || rgb[idx + 1] < 240 || rgb[idx + 2] < 240 {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }
    (min_x <= max_x).then_some((min_x, min_y, max_x, max_y))
}

fn assert_subset_fonts_embedded(info: &PdfTextInfo, label: &str) {
    assert!(
        !info.embedded_fonts.is_empty(),
        "{label}: expected embedded fonts"
    );
    for (name, has_file) in &info.embedded_fonts {
        assert!(*has_file, "{label}: font {name} missing embedded FontFile");
        assert!(
            name.contains('+'),
            "{label}: font {name} is not subsetted (missing '+' prefix)"
        );
    }
}

fn assert_all_runs_visible(info: &PdfTextInfo, label: &str) {
    assert!(
        !info.runs.is_empty(),
        "{label}: expected real PDF text runs"
    );
    for (text, _, _, tr) in &info.runs {
        assert!(
            matches!(tr, 0 | 1 | 2 | 4 | 5 | 6),
            "{label}: run {text:?} has non-visible Tr {tr}"
        );
    }
}

// ---------------------------------------------------------------------------
// 1. Searchable PDF text features
// ---------------------------------------------------------------------------

#[test]
fn text_anchor_ltr_and_rtl() {
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='300' height='180'>\
        <text x='150' y='25' font-size='14' text-anchor='start'>Start</text>\
        <text x='150' y='50' font-size='14' text-anchor='middle'>Middle</text>\
        <text x='150' y='75' font-size='14' text-anchor='end'>End</text>\
        <text x='150' y='110' font-size='14' direction='rtl' text-anchor='start'>مرحبا</text>\
        <text x='150' y='135' font-size='14' direction='rtl' text-anchor='middle'>مرحبا</text>\
        <text x='150' y='160' font-size='14' direction='rtl' text-anchor='end'>مرحبا</text>\
    </svg>";

    for (mode, output) in [
        ("file", render_file(svg, &RenderOptions::default())),
        ("inline", render_inline(svg, &RenderOptions::default())),
    ] {
        assert!(output.warnings.is_empty(), "{mode}: {:?}", output.warnings);
        assert_eq!(image_count(&output.pdf), 0, "{mode}: no raster images");
        let info = inspect_pdf_text(&output.pdf);
        assert_eq!(info.path_fills, 0, "{mode}: text must not be outlined");
        assert_all_runs_visible(&info, mode);
        assert_subset_fonts_embedded(&info, mode);
        assert_eq!(info.runs.len(), 6, "{mode}: runs = {:?}", info.runs);
        assert_eq!(info.runs[0].0, "Start", "{mode}");
        assert_eq!(info.runs[1].0, "Middle", "{mode}");
        assert_eq!(info.runs[2].0, "End", "{mode}");

        // LTR: start.x > middle.x > end.x (start begins at 150, end finishes at 150).
        let ltr_start_x = info.runs[0].1;
        let ltr_mid_x = info.runs[1].1;
        let ltr_end_x = info.runs[2].1;
        assert!(
            ltr_start_x > ltr_mid_x && ltr_mid_x > ltr_end_x,
            "{mode}: LTR anchor x order wrong: start={ltr_start_x}, mid={ltr_mid_x}, end={ltr_end_x}"
        );

        // RTL: start is right-aligned (visual left x < 150), end is left-aligned (visual left x == 150).
        let rtl_start_x = info.runs[3].1;
        let rtl_mid_x = info.runs[4].1;
        let rtl_end_x = info.runs[5].1;
        assert!(
            rtl_start_x < rtl_mid_x && rtl_mid_x < rtl_end_x,
            "{mode}: RTL anchor x order wrong: start={rtl_start_x}, mid={rtl_mid_x}, end={rtl_end_x}"
        );
        assert!(
            (rtl_end_x - ltr_start_x).abs() < 0.5,
            "{mode}: RTL text-anchor=end ({rtl_end_x}) should match LTR text-anchor=start ({ltr_start_x})"
        );
    }

    // Inline <svg> inside <div dir='rtl'> inherits host RTL direction for text-anchor.
    let rtl_host = "<!DOCTYPE html><meta charset='utf-8'><body><div dir='rtl'>\
        <svg xmlns='http://www.w3.org/2000/svg' width='220' height='70'>\
            <text x='110' y='25' font-size='16' text-anchor='start'>مرحبا</text>\
            <text x='110' y='55' font-size='16' text-anchor='end'>مرحبا</text>\
        </svg></div></body>";
    let out_host = render(rtl_host, &RenderOptions::default()).expect("renders");
    assert!(out_host.warnings.is_empty(), "{:?}", out_host.warnings);
    let info_host = inspect_pdf_text(&out_host.pdf);
    assert_eq!(info_host.path_fills, 0);
    assert_eq!(info_host.runs.len(), 2);
    assert!(
        info_host.runs[0].1 < info_host.runs[1].1 - 10.0,
        "RTL host inline SVG should inherit direction=rtl: start_x={} vs end_x={}",
        info_host.runs[0].1,
        info_host.runs[1].1
    );
}

#[test]
fn all_seven_dominant_baselines_match_outlines() {
    let baselines = [
        "auto",
        "alphabetic",
        "middle",
        "central",
        "hanging",
        "text-before-edge",
        "text-after-edge",
    ];
    let mut ys_by_mode: HashMap<(&str, &str), f32> = HashMap::new();
    let mut outline_y_by_baseline: HashMap<&str, (f32, f32)> = HashMap::new();

    for baseline in baselines {
        let real_svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='60'>\
                <text x='10' y='30' font-size='20' dominant-baseline='{baseline}' fill='#000000'>Hg</text>\
             </svg>"
        );
        for (mode, out_real) in [
            ("file", render_file(&real_svg, &RenderOptions::default())),
            (
                "inline",
                render_inline(&real_svg, &RenderOptions::default()),
            ),
        ] {
            assert!(
                out_real.warnings.is_empty(),
                "{baseline}/{mode}: {:?}",
                out_real.warnings
            );
            assert_eq!(image_count(&out_real.pdf), 0, "{baseline}/{mode}");
            let info = inspect_pdf_text(&out_real.pdf);
            assert_eq!(
                info.path_fills, 0,
                "{baseline}/{mode}: must not be outlined"
            );
            assert_all_runs_visible(&info, baseline);
            assert_subset_fonts_embedded(&info, baseline);
            assert_eq!(info.runs[0].0, "Hg", "{baseline}/{mode}");
            ys_by_mode.insert((baseline, mode), info.runs[0].2);
        }

        // Compare one ascent-sensitive (`hanging`) and one descent-sensitive (`text-after-edge`)
        // baseline against the outlined route in process, plus a tight-page optional raster check.
        if matches!(baseline, "hanging" | "text-after-edge") {
            let page = |body: &str| {
                format!(
                    "<!DOCTYPE html><meta charset='utf-8'>\
                     <style>@page{{size:100px 60px;margin:0}}body{{margin:0}}</style>{body}"
                )
            };
            let outline_svg = format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='60'>\
                    <text x='10' y='30' font-size='20' dominant-baseline='{baseline}' fill='#000000' stroke='#000000' stroke-width='0.01'>Hg</text>\
                 </svg>"
            );
            let out_real = render(&page(&real_svg), &RenderOptions::default()).expect("real");
            let out_outline =
                render(&page(&outline_svg), &RenderOptions::default()).expect("outline");
            let real_info = inspect_pdf_text(&out_real.pdf);
            let out_info = inspect_pdf_text(&out_outline.pdf);
            let real_y = real_info.runs[0].2;
            let bbox = out_info
                .path_bbox
                .expect("outlined baseline control has path bbox");
            assert!(
                real_y > bbox.1 && real_y < bbox.3,
                "{baseline}: real text baseline y={real_y} should lie inside outline y-span [{}, {}]",
                bbox.1,
                bbox.3
            );
            outline_y_by_baseline.insert(baseline, (bbox.1, bbox.3));

            if let (Some((w1, h1, rgb1)), Some((w2, h2, rgb2))) = (
                rasterise_pdf_96dpi(&out_real.pdf),
                rasterise_pdf_96dpi(&out_outline.pdf),
            ) {
                let b1 = ink_bbox(w1, h1, &rgb1).expect("real text has ink");
                let b2 = ink_bbox(w2, h2, &rgb2).expect("outline text has ink");
                assert!(
                    b1.1.abs_diff(b2.1) <= 2 && b1.3.abs_diff(b2.3) <= 2,
                    "{baseline}: real bbox {b1:?} vs outline bbox {b2:?}"
                );
            }
        }
    }

    // Verify outline-route vertical ordering agrees with real-text ordering (PDF y increases upward).
    let (hang_y0, _) = outline_y_by_baseline["hanging"];
    let (after_y0, _) = outline_y_by_baseline["text-after-edge"];
    assert!(
        after_y0 > hang_y0 + 10.0,
        "text-after-edge outline ({after_y0}) must sit well above hanging outline ({hang_y0})"
    );

    // Verify file and inline produce the same baseline shift and every non-auto baseline
    // moves in the right direction relative to `alphabetic`.
    for mode in ["file", "inline"] {
        let y_alpha = ys_by_mode[&("alphabetic", mode)];
        let y_auto = ys_by_mode[&("auto", mode)];
        let y_mid = ys_by_mode[&("middle", mode)];
        let y_central = ys_by_mode[&("central", mode)];
        let y_hanging = ys_by_mode[&("hanging", mode)];
        let y_before = ys_by_mode[&("text-before-edge", mode)];
        let y_after = ys_by_mode[&("text-after-edge", mode)];
        assert!((y_auto - y_alpha).abs() < 0.1, "{mode}: auto vs alphabetic");
        assert!(
            y_after > y_alpha + 2.0,
            "{mode}: text-after-edge ({y_after}) must sit above alphabetic ({y_alpha})"
        );
        assert!(
            y_mid < y_alpha - 2.0,
            "{mode}: middle ({y_mid}) must sit below alphabetic ({y_alpha})"
        );
        assert!(
            y_central < y_mid - 1.0,
            "{mode}: central ({y_central}) must sit below middle ({y_mid})"
        );
        assert!(
            y_hanging < y_central - 2.0,
            "{mode}: hanging ({y_hanging}) must sit below central ({y_central})"
        );
        assert!(
            y_before < y_hanging - 1.0,
            "{mode}: text-before-edge ({y_before}) must sit below hanging ({y_hanging})"
        );
    }
    for baseline in baselines {
        let yf = ys_by_mode[&(baseline, "file")];
        let yi = ys_by_mode[&(baseline, "inline")];
        assert!(
            (yf - yi).abs() < 0.25,
            "{baseline}: file y ({yf}) vs inline y ({yi}) diverged"
        );
    }
}

#[test]
fn tspan_single_valued_x_y_dx_dy_and_mid_run_font_change() {
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='260' height='100'>\
        <text x='10' y='25' font-size='14'>Alpha <tspan x='10' dy='20'>Beta</tspan></text>\
        <text x='10' y='70' font-size='14' font-family='serif'>Left<tspan dx='12' dy='4' font-family='monospace' font-weight='700'>Right</tspan></text>\
    </svg>";

    for (mode, output) in [
        ("file", render_file(svg, &RenderOptions::default())),
        ("inline", render_inline(svg, &RenderOptions::default())),
    ] {
        assert!(output.warnings.is_empty(), "{mode}: {:?}", output.warnings);
        assert_eq!(image_count(&output.pdf), 0, "{mode}");
        let info = inspect_pdf_text(&output.pdf);
        assert_eq!(
            info.path_fills, 0,
            "{mode}: tspan with single-valued dx/dy must be real text, not outlined"
        );
        assert_all_runs_visible(&info, mode);
        assert_subset_fonts_embedded(&info, mode);
        let joined: String = info.runs.iter().map(|(t, ..)| t.as_str()).collect();
        assert_eq!(
            joined, "Alpha BetaLeftRight",
            "{mode}: runs = {:?}",
            info.runs
        );
        // Both NotoSerif and NotoSansMono-Bold must be embedded.
        assert!(
            info.embedded_fonts
                .iter()
                .any(|(n, _)| n.contains("NotoSerif")),
            "{mode}: {:?}",
            info.embedded_fonts
        );
        assert!(
            info.embedded_fonts
                .iter()
                .any(|(n, _)| n.contains("NotoSansMono-Bold")),
            "{mode}: {:?}",
            info.embedded_fonts
        );
    }
}

#[test]
fn transforms_rotation_and_nested_transforms() {
    let make_svg = |extra_attrs: &str| {
        format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='240' height='200'>\
        <text transform='rotate(-90 30 120)' x='30' y='120' font-size='14'{extra_attrs}>AxisLabel</text>\
        <text transform='rotate(30 120 60)' x='120' y='60' font-size='14'{extra_attrs}>Angled</text>\
        <g transform='translate(20 130)'>\
          <g transform='rotate(10) scale(1.2 0.9) skewX(8)'>\
            <text x='10' y='20' font-size='14'{extra_attrs}>Nested</text>\
          </g>\
        </g>\
    </svg>"
        )
    };
    let svg = make_svg("");
    let outlined_ref_svg = make_svg(" stroke='black' stroke-width='0.2'");

    // Expected PDF linear matrices [a, b, c, d] = [a_s, -b_s, -c_s, d_s] (y-down SVG to y-up PDF):
    // 1. rotate(-90): a_s = 0, b_s = -1, c_s = 1, d_s = 0 -> [0, 1, -1, 0]
    let expected_axis = [0.0_f32, 1.0, -1.0, 0.0];
    // 2. rotate(30): a_s = cos 30, b_s = sin 30, c_s = -sin 30, d_s = cos 30
    let (s30, c30) = (30.0_f32.to_radians().sin(), 30.0_f32.to_radians().cos());
    let expected_angled = [c30, -s30, s30, c30];
    // 3. rotate(10) * scale(1.2, 0.9) * skewX(8)
    let (s10, c10) = (10.0_f32.to_radians().sin(), 10.0_f32.to_radians().cos());
    let t8 = 8.0_f32.to_radians().tan();
    let a_n = c10 * 1.2;
    let b_n = s10 * 1.2;
    let c_n = c10 * 1.2 * t8 - s10 * 0.9;
    let d_n = s10 * 1.2 * t8 + c10 * 0.9;
    let expected_nested = [a_n, -b_n, -c_n, d_n];

    let assert_linear = |mode: &str, label: &str, got: [f32; 6], want: [f32; 4]| {
        for (idx, (g, w)) in got[..4].iter().zip(want.iter()).enumerate() {
            assert!(
                (g - w).abs() < 0.01,
                "{mode}: {label} transform component {idx} = {g:.4}, want {w:.4} (full matrix {got:?})"
            );
        }
    };

    for (mode, output, ref_output) in [
        (
            "file",
            render_file(&svg, &RenderOptions::default()),
            render_file(&outlined_ref_svg, &RenderOptions::default()),
        ),
        (
            "inline",
            render_inline(&svg, &RenderOptions::default()),
            render_inline(&outlined_ref_svg, &RenderOptions::default()),
        ),
    ] {
        assert!(output.warnings.is_empty(), "{mode}: {:?}", output.warnings);
        assert!(
            ref_output.warnings.is_empty(),
            "{mode} ref: {:?}",
            ref_output.warnings
        );
        assert_eq!(image_count(&output.pdf), 0, "{mode}");
        let info = inspect_pdf_text(&output.pdf);
        assert_eq!(
            info.path_fills, 0,
            "{mode}: rotated/transformed text must not be outlined"
        );
        assert_all_runs_visible(&info, mode);
        assert_subset_fonts_embedded(&info, mode);
        let labels: Vec<&str> = info.runs.iter().map(|(t, ..)| t.as_str()).collect();
        assert_eq!(labels, vec!["AxisLabel", "Angled", "Nested"], "{mode}");

        assert_eq!(info.glyph_runs.len(), 3, "{mode}: {:?}", info.glyph_runs);
        assert_linear(mode, "AxisLabel", info.glyph_runs[0].1, expected_axis);
        assert_linear(mode, "Angled", info.glyph_runs[1].1, expected_angled);
        assert_linear(mode, "Nested", info.glyph_runs[2].1, expected_nested);
        // Nested text sits in the lower-left area (below Angled in SVG, so lower PDF y).
        assert!(
            info.glyph_runs[2].1[5] < info.glyph_runs[1].1[5] - 40.0,
            "{mode}: Nested should be translated below Angled: {:?}",
            info.glyph_runs
        );

        // Verify the outlined reference uses the outline path and encloses the real-text origins.
        let ref_info = inspect_pdf_text(&ref_output.pdf);
        assert!(
            ref_info.runs.is_empty() && ref_info.path_fills > 0,
            "{mode}: reference should be outlined"
        );
        let ref_box = ref_info
            .path_bbox
            .expect("outlined reference has path bbox");
        for (label, (_, mat)) in ["AxisLabel", "Angled", "Nested"]
            .into_iter()
            .zip(&info.glyph_runs)
        {
            assert!(
                mat[4] >= ref_box.0 - 4.0
                    && mat[4] <= ref_box.2 + 4.0
                    && mat[5] >= ref_box.1 - 4.0
                    && mat[5] <= ref_box.3 + 4.0,
                "{mode}: {label} origin ({}, {}) outside outlined bounds {ref_box:?}",
                mat[4],
                mat[5]
            );
        }
    }
}

#[test]
fn whitespace_default_and_xml_space_preserve() {
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='260' height='80'>\
        <text x='10' y='25' font-size='14'>   one   \n\t  two   </text>\
        <text x='10' y='55' font-size='14' xml:space='preserve'>a   b\tc</text>\
    </svg>";

    for (mode, output) in [
        ("file", render_file(svg, &RenderOptions::default())),
        ("inline", render_inline(svg, &RenderOptions::default())),
    ] {
        assert!(output.warnings.is_empty(), "{mode}: {:?}", output.warnings);
        assert_eq!(image_count(&output.pdf), 0, "{mode}");
        let info = inspect_pdf_text(&output.pdf);
        assert_eq!(info.path_fills, 0, "{mode}");
        assert_all_runs_visible(&info, mode);
        assert_eq!(info.runs.len(), 2, "{mode}: {:?}", info.runs);
        assert_eq!(info.runs[0].0, "one two", "{mode}");
        assert_eq!(info.runs[1].0, "a   b c", "{mode}");
    }

    // Pretty-printed XML indentation inside `<text>` collapses before glyph budgeting.
    let pad = " ".repeat(400);
    let indented = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='40'>\
            <text x='10' y='25' font-size='16'>{pad}Hello{pad}</text>\
        </svg>"
    );
    let mut opts5 = RenderOptions::default();
    opts5.limits.max_svg_glyphs = 5;
    let out_indented = render_file(&indented, &opts5);
    assert!(
        out_indented.warnings.is_empty(),
        "indented 5-glyph text must fit in max_svg_glyphs=5: {:?}",
        out_indented.warnings
    );
    assert_eq!(inspect_pdf_text(&out_indented.pdf).runs[0].0, "Hello");
}

#[test]
fn rtl_and_non_latin_script_fallback() {
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='260' height='100'>\
        <text x='240' y='35' font-size='16' direction='rtl' text-anchor='start'>مرحبا بالعالم</text>\
        <text x='10' y='75' font-size='16'>简体中文测试</text>\
    </svg>";

    for (mode, output) in [
        ("file", render_file(svg, &RenderOptions::default())),
        ("data", render_data(svg, &RenderOptions::default())),
        ("inline", render_inline(svg, &RenderOptions::default())),
    ] {
        assert!(output.warnings.is_empty(), "{mode}: {:?}", output.warnings);
        assert_eq!(image_count(&output.pdf), 0, "{mode}");
        let info = inspect_pdf_text(&output.pdf);
        assert_eq!(
            info.path_fills, 0,
            "{mode}: Arabic and CJK fallback text must be real text, not outlined"
        );
        assert_all_runs_visible(&info, mode);
        assert_subset_fonts_embedded(&info, mode);
        assert!(
            info.embedded_fonts
                .iter()
                .any(|(n, _)| n.contains("Arabic")),
            "{mode}: expected Arabic bundled font, got {:?}",
            info.embedded_fonts
        );
        #[cfg(feature = "cjk")]
        assert!(
            info.embedded_fonts
                .iter()
                .any(|(n, _)| n.contains("NotoSansSC")),
            "{mode}: expected NotoSansSC bundled font, got {:?}",
            info.embedded_fonts
        );
        let joined: String = info.runs.iter().map(|(t, ..)| t.as_str()).collect();
        assert!(
            joined.contains('م') && joined.contains('ع') && joined.contains("简体中文测试"),
            "{mode}: expected Arabic and CJK codepoints in PDF runs, got {joined:?}"
        );
    }
}

#[test]
fn mixed_direction_and_unicode_bidi_on_spans() {
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='300' height='130'>\
        <text x='10' y='30' font-size='16'>Hello مرحبا world</text>\
        <text x='280' y='65' font-size='16' direction='rtl' text-anchor='start'>مرحبا <tspan font-weight='700'>ABC</tspan> عالم</text>\
        <text x='10' y='100' font-size='16'>Pre <tspan direction='rtl' unicode-bidi='bidi-override'>ABC</tspan> Post</text>\
    </svg>";

    for (mode, output) in [
        ("file", render_file(svg, &RenderOptions::default())),
        ("inline", render_inline(svg, &RenderOptions::default())),
    ] {
        assert!(output.warnings.is_empty(), "{mode}: {:?}", output.warnings);
        assert_eq!(image_count(&output.pdf), 0, "{mode}");
        let info = inspect_pdf_text(&output.pdf);
        assert_eq!(
            info.path_fills, 0,
            "{mode}: mixed/bidi text must be real text"
        );
        assert_all_runs_visible(&info, mode);
        assert_subset_fonts_embedded(&info, mode);

        // Verify all three lines are present and bidi-override extracts the logical string
        // "Pre ABC Post" while its underlying glyph run is shaped visually reversed ("CBA").
        let joined: String = info.runs.iter().map(|(t, ..)| t.as_str()).collect();
        assert!(
            joined.contains("Hello") && joined.contains("world") && joined.contains("ABC"),
            "{mode}: missing expected mixed-direction runs: {:?}",
            info.runs
        );
        assert!(
            info.runs.iter().any(|(t, ..)| t == "Pre ABC Post"),
            "{mode}: expected logical 'Pre ABC Post' in extracted runs, got {:?}",
            info.runs
        );
        assert!(
            info.glyph_runs.iter().any(|(t, _)| t == "CBA"),
            "{mode}: expected bidi-override RTL 'ABC' to shape visually as 'CBA', glyph_runs = {:?}",
            info.glyph_runs
        );
    }

    // Inline <svg> inherits host `dir="rtl"` from an HTML ancestor.
    let host_rtl = "<!DOCTYPE html><meta charset='utf-8'><body dir='rtl'>\
        <svg width='260' height='50'>\
          <text x='240' y='30' font-size='16' text-anchor='start'>مرحبا ABC عالم</text>\
        </svg></body>";
    let output = render(host_rtl, &RenderOptions::default()).expect("renders");
    assert!(output.warnings.is_empty(), "{:?}", output.warnings);
    let info = inspect_pdf_text(&output.pdf);
    assert_eq!(info.path_fills, 0);
    // Right-aligned at x=240: first logical run ("مرحبا") is to the RIGHT of "ABC" which is to the RIGHT of "عالم".
    let first_x = info.runs.first().map(|r| r.1).unwrap_or(0.0);
    let last_x = info.runs.last().map(|r| r.1).unwrap_or(0.0);
    assert!(
        first_x > last_x,
        "host dir=rtl should order RTL chunk visually right-to-left: runs = {:?}",
        info.runs
    );
}

#[test]
fn text_cloned_by_use_under_differing_directions_and_id_selector() {
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='260' height='100'>\
        <style>[id] { fill: #0000cc; }</style>\
        <defs><text id='lbl' x='130' y='30' font-size='16' text-anchor='start'>مرحبا</text></defs>\
        <g direction='ltr'><use href='#lbl'/></g>\
        <g direction='rtl' transform='translate(0 40)'><use href='#lbl'/></g>\
    </svg>";

    for (mode, output) in [
        ("file", render_file(svg, &RenderOptions::default())),
        ("inline", render_inline(svg, &RenderOptions::default())),
    ] {
        assert!(output.warnings.is_empty(), "{mode}: {:?}", output.warnings);
        assert_eq!(image_count(&output.pdf), 0, "{mode}");
        let info = inspect_pdf_text(&output.pdf);
        assert_eq!(info.path_fills, 0, "{mode}");
        assert_eq!(info.runs.len(), 2, "{mode}: runs = {:?}", info.runs);
        // First <use> has direction=ltr -> text-anchor=start puts visual left at x=130.
        // Second <use> has direction=rtl -> text-anchor=start puts visual right at x=130 (left < 130).
        let ltr_x = info.runs[0].1;
        let rtl_x = info.runs[1].1;
        assert!(
            ltr_x > rtl_x + 10.0,
            "{mode}: <use> under ltr ({ltr_x}) vs rtl ({rtl_x}) must honour each ancestor's direction"
        );
    }
}

#[test]
fn searchable_text_three_embed_forms() {
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='400' height='260'>\
        <text x='10' y='20' font-size='12' text-anchor='start' dominant-baseline='auto'>AutoStart</text>\
        <text x='200' y='45' font-size='16' font-weight='700' text-anchor='middle' dominant-baseline='alphabetic'>AlphaMid</text>\
        <text x='390' y='70' font-size='14' text-anchor='end' dominant-baseline='middle'>MiddleEnd</text>\
        <text x='10' y='100' font-size='14' dominant-baseline='central'>Central</text>\
        <text x='10' y='130' font-size='14' dominant-baseline='hanging'>Hanging</text>\
        <text x='10' y='160' font-size='14' dominant-baseline='text-before-edge'>BeforeEdge</text>\
        <text x='10' y='195' font-size='14' dominant-baseline='text-after-edge'>AfterEdge</text>\
        <text transform='rotate(-90 360 220)' x='360' y='220' font-size='12' font-style='italic'>Rotated</text>\
    </svg>";

    let expected = vec![
        "AutoStart",
        "AlphaMid",
        "MiddleEnd",
        "Central",
        "Hanging",
        "BeforeEdge",
        "AfterEdge",
        "Rotated",
    ];
    for (mode, output) in [
        ("file", render_file(svg, &RenderOptions::default())),
        ("data", render_data(svg, &RenderOptions::default())),
        ("inline", render_inline(svg, &RenderOptions::default())),
    ] {
        assert!(output.warnings.is_empty(), "{mode}: {:?}", output.warnings);
        assert_eq!(image_count(&output.pdf), 0, "{mode}");
        let info = inspect_pdf_text(&output.pdf);
        assert_eq!(info.path_fills, 0, "{mode}: labels must all be real text");
        assert_all_runs_visible(&info, mode);
        assert_subset_fonts_embedded(&info, mode);
        let got: Vec<&str> = info.runs.iter().map(|(t, ..)| t.as_str()).collect();
        assert_eq!(got, expected, "{mode}");
    }
}

// ---------------------------------------------------------------------------
// 2. Outlined and fallback text features, unicode-range, negative startOffset
// ---------------------------------------------------------------------------

#[test]
fn outlined_and_fallback_text_features_draw_visibly_in_right_place() {
    let page = |body: &str| {
        format!(
            "<!DOCTYPE html><meta charset='utf-8'>\
             <style>@page{{size:180px 90px;margin:0}}body{{margin:0}}</style>\
             <svg xmlns='http://www.w3.org/2000/svg' width='180' height='90'>{body}</svg>"
        )
    };
    let inspect = |name: &str, body: &str| -> PdfTextInfo {
        let out = render(&page(body), &RenderOptions::default()).expect("renders");
        assert!(out.warnings.is_empty(), "{name}: {:?}", out.warnings);
        inspect_pdf_text(&out.pdf)
    };

    // Baseline unspaced outlined `Hi` and `A B` controls for coordinate/span comparisons.
    let ctrl_hi = inspect(
        "control-hi",
        "<text x='10' y='35' font-size='22' fill='#000' stroke='#000' stroke-width='0.01'>Hi</text>",
    );
    let ctrl_box = ctrl_hi.path_bbox.expect("control Hi bbox");
    let ctrl_w = ctrl_box.2 - ctrl_box.0;
    let ctrl_ab = inspect(
        "control-ab",
        "<text x='10' y='35' font-size='22' fill='#000' stroke='#000' stroke-width='0.01'>A B</text>",
    );
    let ctrl_ab_box = ctrl_ab.path_bbox.expect("control A B bbox");
    let ctrl_ab_w = ctrl_ab_box.2 - ctrl_ab_box.0;

    // 1. Stroked text: filled + stroked in red at the control location.
    let stroked = inspect(
        "stroked",
        "<text x='10' y='35' font-size='22' fill='#000' stroke='#cc0000' stroke-width='1'>Hi</text>",
    );
    assert!(stroked.path_fills > 0 && stroked.path_strokes > 0);
    assert!(
        stroked
            .stroke_colors
            .iter()
            .any(|c| c[0] > 180 && c[1] < 30 && c[2] < 30),
        "stroked text missing red stroke: {:?}",
        stroked.stroke_colors
    );
    let sbox = stroked.path_bbox.expect("stroked bbox");
    assert!(
        (sbox.0 - ctrl_box.0).abs() < 3.0 && (sbox.2 - ctrl_box.2).abs() < 3.0,
        "stroked bbox {sbox:?} vs control {ctrl_box:?}"
    );

    // 2. Per-glyph rotate: outlines drawn and vertical span grows relative to upright text.
    let rotated = inspect(
        "per-glyph rotate",
        "<text x='10' y='35' font-size='22' rotate='25 -25'>Hi</text>",
    );
    assert!(rotated.runs.is_empty() && rotated.path_fills > 0);
    let rbox = rotated.path_bbox.expect("rotated bbox");
    assert!(
        (rbox.3 - rbox.1) > (ctrl_box.3 - ctrl_box.1) + 0.5 || (rbox.2 - ctrl_box.2).abs() > 1.0,
        "per-glyph rotate {rbox:?} should differ from upright control {ctrl_box:?}"
    );

    // 3. Multi-valued `x`: second glyph jumps to x=45, widening the box well beyond control.
    let multi_x = inspect(
        "multi-valued x",
        "<text x='10 45' y='35' font-size='22'>Hi</text>",
    );
    assert!(multi_x.runs.is_empty() && multi_x.path_fills > 0);
    let mx_box = multi_x.path_bbox.expect("multi-x bbox");
    assert!(
        mx_box.2 > ctrl_box.2 + 10.0,
        "multi-valued x {mx_box:?} must extend right of control {ctrl_box:?}"
    );

    // 4. Multi-valued `dx`: second glyph shifts right by 15 CSS px (~11.25 pt).
    let multi_dx = inspect(
        "multi-valued dx",
        "<text x='10' y='35' dx='0 15' font-size='22'>Hi</text>",
    );
    assert!(multi_dx.runs.is_empty() && multi_dx.path_fills > 0);
    let mdx_box = multi_dx.path_bbox.expect("multi-dx bbox");
    assert!(
        (mdx_box.2 - mdx_box.0) > ctrl_w + 8.0,
        "multi-valued dx width {} vs control {ctrl_w}",
        mdx_box.2 - mdx_box.0
    );

    // 5. letter-spacing: expands horizontal span beyond control.
    let letter_sp = inspect(
        "letter-spacing",
        "<text x='10' y='35' font-size='22' letter-spacing='6'>Hi</text>",
    );
    assert!(letter_sp.runs.is_empty() && letter_sp.path_fills > 0);
    let ls_box = letter_sp.path_bbox.expect("letter-spacing bbox");
    assert!(
        (ls_box.2 - ls_box.0) > ctrl_w + 3.0,
        "letter-spacing width {} vs control {ctrl_w}",
        ls_box.2 - ls_box.0
    );

    // 6. word-spacing: expands horizontal span of "A B" beyond unspaced control.
    let word_sp = inspect(
        "word-spacing",
        "<text x='10' y='35' font-size='22' word-spacing='14'>A B</text>",
    );
    assert!(word_sp.runs.is_empty() && word_sp.path_fills > 0);
    let ws_box = word_sp.path_bbox.expect("word-spacing bbox");
    assert!(
        (ws_box.2 - ws_box.0) > ctrl_ab_w + 8.0,
        "word-spacing width {} vs control {ctrl_ab_w}",
        ws_box.2 - ws_box.0
    );

    // 7. text-decoration='underline': adds underline geometry below the baseline.
    let deco = inspect(
        "text-decoration",
        "<text x='10' y='35' font-size='22' text-decoration='underline'>Hi</text>",
    );
    assert!(deco.runs.is_empty() && deco.path_fills > 0);
    let dbox = deco.path_bbox.expect("underline bbox");
    assert!(
        dbox.1 < ctrl_box.1 - 0.5,
        "underline bottom {} should sit below un-underlined control {}",
        dbox.1,
        ctrl_box.1
    );

    // 8. textLength='90': stretches text span close to 90 CSS px (67.5 pt).
    let tlen = inspect(
        "textLength",
        "<text x='10' y='35' font-size='22' textLength='90'>Hi</text>",
    );
    assert!(tlen.runs.is_empty() && tlen.path_fills > 0);
    let tl_box = tlen.path_bbox.expect("textLength bbox");
    assert!(
        (tl_box.2 - tl_box.0) > ctrl_w + 30.0,
        "textLength width {} should stretch far past control {ctrl_w}",
        tl_box.2 - tl_box.0
    );

    // 9. textPath along horizontal path + narrow declared-font textPath near end of path.
    let tp = inspect(
        "textPath",
        "<defs><path id='p' d='M 10 35 L 120 35'/></defs>\
         <text font-size='22'><textPath href='#p'>Hi</textPath></text>",
    );
    assert!(tp.runs.is_empty() && tp.path_fills > 0);
    let tp_box = tp.path_bbox.expect("textPath bbox");
    assert!(
        (tp_box.0 - ctrl_box.0).abs() < 4.0,
        "textPath x0 {} should align near start of path {}",
        tp_box.0,
        ctrl_box.0
    );

    let noto_reg_uri = data_uri("font/ttf", NOTO_SANS_REGULAR_TTF);
    let narrow_tp = inspect(
        "narrow-declared-textPath",
        &format!(
            "<style>@font-face {{ font-family: 'DeclSans'; src: url('{noto_reg_uri}'); }}</style>\
             <defs><path id='p' d='M 10,50 L 110,50'/></defs>\
             <text font-family='DeclSans' font-size='20' fill='#112233'>\
               <textPath href='#p' startOffset='80'>iiii</textPath>\
             </text>"
        ),
    );
    assert!(narrow_tp.path_fills > 0);
    let ntp_box = narrow_tp.path_bbox.expect("narrow textPath bbox");
    // startOffset=80 along x=10..110 puts glyphs near x=90 CSS px (~67.5 pt).
    assert!(
        ntp_box.0 > 60.0 && ntp_box.0 < 78.0,
        "narrow textPath startOffset=80 expected near x≈67.5pt, got {ntp_box:?}"
    );

    // 10. vertical writing-mode: taller than wide.
    let vert = inspect(
        "vertical writing-mode",
        "<text x='40' y='15' font-size='18' writing-mode='vertical-rl'>Hi</text>",
    );
    assert!(vert.runs.is_empty() && vert.path_fills > 0);
    let vbox = vert.path_bbox.expect("vertical bbox");
    assert!(
        (vbox.3 - vbox.1) > (vbox.2 - vbox.0),
        "vertical-rl text should be taller than wide, got {vbox:?}"
    );

    // 12. Multi-valued `y` and `dy`: the second glyph drops 15 CSS px (11.25 pt) below the
    // first, so the outline reaches well below the control's bottom.
    for (name, attrs) in [
        ("multi-valued y", "x='10' y='35 50'"),
        ("multi-valued dy", "x='10' y='35' dy='0 15'"),
    ] {
        let shifted = inspect(name, &format!("<text {attrs} font-size='22'>Hi</text>"));
        assert!(
            shifted.runs.is_empty() && shifted.path_fills > 0,
            "{name}: outlined"
        );
        let b = shifted.path_bbox.expect("shifted bbox");
        assert!(
            b.1 < ctrl_box.1 - 9.0 && (b.0 - ctrl_box.0).abs() < 1.0,
            "{name}: {b:?} should drop below the control {ctrl_box:?}"
        );
    }

    // 13. `baseline-shift` on a tspan: the `i` rises 12 CSS px (9 pt) above the control.
    let shift = inspect(
        "baseline-shift",
        "<text x='10' y='35' font-size='22'>H<tspan baseline-shift='12'>i</tspan></text>",
    );
    assert!(
        shift.runs.is_empty() && shift.path_fills > 0,
        "baseline-shift: outlined"
    );
    let bs_box = shift.path_bbox.expect("baseline-shift bbox");
    assert!(
        bs_box.3 > ctrl_box.3 + 6.0 && (bs_box.1 - ctrl_box.1).abs() < 1.0,
        "baseline-shift {bs_box:?} should rise above the control {ctrl_box:?}"
    );

    // 14. `font-variant: small-caps`: lower-case `hx` becomes small capitals, which stand lower
    // than the ascender of `h`, against an outlined control of the same letters.
    let ctrl_hx = inspect(
        "control-hx",
        "<text x='10' y='35' font-size='22' fill='#000' stroke='#000' stroke-width='0.01'>hx</text>",
    );
    let hx_box = ctrl_hx.path_bbox.expect("control hx bbox");
    let caps = inspect(
        "small-caps",
        "<text x='10' y='35' font-size='22' font-variant='small-caps'>hx</text>",
    );
    assert!(
        caps.runs.is_empty() && caps.path_fills > 0,
        "small-caps: outlined"
    );
    let caps_box = caps.path_bbox.expect("small-caps bbox");
    assert!(
        caps_box.3 < hx_box.3 - 2.0 && (caps_box.1 - hx_box.1).abs() < 1.0,
        "small-caps {caps_box:?} should stand lower than the ascender in {hx_box:?}"
    );

    // 15. `font-kerning: none` (a CSS property, given in `style`): `AV` loses its kerning
    // pair and is wider than the kerned outlined control.
    let kerned = inspect(
        "control-kerned",
        "<text x='10' y='60' font-size='40' fill='#000' stroke='#000' stroke-width='0.01'>AV</text>",
    );
    let unkerned = inspect(
        "font-kerning none",
        "<text x='10' y='60' font-size='40' style='font-kerning: none'>AV</text>",
    );
    assert!(
        unkerned.runs.is_empty() && unkerned.path_fills > 0,
        "font-kerning: outlined"
    );
    let (k, u) = (
        kerned.path_bbox.expect("kerned bbox"),
        unkerned.path_bbox.expect("unkerned bbox"),
    );
    assert!(
        (u.2 - u.0) > (k.2 - k.0) + 1.0 && (u.0 - k.0).abs() < 0.5,
        "unkerned AV {u:?} should be wider than kerned AV {k:?}"
    );

    // 11. gradient fill on text: falls back to a non-white raster image.
    let grad = inspect(
        "gradient fill",
        "<defs><linearGradient id='g'><stop offset='0' stop-color='#f00'/><stop offset='1' stop-color='#00f'/></linearGradient></defs>\
         <text x='10' y='35' font-size='22' fill='url(#g)'>Hi</text>",
    );
    assert!(
        grad.image_count >= 1 && grad.has_non_white_image,
        "gradient-filled text must emit a non-white fallback image (count={})",
        grad.image_count
    );
}

#[test]
fn unicode_range_applies_to_outlined_and_pixel_fallback_text() {
    let simple_uri = data_uri("font/ttf", SIMPLE_TTF);
    let narrow_uri = data_uri("font/ttf", NARROW_TTF);
    let split_style = format!(
        "<style>\
            @font-face {{ font-family: 'Split'; src: url('{simple_uri}') format('truetype'); unicode-range: U+0041; }}\
            @font-face {{ font-family: 'Split'; src: url('{narrow_uri}') format('truetype'); unicode-range: U+0042; }}\
         </style>"
    );
    let all_simple_style = format!(
        "<style>\
            @font-face {{ font-family: 'Split'; src: url('{simple_uri}') format('truetype'); }}\
         </style>"
    );

    // 1) Stroked (outlined) text: "AB" with Split (A=simple, B=narrow) must be narrower than all-simple.
    let split_outlined = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='140' height='60'>{split_style}\
            <text x='10' y='45' font-family='Split' font-size='36' fill='#000' stroke='#000' stroke-width='0.5'>AB</text>\
         </svg>"
    );
    let simple_outlined = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='140' height='60'>{all_simple_style}\
            <text x='10' y='45' font-family='Split' font-size='36' fill='#000' stroke='#000' stroke-width='0.5'>AB</text>\
         </svg>"
    );
    let out_split_ol = render_file(&split_outlined, &RenderOptions::default());
    let out_simple_ol = render_file(&simple_outlined, &RenderOptions::default());
    assert!(
        out_split_ol.warnings.is_empty(),
        "{:?}",
        out_split_ol.warnings
    );
    assert!(
        out_simple_ol.warnings.is_empty(),
        "{:?}",
        out_simple_ol.warnings
    );
    let b_split_ol = inspect_pdf_text(&out_split_ol.pdf)
        .path_bbox
        .expect("split outlined bbox");
    let b_simple_ol = inspect_pdf_text(&out_simple_ol.pdf)
        .path_bbox
        .expect("simple outlined bbox");
    assert!(
        (b_split_ol.2 - b_split_ol.0) + 3.0 < (b_simple_ol.2 - b_simple_ol.0),
        "outlined unicode-range split {b_split_ol:?} must be narrower than all-simple {b_simple_ol:?}"
    );

    // 2) Pixel-fallback text (gradient fill): distinct non-white raster image widths.
    let grad = "<defs><linearGradient id='g'><stop offset='0' stop-color='#000'/><stop offset='1' stop-color='#333'/></linearGradient></defs>";
    let split_pixel = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='140' height='60'>{split_style}{grad}\
            <text x='10' y='45' font-family='Split' font-size='36' fill='url(#g)'>AB</text>\
         </svg>"
    );
    let simple_pixel = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='140' height='60'>{all_simple_style}{grad}\
            <text x='10' y='45' font-family='Split' font-size='36' fill='url(#g)'>AB</text>\
         </svg>"
    );
    let out_split_px = render_file(&split_pixel, &RenderOptions::default());
    let out_simple_px = render_file(&simple_pixel, &RenderOptions::default());
    assert!(
        out_split_px.warnings.is_empty(),
        "{:?}",
        out_split_px.warnings
    );
    assert!(
        out_simple_px.warnings.is_empty(),
        "{:?}",
        out_simple_px.warnings
    );
    assert!(inspect_pdf_text(&out_split_px.pdf).has_non_white_image);
    assert!(inspect_pdf_text(&out_simple_px.pdf).has_non_white_image);
    assert_ne!(
        out_split_px.pdf, out_simple_px.pdf,
        "pixel fallback with unicode-range narrow B must differ from all-simple"
    );

    // 3) Fallback from unicode-range face to unrestricted face: later unicode-range rule
    //    overrides 'A' with narrow without being clobbered by the earlier unrestricted rule.
    let mixed_style = format!(
        "<style>\
            @font-face {{ font-family: 'Mix'; src: url('{simple_uri}') format('truetype'); }}\
            @font-face {{ font-family: 'Mix'; src: url('{narrow_uri}') format('truetype'); unicode-range: U+0041; }}\
         </style>"
    );
    let mix_outlined = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='140' height='60'>{mixed_style}\
            <text x='10' y='45' font-family='Mix' font-size='36' fill='#000' stroke='#000' stroke-width='0.5'>AB</text>\
         </svg>"
    );
    let out_mix = render_file(&mix_outlined, &RenderOptions::default());
    assert!(out_mix.warnings.is_empty(), "{:?}", out_mix.warnings);
    let b_mix = inspect_pdf_text(&out_mix.pdf)
        .path_bbox
        .expect("mix outlined bbox");
    assert!(
        (b_mix.2 - b_mix.0) + 3.0 < (b_simple_ol.2 - b_simple_ol.0),
        "fallback to unrestricted face must not clobber unicode-range face on 'A': mix={b_mix:?}, simple={b_simple_ol:?}"
    );
}

#[test]
fn closed_path_negative_start_offset_warns_not_silent_loss() {
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='120'>\
        <defs><circle id='c' cx='60' cy='60' r='40'/></defs>\
        <text font-size='14'><textPath href='#c' startOffset='-25%'>Arc</textPath></text>\
    </svg>";

    for (mode, output, expected_source) in [
        (
            "file",
            render_file(svg, &RenderOptions::default()),
            "test.svg",
        ),
        (
            "inline",
            render_inline(svg, &RenderOptions::default()),
            "<svg>",
        ),
    ] {
        assert!(
            !output.warnings.is_empty(),
            "{mode}: negative startOffset on closed path must warn, got no warnings"
        );
        assert!(
            output
                .warnings
                .iter()
                .any(|w| w.contains("textPath") && w.contains(expected_source)),
            "{mode}: warning must name feature class and image, got {:?}",
            output.warnings
        );
    }

    // Empty <textPath> with negative startOffset draws nothing and must not emit a false warning.
    let empty_tp = "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='120'>\
        <defs><circle id='c' cx='60' cy='60' r='30'/></defs>\
        <text font-size='12'><textPath href='#c' startOffset='-10'></textPath></text>\
    </svg>";
    let out_empty = render_file(empty_tp, &RenderOptions::default());
    assert!(
        out_empty.warnings.is_empty(),
        "empty textPath should not warn: {:?}",
        out_empty.warnings
    );
}

// ---------------------------------------------------------------------------
// 3. Missing glyph behaviour
// ---------------------------------------------------------------------------

#[test]
fn missing_glyph_matches_html_real_text_behaviour() {
    // U+E000 is Private Use Area, absent from all bundled fonts.
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='140' height='50'>\
        <text x='10' y='30' font-size='16'>A\u{E000}B</text>\
    </svg>";
    let html_ref = "<!DOCTYPE html><meta charset='utf-8'><body><p>A\u{E000}B</p></body>";

    let out_html = render(html_ref, &RenderOptions::default()).expect("html renders");
    let info_html = inspect_pdf_text(&out_html.pdf);

    for (mode, output) in [
        ("file", render_file(svg, &RenderOptions::default())),
        ("inline", render_inline(svg, &RenderOptions::default())),
    ] {
        assert!(output.warnings.is_empty(), "{mode}: {:?}", output.warnings);
        assert_eq!(image_count(&output.pdf), 0, "{mode}");
        let info = inspect_pdf_text(&output.pdf);
        assert_eq!(
            info.path_fills, 0,
            "{mode}: missing glyph must stay real text (.notdef) like HTML, not fall back to outlines"
        );
        assert_all_runs_visible(&info, mode);
        let svg_text: String = info.runs.iter().map(|(t, ..)| t.as_str()).collect();
        let html_text: String = info_html.runs.iter().map(|(t, ..)| t.as_str()).collect();
        assert_eq!(
            svg_text, html_text,
            "{mode}: SVG missing-glyph text must match HTML"
        );
    }
}

// ---------------------------------------------------------------------------
// 4. Glyph limit and GSUB shaping expansion bounds
// ---------------------------------------------------------------------------

/// Replaces or appends `tag` in `base` SFNT and recomputes table directory and head checksum.
fn rebuild_sfnt_with_table(base: &[u8], tag: [u8; 4], data: Vec<u8>) -> Vec<u8> {
    let num_tables = u16::from_be_bytes([base[4], base[5]]) as usize;
    let mut tables: Vec<([u8; 4], Vec<u8>)> = Vec::with_capacity(num_tables + 1);
    for i in 0..num_tables {
        let rec = 12 + i * 16;
        let t = [base[rec], base[rec + 1], base[rec + 2], base[rec + 3]];
        if t == tag {
            continue;
        }
        let offset =
            u32::from_be_bytes([base[rec + 8], base[rec + 9], base[rec + 10], base[rec + 11]])
                as usize;
        let length = u32::from_be_bytes([
            base[rec + 12],
            base[rec + 13],
            base[rec + 14],
            base[rec + 15],
        ]) as usize;
        let mut bytes = base[offset..offset + length].to_vec();
        if &t == b"head" && bytes.len() >= 12 {
            bytes[8..12].copy_from_slice(&[0, 0, 0, 0]);
        }
        tables.push((t, bytes));
    }
    tables.push((tag, data));
    tables.sort_by_key(|(t, _)| *t);

    let checksum = |bytes: &[u8]| -> u32 {
        let mut sum = 0u32;
        for chunk in bytes.chunks(4) {
            let mut b = [0u8; 4];
            b[..chunk.len()].copy_from_slice(chunk);
            sum = sum.wrapping_add(u32::from_be_bytes(b));
        }
        sum
    };

    let n = tables.len() as u16;
    let entry_selector = n.ilog2() as u16;
    let search_range = 16u16 << entry_selector;
    let range_shift = n * 16 - search_range;

    let mut out = Vec::new();
    out.extend_from_slice(&base[0..4]);
    out.extend_from_slice(&n.to_be_bytes());
    out.extend_from_slice(&search_range.to_be_bytes());
    out.extend_from_slice(&entry_selector.to_be_bytes());
    out.extend_from_slice(&range_shift.to_be_bytes());

    let mut offset = 12 + tables.len() * 16;
    let mut head_offset = 0usize;
    for (t, bytes) in &tables {
        if t == b"head" {
            head_offset = offset;
        }
        out.extend_from_slice(t);
        out.extend_from_slice(&checksum(bytes).to_be_bytes());
        out.extend_from_slice(&(offset as u32).to_be_bytes());
        out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
        offset += (bytes.len() + 3) & !3;
    }
    for (_, bytes) in &tables {
        out.extend_from_slice(bytes);
        while !out.len().is_multiple_of(4) {
            out.push(0);
        }
    }
    let adj = 0xB1B0_AFBAu32.wrapping_sub(checksum(&out));
    out[head_offset + 8..head_offset + 12].copy_from_slice(&adj.to_be_bytes());
    out
}

/// Builds a valid SFNT TrueType font based on `SIMPLE_TTF` with an added `GSUB` table
/// containing `lookups` chained `MultipleSubst` lookups, each expanding glyph 2 ('A') into
/// `fanout` copies of glyph 2.
fn build_gsub_expanding_ttf(lookups: usize, fanout: usize) -> Vec<u8> {
    let mut gsub = Vec::new();
    let push_u16 = |buf: &mut Vec<u8>, v: u16| buf.extend_from_slice(&v.to_be_bytes());

    // Header (10 bytes): major=1, minor=0, scriptListOffset, featureListOffset, lookupListOffset
    push_u16(&mut gsub, 1);
    push_u16(&mut gsub, 0);
    let script_list_off_pos = gsub.len();
    push_u16(&mut gsub, 0);
    let feature_list_off_pos = gsub.len();
    push_u16(&mut gsub, 0);
    let lookup_list_off_pos = gsub.len();
    push_u16(&mut gsub, 0);

    // ScriptList: 2 scripts ('DFLT', 'latn') sharing one ScriptTable -> DefaultLangSys -> feature 0
    let script_list_off = gsub.len() as u16;
    push_u16(&mut gsub, 2);
    gsub.extend_from_slice(b"DFLT");
    push_u16(&mut gsub, 14);
    gsub.extend_from_slice(b"latn");
    push_u16(&mut gsub, 14);
    push_u16(&mut gsub, 4);
    push_u16(&mut gsub, 0);
    push_u16(&mut gsub, 0);
    push_u16(&mut gsub, 0xFFFF);
    push_u16(&mut gsub, 1);
    push_u16(&mut gsub, 0);

    // FeatureList: 1 feature 'ccmp' referencing lookups 0..lookups
    let feature_list_off = gsub.len() as u16;
    push_u16(&mut gsub, 1);
    gsub.extend_from_slice(b"ccmp");
    push_u16(&mut gsub, 8);
    push_u16(&mut gsub, 0);
    push_u16(&mut gsub, lookups as u16);
    for idx in 0..lookups {
        push_u16(&mut gsub, idx as u16);
    }

    // LookupList: `lookups` identical MultipleSubst (type 2) lookups sharing one subtable.
    let lookup_list_off = gsub.len() as u16;
    push_u16(&mut gsub, lookups as u16);
    let lookup_table_off = (2 + lookups * 2) as u16;
    for _ in 0..lookups {
        push_u16(&mut gsub, lookup_table_off);
    }
    push_u16(&mut gsub, 2);
    push_u16(&mut gsub, 0);
    push_u16(&mut gsub, 1);
    push_u16(&mut gsub, 8);
    push_u16(&mut gsub, 1);
    push_u16(&mut gsub, 8);
    push_u16(&mut gsub, 1);
    push_u16(&mut gsub, 14);
    push_u16(&mut gsub, 1);
    push_u16(&mut gsub, 1);
    push_u16(&mut gsub, 2);
    push_u16(&mut gsub, fanout as u16);
    for _ in 0..fanout {
        push_u16(&mut gsub, 2);
    }

    gsub[script_list_off_pos..script_list_off_pos + 2]
        .copy_from_slice(&script_list_off.to_be_bytes());
    gsub[feature_list_off_pos..feature_list_off_pos + 2]
        .copy_from_slice(&feature_list_off.to_be_bytes());
    gsub[lookup_list_off_pos..lookup_list_off_pos + 2]
        .copy_from_slice(&lookup_list_off.to_be_bytes());

    rebuild_sfnt_with_table(SIMPLE_TTF, *b"GSUB", gsub)
}

#[test]
fn glyph_limit_counts_produced_glyphs_for_real_and_outlined_and_expanding_fonts() {
    // 1. Plain real text & outlined text ("Hello" = 5 glyphs): just under (5) and just over (4).
    for (kind, extra) in [
        ("real", ""),
        ("outlined", " stroke='#000' stroke-width='0.5'"),
    ] {
        let svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='40'>\
                <text x='5' y='25' font-size='16' fill='#000'{extra}>Hello</text>\
             </svg>"
        );
        let html = format!("<!DOCTYPE html><meta charset='utf-8'><body>{svg}<p>AFTER</p></body>");

        let mut opts_fit = RenderOptions::default();
        opts_fit.limits.max_svg_glyphs = 5;
        let out_fit = render(&html, &opts_fit).expect("fits");
        assert!(
            out_fit.warnings.is_empty(),
            "{kind} fit: {:?}",
            out_fit.warnings
        );

        let mut opts_over = RenderOptions::default();
        opts_over.limits.max_svg_glyphs = 4;
        let out_over = render(&html, &opts_over).expect("refuses cleanly");
        assert_eq!(
            out_over.warnings.len(),
            1,
            "{kind} over: {:?}",
            out_over.warnings
        );
        assert!(
            out_over.warnings[0].contains("max_svg_glyphs"),
            "{kind} over: {:?}",
            out_over.warnings
        );
        let info = inspect_pdf_text(&out_over.pdf);
        let text: String = info.runs.iter().map(|(t, ..)| t.as_str()).collect();
        assert_eq!(
            text, "AFTER",
            "{kind}: refused SVG must be blank, page marker kept"
        );
        assert_eq!(
            info.path_fills, 0,
            "{kind}: refused SVG must draw no outlines"
        );
    }

    // 2. Mildly expanding GSUB font (1 lookup, 1 -> 4 glyphs): "AAAA" (4 chars) produces 16 glyphs!
    let expand4_uri = data_uri("font/ttf", &build_gsub_expanding_ttf(1, 4));
    for (kind, extra) in [
        ("real-expand", ""),
        ("outlined-expand", " stroke='#000' stroke-width='0.5'"),
    ] {
        let svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='50'>\
                <style>@font-face {{ font-family: 'Exp4'; src: url('{expand4_uri}') format('truetype'); }}</style>\
                <text x='5' y='35' font-family='Exp4' font-size='20' fill='#000'{extra}>AAAA</text>\
             </svg>"
        );
        let html = format!("<!DOCTYPE html><meta charset='utf-8'><body>{svg}<p>AFTER</p></body>");

        let mut opts_fit = RenderOptions::default();
        opts_fit.limits.max_svg_glyphs = 16;
        let out_fit = render(&html, &opts_fit).expect("fits");
        assert!(
            out_fit.warnings.is_empty(),
            "{kind} fit: {:?}",
            out_fit.warnings
        );

        let mut opts_over = RenderOptions::default();
        opts_over.limits.max_svg_glyphs = 15;
        let out_over = render(&html, &opts_over).expect("refuses cleanly");
        assert_eq!(
            out_over.warnings.len(),
            1,
            "{kind} over: {:?}",
            out_over.warnings
        );
        assert!(
            out_over.warnings[0].contains("max_svg_glyphs"),
            "{kind} over: expected max_svg_glyphs for 16 produced glyphs from 4 chars, got {:?}",
            out_over.warnings
        );
        let info = inspect_pdf_text(&out_over.pdf);
        let text: String = info.runs.iter().map(|(t, ..)| t.as_str()).collect();
        assert_eq!(text, "AFTER", "{kind}: refused SVG must be blank");
    }

    // 2b. Pixel-fallback SVG text (<filter> forces rasterisation): `max_svg_glyphs` counts
    //     produced glyphs for both plain and expanding-GSUB text before rasterising.
    for (kind, font_css, family_attr, text_str, fit_limit) in [
        ("pixel-plain", String::new(), "", "Hello", 5u64),
        (
            "pixel-expand",
            format!(
                "<style>@font-face {{ font-family: 'Exp4'; src: url('{expand4_uri}') format('truetype'); }}</style>"
            ),
            " font-family='Exp4'",
            "AAAA",
            16u64,
        ),
    ] {
        let svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='160' height='50'>\
                <defs><filter id='f'><feGaussianBlur stdDeviation='0.5'/></filter></defs>\
                {font_css}\
                <g filter='url(#f)'><text x='5' y='32'{family_attr} font-size='20' fill='#000'>{text_str}</text></g>\
             </svg>"
        );
        let html = format!("<!DOCTYPE html><meta charset='utf-8'><body>{svg}<p>AFTER</p></body>");

        let mut opts_fit = RenderOptions::default();
        opts_fit.limits.max_svg_glyphs = fit_limit;
        let out_fit = render(&html, &opts_fit).expect("pixel fits");
        assert!(
            out_fit.warnings.is_empty(),
            "{kind} fit: {:?}",
            out_fit.warnings
        );
        assert!(
            inspect_pdf_text(&out_fit.pdf).image_count > 0,
            "{kind} fit: expected pixel fallback image"
        );

        let mut opts_over = RenderOptions::default();
        opts_over.limits.max_svg_glyphs = fit_limit - 1;
        let out_over = render(&html, &opts_over).expect("pixel over refuses cleanly");
        assert_eq!(
            out_over.warnings.len(),
            1,
            "{kind} over: {:?}",
            out_over.warnings
        );
        assert!(
            out_over.warnings[0].contains("max_svg_glyphs"),
            "{kind} over: {:?}",
            out_over.warnings
        );
        let info = inspect_pdf_text(&out_over.pdf);
        assert_eq!(
            info.image_count, 0,
            "{kind} over: refused SVG must draw no image"
        );
        let text: String = info.runs.iter().map(|(t, ..)| t.as_str()).collect();
        assert_eq!(text, "AFTER", "{kind} over: page marker must still draw");
    }

    // 3. `fill='none'` text still charges against `max_svg_glyphs`.
    let fill_none_over = "<svg xmlns='http://www.w3.org/2000/svg' width='160' height='40'>\
        <text x='10' y='25' font-size='16' fill='none'>TenLetters</text>\
    </svg>";
    let mut opts5 = RenderOptions::default();
    opts5.limits.max_svg_glyphs = 5;
    let out_none = render_file(fill_none_over, &opts5);
    assert!(
        out_none
            .warnings
            .iter()
            .any(|w| w.contains("max_svg_glyphs")),
        "fill=none text exceeding max_svg_glyphs must still be refused: {:?}",
        out_none.warnings
    );
}

#[test]
fn font_family_list_sizes_weights_styles_and_fill_opacity() {
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='260' height='140'>\
        <text x='10' y='24' font-family='NoSuchFace, serif' font-size='12' font-weight='400' fill='#111'>Regular12</text>\
        <text x='10' y='52' font-family='NoSuchFace, sans-serif' font-size='18' font-weight='700' fill='#003399'>Bold18</text>\
        <text x='10' y='82' font-family='monospace' font-size='14' font-style='italic' fill='#990000'>ItalicMono</text>\
        <text x='10' y='112' font-family='sans-serif' font-size='16' fill='#000000' fill-opacity='0.35'>Translucent</text>\
    </svg>";

    for (form, out) in [
        ("inline", render_inline(svg, &RenderOptions::default())),
        ("file", render_file(svg, &RenderOptions::default())),
    ] {
        assert!(out.warnings.is_empty(), "{form}: {:?}", out.warnings);
        let info = inspect_pdf_text(&out.pdf);
        assert_eq!(info.image_count, 0, "{form}: no pixel fallback");
        assert_eq!(info.path_fills, 0, "{form}: no outlined glyphs");
        assert_subset_fonts_embedded(&info, form);
        assert_all_runs_visible(&info, form);
        assert_eq!(info.run_styles.len(), 4, "{form}: {:?}", info.run_styles);

        let expected: [(&str, &str, f32, f32); 4] = [
            ("Regular12", "NotoSerif", 12.0 * 0.75, 1.0),
            ("Bold18", "NotoSans-Bold", 18.0 * 0.75, 1.0),
            ("ItalicMono", "NotoSansMono", 14.0 * 0.75, 1.0),
            ("Translucent", "NotoSans", 16.0 * 0.75, 0.35),
        ];
        for (got, (exp_text, exp_font, exp_pt, exp_alpha)) in info.run_styles.iter().zip(expected) {
            assert_eq!(got.0, exp_text, "{form}: run text mismatch");
            assert!(
                got.1.contains(exp_font),
                "{form}/{exp_text}: expected font containing {exp_font}, got {}",
                got.1
            );
            assert!(
                (got.2 - exp_pt).abs() < 0.25,
                "{form}/{exp_text}: expected effective font size ≈{exp_pt}pt, got {}",
                got.2
            );
            assert!(
                (got.3 - exp_alpha).abs() < 0.02,
                "{form}/{exp_text}: expected fill alpha ≈{exp_alpha}, got {}",
                got.3
            );
        }
        // Verify synthetic italic shear (`Tm` component `c > 0.15`) on ItalicMono.
        assert!(
            info.glyph_runs[2].1[2] > 0.15,
            "{form}: ItalicMono expected italic slant in Tm, got {:?}",
            info.glyph_runs[2].1
        );
    }
}

#[test]
fn logical_text_extraction_for_arabic_overrides_shifts_and_whitespace() {
    // 1. Arabic word (`العربية`) and Arabic with combining marks (`مَرْحَبًا`): real PDF text,
    //    preserving all base letters and combining vowel marks without dropping any cluster.
    let arabic_svg = "<svg xmlns='http://www.w3.org/2000/svg' width='440' height='145' \
        font-family='sans-serif' font-size='24'>\
        <text x='95' y='62'>العربية</text>\
        <text x='280' y='110' direction='rtl' text-anchor='start'>مَرْحَبًا</text>\
    </svg>";
    for (mode, output) in [
        ("file", render_file(arabic_svg, &RenderOptions::default())),
        (
            "inline",
            render_inline(arabic_svg, &RenderOptions::default()),
        ),
        ("data", render_data(arabic_svg, &RenderOptions::default())),
    ] {
        assert!(output.warnings.is_empty(), "{mode}: {:?}", output.warnings);
        assert_eq!(image_count(&output.pdf), 0, "{mode}");
        let info = inspect_pdf_text(&output.pdf);
        assert_eq!(info.path_fills, 0, "{mode}");
        assert_all_runs_visible(&info, mode);
        assert_subset_fonts_embedded(&info, mode);
        let joined: String = info.runs.iter().map(|(t, ..)| t.as_str()).collect();
        for ch in ['ع', 'ر', 'ب', 'ي', 'ة'] {
            assert!(
                joined.contains(ch),
                "{mode}: Arabic text missing {ch:?} in {joined:?}"
            );
        }
        assert!(
            joined.contains("مَ")
                && joined.contains("رْ")
                && joined.contains("حَ")
                && joined.contains("بً"),
            "{mode}: expected base+mark clusters in PDF runs, got {joined:?}"
        );
    }

    // 2. Directional overrides, tspan shifts, and preserved/default whitespace: check both
    //    logical extracted text (`runs`) and underlying visual glyph order/positions (`glyph_runs`).
    let cases: &[(&str, &str, &str)] = &[
        (
            "override-root",
            "<text x='95' y='62' direction='rtl' unicode-bidi='bidi-override'>ABCDE</text>",
            "ABCDE",
        ),
        (
            "override-span",
            "<text x='95' y='62'>A <tspan direction='rtl' unicode-bidi='bidi-override'>BCDE</tspan> F</text>",
            "A BCDE F",
        ),
        (
            "shift-dx-dy",
            "<text x='95' y='62'>A<tspan dx='18' dy='9'>B</tspan>C</text>",
            "ABC",
        ),
        (
            "ws-preserve",
            "<text x='95' y='62' xml:space='preserve'>  A   B <tspan> C</tspan>   D </text>",
            "  A   B  C   D ",
        ),
        (
            "spaces-between",
            "<text x='95' y='62' xml:space='preserve'>Units<tspan>   </tspan>sold</text>",
            "Units   sold",
        ),
        (
            "ws-default",
            "<text x='95' y='62'>  A \n   B <tspan> C</tspan>   D </text>",
            "A B C D",
        ),
    ];

    for &(name, body, expected) in cases {
        let svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='440' height='145' \
             font-family='sans-serif' font-size='24'>{body}</svg>"
        );
        for (mode, output) in [
            ("file", render_file(&svg, &RenderOptions::default())),
            ("inline", render_inline(&svg, &RenderOptions::default())),
        ] {
            assert!(
                output.warnings.is_empty(),
                "{name}/{mode}: {:?}",
                output.warnings
            );
            assert_eq!(image_count(&output.pdf), 0, "{name}/{mode}");
            let info = inspect_pdf_text(&output.pdf);
            assert_eq!(info.path_fills, 0, "{name}/{mode}");
            assert_all_runs_visible(&info, &format!("{name}/{mode}"));
            let joined: String = info.runs.iter().map(|(t, ..)| t.as_str()).collect();
            assert_eq!(joined, expected, "{name}/{mode}: logical text");
            if name == "override-root" {
                assert!(
                    info.glyph_runs.iter().any(|(t, _)| t == "EDCBA"),
                    "{name}/{mode}: expected visually reversed glyphs 'EDCBA', got {:?}",
                    info.glyph_runs
                );
            } else if name == "override-span" {
                assert!(
                    info.glyph_runs.iter().any(|(t, _)| t == "EDCB"),
                    "{name}/{mode}: expected visually reversed span glyphs 'EDCB', got {:?}",
                    info.glyph_runs
                );
            } else if name == "shift-dx-dy" {
                let a = info
                    .glyph_runs
                    .iter()
                    .find(|(t, _)| t == "A")
                    .expect("A glyph run");
                let b = info
                    .glyph_runs
                    .iter()
                    .find(|(t, _)| t == "B")
                    .expect("B glyph run");
                assert!(
                    b.1[4] > a.1[4] + 15.0 && b.1[5] < a.1[5] - 4.0,
                    "{name}/{mode}: expected B shifted right & down from A: A={:?}, B={:?}",
                    a.1,
                    b.1
                );
            }
        }
    }
}

#[test]
fn metadata_binds_by_identity_when_earlier_text_is_skipped() {
    let control_svg = "<svg xmlns='http://www.w3.org/2000/svg' width='440' height='145' \
        font-family='sans-serif' font-size='24'>\
        <text x='0' y='20' direction='ltr' display='none'>مرحبا</text>\
        <text x='95' y='62' direction='rtl'>مرحبا</text>\
    </svg>";
    let control = render_file(control_svg, &RenderOptions::default());
    assert!(control.warnings.is_empty(), "{:?}", control.warnings);
    let control_info = inspect_pdf_text(&control.pdf);
    assert_eq!(control_info.runs.len(), 1);
    let control_x = control_info.runs[0].1;

    let skipped_variants: &[(&str, &str)] = &[
        (
            "zero-font-size",
            "<text x='0' y='20' direction='ltr' font-size='0'>مرحبا</text>\
             <text x='95' y='62' direction='rtl'>مرحبا</text>",
        ),
        (
            "system-language",
            "<text x='0' y='20' direction='ltr' systemLanguage='fr'>مرحبا</text>\
             <text x='95' y='62' direction='rtl'>مرحبا</text>",
        ),
        (
            "required-features",
            "<text x='0' y='20' direction='ltr' requiredFeatures='http://www.w3.org/TR/SVG11/feature#Animation'>مرحبا</text>\
             <text x='95' y='62' direction='rtl'>مرحبا</text>",
        ),
        (
            "opacity-zero-group",
            "<g opacity='0'><text x='0' y='20' direction='ltr'>مرحبا</text></g>\
             <text x='95' y='62' direction='rtl'>مرحبا</text>",
        ),
    ];

    for &(name, body) in skipped_variants {
        let svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='440' height='145' \
             font-family='sans-serif' font-size='24'>{body}</svg>"
        );
        for (mode, output) in [
            ("file", render_file(&svg, &RenderOptions::default())),
            ("inline", render_inline(&svg, &RenderOptions::default())),
        ] {
            assert!(
                output.warnings.is_empty(),
                "{name}/{mode}: {:?}",
                output.warnings
            );
            let info = inspect_pdf_text(&output.pdf);
            assert_eq!(info.path_fills, 0, "{name}/{mode}");
            assert_eq!(info.runs.len(), 1, "{name}/{mode}: {:?}", info.runs);
            let x = info.runs[0].1;
            assert!(
                (x - control_x).abs() < 0.25,
                "{name}/{mode}: expected RTL anchor x≈{control_x}, got {x}"
            );
        }
    }

    // `display: none` <tspan> inside RTL <text> must not break bidi metadata matching.
    let rtl_hidden_tspan = "<svg xmlns='http://www.w3.org/2000/svg' width='220' height='50'>\
        <text x='200' y='30' font-size='16' direction='rtl' text-anchor='start'>مرحبا <tspan display='none'>SKIP</tspan>عالم</text>\
    </svg>";
    let out_ht = render_file(rtl_hidden_tspan, &RenderOptions::default());
    assert!(out_ht.warnings.is_empty(), "{:?}", out_ht.warnings);
    let info_ht = inspect_pdf_text(&out_ht.pdf);
    assert_eq!(info_ht.path_fills, 0);
    let joined_ht: String = info_ht.runs.iter().map(|(t, ..)| t.as_str()).collect();
    assert_eq!(
        joined_ht, "ابحرم ملاع",
        "display:none tspan leaked or dropped sibling Arabic in the PDF runs"
    );
    assert_eq!(info_ht.runs.len(), 3, "{:?}", info_ht.runs);
    // `start` in right-to-left text anchors at x = 200 CSS px, 206.7 pt with the 2 cm margin.
    assert!(
        info_ht.runs[0].1 > info_ht.runs[2].1 && info_ht.runs[0].1 < 206.0,
        "RTL text-anchor=start with display:none tspan must right-align at x=200: {:?}",
        info_ht.runs
    );

    // Clipped labels in an empty <clipPath> with a declared font leave the visible title real text.
    let reg_uri = data_uri("font/ttf", NOTO_SANS_REGULAR_TTF);
    let mut clipped = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='320' height='120'>\
         <style>@font-face {{ font-family: 'DeclSans'; src: url('{reg_uri}'); }}</style>\
         <defs><clipPath id='emptyClip'/></defs>\
         <text x='10' y='30' font-family='DeclSans' font-size='18'>Chart Title</text>\
         <g clip-path='url(#emptyClip)'>"
    );
    for i in 0..10 {
        let y = 45 + i * 8;
        clipped.push_str(&format!(
            "<text x='10' y='{y}' font-family='DeclSans' font-size='12'>Clipped label #{i:02}</text>"
        ));
    }
    clipped.push_str("</g></svg>");
    let out_clipped = render_file(&clipped, &RenderOptions::default());
    assert!(
        out_clipped.warnings.is_empty(),
        "clipped declared-font labels: {:?}",
        out_clipped.warnings
    );
    let info_clipped = inspect_pdf_text(&out_clipped.pdf);
    assert_subset_fonts_embedded(&info_clipped, "clipped-declared");
    assert!(
        info_clipped
            .runs
            .iter()
            .any(|r| r.0.contains("Chart Title")),
        "visible title must be drawn as real text"
    );

    // One text run whose two tspans select two declared weights of one family: each tspan
    // uses its own face, and the run stays searchable.
    let bold_uri = data_uri("font/ttf", NOTO_SANS_BOLD_TTF);
    let two_weights = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='320' height='80'>\
         <style>\
           @font-face {{ font-family: 'BrandSans'; font-weight: 400; src: url('{reg_uri}'); }}\
           @font-face {{ font-family: 'BrandSans'; font-weight: 700; src: url('{bold_uri}'); }}\
         </style>\
         <text x='10' y='45' font-family='BrandSans' font-size='18'>\
           <tspan font-weight='400'>Regular </tspan>\
           <tspan font-weight='700'>Bold</tspan>\
         </text></svg>"
    );
    let out_w = render_file(&two_weights, &RenderOptions::default());
    assert!(
        out_w.warnings.is_empty(),
        "two declared weights must draw with 0 warnings, got {:?}",
        out_w.warnings
    );
    let info_w = inspect_pdf_text(&out_w.pdf);
    assert_subset_fonts_embedded(&info_w, "two-weights");
    let joined_w: String = info_w.runs.iter().map(|r| r.0.as_str()).collect();
    assert_eq!(joined_w, "Regular Bold");
    let font_of = |word: &str| -> String {
        let fonts: Vec<&String> = info_w
            .shown_in_font
            .iter()
            .filter(|(_, text)| text.contains(word))
            .map(|(font, _)| font)
            .collect();
        assert_eq!(
            fonts.len(),
            1,
            "{word:?} shown once: {:?}",
            info_w.shown_in_font
        );
        fonts[0].clone()
    };
    let (regular, bold) = (font_of("Regular"), font_of("Bold"));
    assert!(
        regular.ends_with("+NotoSans-Regular") && bold.ends_with("+NotoSans-Bold"),
        "each tspan must use its own declared weight: regular={regular}, bold={bold}"
    );

    // A skipped zero-size text with multi-valued x must not push the following single-coord text to outlines.
    let multi_wrong_svg = "<svg xmlns='http://www.w3.org/2000/svg' width='440' height='145' \
        font-family='sans-serif' font-size='24'>\
        <text x='45 75' y='20' font-size='0'>AB</text>\
        <text x='95' y='62' direction='ltr'>AB</text>\
    </svg>";
    for (mode, output) in [
        (
            "file",
            render_file(multi_wrong_svg, &RenderOptions::default()),
        ),
        (
            "inline",
            render_inline(multi_wrong_svg, &RenderOptions::default()),
        ),
    ] {
        assert!(output.warnings.is_empty(), "{mode}: {:?}", output.warnings);
        let info = inspect_pdf_text(&output.pdf);
        assert_eq!(
            info.path_fills, 0,
            "{mode}: single-coord AB must stay real text, not outlines"
        );
        assert_eq!(info.runs.len(), 1, "{mode}: {:?}", info.runs);
        assert_eq!(info.runs[0].0, "AB", "{mode}");
        assert_subset_fonts_embedded(&info, mode);
    }
}

#[test]
fn outlined_rtl_text_anchors_to_resolved_direction() {
    let page = |svg: &str| {
        format!(
            "<!DOCTYPE html><meta charset='utf-8'>\
             <style>@page{{size:220px 80px;margin:0}}body{{margin:0}}</style>{svg}"
        )
    };
    for mode in ["file", "inline"] {
        let mut anchor_min_x = Vec::new();
        for anchor in ["start", "middle", "end"] {
            let control_svg = format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='220' height='80' \
                 font-family='sans-serif' font-size='20'>\
                 <text x='110' y='45' direction='rtl' text-anchor='{anchor}'>مرحبا</text>\
                 </svg>"
            );
            let stroked_svg = format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='220' height='80' \
                 font-family='sans-serif' font-size='20'>\
                 <text x='110' y='45' direction='rtl' text-anchor='{anchor}' \
                  stroke='black' stroke-width='0.5'>مرحبا</text>\
                 </svg>"
            );
            let (control_out, stroked_out) = if mode == "file" {
                (
                    render_file(&control_svg, &RenderOptions::default()),
                    render_file(&stroked_svg, &RenderOptions::default()),
                )
            } else {
                (
                    render(&page(&control_svg), &RenderOptions::default()).expect("ctrl"),
                    render(&page(&stroked_svg), &RenderOptions::default()).expect("stroked"),
                )
            };
            assert!(
                control_out.warnings.is_empty(),
                "{anchor}/{mode}: {:?}",
                control_out.warnings
            );
            assert!(
                stroked_out.warnings.is_empty(),
                "{anchor}/{mode}: {:?}",
                stroked_out.warnings
            );
            let ctrl_info = inspect_pdf_text(&control_out.pdf);
            let stroked_info = inspect_pdf_text(&stroked_out.pdf);
            assert!(
                stroked_info.runs.is_empty() && stroked_info.path_fills > 0,
                "{anchor}/{mode}: stroked text should use outline route"
            );
            let ctrl_x = ctrl_info.runs[0].1;
            let bbox = stroked_info
                .path_bbox
                .expect("stroked RTL text has path bbox");
            assert!(
                (bbox.0 - ctrl_x).abs() < 4.0,
                "{anchor}/{mode}: outlined RTL left edge {} must align with real-text control x={ctrl_x} (bbox={bbox:?})",
                bbox.0
            );
            anchor_min_x.push(bbox.0);
        }
        assert!(
            anchor_min_x[0] + 5.0 < anchor_min_x[1] && anchor_min_x[1] + 5.0 < anchor_min_x[2],
            "{mode}: outlined RTL start < middle < end violated: {anchor_min_x:?}"
        );
    }
}

#[test]
fn outlined_arabic_in_file_uses_span_sans_serif_fallback() {
    let make = |family: &str| {
        format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='440' height='145' font-size='24'>\
             <text x='95' y='62' font-family='{family}' stroke='black' stroke-width='0.01' \
              stroke-opacity='0.003'>العربية</text>\
             </svg>"
        )
    };
    let generic = render_file(&make("sans-serif"), &RenderOptions::default());
    let sans_arabic = render_file(&make("Noto Sans Arabic"), &RenderOptions::default());
    let naskh_arabic = render_file(&make("Noto Naskh Arabic"), &RenderOptions::default());

    assert!(generic.warnings.is_empty(), "{:?}", generic.warnings);
    assert!(
        sans_arabic.warnings.is_empty(),
        "{:?}",
        sans_arabic.warnings
    );
    assert!(
        naskh_arabic.warnings.is_empty(),
        "{:?}",
        naskh_arabic.warnings
    );
    assert_eq!(
        generic.pdf, sans_arabic.pdf,
        "outlined sans-serif Arabic in SVG file must use Noto Sans Arabic, not Noto Naskh Arabic"
    );
    assert_ne!(
        generic.pdf, naskh_arabic.pdf,
        "outlined sans-serif Arabic in SVG file must not match Noto Naskh Arabic"
    );
}

fn build_morx_insertion_ttf() -> Vec<u8> {
    // Minimal valid AAT morx v2 with 1 chain and 1 no-op Insertion subtable (type = 5).
    let subtable_len: u32 = 12 + 36;
    let chain_len: u32 = 16 + subtable_len;
    let mut morx = Vec::new();
    for v in [2u16, 0] {
        morx.extend_from_slice(&v.to_be_bytes());
    }
    for v in [
        1u32,
        1,
        chain_len,
        0,
        1,
        subtable_len,
        5,
        1,
        1,
        20,
        24,
        28,
        36,
    ] {
        morx.extend_from_slice(&v.to_be_bytes());
    }
    morx.extend_from_slice(&[0u8; 16]);
    rebuild_sfnt_with_table(SIMPLE_TTF, *b"morx", morx)
}

#[test]
fn declared_morx_insertion_font_accepted_and_shaping_truncation_refused() {
    // 1. A valid font with an AAT `morx` Insertion subtable is accepted and embedded.
    let morx_uri = data_uri("font/ttf", &build_morx_insertion_ttf());
    let morx_svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='140' height='50'>\
            <style>@font-face {{ font-family: 'MorxFace'; src: url('{morx_uri}') format('truetype'); }}</style>\
            <text x='5' y='35' font-family='MorxFace' font-size='20'>AB</text>\
         </svg>"
    );
    let out_morx = render_file(&morx_svg, &RenderOptions::default());
    assert!(
        out_morx.warnings.is_empty(),
        "valid morx Insertion font must not be refused: {:?}",
        out_morx.warnings
    );
    let info_morx = inspect_pdf_text(&out_morx.pdf);
    assert!(
        info_morx
            .embedded_fonts
            .iter()
            .any(|(n, _)| n.contains("TestSimple")),
        "morx Insertion font must be embedded: {:?}",
        info_morx.embedded_fonts
    );

    // 2. A font whose GSUB expansion exceeds HarfRust's internal buffer limit
    //    (9 lookups × 2 = 512× on 300 chars -> 153,600 > max(300*256, 65,536)) causes
    //    shaping to be cut short; the SVG must be refused with `max_svg_glyphs` even when
    //    `max_svg_glyphs` is above the truncated length.
    let trunc_uri = data_uri("font/ttf", &build_gsub_expanding_ttf(9, 2));
    let text_300 = "A".repeat(300);
    let trunc_svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='50'>\
            <style>@font-face {{ font-family: 'TruncFace'; src: url('{trunc_uri}') format('truetype'); }}</style>\
            <text x='5' y='35' font-family='TruncFace' font-size='20'>{text_300}</text>\
         </svg>"
    );
    let html = format!("<!DOCTYPE html><meta charset='utf-8'><body>{trunc_svg}<p>AFTER</p></body>");
    let mut opts = RenderOptions::default();
    opts.limits.max_svg_glyphs = 1_000_000;
    let out_trunc = render(&html, &opts).expect("refuses cleanly");
    assert!(
        out_trunc
            .warnings
            .iter()
            .any(|w| w.contains("max_svg_glyphs")),
        "truncated shaping must refuse SVG with max_svg_glyphs warning, got {:?}",
        out_trunc.warnings
    );
    let info_trunc = inspect_pdf_text(&out_trunc.pdf);
    let joined: String = info_trunc.runs.iter().map(|(t, ..)| t.as_str()).collect();
    assert_eq!(joined, "AFTER", "refused SVG must leave only host text");
}

#[test]
fn css_wide_keywords_and_invalid_declarations_in_svg_bidi_cascade() {
    // 1. `direction: initial` inside an RTL `<g>` resets direction to LTR (visual glyphs "ABC",
    //    anchored rightward from x=95, matching an explicit LTR control).
    let ltr_ctrl_svg = "<svg xmlns='http://www.w3.org/2000/svg' width='440' height='145' \
        font-family='sans-serif' font-size='24'>\
        <text x='95' y='62' direction='ltr' unicode-bidi='bidi-override'>ABC</text>\
    </svg>";
    let ltr_ctrl = render_file(ltr_ctrl_svg, &RenderOptions::default());
    let ltr_ctrl_info = inspect_pdf_text(&ltr_ctrl.pdf);
    let ltr_ctrl_x = ltr_ctrl_info.runs[0].1;

    let initial_cases: &[(&str, &str)] = &[
        (
            "cascade-initial",
            "<g direction='rtl'><text x='95' y='62' style='direction:initial;unicode-bidi:bidi-override'>ABC</text></g>",
        ),
        (
            "cascade-attr-then-initial",
            "<text x='95' y='62' direction='rtl' unicode-bidi='bidi-override' style='direction: initial'>ABC</text>",
        ),
    ];
    for &(name, body) in initial_cases {
        let svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='440' height='145' \
             font-family='sans-serif' font-size='24'>{body}</svg>"
        );
        for (mode, out) in [
            ("file", render_file(&svg, &RenderOptions::default())),
            ("inline", render_inline(&svg, &RenderOptions::default())),
        ] {
            assert!(out.warnings.is_empty(), "{name}/{mode}: {:?}", out.warnings);
            let info = inspect_pdf_text(&out.pdf);
            assert_eq!(info.runs[0].0, "ABC", "{name}/{mode}");
            assert_eq!(
                info.glyph_runs[0].0, "ABC",
                "{name}/{mode}: direction:initial must keep LTR glyph order 'ABC', got {:?}",
                info.glyph_runs
            );
            assert!(
                (info.runs[0].1 - ltr_ctrl_x).abs() < 0.25,
                "{name}/{mode}: expected LTR x≈{ltr_ctrl_x}, got {}",
                info.runs[0].1
            );
        }
    }

    // 2. Invalid declaration (`direction: oops`) must be discarded, keeping `direction: rtl`,
    //    and `direction: unset` on an inherited property inherits `rtl` from parent `<g>`.
    let rtl_ctrl_svg = "<svg xmlns='http://www.w3.org/2000/svg' width='440' height='145' \
        font-family='sans-serif' font-size='24'>\
        <text x='95' y='62' direction='rtl'>مرحبا</text>\
    </svg>";
    let rtl_ctrl = render_file(rtl_ctrl_svg, &RenderOptions::default());
    let rtl_ctrl_x = inspect_pdf_text(&rtl_ctrl.pdf).runs[0].1;

    let rtl_cases: &[(&str, &str)] = &[
        (
            "invalid-direction",
            "<text x='95' y='62' style='direction: rtl; direction: oops'>مرحبا</text>",
        ),
        (
            "unset-inherits-rtl",
            "<g direction='rtl'><text x='95' y='62' style='direction: ltr; direction: unset'>مرحبا</text></g>",
        ),
    ];
    for &(name, body) in rtl_cases {
        let svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='440' height='145' \
             font-family='sans-serif' font-size='24'>{body}</svg>"
        );
        for (mode, out) in [
            ("file", render_file(&svg, &RenderOptions::default())),
            ("inline", render_inline(&svg, &RenderOptions::default())),
        ] {
            assert!(out.warnings.is_empty(), "{name}/{mode}: {:?}", out.warnings);
            let info = inspect_pdf_text(&out.pdf);
            assert!(
                (info.runs[0].1 - rtl_ctrl_x).abs() < 0.25,
                "{name}/{mode}: expected RTL x≈{rtl_ctrl_x}, got {}",
                info.runs[0].1
            );
        }
    }
}

#[test]
fn local_font_glyph_precheck_allows_dense_charts_and_refuses_expanding_fonts() {
    let ordinary_uri = data_uri("font/ttf", SIMPLE_TTF);

    // 1. Multi-label chart with a declared font draws cleanly with zero warnings.
    let mut labels_xml = String::new();
    for i in 0..20 {
        let y = 14 + i * 14;
        labels_xml.push_str(&format!(
            "<text x='10' y='{y}' font-family='ChartFace' font-size='10'>ABAB ABAB ABAB ABAB ABAB ABAB ABAB ABAB </text>"
        ));
    }
    let dense_svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='400' height='320'>\
            <style>@font-face {{ font-family: 'ChartFace'; src: url('{ordinary_uri}') format('truetype'); }}</style>\
            {labels_xml}\
         </svg>"
    );
    let dense_out = render_file(&dense_svg, &RenderOptions::default());
    assert!(
        dense_out.warnings.is_empty(),
        "multi-label chart with declared font must draw without warnings: {:?}",
        dense_out.warnings
    );
    let dense_info = inspect_pdf_text(&dense_out.pdf);
    assert_eq!(dense_info.path_fills, 0);
    assert_eq!(dense_info.runs.len(), 20, "all 20 labels must be drawn");
    assert!(
        dense_info
            .embedded_fonts
            .iter()
            .any(|(n, _)| n.contains("TestSimple")),
        "declared font must be embedded: {:?}",
        dense_info.embedded_fonts
    );

    // 2. Single `<text>` crossing the 2,000-char precheck window boundary (2,200 chars) with an
    //    ordinary declared font draws cleanly with zero warnings.
    let long_2200 = "ABAB ".repeat(440);
    let windowed_svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='400' height='60'>\
            <style>@font-face {{ font-family: 'ChartFace'; src: url('{ordinary_uri}') format('truetype'); }}</style>\
            <text x='10' y='30' font-family='ChartFace' font-size='10'>{long_2200}</text>\
         </svg>"
    );
    let windowed_out = render_file(&windowed_svg, &RenderOptions::default());
    assert!(
        windowed_out.warnings.is_empty(),
        "2,200-char windowed local-font text must draw cleanly: {:?}",
        windowed_out.warnings
    );
    assert_eq!(inspect_pdf_text(&windowed_out.pdf).runs.len(), 1);

    // 3. Expanding 16× GSUB font with a tight `max_svg_glyphs = 200` budget: 10 chars (160 glyphs)
    //    draws cleanly, while 20 chars (320 glyphs) is refused across real, outline, clipPath,
    //    and host-inherited inline `<svg>` routes.
    let exp16_uri = data_uri("font/ttf", &build_gsub_expanding_ttf(4, 2));
    let mut opts = RenderOptions::default();
    opts.limits.max_svg_glyphs = 200;

    let ok_svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='50'>\
            <style>@font-face {{ font-family: 'Exp16'; src: url('{exp16_uri}') format('truetype'); }}</style>\
            <text x='5' y='30' font-family='Exp16' font-size='12'>{}</text>\
         </svg>",
        "A".repeat(10)
    );
    let ok_out = render_file(&ok_svg, &opts);
    assert!(
        ok_out.warnings.is_empty(),
        "16× font within budget (160 <= 200) must draw: {:?}",
        ok_out.warnings
    );

    let txt_20 = "A".repeat(20);
    for (route, body) in [
        (
            "real",
            format!("<text x='5' y='30' font-family='Exp16' font-size='12'>{txt_20}</text>"),
        ),
        (
            "outline",
            format!(
                "<text x='5' y='30' font-family='Exp16' font-size='12' stroke='black' stroke-width='0.5'>{txt_20}</text>"
            ),
        ),
        (
            "clip",
            format!(
                "<defs><clipPath id='c'><text x='5' y='30' font-family='Exp16' font-size='12'>{txt_20}</text></clipPath></defs>\
                 <rect width='100' height='40' clip-path='url(#c)'/>"
            ),
        ),
    ] {
        let svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='50'>\
                <style>@font-face {{ font-family: 'Exp16'; src: url('{exp16_uri}') format('truetype'); }}</style>\
                {body}\
             </svg>"
        );
        let html = format!("<!DOCTYPE html><meta charset='utf-8'><body>{svg}<p>AFTER</p></body>");
        let out = render(&html, &opts).expect("refuses cleanly");
        assert!(
            out.warnings.iter().any(|w| w.contains("max_svg_glyphs")),
            "16× font route={route} must warn max_svg_glyphs: {:?}",
            out.warnings
        );
        let info = inspect_pdf_text(&out.pdf);
        let joined: String = info.runs.iter().map(|(t, ..)| t.as_str()).collect();
        assert_eq!(joined, "AFTER", "route={route}: only host text");
    }

    // Inline `<svg>` inheriting a host HTML `@font-face` with the expanding font is also refused.
    for (route, extra) in [
        ("host-real", ""),
        ("host-outline", " stroke='black' stroke-width='0.5'"),
    ] {
        let html = format!(
            "<!DOCTYPE html><meta charset='utf-8'><head><style>\
             @font-face {{ font-family: 'HostExp16'; src: url('{exp16_uri}') format('truetype'); }}\
             </style></head><body>\
             <svg width='200' height='50'>\
               <text x='5' y='30' font-family='HostExp16' font-size='12'{extra}>{txt_20}</text>\
             </svg><p>AFTER</p></body>"
        );
        let out = render(&html, &opts).expect("refuses cleanly");
        assert!(
            out.warnings.iter().any(|w| w.contains("max_svg_glyphs")),
            "{route} must warn max_svg_glyphs: {:?}",
            out.warnings
        );
        let info = inspect_pdf_text(&out.pdf);
        let joined: String = info.runs.iter().map(|(t, ..)| t.as_str()).collect();
        assert_eq!(joined, "AFTER", "{route}: only host text");
    }
}

#[test]
fn expanding_font_through_all_reference_kinds_is_refused_with_glyph_limit() {
    let exp4_uri = data_uri("font/ttf", &build_gsub_expanding_ttf(2, 2));
    let txt_ok = "A".repeat(10); // 10 × 4 = 40 glyphs <= 50
    let txt_over = "A".repeat(20); // 20 × 4 = 80 glyphs > 50
    let style_tag = format!(
        "<style>@font-face {{ font-family: 'Exp4'; src: url('{exp4_uri}') format('truetype'); }}</style>"
    );
    let mut opts = RenderOptions::default();
    opts.limits.max_svg_glyphs = 50;

    // Positive within-budget control through `<use>`.
    let ok_use = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='50'>{style_tag}\
         <defs><text id='t' x='5' y='30' font-family='Exp4' font-size='12'>{txt_ok}</text></defs>\
         <use href='#t'/>\
         </svg>"
    );
    let ok_out = render_file(&ok_use, &opts);
    assert!(
        ok_out.warnings.is_empty(),
        "within-budget <use> control (40 <= 50) must draw cleanly: {:?}",
        ok_out.warnings
    );

    for (route, stroke_attr) in [
        ("real", ""),
        ("outline", " stroke='black' stroke-width='0.5'"),
    ] {
        let nested_inner = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='40'>{style_tag}\
             <text x='5' y='25' font-family='Exp4' font-size='12'{stroke_attr}>{txt_over}</text>\
             </svg>"
        );
        let nested_uri = data_uri("image/svg+xml", nested_inner.as_bytes());

        let cases: &[(&str, String, bool)] = &[
            (
                "use",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='50'>{style_tag}\
                     <defs><text id='t' x='5' y='30' font-family='Exp4' font-size='12'{stroke_attr}>{txt_over}</text></defs>\
                     <use href='#t'/>\
                     </svg>"
                ),
                false,
            ),
            (
                "pattern",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='50'>{style_tag}\
                     <defs><pattern id='p' width='20' height='20' patternUnits='userSpaceOnUse'>\
                       <text x='5' y='15' font-family='Exp4' font-size='12'{stroke_attr}>{txt_over}</text>\
                     </pattern></defs>\
                     <rect width='100' height='40' fill='url(#p)'/>\
                     </svg>"
                ),
                false,
            ),
            (
                "pattern-href",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='50'>{style_tag}\
                     <defs>\
                       <pattern id='p1' width='20' height='20' patternUnits='userSpaceOnUse'>\
                         <text x='5' y='15' font-family='Exp4' font-size='12'{stroke_attr}>{txt_over}</text>\
                       </pattern>\
                       <pattern id='p2' href='#p1'/>\
                     </defs>\
                     <rect width='100' height='40' fill='url(#p2)'/>\
                     </svg>"
                ),
                false,
            ),
            (
                "mask",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='50'>{style_tag}\
                     <defs><mask id='m'>\
                       <text x='5' y='30' font-family='Exp4' font-size='12' fill='white'{stroke_attr}>{txt_over}</text>\
                     </mask></defs>\
                     <rect width='100' height='40' mask='url(#m)'/>\
                     </svg>"
                ),
                false,
            ),
            (
                "clipPath",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='50'>{style_tag}\
                     <defs><clipPath id='c'>\
                       <text x='5' y='30' font-family='Exp4' font-size='12'{stroke_attr}>{txt_over}</text>\
                     </clipPath></defs>\
                     <rect width='100' height='40' clip-path='url(#c)'/>\
                     </svg>"
                ),
                false,
            ),
            (
                "marker",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='50'>{style_tag}\
                     <defs><marker id='mk' markerWidth='10' markerHeight='10'>\
                       <text x='5' y='10' font-family='Exp4' font-size='12'{stroke_attr}>{txt_over}</text>\
                     </marker></defs>\
                     <path d='M0 0 L50 20' marker-start='url(#mk)'/>\
                     </svg>"
                ),
                false,
            ),
            (
                "feImage",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='50'>{style_tag}\
                     <defs>\
                       <text id='t' x='5' y='30' font-family='Exp4' font-size='12'{stroke_attr}>{txt_over}</text>\
                       <filter id='f'><feImage href='#t'/></filter>\
                     </defs>\
                     <rect width='100' height='40' filter='url(#f)'/>\
                     </svg>"
                ),
                false,
            ),
            (
                "dup-id-pattern",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='50'>{style_tag}\
                     <defs>\
                       <pattern id='p' width='20' height='20' patternUnits='userSpaceOnUse'/>\
                       <pattern id='p' width='20' height='20' patternUnits='userSpaceOnUse'>\
                         <text x='5' y='15' font-family='Exp4' font-size='12'{stroke_attr}>{txt_over}</text>\
                       </pattern>\
                     </defs>\
                     <rect width='100' height='40' fill='url(#p)'/>\
                     </svg>"
                ),
                false,
            ),
            (
                "nested-svg-image",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='50'>\
                     <image href='{nested_uri}' width='100' height='40'/>\
                     </svg>"
                ),
                true,
            ),
            (
                "tref",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='50'>{style_tag}\
                     <defs><g id='src'>{txt_over}</g></defs>\
                     <text x='5' y='30' font-family='Exp4' font-size='12'{stroke_attr}><tref href='#src'/></text>\
                     </svg>"
                ),
                false,
            ),
        ];

        for &(label, ref svg, is_nested) in cases {
            let html =
                format!("<!DOCTYPE html><meta charset='utf-8'><body>{svg}<p>AFTER</p></body>");
            let out = render(&html, &opts).expect("refuses cleanly");
            assert_eq!(
                out.warnings.len(),
                1,
                "{label}/{route}: expected one glyph-limit warning, got {:?}",
                out.warnings
            );
            assert!(
                out.warnings[0].contains("max_svg_glyphs"),
                "{label}/{route}: expected max_svg_glyphs warning, got {:?}",
                out.warnings
            );
            if !is_nested {
                let info = inspect_pdf_text(&out.pdf);
                let joined: String = info.runs.iter().map(|(t, ..)| t.as_str()).collect();
                assert_eq!(
                    joined, "AFTER",
                    "{label}/{route}: refused SVG must leave only host text"
                );
            }
        }
    }
}

#[test]
fn metadata_resolves_per_span_font_size_font_shorthand_missing_textpath_and_repeated_ticks() {
    // 1. `<text font-size="0"><tspan font-size="16">Hello</tspan></text>` followed by repeated
    //    `"0"` tick labels inside translated groups: all three must remain real PDF text.
    let zero_parent_svg = "<svg xmlns='http://www.w3.org/2000/svg' width='300' height='120' \
        font-family='sans-serif' font-size='16'>\
        <text x='10' y='30' font-size='0'><tspan font-size='16'>Hello</tspan></text>\
        <g transform='translate(0, 40)'><text x='10' y='30'>0</text></g>\
        <g transform='translate(0, 70)'><text x='10' y='30'>0</text></g>\
    </svg>";
    for (mode, out) in [
        (
            "file",
            render_file(zero_parent_svg, &RenderOptions::default()),
        ),
        (
            "inline",
            render_inline(zero_parent_svg, &RenderOptions::default()),
        ),
    ] {
        assert!(
            out.warnings.is_empty(),
            "zero-parent/{mode}: {:?}",
            out.warnings
        );
        let info = inspect_pdf_text(&out.pdf);
        assert_eq!(info.path_fills, 0, "zero-parent/{mode}: must not outline");
        assert_subset_fonts_embedded(&info, &format!("zero-parent/{mode}"));
        let strings: Vec<&str> = info.runs.iter().map(|(t, ..)| t.as_str()).collect();
        assert_eq!(strings, vec!["Hello", "0", "0"], "zero-parent/{mode}");
    }

    // 2. CSS `font` shorthand overriding `font-size="0"` on `<text>` and ancestor `<g>`.
    for (label, svg) in [
        (
            "text-shorthand-override",
            "<svg xmlns='http://www.w3.org/2000/svg' width='300' height='80'>\
             <text x='10' y='40' font-size='0' style='font: 16px sans-serif'>Hello</text>\
             </svg>",
        ),
        (
            "group-shorthand-override",
            "<svg xmlns='http://www.w3.org/2000/svg' width='240' height='80'>\
             <g font-size='0'><text x='10' y='40' style='font: 16px sans-serif'>Hello</text></g>\
             </svg>",
        ),
    ] {
        for (mode, out) in [
            ("file", render_file(svg, &RenderOptions::default())),
            ("inline", render_inline(svg, &RenderOptions::default())),
        ] {
            assert!(
                out.warnings.is_empty(),
                "{label}/{mode}: {:?}",
                out.warnings
            );
            let info = inspect_pdf_text(&out.pdf);
            assert_eq!(info.path_fills, 0, "{label}/{mode}: must not outline");
            assert_subset_fonts_embedded(&info, &format!("{label}/{mode}"));
            let strings: Vec<&str> = info.runs.iter().map(|(t, ..)| t.as_str()).collect();
            assert_eq!(strings, vec!["Hello"], "{label}/{mode}");
        }
    }

    // 3. CSS `font` shorthand setting `0px` skips the first `<text>` so a second identical RTL
    //    `<text>` at the same coordinates stays real text anchored RTL (matching control).
    let rtl_ctrl_svg = "<svg xmlns='http://www.w3.org/2000/svg' width='300' height='80' \
        font-family='sans-serif' font-size='24'>\
        <text x='95' y='62' direction='rtl'>مرحبا</text>\
    </svg>";
    let rtl_ctrl_x =
        inspect_pdf_text(&render_file(rtl_ctrl_svg, &RenderOptions::default()).pdf).runs[0].1;
    let shorthand_zero_svg = "<svg xmlns='http://www.w3.org/2000/svg' width='300' height='80' \
        font-family='sans-serif' font-size='24'>\
        <text x='95' y='62' style='font: 0px sans-serif' direction='ltr'>مرحبا</text>\
        <text x='95' y='62' direction='rtl'>مرحبا</text>\
    </svg>";
    for (mode, out) in [
        (
            "file",
            render_file(shorthand_zero_svg, &RenderOptions::default()),
        ),
        (
            "inline",
            render_inline(shorthand_zero_svg, &RenderOptions::default()),
        ),
    ] {
        assert!(
            out.warnings.is_empty(),
            "shorthand-zero/{mode}: {:?}",
            out.warnings
        );
        let info = inspect_pdf_text(&out.pdf);
        assert_eq!(
            info.path_fills, 0,
            "shorthand-zero/{mode}: must not outline"
        );
        assert_subset_fonts_embedded(&info, &format!("shorthand-zero/{mode}"));
        assert!(
            (info.runs[0].1 - rtl_ctrl_x).abs() < 0.25,
            "shorthand-zero/{mode}: expected RTL x≈{rtl_ctrl_x}, got {}",
            info.runs[0].1
        );
    }

    // 4. `<text><textPath href="#missing">Ghost</textPath></text>` followed by repeated `"0"`
    //    tick labels: the broken textPath is dropped by usvg and both `"0"` labels stay real text.
    let broken_tp_svg = "<svg xmlns='http://www.w3.org/2000/svg' width='300' height='120' \
        font-family='sans-serif' font-size='16'>\
        <text><textPath href='#missing'>Ghost</textPath></text>\
        <g transform='translate(0, 40)'><text x='10' y='30'>0</text></g>\
        <g transform='translate(0, 70)'><text x='10' y='30'>0</text></g>\
    </svg>";
    for (mode, out) in [
        (
            "file",
            render_file(broken_tp_svg, &RenderOptions::default()),
        ),
        (
            "inline",
            render_inline(broken_tp_svg, &RenderOptions::default()),
        ),
    ] {
        let info = inspect_pdf_text(&out.pdf);
        assert_eq!(info.path_fills, 0, "broken-tp/{mode}: must not outline");
        assert_subset_fonts_embedded(&info, &format!("broken-tp/{mode}"));
        let strings: Vec<&str> = info.runs.iter().map(|(t, ..)| t.as_str()).collect();
        assert_eq!(strings, vec!["0", "0"], "broken-tp/{mode}");
    }

    // 5. Chart with a dozen identical `"0"` tick labels plus one odd text of each of the three
    //    kinds: every drawn label (12 ticks + LabelA + LabelB = 14) must stay real text.
    let mut ticks = String::new();
    for i in 0..12 {
        let y = 20 + i * 18;
        ticks.push_str(&format!(
            "<g transform='translate(0, {y})'><text x='10' y='15'>0</text></g>"
        ));
    }
    let chart_svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='360' height='320' \
            font-family='sans-serif' font-size='14'>\
            <text x='10' y='16' font-size='0'><tspan font-size='14'>LabelA</tspan></text>\
            <g font-size='0'><text x='120' y='16' style='font: 14px sans-serif'>LabelB</text></g>\
            <text><textPath href='#missing'>Ghost</textPath></text>\
            {ticks}\
         </svg>"
    );
    for (mode, out) in [
        ("file", render_file(&chart_svg, &RenderOptions::default())),
        (
            "inline",
            render_inline(&chart_svg, &RenderOptions::default()),
        ),
    ] {
        let info = inspect_pdf_text(&out.pdf);
        assert_eq!(info.path_fills, 0, "chart/{mode}: no label may be outlined");
        assert_subset_fonts_embedded(&info, &format!("chart/{mode}"));
        let strings: Vec<&str> = info.runs.iter().map(|(t, ..)| t.as_str()).collect();
        let mut expected = vec!["LabelA", "LabelB"];
        expected.extend(std::iter::repeat_n("0", 12));
        assert_eq!(strings, expected, "chart/{mode}");
    }
}

#[test]
fn zero_sized_shape_textpath_keeps_differing_identical_labels_real_and_anchored() {
    let ctrl_rtl = "<svg xmlns='http://www.w3.org/2000/svg' width='300' height='120' \
        font-family='sans-serif' font-size='20'>\
        <text x='150' y='40' direction='rtl'>Hello</text>\
    </svg>";
    let ctrl_ltr = "<svg xmlns='http://www.w3.org/2000/svg' width='300' height='120' \
        font-family='sans-serif' font-size='20'>\
        <text x='150' y='80' direction='ltr'>Hello</text>\
    </svg>";
    let ctrl_rtl_x =
        inspect_pdf_text(&render_file(ctrl_rtl, &RenderOptions::default()).pdf).runs[0].1;
    let ctrl_ltr_x =
        inspect_pdf_text(&render_file(ctrl_ltr, &RenderOptions::default()).pdf).runs[0].1;
    assert!(
        ctrl_rtl_x + 10.0 < ctrl_ltr_x,
        "RTL start-anchored Hello ({ctrl_rtl_x}) must sit left of LTR ({ctrl_ltr_x})"
    );

    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='300' height='120' \
        font-family='sans-serif' font-size='20'>\
        <defs><rect id='zr' width='0' height='0'/></defs>\
        <text><textPath href='#zr'>Ghost</textPath></text>\
        <g transform='translate(0, 0)'><text x='150' y='40' direction='rtl'>Hello</text></g>\
        <g transform='translate(0, 40)'><text x='150' y='40' direction='ltr'>Hello</text></g>\
    </svg>";

    for (mode, out) in [
        ("file", render_file(svg, &RenderOptions::default())),
        ("inline", render_inline(svg, &RenderOptions::default())),
    ] {
        assert!(
            out.warnings.is_empty(),
            "zero-rect/{mode}: {:?}",
            out.warnings
        );
        let info = inspect_pdf_text(&out.pdf);
        assert_eq!(
            info.path_fills, 0,
            "zero-rect/{mode}: must emit real text, not outlines"
        );
        assert_subset_fonts_embedded(&info, &format!("zero-rect/{mode}"));
        assert_eq!(
            info.runs.len(),
            2,
            "zero-rect/{mode}: expected 2 Hello runs"
        );
        assert_eq!(info.runs[0].0, "Hello", "zero-rect/{mode}: first run text");
        assert_eq!(info.runs[1].0, "Hello", "zero-rect/{mode}: second run text");
        assert!(
            (info.runs[0].1 - ctrl_rtl_x).abs() < 0.25,
            "zero-rect/{mode}: RTL Hello x={} expected ≈{ctrl_rtl_x}",
            info.runs[0].1
        );
        assert!(
            (info.runs[1].1 - ctrl_ltr_x).abs() < 0.25,
            "zero-rect/{mode}: LTR Hello x={} expected ≈{ctrl_ltr_x}",
            info.runs[1].1
        );
    }
}

/// Builds a valid SFNT from repository `simple.ttf` with an injected `SVG ` table whose
/// glyph 2 (`'A'`) document is `glyph_svg`.
fn build_svg_table_ttf(glyph_svg: &[u8]) -> Vec<u8> {
    // OpenType `SVG ` table: 10-byte header + 2-byte numEntries + 12-byte record + SVG doc.
    let mut svg_table = Vec::with_capacity(24 + glyph_svg.len());
    svg_table.extend_from_slice(&0u16.to_be_bytes()); // version = 0
    svg_table.extend_from_slice(&10u32.to_be_bytes()); // svgDocumentListOffset = 10
    svg_table.extend_from_slice(&0u32.to_be_bytes()); // reserved
    svg_table.extend_from_slice(&1u16.to_be_bytes()); // numEntries = 1
    svg_table.extend_from_slice(&2u16.to_be_bytes()); // startGlyphID = 2 ('A')
    svg_table.extend_from_slice(&2u16.to_be_bytes()); // endGlyphID = 2 ('A')
    svg_table.extend_from_slice(&14u32.to_be_bytes()); // svgDocOffset relative to doc list
    svg_table.extend_from_slice(&(glyph_svg.len() as u32).to_be_bytes());
    svg_table.extend_from_slice(glyph_svg);
    rebuild_sfnt_with_table(SIMPLE_TTF, *b"SVG ", svg_table)
}

#[test]
fn declared_font_svg_table_is_stripped_on_admission() {
    // Embed a bright green rectangle (`#00FF00`) inside glyph 2's OpenType `SVG ` table.
    // Because the `SVG ` table is stripped on font admission, outlined text draws `simple.ttf`'s
    // black TrueType outline and never emits `#00FF00` or any embedded image.
    let glyph_svg = b"<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 100 100'>\
        <rect width='100' height='100' fill='#00FF00'/></svg>";
    let font_bytes = build_svg_table_ttf(glyph_svg);
    let font_uri = data_uri("font/ttf", &font_bytes);
    let is_marker_green = |c: &[u8; 3]| c[0] < 20 && c[1] > 235 && c[2] < 20;

    // 1) SVG-declared @font-face on outlined text, plain and with unicode-range.
    for (label, extra_desc) in [("plain", ""), ("unicode-range", "unicode-range: U+0041;")] {
        let svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='80'>\
             <style>@font-face {{ font-family: 'SvgTabFont'; src: url('{font_uri}'); {extra_desc} }}</style>\
             <text x='10' y='50' font-family='SvgTabFont' font-size='32' \
                   fill='#000000' stroke='#000000' stroke-width='0.5'>AAA</text>\
             </svg>"
        );
        let out = render_file(&svg, &RenderOptions::default());
        assert!(
            out.warnings.is_empty(),
            "svg-table outline/{label}: expected 0 warnings, got {:?}",
            out.warnings
        );
        let info = inspect_pdf_text(&out.pdf);
        assert_eq!(info.image_count, 0, "svg-table outline/{label}: no images");
        assert!(
            info.path_fills > 0,
            "svg-table outline/{label}: ordinary TrueType outline glyphs must draw"
        );
        assert!(
            !info.fill_colors.iter().any(is_marker_green),
            "svg-table outline/{label}: OpenType SVG table painted #00FF00 instead of being stripped: {:?}",
            info.fill_colors
        );
    }

    // 2) SVG-declared @font-face on real-text route.
    let svg_real = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='80'>\
         <style>@font-face {{ font-family: 'SvgTabFont'; src: url('{font_uri}'); }}</style>\
         <text x='10' y='50' font-family='SvgTabFont' font-size='32'>AAA</text>\
         </svg>"
    );
    let out_real = render_file(&svg_real, &RenderOptions::default());
    assert!(
        out_real.warnings.is_empty(),
        "svg-table real: expected 0 warnings, got {:?}",
        out_real.warnings
    );
    let info_real = inspect_pdf_text(&out_real.pdf);
    assert_eq!(info_real.image_count, 0, "svg-table real: no images");
    assert_eq!(
        info_real.runs.first().map(|r| r.0.as_str()),
        Some("AAA"),
        "svg-table real: expected real text AAA"
    );
    assert!(
        !info_real.fill_colors.iter().any(is_marker_green),
        "svg-table real: OpenType SVG table leaked #00FF00"
    );

    // 3) Inline <svg> inheriting host @font-face carrying an `SVG ` table (outlined route).
    let html_inline = format!(
        "<!DOCTYPE html><meta charset='utf-8'><style>\
         @font-face {{ font-family: 'HostSvgTab'; src: url('{font_uri}'); }}\
         </style><body>\
         <svg xmlns='http://www.w3.org/2000/svg' width='200' height='80'>\
         <text x='10' y='50' font-family='HostSvgTab' font-size='32' \
               fill='#000000' stroke='#000000' stroke-width='0.5'>AAA</text>\
         </svg></body>"
    );
    let out_inline = render(&html_inline, &RenderOptions::default()).expect("inline renders");
    assert!(
        out_inline.warnings.is_empty(),
        "svg-table host inline: expected 0 warnings, got {:?}",
        out_inline.warnings
    );
    let info_inline = inspect_pdf_text(&out_inline.pdf);
    assert_eq!(
        info_inline.image_count, 0,
        "svg-table host inline: no images"
    );
    assert!(
        info_inline.path_fills > 0,
        "svg-table host inline: ordinary TrueType outline glyphs must draw"
    );
    assert!(
        !info_inline.fill_colors.iter().any(is_marker_green),
        "svg-table host inline: OpenType SVG table painted #00FF00 instead of being stripped: {:?}",
        info_inline.fill_colors
    );
}

#[test]
fn single_text_chunk_over_cap_is_refused_while_multi_chunk_draws() {
    // 1) Short ordinary single <text> draws cleanly with zero warnings.
    let short_svg = "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='50'>\
         <text x='10' y='30' font-family='sans-serif' font-size='14'>Hello world</text>\
         </svg>";
    let out_short = render_file(short_svg, &RenderOptions::default());
    assert!(
        out_short.warnings.is_empty(),
        "short text: {:?}",
        out_short.warnings
    );
    assert_eq!(inspect_pdf_text(&out_short.pdf).runs[0].0, "Hello world");

    // 2) Single chunk over the 40,000-character cap is refused pre-conversion with
    //    `max_svg_glyphs`, leaving surrounding host content intact: direct, via `<use>`,
    //    and with empty/hidden `<tspan x>` dividers that do not start a real chunk.
    let big_chunk = "a".repeat(40_001);
    let half = "a".repeat(20_001);
    let refusal_cases = [
        (
            "direct",
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='400' height='80'>\
                 <text x='10' y='40' font-family='sans-serif' font-size='12'>{big_chunk}</text>\
                 </svg>"
            ),
        ),
        (
            "via-use",
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='400' height='80'>\
                 <defs><text id='big' x='10' y='40' font-family='sans-serif' font-size='12'>{big_chunk}</text></defs>\
                 <use href='#big'/>\
                 </svg>"
            ),
        ),
        (
            "empty-tspan-x",
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='400' height='80'>\
                 <text x='10' y='40'>{half}<tspan x='10'/>{half}</text></svg>"
            ),
        ),
        (
            "display-none-tspan-x",
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='400' height='80'>\
                 <text x='10' y='40'>{half}<tspan x='10' display='none'>x</tspan>{half}</text></svg>"
            ),
        ),
        (
            "font-size-zero-tspan-x",
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='400' height='80'>\
                 <text x='10' y='40'>{half}<tspan x='10' font-size='0'>x</tspan>{half}</text></svg>"
            ),
        ),
    ];
    for (label, svg) in refusal_cases {
        let html = format!("<!DOCTYPE html><meta charset='utf-8'><body>{svg}<p>AFTER</p></body>");
        let out = render(&html, &RenderOptions::default()).expect("refuses cleanly");
        assert!(
            out.warnings.iter().any(|w| w.contains("max_svg_glyphs")),
            "{label}: over-cap single chunk must warn max_svg_glyphs, got {:?}",
            out.warnings
        );
        let info = inspect_pdf_text(&out.pdf);
        let joined: String = info.runs.iter().map(|r| r.0.as_str()).collect();
        assert_eq!(
            joined, "AFTER",
            "{label}: refused SVG must leave only host text"
        );
    }

    // 3) Over 40,000 characters split across real visible `<tspan x/y>` chunks (200 × 201 =
    //    40,200 chars) draws all characters cleanly with zero warnings.
    let line = "b".repeat(201);
    let mut multi = String::from(
        "<svg xmlns='http://www.w3.org/2000/svg' width='400' height='120'>\
         <text font-family='sans-serif' font-size='10'>",
    );
    for idx in 0..200 {
        let y = 10 + (idx % 10) * 10;
        multi.push_str(&format!("<tspan x='10' y='{y}'>{line}</tspan>"));
    }
    multi.push_str("</text></svg>");
    let out_multi = render_file(&multi, &RenderOptions::default());
    assert!(
        out_multi.warnings.is_empty(),
        "200x201 multi-chunk text must draw without warning, got {:?}",
        out_multi.warnings
    );
    let extracted_multi: usize = inspect_pdf_text(&out_multi.pdf)
        .runs
        .iter()
        .map(|r| r.0.len())
        .sum();
    assert_eq!(
        extracted_multi, 40_200,
        "200x201 multi-chunk text must draw all 40,200 chars"
    );
}

#[test]
fn nested_svg_images_and_rollback_reuse_respect_glyph_budget() {
    let mut opts = RenderOptions::default();
    opts.limits.max_svg_glyphs = 500;

    // 1) Rollback-then-reuse: nested X embeds A (300 chars with marker "VISIBLE_A") plus 250 own
    //    chars (550 > 500), so X is refused and rolls back glyph usage to 0. Outer then draws A
    //    directly (300 <= 500): A must be drawn cleanly, never silently dropped.
    let a_text = format!("VISIBLE_A{}", "a".repeat(291));
    let a_svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='30'>\
         <text x='2' y='18' font-family='sans-serif' font-size='10'>{a_text}</text></svg>"
    );
    let a_uri = data_uri("image/svg+xml", a_svg.as_bytes());
    let x_svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='140' height='60'>\
         <image href='{a_uri}' width='120' height='30'/>\
         <text x='2' y='48' font-family='sans-serif' font-size='10'>{}</text></svg>",
        "x".repeat(250)
    );
    let x_uri = data_uri("image/svg+xml", x_svg.as_bytes());
    let outer_rb = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='300' height='80'>\
         <image href='{x_uri}' width='140' height='60'/>\
         <image href='{a_uri}' x='150' width='120' height='30'/></svg>"
    );
    let out_rb = render_file(&outer_rb, &opts);
    assert_eq!(
        out_rb.warnings.len(),
        1,
        "rollback-reuse: expected 1 warning for X only, got {:?}",
        out_rb.warnings
    );
    assert!(
        out_rb.warnings[0].contains("max_svg_glyphs"),
        "rollback-reuse: expected max_svg_glyphs warning, got {:?}",
        out_rb.warnings
    );
    let info_rb = inspect_pdf_text(&out_rb.pdf);
    let joined_rb: String = info_rb.runs.iter().map(|r| r.0.as_str()).collect();
    assert!(
        joined_rb.contains("VISIBLE_A"),
        "rollback-reuse: outer A must be drawn after X's rollback, got {joined_rb:?}"
    );

    // 2) Single nested SVG of 200 chars reused 3x via <use> (limit 500): first 2 draw (400),
    //    3rd cache hit is refused with max_svg_glyphs.
    let item_svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='80' height='20'>\
         <text x='2' y='14' font-family='sans-serif' font-size='10'>MARK{}</text></svg>",
        "m".repeat(196)
    );
    let item_uri = data_uri("image/svg+xml", item_svg.as_bytes());
    let outer_3x = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='260' height='30'>\
         <defs><image id='it' href='{item_uri}' width='80' height='20'/></defs>\
         <use href='#it'/><use href='#it' x='85'/><use href='#it' x='170'/></svg>"
    );
    let out_3x = render_file(&outer_3x, &opts);
    assert!(
        out_3x.warnings.iter().any(|w| w.contains("max_svg_glyphs")),
        "3x cached reuse must warn max_svg_glyphs, got {:?}",
        out_3x.warnings
    );
    let info_3x = inspect_pdf_text(&out_3x.pdf);
    let marks = info_3x.runs.iter().filter(|r| r.0.contains("MARK")).count();
    assert_eq!(
        marks, 2,
        "first 2 cached reuses must draw and 3rd must be refused"
    );
}
