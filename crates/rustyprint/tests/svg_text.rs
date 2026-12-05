//! Phase 11: SVG text as real, searchable PDF text (S4, section 5.4, F1–F5, L2, B1, X6).

mod common;

use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::process::Command;

use common::image_count;
use rustyprint::{Output, RenderOptions, render};

const SIMPLE_TTF: &[u8] = include_bytes!("../../../tests/fixtures/css-at-rules/assets/simple.ttf");
const NARROW_TTF: &[u8] = include_bytes!("../../../tests/fixtures/css-at-rules/assets/narrow.ttf");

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

/// Decoded text runs extracted structurally from page 1 (recursing into Form XObjects),
/// checking that every text object paints visibly (`Tr 0` or `Tr 2` for synthetic bold).
#[derive(Debug)]
struct PdfTextInfo {
    /// Text runs in content stream order, each with `(text, x_pt, y_pt, tr_mode)`.
    runs: Vec<(String, f32, f32, i64)>,
    /// Underlying glyph-level text decoded purely from `ToUnicode` (ignoring `/ActualText`),
    /// each with `(glyph_text, effective_matrix)`.
    glyph_runs: Vec<(String, [f32; 6])>,
    /// Number of filled path operators (`f` / `f*`) outside clip paths.
    path_fills: usize,
    /// Embedded font descriptor names (subset fonts have a 6-letter `XXXXXX+` prefix).
    embedded_fonts: Vec<(String, bool)>,
    /// Number of Image XObjects (`/Subtype /Image`) in the PDF.
    image_count: usize,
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

    struct WalkState {
        runs: Vec<(String, f32, f32, i64)>,
        glyph_runs: Vec<(String, [f32; 6])>,
        path_fills: usize,
    }

    fn walk_stream(
        pdf: &Document,
        content_bytes: &[u8],
        resources: &lopdf::Dictionary,
        parse_to_unicode: &dyn Fn(&lopdf::Dictionary) -> HashMap<u16, String>,
        utf16: &dyn Fn(&[u8]) -> String,
        ctm: [f32; 6],
        state: &mut WalkState,
    ) {
        let Ok(content) = Content::decode(content_bytes) else {
            return;
        };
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

        let mut stack: Vec<[f32; 6]> = Vec::new();
        let mut cur_ctm = ctm;
        let mut cur_map: HashMap<u16, String> = HashMap::new();
        let mut in_text = false;
        let mut tr_mode: i64 = 0;
        let mut tm = [1.0f32, 0.0, 0.0, 1.0, 0.0, 0.0];
        let mut run_text = String::new();
        let mut raw_glyph_text = String::new();
        let mut actual_text_depth = 0usize;
        let mut outer_actual_depth = 0usize;
        let mut outer_actual_text: Option<String> = None;
        let mut outer_first_pos: Option<(f32, f32, i64)> = None;

        for op in &content.operations {
            match op.operator.as_str() {
                "q" => stack.push(cur_ctm),
                "Q" => {
                    if let Some(prev) = stack.pop() {
                        cur_ctm = prev;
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
                    cur_ctm = mul(cur_ctm, m);
                }
                "f" | "f*" | "F" => {
                    state.path_fills += 1;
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
                        if let Ok(inner_bytes) = stream.decompressed_content() {
                            walk_stream(
                                pdf,
                                &inner_bytes,
                                inner_res,
                                parse_to_unicode,
                                utf16,
                                cur_ctm,
                                state,
                            );
                        }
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
                        let eff = mul(cur_ctm, tm);
                        let px = eff[4];
                        let py = eff[5];
                        if !raw_glyph_text.is_empty() {
                            state
                                .glyph_runs
                                .push((std::mem::take(&mut raw_glyph_text), eff));
                        }
                        if outer_actual_depth > 0 {
                            if outer_first_pos.is_none() {
                                outer_first_pos = Some((px, py, tr_mode));
                            }
                        } else if !run_text.is_empty() {
                            state
                                .runs
                                .push((std::mem::take(&mut run_text), px, py, tr_mode));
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
                            let (px, py, tr) = outer_first_pos.take().unwrap_or((0.0, 0.0, 0));
                            state.runs.push((text, px, py, tr));
                        }
                    }
                }
                "TJ" | "Tj" => {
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
        glyph_runs: Vec::new(),
        path_fills: 0,
    };
    walk_stream(
        &pdf,
        &content,
        resources,
        &parse_to_unicode,
        &utf16,
        [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
        &mut state,
    );
    let WalkState {
        runs,
        glyph_runs,
        path_fills,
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

    let image_count = pdf
        .objects
        .values()
        .filter(|obj| {
            obj.as_stream()
                .ok()
                .and_then(|s| s.dict.get(b"Subtype").ok())
                .and_then(|v| v.as_name().ok())
                == Some(b"Image")
        })
        .count();

    PdfTextInfo {
        runs,
        glyph_runs,
        path_fills,
        embedded_fonts,
        image_count,
    }
}

fn make_temp_dir(tag: &str) -> Option<std::path::PathBuf> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("rp-svg-text-{tag}-{}-{id}", std::process::id()));
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

/// Extracts text via `pdftotext -enc UTF-8` (in `-raw` or default mode) when `pdftotext`
/// is on PATH, stripping only Poppler's directional controls and trailing line/page breaks
/// without collapsing or trimming leading/trailing spaces.
fn pdftotext_exact(pdf_bytes: &[u8], raw_mode: bool) -> Option<String> {
    let dir = make_temp_dir("txt")?;
    let path = dir.join("out.pdf");
    std::fs::File::create(&path)
        .ok()?
        .write_all(pdf_bytes)
        .ok()?;
    let mut cmd = Command::new("pdftotext");
    cmd.args(["-enc", "UTF-8"]);
    if raw_mode {
        cmd.arg("-raw");
    }
    let output = cmd.arg(&path).arg("-").output().ok();
    let _ = std::fs::remove_dir_all(&dir);
    let output = output?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    let cleaned = text.replace(['\u{202A}', '\u{202B}', '\u{202C}', '\x0c'], "");
    Some(cleaned.trim_end_matches(['\n', '\r']).to_owned())
}

/// Extracts logical text via `pdftotext -enc UTF-8 -raw` when `pdftotext` is on PATH.
/// Strips only Poppler's outer/span `\u{202B}`/`\u{202C}`/`\u{202A}` wrappers and form feeds.
fn pdftotext_raw(pdf_bytes: &[u8]) -> Option<String> {
    pdftotext_exact(pdf_bytes, true).map(|s| s.trim().to_owned())
}

/// Rasterises page 1 of a PDF with `pdftoppm -png -r 96` (1 pixel = 1 CSS pixel) when
/// available, returning `(width, height, rgb_bytes)`.
fn rasterise_pdf_96dpi(pdf_bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let dir = make_temp_dir("ppm")?;
    let pdf_path = dir.join("page.pdf");
    let prefix = dir.join("img");
    std::fs::write(&pdf_path, pdf_bytes).ok()?;
    let status = Command::new("pdftoppm")
        .args(["-png", "-r", "96", "-f", "1", "-l", "1"])
        .arg(&pdf_path)
        .arg(&prefix)
        .status()
        .ok();
    let result = status
        .filter(|s| s.success())
        .and_then(|_| {
            [
                dir.join("img-1.png"),
                dir.join("img-01.png"),
                dir.join("img-001.png"),
            ]
            .into_iter()
            .find(|p| p.exists())
        })
        .and_then(|p| decode_png_rgb(&p));
    let _ = std::fs::remove_dir_all(&dir);
    result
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
// 1. MUST-list features
// ---------------------------------------------------------------------------

#[test]
fn must_text_anchor_ltr_and_rtl() {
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

        // LTR: start.x > middle.x > end.x (start is right of end because start starts at 150, end ends at 150)
        let ltr_start_x = info.runs[0].1;
        let ltr_mid_x = info.runs[1].1;
        let ltr_end_x = info.runs[2].1;
        assert!(
            ltr_start_x > ltr_mid_x && ltr_mid_x > ltr_end_x,
            "{mode}: LTR anchor x order wrong: start={ltr_start_x}, mid={ltr_mid_x}, end={ltr_end_x}"
        );

        // RTL: start is right-aligned (visual left x < 150), end is left-aligned (visual left x == 150)
        // Therefore rtl_start_x < rtl_mid_x < rtl_end_x, and rtl_end_x ≈ ltr_start_x!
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

        if let Some(extracted) = pdftotext_raw(&output.pdf) {
            let lines: Vec<&str> = extracted.lines().map(str::trim).collect();
            assert_eq!(
                lines,
                vec!["Start", "Middle", "End", "مرحبا", "مرحبا", "مرحبا"],
                "{mode}: pdftotext mismatch"
            );
        }
    }
}

#[test]
fn must_all_seven_dominant_baselines_match_outlines() {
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
    for baseline in baselines {
        let real_svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='160' height='80'>\
                <text x='10' y='40' font-size='20' dominant-baseline='{baseline}' fill='#000000'>Hg</text>\
             </svg>"
        );
        // Same text forced onto outline route via zero-width stroke, to compare against usvg's layout.
        let outline_svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='160' height='80'>\
                <text x='10' y='40' font-size='20' dominant-baseline='{baseline}' fill='#000000' stroke='#000000' stroke-width='0.01'>Hg</text>\
             </svg>"
        );
        for (mode, out_real, out_outline) in [
            (
                "file",
                render_file(&real_svg, &RenderOptions::default()),
                render_file(&outline_svg, &RenderOptions::default()),
            ),
            (
                "inline",
                render_inline(&real_svg, &RenderOptions::default()),
                render_inline(&outline_svg, &RenderOptions::default()),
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

            if let (Some((w1, h1, rgb1)), Some((w2, h2, rgb2))) = (
                rasterise_pdf_96dpi(&out_real.pdf),
                rasterise_pdf_96dpi(&out_outline.pdf),
            ) {
                let b1 = ink_bbox(w1, h1, &rgb1).expect("real text has ink");
                let b2 = ink_bbox(w2, h2, &rgb2).expect("outline text has ink");
                let dy_top = b1.1.abs_diff(b2.1);
                let dy_bot = b1.3.abs_diff(b2.3);
                assert!(
                    dy_top <= 2 && dy_bot <= 2,
                    "{baseline}/{mode}: real bbox {b1:?} vs outline bbox {b2:?}"
                );
            }
        }
    }
    // Verify file and inline produce the same baseline shift and every non-auto baseline
    // moves in the right direction relative to `alphabetic` (PDF y increases upward).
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
fn must_tspan_single_valued_x_y_dx_dy_and_mid_run_font_change() {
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
fn must_transforms_rotation_and_nested_transforms() {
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

        // Verify the outlined reference actually uses the outline path and matches painted bounds.
        let ref_info = inspect_pdf_text(&ref_output.pdf);
        assert!(
            ref_info.runs.is_empty() && ref_info.path_fills > 0,
            "{mode}: reference should be outlined"
        );
        if let (Some((w, h, rgb)), Some((rw, rh, rrgb))) = (
            rasterise_pdf_96dpi(&output.pdf),
            rasterise_pdf_96dpi(&ref_output.pdf),
        ) {
            assert_eq!((w, h), (rw, rh), "{mode}: page dimensions must match");
            let real_box = ink_bbox(w, h, &rgb).expect("real transformed text has ink");
            let ref_box = ink_bbox(rw, rh, &rrgb).expect("outlined reference has ink");
            for (edge, a, b) in [
                ("x0", real_box.0, ref_box.0),
                ("y0", real_box.1, ref_box.1),
                ("x1", real_box.2, ref_box.2),
                ("y1", real_box.3, ref_box.3),
            ] {
                assert!(
                    a.abs_diff(b) <= 3,
                    "{mode}: transformed text {edge} = {a} differs from outlined reference {b} (real={real_box:?}, ref={ref_box:?})"
                );
            }
        }
    }
}

#[test]
fn must_whitespace_default_and_xml_space_preserve() {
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
}

#[test]
fn must_fixture_a16_rtl_and_non_latin_script_fallback() {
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
        if let Some(extracted) = pdftotext_raw(&output.pdf) {
            let lines: Vec<&str> = extracted.lines().map(str::trim).collect();
            assert_eq!(lines, vec!["مرحبا بالعالم", "简体中文测试"], "{mode}");
        }
    }
}

#[test]
fn must_mixed_direction_and_unicode_bidi_on_spans() {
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

        // Verify bidi-override extracts the logical string "Pre ABC Post" while its
        // underlying glyph run is shaped visually reversed ("CBA").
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

        if let Some(extracted) = pdftotext_raw(&output.pdf) {
            let lines: Vec<&str> = extracted.lines().map(str::trim).collect();
            assert_eq!(lines[0], "Hello مرحبا world", "{mode}: line 0");
            assert_eq!(lines[1], "مرحبا ABC عالم", "{mode}: line 1");
            assert_eq!(lines[2], "Pre ABC Post", "{mode}: line 2");
        }
        if let Some(extracted) = pdftotext_exact(&output.pdf, false) {
            assert!(
                extracted.contains("Pre ABC Post"),
                "{mode}: pdftotext default missing logical 'Pre ABC Post': {extracted:?}"
            );
        }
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
fn must_text_cloned_by_use_under_differing_directions_and_id_selector() {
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
        if let Some(extracted) = pdftotext_raw(&output.pdf) {
            let lines: Vec<&str> = extracted.lines().map(str::trim).collect();
            assert_eq!(lines, vec!["مرحبا", "مرحبا"], "{mode}");
        }
    }
}

#[test]
fn must_fixture_a6_three_embed_forms() {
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
        assert_eq!(
            info.path_fills, 0,
            "{mode}: A6 labels must all be real text"
        );
        assert_all_runs_visible(&info, mode);
        assert_subset_fonts_embedded(&info, mode);
        let got: Vec<&str> = info.runs.iter().map(|(t, ..)| t.as_str()).collect();
        assert_eq!(got, expected, "{mode}");
        if let Some(extracted) = pdftotext_raw(&output.pdf) {
            let lines: Vec<&str> = extracted.lines().map(str::trim).collect();
            assert_eq!(lines, expected, "{mode}: pdftotext order");
        }
    }
}

#[test]
fn must_fixture_a14_data_font_with_alias() {
    let font_uri = data_uri("font/ttf", SIMPLE_TTF);
    let svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='140' height='60'>\
            <style>@font-face {{ font-family: 'A14Alias'; src: url('{font_uri}') format('truetype'); }}</style>\
            <text x='12' y='40' font-family='A14Alias' font-size='28' fill='#1f4e9c'>AB</text>\
         </svg>"
    );
    for (mode, output) in [
        ("file", render_file(&svg, &RenderOptions::default())),
        ("data", render_data(&svg, &RenderOptions::default())),
        ("inline", render_inline(&svg, &RenderOptions::default())),
    ] {
        assert!(output.warnings.is_empty(), "{mode}: {:?}", output.warnings);
        assert_eq!(image_count(&output.pdf), 0, "{mode}");
        let info = inspect_pdf_text(&output.pdf);
        assert_eq!(info.path_fills, 0, "{mode}");
        assert_all_runs_visible(&info, mode);
        assert_subset_fonts_embedded(&info, mode);
        assert!(
            info.embedded_fonts
                .iter()
                .any(|(n, _)| n.contains("TestSimple")),
            "{mode}: {:?}",
            info.embedded_fonts
        );
        assert_eq!(info.runs[0].0, "AB", "{mode}");
    }
}

// ---------------------------------------------------------------------------
// 2. MAY-list features, unicode-range for outlines/pixels, closed-path negative startOffset
// ---------------------------------------------------------------------------

#[test]
fn may_list_features_draw_visibly_in_right_place() {
    let cases = [
        (
            "stroked",
            "<text x='10' y='35' font-size='22' fill='#000' stroke='#c00' stroke-width='1'>Hi</text>",
        ),
        (
            "per-glyph rotate",
            "<text x='10' y='35' font-size='22' rotate='15 -15'>Hi</text>",
        ),
        (
            "multi-valued x",
            "<text x='10 45' y='35' font-size='22'>Hi</text>",
        ),
        (
            "multi-valued dx",
            "<text x='10' y='35' dx='0 15' font-size='22'>Hi</text>",
        ),
        (
            "letter-spacing",
            "<text x='10' y='35' font-size='22' letter-spacing='6'>Hi</text>",
        ),
        (
            "word-spacing",
            "<text x='10' y='35' font-size='22' word-spacing='14'>A B</text>",
        ),
        (
            "text-decoration",
            "<text x='10' y='35' font-size='22' text-decoration='underline'>Hi</text>",
        ),
        (
            "textLength",
            "<text x='10' y='35' font-size='22' textLength='90'>Hi</text>",
        ),
        (
            "textPath",
            "<defs><path id='p' d='M 10 35 L 120 35'/></defs>\
             <text font-size='22'><textPath href='#p'>Hi</textPath></text>",
        ),
        (
            "vertical writing-mode",
            "<text x='40' y='15' font-size='18' writing-mode='vertical-rl'>Hi</text>",
        ),
        (
            "gradient fill",
            "<defs><linearGradient id='g'><stop offset='0' stop-color='#f00'/><stop offset='1' stop-color='#00f'/></linearGradient></defs>\
             <text x='10' y='35' font-size='22' fill='url(#g)'>Hi</text>",
        ),
    ];

    for (name, body) in cases {
        let svg =
            format!("<svg xmlns='http://www.w3.org/2000/svg' width='150' height='60'>{body}</svg>");
        let output = render_file(&svg, &RenderOptions::default());
        assert!(output.warnings.is_empty(), "{name}: {:?}", output.warnings);
        if let Some((w, h, rgb)) = rasterise_pdf_96dpi(&output.pdf) {
            let bbox = ink_bbox(w, h, &rgb);
            assert!(bbox.is_some(), "{name}: expected visible ink on page");
        }
    }
}

#[test]
fn may_unicode_range_applies_to_outlined_and_pixel_fallback_text() {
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

    // 1) Stroked (outlined) text: "AB" with Split (A=simple, B=narrow) must be narrower than "AB" with all-simple!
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

    // 2) Pixel-fallback text (gradient fill): same width distinction!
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

    for (label, split_svg, simple_svg) in [
        ("outlined-file", &split_outlined, &simple_outlined),
        ("pixel-file", &split_pixel, &simple_pixel),
    ] {
        let out_split = render_file(split_svg, &RenderOptions::default());
        let out_simple = render_file(simple_svg, &RenderOptions::default());
        assert!(
            out_split.warnings.is_empty(),
            "{label}: {:?}",
            out_split.warnings
        );
        assert!(
            out_simple.warnings.is_empty(),
            "{label}: {:?}",
            out_simple.warnings
        );

        if let (Some((w1, h1, rgb1)), Some((w2, h2, rgb2))) = (
            rasterise_pdf_96dpi(&out_split.pdf),
            rasterise_pdf_96dpi(&out_simple.pdf),
        ) {
            let b_split = ink_bbox(w1, h1, &rgb1).expect("split has ink");
            let b_simple = ink_bbox(w2, h2, &rgb2).expect("simple has ink");
            let width_split = b_split.2 - b_split.0;
            let width_simple = b_simple.2 - b_simple.0;
            assert!(
                width_split + 4 < width_simple,
                "{label}: expected narrow 'B' via unicode-range (split width {width_split} vs all-simple width {width_simple})"
            );
        }
    }

    // 3) Fallback from unicode-range face to an unrestricted face (in CSS Fonts, later
    //    `@font-face` rules take precedence, so the base `simple` face comes first and
    //    `narrow` with `unicode-range: U+0041` overrides `'A'`; `simple` must not clobber `'A'`).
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
    let out_simple = render_file(&simple_outlined, &RenderOptions::default());
    assert!(out_mix.warnings.is_empty(), "{:?}", out_mix.warnings);
    if let (Some((w1, h1, rgb1)), Some((w2, h2, rgb2))) = (
        rasterise_pdf_96dpi(&out_mix.pdf),
        rasterise_pdf_96dpi(&out_simple.pdf),
    ) {
        let b_mix = ink_bbox(w1, h1, &rgb1).expect("mix has ink");
        let b_simple = ink_bbox(w2, h2, &rgb2).expect("simple has ink");
        assert!(
            (b_mix.2 - b_mix.0) + 4 < (b_simple.2 - b_simple.0),
            "fallback to unrestricted face must not clobber unicode-range face on 'A': mix={b_mix:?}, simple={b_simple:?}"
        );
    }
}

#[test]
fn may_closed_path_negative_start_offset_warns_not_silent_loss() {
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
            "{mode}: negative startOffset on closed path must warn (B1), got no warnings"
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
}

// ---------------------------------------------------------------------------
// 3. F5 missing glyph behaviour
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
// 4. Glyph limit (L2) and GSUB shaping expansion bounds (X6)
// ---------------------------------------------------------------------------

/// Builds a valid SFNT TrueType font based on `SIMPLE_TTF` with an added `GSUB` table
/// containing `lookups` chained `MultipleSubst` lookups, each expanding glyph 1 ('A') into
/// `fanout` copies of glyph 1.
fn build_gsub_expanding_ttf(lookups: usize, fanout: usize) -> Vec<u8> {
    // Parse existing SFNT tables from SIMPLE_TTF.
    let num_tables = u16::from_be_bytes([SIMPLE_TTF[4], SIMPLE_TTF[5]]) as usize;
    let mut tables: Vec<([u8; 4], Vec<u8>)> = Vec::with_capacity(num_tables + 1);
    for i in 0..num_tables {
        let rec = 12 + i * 16;
        let tag = [
            SIMPLE_TTF[rec],
            SIMPLE_TTF[rec + 1],
            SIMPLE_TTF[rec + 2],
            SIMPLE_TTF[rec + 3],
        ];
        let offset = u32::from_be_bytes([
            SIMPLE_TTF[rec + 8],
            SIMPLE_TTF[rec + 9],
            SIMPLE_TTF[rec + 10],
            SIMPLE_TTF[rec + 11],
        ]) as usize;
        let length = u32::from_be_bytes([
            SIMPLE_TTF[rec + 12],
            SIMPLE_TTF[rec + 13],
            SIMPLE_TTF[rec + 14],
            SIMPLE_TTF[rec + 15],
        ]) as usize;
        tables.push((tag, SIMPLE_TTF[offset..offset + length].to_vec()));
    }

    // Build a minimal GSUB v1.0 with ScriptList ('DFLT' + 'latn'), FeatureList ('ccmp'), LookupList.
    let mut gsub = Vec::new();
    let push_u16 = |buf: &mut Vec<u8>, v: u16| buf.extend_from_slice(&v.to_be_bytes());
    let push_u32 = |buf: &mut Vec<u8>, v: u32| buf.extend_from_slice(&v.to_be_bytes());

    // Header (10 bytes): major=1, minor=0, scriptListOffset, featureListOffset, lookupListOffset
    push_u16(&mut gsub, 1);
    push_u16(&mut gsub, 0);
    let script_list_off_pos = gsub.len();
    push_u16(&mut gsub, 0);
    let feature_list_off_pos = gsub.len();
    push_u16(&mut gsub, 0);
    let lookup_list_off_pos = gsub.len();
    push_u16(&mut gsub, 0);

    // ScriptList: 2 scripts ('DFLT', 'latn') sharing one ScriptTable -> one DefaultLangSys -> feature 0
    let script_list_off = gsub.len() as u16;
    push_u16(&mut gsub, 2); // scriptCount
    gsub.extend_from_slice(b"DFLT");
    push_u16(&mut gsub, 14); // offset from ScriptList to ScriptTable
    gsub.extend_from_slice(b"latn");
    push_u16(&mut gsub, 14);
    // ScriptTable (4 bytes): defaultLangSysOffset=4, langSysCount=0
    push_u16(&mut gsub, 4);
    push_u16(&mut gsub, 0);
    // LangSysTable (8 bytes): lookupOrder=0, reqFeatureIndex=0xFFFF, featureIndexCount=1, featureIndex[0]=0
    push_u16(&mut gsub, 0);
    push_u16(&mut gsub, 0xFFFF);
    push_u16(&mut gsub, 1);
    push_u16(&mut gsub, 0);

    // FeatureList: 1 feature 'ccmp' referencing all `lookups` lookups 0..lookups
    let feature_list_off = gsub.len() as u16;
    push_u16(&mut gsub, 1); // featureCount
    gsub.extend_from_slice(b"ccmp");
    push_u16(&mut gsub, 8); // offset from FeatureList to FeatureTable
    // FeatureTable: featureParams=0, lookupIndexCount=lookups, lookupListIndices=0..lookups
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
    // LookupTable (8 bytes): lookupType=2 (Multiple), lookupFlag=0, subTableCount=1, subtableOffset=8
    push_u16(&mut gsub, 2);
    push_u16(&mut gsub, 0);
    push_u16(&mut gsub, 1);
    push_u16(&mut gsub, 8);
    // MultipleSubstFormat1: format=1, coverageOffset=8, sequenceCount=1, sequenceOffset=14
    push_u16(&mut gsub, 1);
    push_u16(&mut gsub, 8);
    push_u16(&mut gsub, 1);
    push_u16(&mut gsub, 14);
    // CoverageFormat1 (6 bytes): format=1, glyphCount=1, glyphArray=[2 ('A')]
    push_u16(&mut gsub, 1);
    push_u16(&mut gsub, 1);
    push_u16(&mut gsub, 2);
    // SequenceTable: glyphCount=fanout, substituteGlyphIDs=[2; fanout]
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

    tables.push((*b"GSUB", gsub));
    tables.sort_by_key(|(tag, _)| *tag);

    // Zero head.checkSumAdjustment before assembling.
    for (tag, data) in &mut tables {
        if tag == b"head" && data.len() >= 12 {
            data[8..12].copy_from_slice(&[0, 0, 0, 0]);
        }
    }

    let n = tables.len() as u16;
    let entry_selector = (n as f32).log2().floor() as u16;
    let search_range = (1u16 << entry_selector) * 16;
    let range_shift = n * 16 - search_range;

    let mut out = Vec::new();
    push_u32(&mut out, 0x0001_0000);
    push_u16(&mut out, n);
    push_u16(&mut out, search_range);
    push_u16(&mut out, entry_selector);
    push_u16(&mut out, range_shift);

    let checksum = |data: &[u8]| -> u32 {
        let mut sum = 0u32;
        for chunk in data.chunks(4) {
            let mut b = [0u8; 4];
            b[..chunk.len()].copy_from_slice(chunk);
            sum = sum.wrapping_add(u32::from_be_bytes(b));
        }
        sum
    };

    let mut offset = 12 + tables.len() * 16;
    let mut head_offset = 0usize;
    for (tag, data) in &tables {
        if tag == b"head" {
            head_offset = offset;
        }
        out.extend_from_slice(tag);
        push_u32(&mut out, checksum(data));
        push_u32(&mut out, offset as u32);
        push_u32(&mut out, data.len() as u32);
        offset += (data.len() + 3) & !3;
    }
    for (_, data) in &tables {
        out.extend_from_slice(data);
        while out.len() % 4 != 0 {
            out.push(0);
        }
    }
    let whole_checksum = checksum(&out);
    let adj = 0xB1B0_AFBAu32.wrapping_sub(whole_checksum);
    out[head_offset + 8..head_offset + 12].copy_from_slice(&adj.to_be_bytes());
    out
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

    // 3. Expanding GSUB font (6 lookups × 2 = 64× expansion) is accepted and metered by
    //    `max_svg_glyphs` (4 chars -> 256 glyphs: fits at 256, refused at 255).
    let expand64_uri = data_uri("font/ttf", &build_gsub_expanding_ttf(6, 2));
    let svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='140' height='50'>\
            <style>@font-face {{ font-family: 'Exp64'; src: url('{expand64_uri}') format('truetype'); }}</style>\
            <text x='5' y='35' font-family='Exp64' font-size='20'>AAAA</text>\
         </svg>"
    );
    let mut opts_fit64 = RenderOptions::default();
    opts_fit64.limits.max_svg_glyphs = 256;
    let out_fit64 = render_file(&svg, &opts_fit64);
    assert!(
        out_fit64.warnings.is_empty(),
        "valid 64x GSUB font must be accepted within glyph budget, got {:?}",
        out_fit64.warnings
    );
    let info_fit64 = inspect_pdf_text(&out_fit64.pdf);
    assert!(
        info_fit64
            .embedded_fonts
            .iter()
            .any(|(n, _)| n.contains("TestSimple")),
        "64x GSUB font must be embedded: {:?}",
        info_fit64.embedded_fonts
    );
    let mut opts_over64 = RenderOptions::default();
    opts_over64.limits.max_svg_glyphs = 255;
    let out_over64 = render_file(&svg, &opts_over64);
    assert!(
        out_over64
            .warnings
            .iter()
            .any(|w| w.contains("max_svg_glyphs")),
        "64x GSUB expansion exceeding max_svg_glyphs must warn, got {:?}",
        out_over64.warnings
    );
}

#[test]
fn must_font_family_list_sizes_weights_styles_and_fill_opacity() {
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
        let joined: String = info.runs.iter().map(|(t, ..)| t.as_str()).collect();
        assert_eq!(
            joined, "Regular12Bold18ItalicMonoTranslucent",
            "{form}: logical order"
        );
        if let Some(raw) = pdftotext_raw(&out.pdf) {
            for word in ["Regular12", "Bold18", "ItalicMono", "Translucent"] {
                assert!(
                    raw.contains(word),
                    "{form}: pdftotext missing {word}: {raw:?}"
                );
            }
        }
        // Check that `fill-opacity='0.35'` produces a lighter-than-black rasterised row while
        // `Regular12` (opaque `#111`) renders near black.
        if let Some((w, h, rgb)) = rasterise_pdf_96dpi(&out.pdf) {
            let (_, top, _, bottom) = ink_bbox(w, h, &rgb).expect("ink");
            let min_luma_in_band = |y_min: u32, y_max: u32| -> u8 {
                let mut best = 255u8;
                for y in y_min.min(h)..y_max.min(h) {
                    for x in 0..w {
                        let off = ((y * w + x) * 3) as usize;
                        let luma = ((u16::from(rgb[off])
                            + u16::from(rgb[off + 1])
                            + u16::from(rgb[off + 2]))
                            / 3) as u8;
                        best = best.min(luma);
                    }
                }
                best
            };
            let opaque_min = min_luma_in_band(top, top + 14);
            let translucent_min = min_luma_in_band(bottom.saturating_sub(14), bottom + 1);
            assert!(
                opaque_min < 60,
                "{form}: opaque text should be dark, got luma {opaque_min}"
            );
            assert!(
                translucent_min > 120 && translucent_min < 230,
                "{form}: fill-opacity=0.35 text should be mid-grey (~166), got luma {translucent_min}"
            );
        }
    }
}

#[test]
fn edge_cases_display_none_tspan_multi_xy_indented_precheck_fill_none_and_host_dir() {
    // 1. `display: none` <tspan> inside RTL <text> must not break bidi metadata matching.
    let rtl_hidden_tspan = "<svg xmlns='http://www.w3.org/2000/svg' width='220' height='50'>\
        <text x='200' y='30' font-size='16' direction='rtl' text-anchor='start'>مرحبا <tspan display='none'>SKIP</tspan>عالم</text>\
    </svg>";
    let out = render_file(rtl_hidden_tspan, &RenderOptions::default());
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    let info = inspect_pdf_text(&out.pdf);
    assert_eq!(info.path_fills, 0);
    let joined: String = info.runs.iter().map(|(t, ..)| t.as_str()).collect();
    assert_eq!(joined, "ابحرم ملاع");
    if let Some(raw) = pdftotext_raw(&out.pdf) {
        assert_eq!(raw.trim(), "مرحبا عالم");
    }
    assert!(
        info.runs[0].1 > info.runs[2].1 && info.runs[0].1 < 206.0,
        "RTL text-anchor=start with display:none tspan must right-align at x=200 (206.7pt with 2cm margin): {:?}",
        info.runs
    );

    // 2. Multi-valued `x` routes to outlines (MAY list), visibly drawn.
    let multi_x = "<svg xmlns='http://www.w3.org/2000/svg' width='140' height='50'>\
        <text x='10 40 70' y='30' font-size='18' fill='#000'>ABC</text>\
    </svg>";
    let out = render_file(multi_x, &RenderOptions::default());
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    let info = inspect_pdf_text(&out.pdf);
    assert!(
        info.runs.is_empty() && info.path_fills > 0,
        "multi-valued x should stay on outline route: runs={:?}, fills={}",
        info.runs,
        info.path_fills
    );

    // 3. Pretty-printed XML indentation inside `<text>` must not trigger a false glyph-limit error,
    //    while `fill='none'` text must still be charged against `max_svg_glyphs`.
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

    let fill_none_over = "<svg xmlns='http://www.w3.org/2000/svg' width='160' height='40'>\
        <text x='10' y='25' font-size='16' fill='none'>TenLetters</text>\
    </svg>";
    let out_none = render_file(fill_none_over, &opts5);
    assert!(
        out_none
            .warnings
            .iter()
            .any(|w| w.contains("max_svg_glyphs")),
        "fill=none text exceeding max_svg_glyphs must still be refused: {:?}",
        out_none.warnings
    );

    // 4. Empty `<textPath>` with negative `startOffset` must not emit a false warning.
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

    // 5. Inline `<svg>` inside `<div dir='rtl'>` inherits host RTL direction for `text-anchor`
    //    (so `text-anchor='start'` lies to the LEFT of `text-anchor='end'` at the same `x`).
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
    assert_eq!(info_host.runs[0].0, "ابحرم");
    if let Some(raw) = pdftotext_raw(&out_host.pdf) {
        let lines: Vec<&str> = raw.lines().map(str::trim).collect();
        assert_eq!(lines, vec!["مرحبا", "مرحبا"]);
    }
    assert!(
        info_host.runs[0].1 < info_host.runs[1].1 - 10.0,
        "RTL host inline SVG should inherit direction=rtl: start_x={} vs end_x={}",
        info_host.runs[0].1,
        info_host.runs[1].1
    );
}

#[test]
fn logical_text_extraction_for_arabic_overrides_shifts_and_whitespace() {
    // 1. Arabic word with raised dots (`العربية`) must extract intact in both pdftotext modes.
    let arabic_svg = "<svg xmlns='http://www.w3.org/2000/svg' width='440' height='145' \
        font-family='sans-serif' font-size='24'>\
        <text x='95' y='62'>العربية</text>\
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
        if let Some(raw) = pdftotext_exact(&output.pdf, true) {
            assert_eq!(raw, "العربية", "{mode}: pdftotext -raw");
        }
        if let Some(default) = pdftotext_exact(&output.pdf, false) {
            assert_eq!(default, "العربية", "{mode}: pdftotext default");
        }
    }

    // 2. Non-RTL chunks with directional overrides, tspan shifts, and preserved/default
    //    whitespace must extract the exact logical source string in both pdftotext modes
    //    and in our own PDF text reader.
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
            assert_eq!(joined, expected, "{name}/{mode}: inspect_pdf_text");
            if let Some(raw) = pdftotext_exact(&output.pdf, true) {
                assert_eq!(raw, expected, "{name}/{mode}: pdftotext -raw");
            }
            if let Some(default) = pdftotext_exact(&output.pdf, false) {
                assert_eq!(default, expected, "{name}/{mode}: pdftotext default");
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
    for anchor in ["start", "middle", "end"] {
        let control_svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='440' height='145' \
             font-family='sans-serif' font-size='24'>\
             <text x='95' y='62' direction='rtl' text-anchor='{anchor}'>مرحبا</text>\
             </svg>"
        );
        let stroked_svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='440' height='145' \
             font-family='sans-serif' font-size='24'>\
             <text x='95' y='62' direction='rtl' text-anchor='{anchor}' \
              stroke='black' stroke-width='0.5'>مرحبا</text>\
             </svg>"
        );
        for (mode, control_out, stroked_out) in [
            (
                "file",
                render_file(&control_svg, &RenderOptions::default()),
                render_file(&stroked_svg, &RenderOptions::default()),
            ),
            (
                "inline",
                render_inline(&control_svg, &RenderOptions::default()),
                render_inline(&stroked_svg, &RenderOptions::default()),
            ),
        ] {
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
            let stroked_info = inspect_pdf_text(&stroked_out.pdf);
            assert!(
                stroked_info.runs.is_empty() && stroked_info.path_fills > 0,
                "{anchor}/{mode}: stroked text should use outline route"
            );
            if let (Some((cw, ch, crgb)), Some((sw, sh, srgb))) = (
                rasterise_pdf_96dpi(&control_out.pdf),
                rasterise_pdf_96dpi(&stroked_out.pdf),
            ) {
                let cb = ink_bbox(cw, ch, &crgb).expect("control has ink");
                let sb = ink_bbox(sw, sh, &srgb).expect("stroked has ink");
                assert!(
                    cb.0.abs_diff(sb.0) <= 2 && cb.2.abs_diff(sb.2) <= 2,
                    "{anchor}/{mode}: stroked RTL bbox {sb:?} must match unstroked control {cb:?}"
                );
            }
        }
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
    let num_tables = u16::from_be_bytes([SIMPLE_TTF[4], SIMPLE_TTF[5]]) as usize;
    let mut tables: Vec<([u8; 4], Vec<u8>)> = Vec::with_capacity(num_tables + 1);
    for i in 0..num_tables {
        let rec = 12 + i * 16;
        let tag = [
            SIMPLE_TTF[rec],
            SIMPLE_TTF[rec + 1],
            SIMPLE_TTF[rec + 2],
            SIMPLE_TTF[rec + 3],
        ];
        let offset = u32::from_be_bytes([
            SIMPLE_TTF[rec + 8],
            SIMPLE_TTF[rec + 9],
            SIMPLE_TTF[rec + 10],
            SIMPLE_TTF[rec + 11],
        ]) as usize;
        let length = u32::from_be_bytes([
            SIMPLE_TTF[rec + 12],
            SIMPLE_TTF[rec + 13],
            SIMPLE_TTF[rec + 14],
            SIMPLE_TTF[rec + 15],
        ]) as usize;
        tables.push((tag, SIMPLE_TTF[offset..offset + length].to_vec()));
    }
    // Minimal valid AAT morx v2 with 1 chain and 1 no-op Insertion subtable (type = 5).
    let subtable_len: u32 = 12 + 36;
    let chain_len: u32 = 16 + subtable_len;
    let mut morx = Vec::new();
    morx.extend_from_slice(&2u16.to_be_bytes());
    morx.extend_from_slice(&0u16.to_be_bytes());
    morx.extend_from_slice(&1u32.to_be_bytes());
    morx.extend_from_slice(&1u32.to_be_bytes());
    morx.extend_from_slice(&chain_len.to_be_bytes());
    morx.extend_from_slice(&0u32.to_be_bytes());
    morx.extend_from_slice(&1u32.to_be_bytes());
    morx.extend_from_slice(&subtable_len.to_be_bytes());
    morx.extend_from_slice(&5u32.to_be_bytes());
    morx.extend_from_slice(&1u32.to_be_bytes());
    morx.extend_from_slice(&1u32.to_be_bytes());
    morx.extend_from_slice(&20u32.to_be_bytes());
    morx.extend_from_slice(&24u32.to_be_bytes());
    morx.extend_from_slice(&28u32.to_be_bytes());
    morx.extend_from_slice(&36u32.to_be_bytes());
    morx.extend_from_slice(&[0u8; 16]);
    tables.push((*b"morx", morx));
    tables.sort_by_key(|(tag, _)| *tag);

    let checksum = |bytes: &[u8]| -> u32 {
        let mut sum = 0u32;
        for chunk in bytes.chunks(4) {
            let mut b = [0u8; 4];
            b[..chunk.len()].copy_from_slice(chunk);
            sum = sum.wrapping_add(u32::from_be_bytes(b));
        }
        sum
    };
    for (tag, data) in &mut tables {
        if tag == b"head" && data.len() >= 12 {
            data[8..12].copy_from_slice(&[0, 0, 0, 0]);
        }
    }
    let num = tables.len() as u16;
    let es = num.ilog2() as u16;
    let sr = 16 * (1u16 << es);
    let rs = num * 16 - sr;
    let mut out = Vec::new();
    out.extend_from_slice(&SIMPLE_TTF[0..4]);
    out.extend_from_slice(&num.to_be_bytes());
    out.extend_from_slice(&sr.to_be_bytes());
    out.extend_from_slice(&es.to_be_bytes());
    out.extend_from_slice(&rs.to_be_bytes());
    let mut off = 12 + tables.len() * 16;
    let mut head_offset = 0usize;
    for (tag, data) in &tables {
        if tag == b"head" {
            head_offset = off;
        }
        out.extend_from_slice(tag);
        out.extend_from_slice(&checksum(data).to_be_bytes());
        out.extend_from_slice(&(off as u32).to_be_bytes());
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        off += (data.len() + 3) & !3;
    }
    for (_, data) in &tables {
        out.extend_from_slice(data);
        while out.len() % 4 != 0 {
            out.push(0);
        }
    }
    let adj = 0xB1B0_AFBAu32.wrapping_sub(checksum(&out));
    out[head_offset + 8..head_offset + 12].copy_from_slice(&adj.to_be_bytes());
    out
}

#[test]
fn declared_morx_insertion_font_accepted_and_shaping_truncation_refused() {
    // 1. A valid font with an AAT `morx` Insertion subtable must be accepted and embedded.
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
    //    shaping to be cut short (`allocation_successful() == false`); the SVG must be
    //    refused with `max_svg_glyphs` even when `max_svg_glyphs` is above the truncated length.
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

    // 3. A 256× expanding local `@font-face` exceeding `max_svg_glyphs` is refused with
    //    `max_svg_glyphs`, while bundled-font SVG text of the same length is unaffected.
    let exp256_uri = data_uri("font/ttf", &build_gsub_expanding_ttf(8, 2));
    let long_2001 = "A".repeat(2_001);
    let local_long_svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='50'>\
            <style>@font-face {{ font-family: 'Exp256'; src: url('{exp256_uri}') format('truetype'); }}</style>\
            <text x='5' y='35' font-family='Exp256' font-size='20'>{long_2001}</text>\
         </svg>"
    );
    let html_local_long =
        format!("<!DOCTYPE html><meta charset='utf-8'><body>{local_long_svg}<p>AFTER</p></body>");
    let out_local_long = render(&html_local_long, &RenderOptions::default()).expect("refuses");
    assert!(
        out_local_long
            .warnings
            .iter()
            .any(|w| w.contains("max_svg_glyphs")),
        "local-font SVG above 2,000 chars must be refused with max_svg_glyphs: {:?}",
        out_local_long.warnings
    );
    let bundled_long_svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='50'>\
            <text x='5' y='35' font-size='10'>{long_2001}</text>\
         </svg>"
    );
    let out_bundled_long = render_file(&bundled_long_svg, &RenderOptions::default());
    assert!(
        out_bundled_long.warnings.is_empty(),
        "bundled-font SVG with 2,001 chars must not be capped by local-font limit: {:?}",
        out_bundled_long.warnings
    );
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

    // 1. Dense chart: 250 labels × 40 chars = 10,000 ordinary characters with a declared
    //    repository font must draw completely with zero warnings (no 2,000-char cap).
    let mut labels_xml = String::new();
    for i in 0..250 {
        let y = 12 + (i % 40) * 14;
        // 40 ASCII chars covered by SIMPLE_TTF (A, B, space).
        let label = "ABAB ABAB ABAB ABAB ABAB ABAB ABAB ABAB ";
        labels_xml.push_str(&format!(
            "<text x='10' y='{y}' font-family='ChartFace' font-size='10'>{label}</text>"
        ));
    }
    let dense_svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='400' height='600'>\
            <style>@font-face {{ font-family: 'ChartFace'; src: url('{ordinary_uri}') format('truetype'); }}</style>\
            {labels_xml}\
         </svg>"
    );
    let dense_out = render_file(&dense_svg, &RenderOptions::default());
    assert!(
        dense_out.warnings.is_empty(),
        "dense 10,000-char chart with declared font must draw without warnings: {:?}",
        dense_out.warnings
    );
    let dense_info = inspect_pdf_text(&dense_out.pdf);
    assert_eq!(dense_info.path_fills, 0);
    assert_eq!(dense_info.runs.len(), 250, "all 250 labels must be drawn");
    assert!(
        dense_info
            .embedded_fonts
            .iter()
            .any(|(n, _)| n.contains("TestSimple")),
        "declared font must be embedded: {:?}",
        dense_info.embedded_fonts
    );

    // 2. Single long `<text>` crossing multiple shaping windows (5,000 chars) with an
    //    ordinary declared font must also draw cleanly with zero warnings.
    let long_5000 = "ABAB ".repeat(1_000);
    let windowed_svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='400' height='60'>\
            <style>@font-face {{ font-family: 'ChartFace'; src: url('{ordinary_uri}') format('truetype'); }}</style>\
            <text x='10' y='30' font-family='ChartFace' font-size='10'>{long_5000}</text>\
         </svg>"
    );
    let windowed_out = render_file(&windowed_svg, &RenderOptions::default());
    assert!(
        windowed_out.warnings.is_empty(),
        "5,000-char windowed local-font text must draw cleanly: {:?}",
        windowed_out.warnings
    );
    assert_eq!(inspect_pdf_text(&windowed_out.pdf).runs.len(), 1);

    // 3. Exact glyph metering: a 4× expanding font with `max_svg_glyphs = 100` accepts
    //    25 chars (100 glyphs) and refuses 26 chars (104 glyphs) with `max_svg_glyphs`.
    let exp4_uri = data_uri("font/ttf", &build_gsub_expanding_ttf(2, 2));
    for (chars, expect_ok) in [(25usize, true), (26usize, false)] {
        let txt = "A".repeat(chars);
        let svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='50'>\
                <style>@font-face {{ font-family: 'Exp4'; src: url('{exp4_uri}') format('truetype'); }}</style>\
                <text x='5' y='30' font-family='Exp4' font-size='12'>{txt}</text>\
             </svg>"
        );
        let html = format!("<!DOCTYPE html><meta charset='utf-8'><body>{svg}<p>HOST</p></body>");
        let mut opts = RenderOptions::default();
        opts.limits.max_svg_glyphs = 100;
        let out = render(&html, &opts).expect("renders");
        if expect_ok {
            assert!(
                out.warnings.is_empty(),
                "4× font with {chars} chars (100 glyphs) should fit: {:?}",
                out.warnings
            );
        } else {
            assert!(
                out.warnings.iter().any(|w| w.contains("max_svg_glyphs")),
                "4× font with {chars} chars (104 glyphs) must warn max_svg_glyphs: {:?}",
                out.warnings
            );
        }
    }

    // 4. 256× expanding font at 2,000 and 10,000 chars on both real-text and outline routes
    //    (plus referenced `<clipPath>`) must be refused before conversion with `max_svg_glyphs`.
    let exp256_uri = data_uri("font/ttf", &build_gsub_expanding_ttf(8, 2));
    for count in [2_000usize, 10_000usize] {
        let txt = "A".repeat(count);
        for (route, body) in [
            (
                "real",
                format!("<text x='5' y='30' font-family='Exp256' font-size='12'>{txt}</text>"),
            ),
            (
                "outline",
                format!(
                    "<text x='5' y='30' font-family='Exp256' font-size='12' stroke='black' stroke-width='0.5'>{txt}</text>"
                ),
            ),
            (
                "clip",
                format!(
                    "<defs><clipPath id='c'><text x='5' y='30' font-family='Exp256' font-size='12'>{txt}</text></clipPath></defs>\
                     <rect width='100' height='40' clip-path='url(#c)'/>"
                ),
            ),
        ] {
            let svg = format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='50'>\
                    <style>@font-face {{ font-family: 'Exp256'; src: url('{exp256_uri}') format('truetype'); }}</style>\
                    {body}\
                 </svg>"
            );
            let html =
                format!("<!DOCTYPE html><meta charset='utf-8'><body>{svg}<p>AFTER</p></body>");
            let out = render(&html, &RenderOptions::default()).expect("refuses cleanly");
            assert!(
                out.warnings.iter().any(|w| w.contains("max_svg_glyphs")),
                "256× font n={count} route={route} must warn max_svg_glyphs: {:?}",
                out.warnings
            );
            let info = inspect_pdf_text(&out.pdf);
            let joined: String = info.runs.iter().map(|(t, ..)| t.as_str()).collect();
            assert_eq!(joined, "AFTER", "n={count} route={route}: only host text");
        }
    }

    // 5. Inline `<svg>` inheriting a host HTML `@font-face` (`has_host_faces == true`) with
    //    a 256× expanding font must also be refused before conversion on real and outline routes.
    let txt_10k = "A".repeat(10_000);
    for (route, extra) in [
        ("real", ""),
        ("outline", " stroke='black' stroke-width='0.5'"),
    ] {
        let html = format!(
            "<!DOCTYPE html><meta charset='utf-8'><head><style>\
             @font-face {{ font-family: 'HostExp256'; src: url('{exp256_uri}') format('truetype'); }}\
             </style></head><body>\
             <svg width='200' height='50'>\
               <text x='5' y='30' font-family='HostExp256' font-size='12'{extra}>{txt_10k}</text>\
             </svg><p>AFTER</p></body>"
        );
        let out = render(&html, &RenderOptions::default()).expect("refuses cleanly");
        assert!(
            out.warnings.iter().any(|w| w.contains("max_svg_glyphs")),
            "host @font-face inline SVG route={route} must warn max_svg_glyphs: {:?}",
            out.warnings
        );
        let info = inspect_pdf_text(&out.pdf);
        let joined: String = info.runs.iter().map(|(t, ..)| t.as_str()).collect();
        assert_eq!(
            joined, "AFTER",
            "host @font-face route={route}: only host text"
        );
    }
}

#[test]
fn rtl_combining_marks_extraction_observation() {
    // Arabic word with vowel marks (harakat): م + fatha, ر + sukun, ح + fatha, ب + fathatan, ا
    let source = "مَرْحَبًا";
    let svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='300' height='80'>\
            <text x='280' y='50' font-family='sans-serif' font-size='24' direction='rtl' text-anchor='start'>{source}</text>\
         </svg>"
    );

    for (mode, output) in [
        ("file", render_file(&svg, &RenderOptions::default())),
        ("inline", render_inline(&svg, &RenderOptions::default())),
    ] {
        assert!(output.warnings.is_empty(), "{mode}: {:?}", output.warnings);
        let info = inspect_pdf_text(&output.pdf);
        assert_eq!(info.path_fills, 0, "{mode}: must be real text");
        assert_subset_fonts_embedded(&info, mode);

        // Repository PDF reader: combining marks are NOT dropped; each cluster carries its
        // base followed by its mark (e.g. `مَ`, `رْ`, `حَ`, `بً`), while clusters inside the
        // RTL run remain in visual order (`ابًحَرْمَ`).
        let joined: String = info.runs.iter().map(|(t, ..)| t.as_str()).collect();
        for mark in ['\u{064E}', '\u{0652}', '\u{064B}'] {
            assert!(
                joined.contains(mark),
                "{mode}: inspect_pdf_text dropped combining mark U+{:04X} from {joined:?}",
                mark as u32
            );
        }
        assert!(
            joined.contains("مَ")
                && joined.contains("رْ")
                && joined.contains("حَ")
                && joined.contains("بً"),
            "{mode}: expected base+mark clusters in inspect_pdf_text, got {joined:?}"
        );

        // Poppler `pdftotext` default & `-raw`: marks are preserved (not dropped), and
        // default mode keeps the word intact without a spurious mid-word space, but Poppler
        // reverses codepoints within each RTL run so each mark precedes its base letter
        // (matching host HTML extraction).
        if let Some(def) = pdftotext_exact(&output.pdf, false) {
            assert_eq!(
                def, "َمْرَحًبا",
                "{mode}: observed pdftotext default output for Arabic vowel marks"
            );
        }
        if let Some(raw) = pdftotext_exact(&output.pdf, true) {
            assert_eq!(
                raw, "اًبَحْرَم",
                "{mode}: observed pdftotext -raw output for Arabic vowel marks"
            );
        }
    }
}

#[test]
fn expanding_font_through_all_reference_kinds_is_refused_with_glyph_limit() {
    let exp256_uri = data_uri("font/ttf", &build_gsub_expanding_ttf(8, 2));
    let txt_20k = "A".repeat(20_000);
    let style_tag = format!(
        "<style>@font-face {{ font-family: 'Exp256'; src: url('{exp256_uri}') format('truetype'); }}</style>"
    );

    for (route, stroke_attr) in [
        ("real", ""),
        ("outline", " stroke='black' stroke-width='0.5'"),
    ] {
        let nested_inner = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='40'>{style_tag}\
             <text x='5' y='25' font-family='Exp256' font-size='12'{stroke_attr}>{txt_20k}</text>\
             </svg>"
        );
        let nested_uri = data_uri("image/svg+xml", nested_inner.as_bytes());

        let cases: &[(&str, String, bool)] = &[
            (
                "use",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='50'>{style_tag}\
                     <defs><text id='t' x='5' y='30' font-family='Exp256' font-size='12'{stroke_attr}>{txt_20k}</text></defs>\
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
                       <text x='5' y='15' font-family='Exp256' font-size='12'{stroke_attr}>{txt_20k}</text>\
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
                         <text x='5' y='15' font-family='Exp256' font-size='12'{stroke_attr}>{txt_20k}</text>\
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
                       <text x='5' y='30' font-family='Exp256' font-size='12' fill='white'{stroke_attr}>{txt_20k}</text>\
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
                       <text x='5' y='30' font-family='Exp256' font-size='12'{stroke_attr}>{txt_20k}</text>\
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
                       <text x='5' y='10' font-family='Exp256' font-size='12'{stroke_attr}>{txt_20k}</text>\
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
                       <text id='t' x='5' y='30' font-family='Exp256' font-size='12'{stroke_attr}>{txt_20k}</text>\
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
                         <text x='5' y='15' font-family='Exp256' font-size='12'{stroke_attr}>{txt_20k}</text>\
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
                     <defs><g id='src'>{txt_20k}</g></defs>\
                     <text x='5' y='30' font-family='Exp256' font-size='12'{stroke_attr}><tref href='#src'/></text>\
                     </svg>"
                ),
                false,
            ),
        ];

        for &(label, ref svg, is_nested) in cases {
            let html =
                format!("<!DOCTYPE html><meta charset='utf-8'><body>{svg}<p>AFTER</p></body>");
            let out = render(&html, &RenderOptions::default()).expect("refuses cleanly");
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
    let num_tables = u16::from_be_bytes([SIMPLE_TTF[4], SIMPLE_TTF[5]]) as usize;
    let mut tables: Vec<([u8; 4], Vec<u8>)> = Vec::with_capacity(num_tables + 1);
    for i in 0..num_tables {
        let rec = 12 + i * 16;
        let tag = [
            SIMPLE_TTF[rec],
            SIMPLE_TTF[rec + 1],
            SIMPLE_TTF[rec + 2],
            SIMPLE_TTF[rec + 3],
        ];
        let offset = u32::from_be_bytes([
            SIMPLE_TTF[rec + 8],
            SIMPLE_TTF[rec + 9],
            SIMPLE_TTF[rec + 10],
            SIMPLE_TTF[rec + 11],
        ]) as usize;
        let length = u32::from_be_bytes([
            SIMPLE_TTF[rec + 12],
            SIMPLE_TTF[rec + 13],
            SIMPLE_TTF[rec + 14],
            SIMPLE_TTF[rec + 15],
        ]) as usize;
        let mut data = SIMPLE_TTF[offset..offset + length].to_vec();
        if &tag == b"head" && data.len() >= 12 {
            data[8..12].copy_from_slice(&[0, 0, 0, 0]);
        }
        tables.push((tag, data));
    }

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

    tables.push((*b"SVG ", svg_table));
    tables.sort_by_key(|(tag, _)| *tag);

    let count = tables.len() as u16;
    let entry_selector = count.ilog2() as u16;
    let search_range = 16u16 << entry_selector;
    let range_shift = count * 16 - search_range;

    let checksum = |bytes: &[u8]| -> u32 {
        let mut sum = 0u32;
        for chunk in bytes.chunks(4) {
            let mut b = [0u8; 4];
            b[..chunk.len()].copy_from_slice(chunk);
            sum = sum.wrapping_add(u32::from_be_bytes(b));
        }
        sum
    };

    let dir_size = 12 + tables.len() * 16;
    let mut out = Vec::new();
    out.extend_from_slice(&SIMPLE_TTF[0..4]);
    out.extend_from_slice(&count.to_be_bytes());
    out.extend_from_slice(&search_range.to_be_bytes());
    out.extend_from_slice(&entry_selector.to_be_bytes());
    out.extend_from_slice(&range_shift.to_be_bytes());

    let mut offset = dir_size;
    let mut head_offset = None;
    for (tag, data) in &tables {
        if tag == b"head" {
            head_offset = Some(offset);
        }
        out.extend_from_slice(tag);
        out.extend_from_slice(&checksum(data).to_be_bytes());
        out.extend_from_slice(&(offset as u32).to_be_bytes());
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        offset += (data.len() + 3) & !3;
    }
    for (_, data) in &tables {
        out.extend_from_slice(data);
        while !out.len().is_multiple_of(4) {
            out.push(0);
        }
    }
    if let Some(ho) = head_offset {
        let adj = 0xB1B0_AFBAu32.wrapping_sub(checksum(&out));
        out[ho + 8..ho + 12].copy_from_slice(&adj.to_be_bytes());
    }
    out
}

#[test]
fn declared_font_svg_table_never_reads_local_files() {
    // 1x1 red PNG sentinel written outside any asset root.
    const SENTINEL_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8,
        0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    let dir = make_temp_dir("svg-font-table-x2").expect("temp dir");
    let sentinel_path = dir.join("sentinel.png");
    std::fs::write(&sentinel_path, SENTINEL_PNG).expect("write sentinel");

    let glyph_svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 100 100'>\
         <image href='{}' width='100' height='100'/></svg>",
        sentinel_path.display()
    );
    let font_bytes = build_svg_table_ttf(glyph_svg.as_bytes());
    let font_uri = data_uri("font/ttf", &font_bytes);

    // 1) SVG-declared @font-face on outlined text, plain and with unicode-range.
    for (label, extra_desc) in [("plain", ""), ("unicode-range", "unicode-range: U+0041;")] {
        let svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='80'>\
             <style>@font-face {{ font-family: 'SvgTabFont'; src: url('{font_uri}'); {extra_desc} }}</style>\
             <text x='10' y='50' font-family='SvgTabFont' font-size='32' \
                   fill='#000' stroke='#000' stroke-width='0.5'>AAA</text>\
             </svg>"
        );
        let out = render_file(&svg, &RenderOptions::default());
        assert!(
            out.warnings.is_empty(),
            "svg-table outline/{label}: expected 0 warnings, got {:?}",
            out.warnings
        );
        let info = inspect_pdf_text(&out.pdf);
        assert_eq!(
            info.image_count, 0,
            "svg-table outline/{label}: sentinel image leaked into PDF ({} images)",
            info.image_count
        );
        assert!(
            info.path_fills > 0,
            "svg-table outline/{label}: ordinary outline glyphs must still draw"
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
    assert_eq!(
        info_real.image_count, 0,
        "svg-table real: sentinel image leaked into PDF"
    );
    assert_eq!(
        info_real.runs.first().map(|r| r.0.as_str()),
        Some("AAA"),
        "svg-table real: expected real text AAA"
    );

    // 3) Inline <svg> inheriting host @font-face carrying an `SVG ` table (outlined route).
    let html_inline = format!(
        "<!DOCTYPE html><meta charset='utf-8'><style>\
         @font-face {{ font-family: 'HostSvgTab'; src: url('{font_uri}'); }}\
         </style><body>\
         <svg xmlns='http://www.w3.org/2000/svg' width='200' height='80'>\
         <text x='10' y='50' font-family='HostSvgTab' font-size='32' \
               fill='#000' stroke='#000' stroke-width='0.5'>AAA</text>\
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
        "svg-table host inline: sentinel image leaked into PDF ({} images)",
        info_inline.image_count
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn single_text_chunk_over_cap_is_refused_while_20k_and_multi_chunk_draw() {
    // 1) Ordinary 20,000-character single <text> with bundled font still draws cleanly.
    let ok_20k = "a".repeat(20_000);
    let svg_20k = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='400' height='80'>\
         <text x='10' y='40' font-family='sans-serif' font-size='12'>{ok_20k}</text>\
         </svg>"
    );
    let out_20k = render_file(&svg_20k, &RenderOptions::default());
    assert!(
        out_20k.warnings.is_empty(),
        "20k single chunk must draw without warning, got {:?}",
        out_20k.warnings
    );
    let info_20k = inspect_pdf_text(&out_20k.pdf);
    let extracted_20k: usize = info_20k.runs.iter().map(|r| r.0.len()).sum();
    assert_eq!(
        extracted_20k, 20_000,
        "20k single chunk must draw all 20,000 chars"
    );

    // 2) Single chunk over the 40,000-character cap (direct and via <use>) is refused before
    //    conversion with the existing `max_svg_glyphs` warning.
    let big_chunk = "a".repeat(45_000);
    let svg_direct = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='400' height='80'>\
         <text x='10' y='40' font-family='sans-serif' font-size='12'>{big_chunk}</text>\
         </svg>"
    );
    let out_direct = render_file(&svg_direct, &RenderOptions::default());
    assert!(
        out_direct
            .warnings
            .iter()
            .any(|w| w.contains("max_svg_glyphs")),
        "45k single chunk must be refused with max_svg_glyphs, got {:?}",
        out_direct.warnings
    );
    assert!(
        inspect_pdf_text(&out_direct.pdf).runs.is_empty(),
        "refused 45k single chunk must not draw"
    );

    let svg_via_use = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='400' height='80'>\
         <defs><text id='big' x='10' y='40' font-family='sans-serif' font-size='12'>{big_chunk}</text></defs>\
         <use href='#big'/>\
         </svg>"
    );
    let out_use = render_file(&svg_via_use, &RenderOptions::default());
    assert!(
        out_use
            .warnings
            .iter()
            .any(|w| w.contains("max_svg_glyphs")),
        "45k single chunk via <use> must be refused with max_svg_glyphs, got {:?}",
        out_use.warnings
    );

    // 3) 50,000 characters split across five 10,000-character <tspan x/y> chunks still draws.
    let line = "b".repeat(10_000);
    let mut multi = String::from(
        "<svg xmlns='http://www.w3.org/2000/svg' width='400' height='120'>\
         <text font-family='sans-serif' font-size='12'>",
    );
    for idx in 0..5 {
        let y = 20 + idx * 20;
        multi.push_str(&format!("<tspan x='10' y='{y}'>{line}</tspan>"));
    }
    multi.push_str("</text></svg>");
    let out_multi = render_file(&multi, &RenderOptions::default());
    assert!(
        out_multi.warnings.is_empty(),
        "5x10k multi-chunk text must draw without warning, got {:?}",
        out_multi.warnings
    );
    let extracted_multi: usize = inspect_pdf_text(&out_multi.pdf)
        .runs
        .iter()
        .map(|r| r.0.len())
        .sum();
    assert_eq!(
        extracted_multi, 50_000,
        "5x10k multi-chunk text must draw all 50,000 chars"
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

#[test]
fn ordinary_declared_font_clipped_narrow_textpath_and_two_weights_draw_cleanly() {
    let noto_reg = include_bytes!("../../../fonts/NotoSans-Regular.ttf");
    let noto_bold = include_bytes!("../../../fonts/NotoSans-Bold.ttf");
    let reg_uri = data_uri("font/ttf", noto_reg);
    let bold_uri = data_uri("font/ttf", noto_bold);

    // 1) Diagram with 10 short clipped labels in an empty <clipPath> + visible title,
    //    using a declared font: must draw cleanly with 0 warnings and embedded declared font.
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
            "<text x='10' y='{y}' font-family='DeclSans' font-size='12'>Clipped label #{i:02} ok</text>"
        ));
    }
    clipped.push_str("</g></svg>");
    let out_clipped = render_file(&clipped, &RenderOptions::default());
    assert!(
        out_clipped.warnings.is_empty(),
        "10 short clipped labels in declared font must draw with 0 warnings, got {:?}",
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

    // 2) Narrow text ("iiii") near the end of a <textPath> in a declared font: must draw
    //    with 0 warnings and visible outlines (path_fills > 0).
    let textpath = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='80'>\
         <style>@font-face {{ font-family: 'DeclSans'; src: url('{reg_uri}'); }}</style>\
         <defs><path id='p' d='M 10,50 L 110,50'/></defs>\
         <text font-family='DeclSans' font-size='20' fill='#112233'>\
           <textPath href='#p' startOffset='80'>iiii</textPath>\
         </text></svg>"
    );
    let out_tp = render_file(&textpath, &RenderOptions::default());
    assert!(
        out_tp.warnings.is_empty(),
        "narrow textPath in declared font must draw with 0 warnings, got {:?}",
        out_tp.warnings
    );
    let info_tp = inspect_pdf_text(&out_tp.pdf);
    assert!(
        info_tp.path_fills > 0,
        "narrow textPath in declared font must draw visible glyphs"
    );

    // 3) Label set in two declared weights (400 and 700): draws with 0 warnings, both weights
    //    embedded as subset fonts, real text preserved.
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
    assert!(
        info_w.embedded_fonts.len() >= 2,
        "expected both declared weights embedded, got {:?}",
        info_w.embedded_fonts
    );
    let joined_w: String = info_w.runs.iter().map(|r| r.0.as_str()).collect();
    assert_eq!(joined_w, "Regular Bold");
}

#[test]
fn known_limitation_opsz_variable_font_still_refused_by_max_svg_glyphs_after_conversion() {
    let var_ttf = include_bytes!("../../../tests/fixtures/css-at-rules/assets/var.ttf");
    // Build a variable font with FeatureVariations activating 16x expansion on 'A' (gid 2)
    // only at opsz=24 (normalized [0.2, 0.35]), which the pre-conversion screen does not probe.
    let lookups = 4usize;
    let make_mult = || {
        let cov = [0u8, 1, 0, 1, 0, 2];
        let seq = [0u8, 2, 0, 2, 0, 2];
        let mut sub = Vec::new();
        for v in [1u16, 8, 1, 14] {
            sub.extend_from_slice(&v.to_be_bytes());
        }
        sub.extend_from_slice(&cov);
        sub.extend_from_slice(&seq);
        let mut lk = Vec::new();
        for v in [2u16, 0, 1, 8] {
            lk.extend_from_slice(&v.to_be_bytes());
        }
        lk.extend_from_slice(&sub);
        lk
    };
    let lookup_bytes: Vec<Vec<u8>> = (0..lookups).map(|_| make_mult()).collect();
    let mut script_list = Vec::new();
    script_list.extend_from_slice(&1u16.to_be_bytes());
    script_list.extend_from_slice(b"DFLT");
    for v in [8u16, 4, 0, 0, 0xFFFF, 1, 0] {
        script_list.extend_from_slice(&v.to_be_bytes());
    }
    let mut feat_list = Vec::new();
    feat_list.extend_from_slice(&1u16.to_be_bytes());
    feat_list.extend_from_slice(b"calt");
    for v in [8u16, 0, 0] {
        feat_list.extend_from_slice(&v.to_be_bytes());
    }
    let mut lookup_list = Vec::new();
    lookup_list.extend_from_slice(&(lookups as u16).to_be_bytes());
    let mut cur = 2 + 2 * lookups;
    for lk in &lookup_bytes {
        lookup_list.extend_from_slice(&(cur as u16).to_be_bytes());
        cur += lk.len();
    }
    for lk in &lookup_bytes {
        lookup_list.extend_from_slice(lk);
    }
    let f2dot14 = |v: f32| -> i16 { (v * 16384.0).round().clamp(-16384.0, 16384.0) as i16 };
    let mut cond = Vec::new();
    cond.extend_from_slice(&1u16.to_be_bytes());
    cond.extend_from_slice(&2u16.to_be_bytes());
    cond.extend_from_slice(&f2dot14(0.2).to_be_bytes());
    cond.extend_from_slice(&f2dot14(0.35).to_be_bytes());
    let mut cond_set = Vec::new();
    cond_set.extend_from_slice(&1u16.to_be_bytes());
    cond_set.extend_from_slice(&6u32.to_be_bytes());
    cond_set.extend_from_slice(&cond);
    let mut alt_feat = Vec::new();
    alt_feat.extend_from_slice(&0u16.to_be_bytes());
    alt_feat.extend_from_slice(&(lookups as u16).to_be_bytes());
    for i in 0..lookups {
        alt_feat.extend_from_slice(&(i as u16).to_be_bytes());
    }
    let mut fts = Vec::new();
    for v in [1u16, 0, 1, 0] {
        fts.extend_from_slice(&v.to_be_bytes());
    }
    fts.extend_from_slice(&12u32.to_be_bytes());
    fts.extend_from_slice(&alt_feat);
    let mut fv = Vec::new();
    fv.extend_from_slice(&1u16.to_be_bytes());
    fv.extend_from_slice(&0u16.to_be_bytes());
    fv.extend_from_slice(&1u32.to_be_bytes());
    fv.extend_from_slice(&16u32.to_be_bytes());
    fv.extend_from_slice(&(16 + cond_set.len() as u32).to_be_bytes());
    fv.extend_from_slice(&cond_set);
    fv.extend_from_slice(&fts);
    let s_off = 14u16;
    let f_off = s_off + script_list.len() as u16;
    let l_off = f_off + feat_list.len() as u16;
    let fv_off = u32::from(l_off) + lookup_list.len() as u32;
    let mut gsub = Vec::new();
    gsub.extend_from_slice(&1u16.to_be_bytes());
    gsub.extend_from_slice(&1u16.to_be_bytes());
    gsub.extend_from_slice(&s_off.to_be_bytes());
    gsub.extend_from_slice(&f_off.to_be_bytes());
    gsub.extend_from_slice(&l_off.to_be_bytes());
    gsub.extend_from_slice(&fv_off.to_be_bytes());
    gsub.extend_from_slice(&script_list);
    gsub.extend_from_slice(&feat_list);
    gsub.extend_from_slice(&lookup_list);
    gsub.extend_from_slice(&fv);

    let num_tables = u16::from_be_bytes([var_ttf[4], var_ttf[5]]) as usize;
    let mut tables: Vec<([u8; 4], Vec<u8>)> = Vec::with_capacity(num_tables + 1);
    for i in 0..num_tables {
        let rec = 12 + i * 16;
        let tag = [
            var_ttf[rec],
            var_ttf[rec + 1],
            var_ttf[rec + 2],
            var_ttf[rec + 3],
        ];
        if &tag == b"GSUB" {
            continue;
        }
        let offset = u32::from_be_bytes([
            var_ttf[rec + 8],
            var_ttf[rec + 9],
            var_ttf[rec + 10],
            var_ttf[rec + 11],
        ]) as usize;
        let length = u32::from_be_bytes([
            var_ttf[rec + 12],
            var_ttf[rec + 13],
            var_ttf[rec + 14],
            var_ttf[rec + 15],
        ]) as usize;
        let mut data = var_ttf[offset..offset + length].to_vec();
        if &tag == b"head" && data.len() >= 12 {
            data[8..12].copy_from_slice(&[0, 0, 0, 0]);
        }
        tables.push((tag, data));
    }
    tables.push((*b"GSUB", gsub));
    tables.sort_by_key(|(tag, _)| *tag);
    let count = tables.len() as u16;
    let es = count.ilog2() as u16;
    let sr = 16u16 << es;
    let rs = count * 16 - sr;
    let checksum = |bytes: &[u8]| -> u32 {
        let mut sum = 0u32;
        for chunk in bytes.chunks(4) {
            let mut b = [0u8; 4];
            b[..chunk.len()].copy_from_slice(chunk);
            sum = sum.wrapping_add(u32::from_be_bytes(b));
        }
        sum
    };
    let dir_size = 12 + tables.len() * 16;
    let mut opsz_ttf = Vec::new();
    opsz_ttf.extend_from_slice(&var_ttf[0..4]);
    opsz_ttf.extend_from_slice(&count.to_be_bytes());
    opsz_ttf.extend_from_slice(&sr.to_be_bytes());
    opsz_ttf.extend_from_slice(&es.to_be_bytes());
    opsz_ttf.extend_from_slice(&rs.to_be_bytes());
    let mut offset = dir_size;
    let mut head_off = None;
    for (tag, data) in &tables {
        if tag == b"head" {
            head_off = Some(offset);
        }
        opsz_ttf.extend_from_slice(tag);
        opsz_ttf.extend_from_slice(&checksum(data).to_be_bytes());
        opsz_ttf.extend_from_slice(&(offset as u32).to_be_bytes());
        opsz_ttf.extend_from_slice(&(data.len() as u32).to_be_bytes());
        offset += (data.len() + 3) & !3;
    }
    for (_, data) in &tables {
        opsz_ttf.extend_from_slice(data);
        while !opsz_ttf.len().is_multiple_of(4) {
            opsz_ttf.push(0);
        }
    }
    if let Some(ho) = head_off {
        let adj = 0xB1B0_AFBAu32.wrapping_sub(checksum(&opsz_ttf));
        opsz_ttf[ho + 8..ho + 12].copy_from_slice(&adj.to_be_bytes());
    }

    let uri = data_uri("font/ttf", &opsz_ttf);
    let mut opts = RenderOptions::default();
    opts.limits.max_svg_glyphs = 500;
    let text = "A".repeat(100); // 100 * 16 = 1,600 > 500

    for (route, extra) in [
        ("real", ""),
        ("outline", "stroke='#000' stroke-width='0.5'"),
    ] {
        let svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='300' height='80'>\
             <style>@font-face {{ font-family: 'VarOpsz'; src: url('{uri}'); }}</style>\
             <text x='10' y='50' font-family='VarOpsz' font-size='24' {extra}>{text}</text>\
             </svg>"
        );
        let out = render_file(&svg, &opts);
        assert!(
            out.warnings.iter().any(|w| w.contains("max_svg_glyphs")),
            "opsz known-limitation/{route}: must still be refused by max_svg_glyphs, got {:?}",
            out.warnings
        );
        let info = inspect_pdf_text(&out.pdf);
        assert!(
            info.runs.is_empty() && info.path_fills == 0,
            "opsz known-limitation/{route}: nothing over the limit may be drawn (runs={}, fills={})",
            info.runs.len(),
            info.path_fills
        );
    }
}

#[test]
fn empty_or_hidden_tspan_x_cannot_bypass_single_chunk_cap() {
    let half = "a".repeat(25_000);
    let cases = [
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
    for (label, svg) in cases {
        let out = render_file(&svg, &RenderOptions::default());
        assert!(
            out.warnings.iter().any(|w| w.contains("max_svg_glyphs")),
            "{label}: 50k chars in one real chunk must be refused with max_svg_glyphs, got {:?}",
            out.warnings
        );
    }

    // Control: two real visible 25,000-char chunks split by a non-empty visible <tspan x/y>
    // still draw cleanly with 0 warnings.
    let half_b = "b".repeat(25_000);
    let control = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='400' height='80'>\
         <text x='10' y='30'>{half}<tspan x='10' y='60'>{half_b}</tspan></text></svg>"
    );
    let out_ctrl = render_file(&control, &RenderOptions::default());
    assert!(
        out_ctrl.warnings.is_empty(),
        "two real 25k chunks must draw without warning, got {:?}",
        out_ctrl.warnings
    );
    let extracted: usize = inspect_pdf_text(&out_ctrl.pdf)
        .runs
        .iter()
        .map(|r| r.0.len())
        .sum();
    assert_eq!(extracted, 50_000);
}
