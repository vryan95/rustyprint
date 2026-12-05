//! Native PDF shadings for opaque SVG linear and radial gradient fills,
//! pixel-route preservation for excluded cases, degenerate gradient rules,
//! shading object sharing, shape-outside silhouettes, and CSS gradient shadings.

mod common;

use std::collections::HashSet;
use std::io::Cursor;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use common::image_count;
use rustyprint::{Output, RenderOptions, render};

struct ScopedTempDir(PathBuf);

impl ScopedTempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rustyprint-svg-grad-{tag}-{}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for ScopedTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn rendered(html: &str, options: &RenderOptions) -> Output {
    render(html, options).expect("renders")
}

/// Counts PDF Shading dictionaries across all pages and form XObjects in `pdf`.
fn shading_object_count(pdf: &[u8]) -> usize {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    let mut ids = HashSet::new();
    for object in doc.objects.values() {
        let resources = match object {
            lopdf::Object::Dictionary(dict) => dict.get(b"Resources").ok(),
            lopdf::Object::Stream(stream) => stream.dict.get(b"Resources").ok(),
            _ => None,
        };
        let Some(resources) = resources else {
            continue;
        };
        let res_dict = match resources {
            lopdf::Object::Reference(id) => doc.get_object(*id).ok().and_then(|o| o.as_dict().ok()),
            lopdf::Object::Dictionary(d) => Some(d),
            _ => None,
        };
        let Some(res_dict) = res_dict else {
            continue;
        };
        let Ok(shadings) = res_dict.get(b"Shading") else {
            continue;
        };
        let shading_dict = match shadings {
            lopdf::Object::Reference(id) => doc.get_object(*id).ok().and_then(|o| o.as_dict().ok()),
            lopdf::Object::Dictionary(d) => Some(d),
            _ => None,
        };
        if let Some(shading_dict) = shading_dict {
            for (_, val) in shading_dict.iter() {
                if let lopdf::Object::Reference(ref_id) = val {
                    ids.insert(*ref_id);
                }
            }
        }
    }
    ids.len()
}

/// Counts `sh` (paint shading) operators across all page and Form XObject content streams.
fn shading_operator_count(pdf: &[u8]) -> usize {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    let mut total = 0usize;
    for page_id in doc.get_pages().values() {
        let content = doc.get_page_content(*page_id);
        let ops = lopdf::content::Content::decode(&content)
            .expect("page content")
            .operations;
        total += ops.iter().filter(|op| op.operator == "sh").count();
    }
    for object in doc.objects.values() {
        if let Ok(stream) = object.as_stream()
            && stream
                .dict
                .get(b"Subtype")
                .and_then(|s| s.as_name())
                .is_ok_and(|n| n == b"Form")
        {
            let mut decoded = stream.clone();
            let _ = decoded.decompress();
            if let Ok(content) = lopdf::content::Content::decode(&decoded.content) {
                total += content
                    .operations
                    .iter()
                    .filter(|op| op.operator == "sh")
                    .count();
            }
        }
    }
    total
}

/// Extracts all text from page 1 of `pdf`.
fn page1_text(pdf: &[u8]) -> String {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    doc.extract_text(&[1]).expect("page 1 text")
}

/// Rasterises page 1 of `pdf` via `pdftoppm` at 384 DPI (4 device px per CSS px, matching
/// the pixel route's 4x scale 1:1 with no image-resampling blur). Returns `None` (printing
/// a single skip notice) only when `pdftoppm` is not installed; any failure when `pdftoppm`
/// is present fails the test.
fn rasterize_pdf_page1(pdf: &[u8], tag: &str) -> Option<image::RgbImage> {
    static SKIP_NOTICE: std::sync::Once = std::sync::Once::new();
    let dir = ScopedTempDir::new(tag);
    let pdf_path = dir.0.join("doc.pdf");
    let prefix = dir.0.join("page");
    std::fs::write(&pdf_path, pdf).expect("write temp pdf");
    let output = Command::new("pdftoppm")
        .args(["-png", "-r", "384", "-f", "1", "-l", "1"])
        .arg(&pdf_path)
        .arg(&prefix)
        .output();
    let png_path = dir.0.join("page-1.png");
    match output {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            SKIP_NOTICE.call_once(|| {
                eprintln!(
                    "note: skipping pdftoppm pixel comparison because `pdftoppm` is not on PATH"
                );
            });
            None
        }
        Err(err) => panic!("pdftoppm failed to launch for {tag}: {err}"),
        Ok(out) if !out.status.success() => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            panic!("pdftoppm exited with {} for {tag}: {stderr}", out.status);
        }
        Ok(_) => {
            assert!(
                png_path.exists(),
                "pdftoppm succeeded for {tag} but did not write {}",
                png_path.display()
            );
            let bytes = std::fs::read(&png_path).expect("read png");
            let decoded = image::ImageReader::new(Cursor::new(bytes))
                .with_guessed_format()
                .expect("format")
                .decode()
                .expect("decode png")
                .to_rgb8();
            Some(decoded)
        }
    }
}

/// Pixel-comparison summary between two RGB images of the same size.
struct DiffStats {
    mean_abs: f64,
    outlier_fraction: f64,
    interior_outlier_fraction: f64,
    interior_strict_fraction: f64,
}

/// Computes mean absolute channel difference (0..=255), fraction of pixels where any channel
/// differs by more than `channel_threshold`, fraction of interior pixels whose channel
/// difference still exceeds `channel_threshold` across a 5x5 (2-pixel) neighborhood, and
/// fraction of interior pixels whose minimum channel difference across that 5x5 neighborhood
/// exceeds `strict_threshold` (catching small uniform gradient shifts across the interior).
fn compare_rgb(
    a: &image::RgbImage,
    b: &image::RgbImage,
    channel_threshold: u8,
    strict_threshold: u8,
) -> DiffStats {
    assert_eq!(a.dimensions(), b.dimensions(), "raster dimensions match");
    let (w, h) = a.dimensions();
    let total_pixels = u64::from(w) * u64::from(h);
    let mut sum_abs = 0u64;
    let mut outliers = 0u64;
    let mut interior_outliers = 0u64;
    let mut interior_strict = 0u64;
    for y in 0..h {
        for x in 0..w {
            let pa = a.get_pixel(x, y);
            let pb = b.get_pixel(x, y);
            let dr = pa[0].abs_diff(pb[0]);
            let dg = pa[1].abs_diff(pb[1]);
            let db = pa[2].abs_diff(pb[2]);
            let diff = dr.max(dg).max(db);
            sum_abs += u64::from(dr) + u64::from(dg) + u64::from(db);
            if diff > channel_threshold {
                outliers += 1;
            }
            if diff > strict_threshold {
                let x0 = x.saturating_sub(2);
                let x1 = (x + 2).min(w - 1);
                let y0 = y.saturating_sub(2);
                let y1 = (y + 2).min(h - 1);
                let mut best = u8::MAX;
                'nbr: for ny in y0..=y1 {
                    for nx in x0..=x1 {
                        let nb = b.get_pixel(nx, ny);
                        let nd = pa[0]
                            .abs_diff(nb[0])
                            .max(pa[1].abs_diff(nb[1]))
                            .max(pa[2].abs_diff(nb[2]));
                        if nd < best {
                            best = nd;
                            if best <= strict_threshold {
                                break 'nbr;
                            }
                        }
                    }
                }
                if best > strict_threshold {
                    interior_strict += 1;
                    if best > channel_threshold {
                        interior_outliers += 1;
                    }
                }
            }
        }
    }
    DiffStats {
        mean_abs: sum_abs as f64 / (total_pixels * 3) as f64,
        outlier_fraction: outliers as f64 / total_pixels as f64,
        interior_outlier_fraction: interior_outliers as f64 / total_pixels as f64,
        interior_strict_fraction: interior_strict as f64 / total_pixels as f64,
    }
}

/// Samples fixed interior CSS-pixel points `(x_css, y_css)` at 384 DPI (4 device px per CSS px)
/// and requires every sample to agree within `max_channel_diff` on all RGB channels.
fn assert_interior_samples_match(
    name: &str,
    vec_img: &image::RgbImage,
    px_img: &image::RgbImage,
    samples_css: &[(f64, f64)],
    max_channel_diff: u8,
) {
    for &(cx, cy) in samples_css {
        let x = (cx * 4.0).round() as u32;
        let y = (cy * 4.0).round() as u32;
        let a = vec_img.get_pixel(x, y);
        let b = px_img.get_pixel(x, y);
        let diff = a[0]
            .abs_diff(b[0])
            .max(a[1].abs_diff(b[1]))
            .max(a[2].abs_diff(b[2]));
        assert!(
            diff <= max_channel_diff,
            "{name}: interior sample at CSS ({cx:.1}, {cy:.1}) differed by {diff} > {max_channel_diff}: vec={:?}, px={:?}",
            a.0,
            b.0
        );
    }
}

/// Injects a transparent 1x1 `<pattern>` rect at the origin so the SVG takes the existing
/// pixel fallback route without changing any visible pixel or the SVG's bounding box.
fn force_pixel_route(svg: &str) -> String {
    let trigger = "<defs><pattern id='__px_trigger' width='1' height='1'>\
        <rect width='1' height='1' fill='#000'/></pattern></defs>\
        <rect x='0' y='0' width='1' height='1' fill='url(#__px_trigger)' fill-opacity='0'/>";
    let close = svg.rfind("</svg>").expect("closing </svg>");
    format!("{}{trigger}</svg>", &svg[..close])
}

/// Wraps an SVG in a tight fixed-size page with zero margin so pixel comparison focuses
/// squarely on the rendered drawing.
fn page_html(body: &str, w_px: u32, h_px: u32) -> String {
    format!(
        "<!doctype html><html><head><style>\
         @page {{ size: {w_px}px {h_px}px; margin: 0; }}\
         body {{ margin: 0; padding: 0; background: #ffffff; }}\
         svg, img {{ display: block; }}\
         </style></head><body>{body}</body></html>"
    )
}

/// Asserts that `svg` renders as native PDF vector shading (with zero images, zero fallbacks,
/// zero warnings, real searchable text `label`, expected PDF shading type, and strict-mode
/// acceptance). When `compare_pixels` is true and `pdftoppm` is installed, also compares the
/// native rendering against the forced-pixel route.
fn assert_native_gradient_case(
    name: &str,
    svg: &str,
    label: &str,
    expected_shading_type: i64,
    page_w: u32,
    page_h: u32,
    compare_pixels: bool,
) {
    let html = page_html(svg, page_w, page_h);
    let out = rendered(&html, &RenderOptions::default());
    assert!(
        out.warnings.is_empty(),
        "{name}: unexpected warnings: {:?}",
        out.warnings
    );
    assert_eq!(
        image_count(&out.pdf),
        0,
        "{name}: expected 0 PDF image objects for native gradient SVG"
    );
    assert_eq!(
        out.svg_fallbacks.count, 0,
        "{name}: expected 0 svg_fallbacks.count"
    );
    assert_eq!(
        out.svg_fallbacks.pixels, 0,
        "{name}: expected 0 svg_fallbacks.pixels"
    );
    assert!(
        shading_object_count(&out.pdf) >= 1,
        "{name}: expected at least 1 PDF /Shading object"
    );
    assert!(
        shading_operator_count(&out.pdf) >= 1,
        "{name}: expected at least 1 `sh` operator in PDF content stream"
    );
    let calls = extract_page1_shadings(&out.pdf);
    assert_eq!(
        calls.len(),
        1,
        "{name}: expected exactly one shading drawn on page 1"
    );
    let call = &calls[0];
    assert_eq!(
        call.shading_type, expected_shading_type,
        "{name}: expected ShadingType {expected_shading_type}"
    );
    if name == "fill-opacity-and-group-blend" {
        // `gradientTransform='rotate(30 0.5 0.5)'` on the 100×45 box at (10, 10): the axis
        // (0, 0)–(1, 0) of the box turns about its centre to (0.317, -0.183)–(1.183, 0.317),
        // that is (41.70, 1.77)–(128.30, 24.27) CSS px, running from red to blue.
        let (c, s) = (30f64.to_radians().cos(), 30f64.to_radians().sin());
        let turn = |x: f64, y: f64| {
            let (dx, dy) = (x - 0.5, y - 0.5);
            (
                10.0 + 100.0 * (0.5 + dx * c - dy * s),
                10.0 + 45.0 * (0.5 + dx * s + dy * c),
            )
        };
        assert_eq!(call.coords.len(), 4, "{name}: axial coordinates");
        assert_point_close(
            &format!("{name} start"),
            call.map_to_css(call.coords[0], call.coords[1]),
            turn(0.0, 0.0),
            0.05,
        );
        assert_point_close(
            &format!("{name} end"),
            call.map_to_css(call.coords[2], call.coords[3]),
            turn(1.0, 0.0),
            0.05,
        );
        let near = |got: &[f64], want: [f64; 3]| {
            got.len() == 3 && got.iter().zip(want).all(|(g, w)| (g - w).abs() < 1e-3)
        };
        assert!(
            near(&call.end_colors.0, [1.0, 0.0, 0.0]) && near(&call.end_colors.1, [0.0, 0.0, 1.0]),
            "{name}: expected red to blue stops, got {:?}",
            call.end_colors
        );
        // Group opacity 0.6 with `multiply` blending, and fill opacity 0.8 inside it.
        let alphas: Vec<f64> = call.states.iter().map(|(a, _)| *a).collect();
        for expected in [0.6, 0.8] {
            assert!(
                alphas.iter().any(|a| (a - expected).abs() < 1e-3),
                "{name}: expected a fill alpha of {expected} on the way to the shading, got {alphas:?}"
            );
        }
        assert!(
            call.states.iter().any(|(_, bm)| bm == b"Multiply"),
            "{name}: expected the Multiply blend mode on the way to the shading, got {:?}",
            call.states
                .iter()
                .map(|(_, bm)| String::from_utf8_lossy(bm).into_owned())
                .collect::<Vec<_>>()
        );
    } else {
        assert!(
            call.states
                .iter()
                .all(|(a, bm)| (a - 1.0).abs() < 1e-6 && bm == b"Normal"),
            "{name}: the opaque shading is drawn without alpha or blending: {:?}",
            call.states
                .iter()
                .map(|(a, bm)| (a, String::from_utf8_lossy(bm).into_owned()))
                .collect::<Vec<_>>()
        );
    }
    let text = page1_text(&out.pdf);
    assert!(
        text.contains(label),
        "{name}: expected searchable text {label:?} in {text:?}"
    );

    // Strict mode must also succeed cleanly with zero warnings.
    let strict = RenderOptions {
        svg_vector_only: true,
        ..Default::default()
    };
    let strict_out = rendered(&html, &strict);
    assert!(
        strict_out.warnings.is_empty(),
        "{name}: strict mode warned: {:?}",
        strict_out.warnings
    );
    assert_eq!(strict_out.svg_fallbacks.count, 0);

    if !compare_pixels {
        return;
    }

    // Optional visual comparison against the exact same SVG drawn through the pixel route.
    let px_html = page_html(&force_pixel_route(svg), page_w, page_h);
    let px_out = rendered(&px_html, &RenderOptions::default());
    assert!(
        px_out.warnings.is_empty(),
        "{name}: pixel reference warnings: {:?}",
        px_out.warnings
    );
    assert_eq!(
        px_out.svg_fallbacks.count, 1,
        "{name}: pixel reference must use pixel route"
    );

    if let (Some(vec_img), Some(px_img)) = (
        rasterize_pdf_page1(&out.pdf, &format!("{name}-vec")),
        rasterize_pdf_page1(&px_out.pdf, &format!("{name}-px")),
    ) {
        let stats = compare_rgb(&vec_img, &px_img, 14, 4);
        assert!(
            stats.mean_abs <= 2.5
                && stats.outlier_fraction <= 0.035
                && stats.interior_outlier_fraction <= 0.005
                && stats.interior_strict_fraction <= 0.015,
            "{name}: pixel mismatch vs pixel route: mean_abs={:.3}, outlier_frac={:.4}, interior_frac={:.4}, strict_interior_frac={:.4}",
            stats.mean_abs,
            stats.outlier_fraction,
            stats.interior_outlier_fraction,
            stats.interior_strict_fraction
        );
        if name == "linear-obb" {
            let samples: Vec<(f64, f64)> =
                (0..5).map(|i| (20.0 + f64::from(i) * 20.0, 30.0)).collect();
            assert_interior_samples_match(name, &vec_img, &px_img, &samples, 3);
        }
    }
}

#[test]
fn native_linear_and_radial_gradient_geometry_and_text_match_pixel_route() {
    // `(name, svg, label, shading_type, compare_pixels)`
    // All families are verified structurally in process; one compact linear and one compact
    // radial pair also run an optional `pdftoppm` visual check to exercise AA/compositing.
    let cases: &[(&str, &str, &str, i64, bool)] = &[
        (
            "linear-obb",
            "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='80' viewBox='0 0 120 80'>\
               <defs><linearGradient id='g' x1='0%' y1='0%' x2='100%' y2='100%'>\
                 <stop offset='0%' stop-color='#d62728'/>\
                 <stop offset='100%' stop-color='#1f77b4'/>\
               </linearGradient></defs>\
               <rect x='10' y='10' width='100' height='45' fill='url(#g)'/>\
               <text x='10' y='70' font-size='12' fill='#111111'>LinearOBB</text>\
             </svg>",
            "LinearOBB",
            2,
            true,
        ),
        (
            "linear-userspace",
            "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='80' viewBox='0 0 120 80'>\
               <defs><linearGradient id='g' gradientUnits='userSpaceOnUse' x1='15' y1='10' x2='105' y2='55'>\
                 <stop offset='0' stop-color='#2ca02c'/>\
                 <stop offset='1' stop-color='#ff7f0e'/>\
               </linearGradient></defs>\
               <rect x='10' y='10' width='100' height='45' fill='url(#g)'/>\
               <text x='10' y='70' font-size='12' fill='#111111'>LinearUser</text>\
             </svg>",
            "LinearUser",
            2,
            false,
        ),
        (
            "radial-obb",
            "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='80' viewBox='0 0 120 80'>\
               <defs><radialGradient id='g' cx='50%' cy='50%' r='50%'>\
                 <stop offset='0%' stop-color='#ffd700'/>\
                 <stop offset='100%' stop-color='#4b0082'/>\
               </radialGradient></defs>\
               <rect x='10' y='10' width='100' height='45' fill='url(#g)'/>\
               <text x='10' y='70' font-size='12' fill='#111111'>RadialOBB</text>\
             </svg>",
            "RadialOBB",
            3,
            false,
        ),
        (
            "offcenter-focal-and-fr",
            "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='80' viewBox='0 0 120 80'>\
               <defs><radialGradient id='g' cx='0.5' cy='0.5' r='0.5' fx='0.25' fy='0.3' fr='0.08'>\
                 <stop offset='0%' stop-color='#fff59d'/>\
                 <stop offset='60%' stop-color='#ef5350'/>\
                 <stop offset='100%' stop-color='#1a237e'/>\
               </radialGradient></defs>\
               <circle cx='60' cy='32' r='26' fill='url(#g)'/>\
               <text x='10' y='72' font-size='12' fill='#111111'>FocalPoint</text>\
             </svg>",
            "FocalPoint",
            3,
            true,
        ),
        (
            "href-inherited-and-multistop",
            "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='80' viewBox='0 0 120 80'>\
               <defs>\
                 <linearGradient id='base'>\
                   <stop offset='20%' stop-color='#c0392b'/>\
                   <stop offset='50%' stop-color='#c0392b'/>\
                   <stop offset='50%' stop-color='#27ae60'/>\
                   <stop offset='85%' stop-color='#2980b9'/>\
                 </linearGradient>\
                 <linearGradient id='child' href='#base' x1='0' y1='1' x2='1' y2='0'/>\
               </defs>\
               <rect x='10' y='10' width='100' height='45' fill='url(#child)'/>\
               <text x='10' y='70' font-size='12' fill='#111111'>HrefHardEdge</text>\
             </svg>",
            "HrefHardEdge",
            2,
            false,
        ),
        (
            "fill-opacity-and-group-blend",
            "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='80' viewBox='0 0 120 80'>\
               <defs><linearGradient id='g' gradientTransform='rotate(30 0.5 0.5)'>\
                 <stop offset='0%' stop-color='#ff0000'/>\
                 <stop offset='100%' stop-color='#0000ff'/>\
               </linearGradient></defs>\
               <g opacity='0.6' style='mix-blend-mode: multiply'>\
                 <rect x='10' y='10' width='100' height='45' fill='url(#g)' fill-opacity='0.8'/>\
               </g>\
               <text x='10' y='70' font-size='12' fill='#111111'>GroupBlend</text>\
             </svg>",
            "GroupBlend",
            2,
            false,
        ),
        (
            "reflected-and-use-context-fill",
            "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='80' viewBox='0 0 120 80'>\
               <defs>\
                 <linearGradient id='g' x1='0' y1='0' x2='1' y2='0.5' gradientTransform='scale(-1 1) translate(-1 0)'>\
                   <stop offset='0%' stop-color='#43a047'/>\
                   <stop offset='100%' stop-color='#6a1b9a'/>\
                 </linearGradient>\
                 <g id='sym'><rect x='0' y='0' width='40' height='25' fill='context-fill'/></g>\
               </defs>\
               <g transform='translate(120 0) scale(-1 1)'>\
                 <use href='#sym' x='20' y='15' fill='url(#g)'/>\
               </g>\
               <text x='10' y='70' font-size='12' fill='#111111'>ReflectedUse</text>\
             </svg>",
            "ReflectedUse",
            2,
            false,
        ),
    ];

    for &(name, svg, label, shading_type, compare_pixels) in cases {
        assert_native_gradient_case(name, svg, label, shading_type, 120, 80, compare_pixels);
    }
}

#[test]
fn small_span_gradient_with_large_compensating_transform_preserves_precision() {
    // `(name, svg, expected_start, expected_end, spot_check_pixels)`
    let cases = &[
        (
            "small-span-vertical",
            "<svg xmlns='http://www.w3.org/2000/svg' width='220' height='140' viewBox='0 0 220 140'>\
               <defs>\
                 <linearGradient id='g' gradientUnits='userSpaceOnUse' x2='0' y2='.001' \
                                 gradientTransform='scale(100000)'>\
                   <stop stop-color='#ff0020'/>\
                   <stop offset='.42' stop-color='#10eb29'/>\
                   <stop offset='1' stop-color='#1618ff'/>\
                 </linearGradient>\
               </defs>\
               <rect x='15' y='14' width='181' height='96' fill='url(#g)'/>\
             </svg>",
            (0.0, 0.0),
            (0.0, 100.0),
            true,
        ),
        (
            "small-span-horizontal",
            "<svg xmlns='http://www.w3.org/2000/svg' width='220' height='140' viewBox='0 0 220 140'>\
               <defs>\
                 <linearGradient id='g' gradientUnits='userSpaceOnUse' x2='.001' y2='0' \
                                 gradientTransform='scale(100000)'>\
                   <stop stop-color='#ff0020'/>\
                   <stop offset='.42' stop-color='#10eb29'/>\
                   <stop offset='1' stop-color='#1618ff'/>\
                 </linearGradient>\
               </defs>\
               <rect x='15' y='14' width='181' height='96' fill='url(#g)'/>\
             </svg>",
            (0.0, 0.0),
            (100.0, 0.0),
            false,
        ),
    ];

    for &(name, svg, exp_start, exp_end, spot_check) in cases {
        let html = page_html(svg, 220, 140);
        let out = rendered(&html, &RenderOptions::default());
        assert!(out.warnings.is_empty(), "{name}: {:?}", out.warnings);
        assert_eq!(image_count(&out.pdf), 0, "{name}: expected 0 images");
        assert_eq!(out.svg_fallbacks.count, 0, "{name}: expected 0 fallbacks");

        let calls = extract_page1_shadings(&out.pdf);
        assert_eq!(calls.len(), 1, "{name}: expected 1 shading call");
        let call = &calls[0];
        assert_eq!(call.shading_type, 2, "{name}: expected axial shading");
        assert_point_close(
            &format!("{name} start"),
            call.map_to_css(call.coords[0], call.coords[1]),
            exp_start,
            0.05,
        );
        assert_point_close(
            &format!("{name} end"),
            call.map_to_css(call.coords[2], call.coords[3]),
            exp_end,
            0.05,
        );

        if spot_check {
            let px_out = rendered(
                &page_html(&force_pixel_route(svg), 220, 140),
                &RenderOptions::default(),
            );
            assert_eq!(px_out.svg_fallbacks.count, 1, "{name}: pixel ref");
            if let (Some(vec_img), Some(px_img)) = (
                rasterize_pdf_page1(&out.pdf, &format!("{name}-vec")),
                rasterize_pdf_page1(&px_out.pdf, &format!("{name}-px")),
            ) {
                let samples = [(60.0, 25.0), (100.0, 42.0), (100.0, 75.0), (150.0, 95.0)];
                assert_interior_samples_match(name, &vec_img, &px_img, &samples, 4);
            }
        }
    }
}

#[test]
fn native_gradient_works_through_host_translation_transform_and_filter() {
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='140' height='80' viewBox='0 0 140 80'>\
        <defs><radialGradient id='g' cx='0.5' cy='0.5' r='0.5' fx='0.3' fy='0.3' gradientTransform='rotate(25 0.5 0.5)'>\
          <stop offset='0%' stop-color='#ffe082'/>\
          <stop offset='100%' stop-color='#00695c'/>\
        </radialGradient></defs>\
        <rect x='5' y='5' width='130' height='70' rx='8' fill='url(#g)'/>\
      </svg>";

    // 1. Host margin translation + CSS rotate transform.
    let body = format!(
        "<div style='margin: 24px 0 0 32px; transform: rotate(8deg); width: 140px;'>{svg}</div>"
    );
    let html = page_html(&body, 220, 150);
    let out = rendered(&html, &RenderOptions::default());
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    assert_eq!(image_count(&out.pdf), 0);
    assert_eq!(out.svg_fallbacks.count, 0);
    assert!(shading_object_count(&out.pdf) >= 1);

    let px_body = format!(
        "<div style='margin: 24px 0 0 32px; transform: rotate(8deg); width: 140px;'>{}</div>",
        force_pixel_route(svg)
    );
    let px_out = rendered(&page_html(&px_body, 220, 150), &RenderOptions::default());
    if let (Some(vec_img), Some(px_img)) = (
        rasterize_pdf_page1(&out.pdf, "host-tx-vec"),
        rasterize_pdf_page1(&px_out.pdf, "host-tx-px"),
    ) {
        let stats = compare_rgb(&vec_img, &px_img, 14, 4);
        assert!(
            stats.mean_abs <= 1.2
                && stats.outlier_fraction <= 0.015
                && stats.interior_strict_fraction <= 0.005,
            "host transform mismatch: mean_abs={:.3}, outlier_frac={:.4}, strict_interior_frac={:.4}",
            stats.mean_abs,
            stats.outlier_fraction,
            stats.interior_strict_fraction
        );
    }

    // 2. Host CSS filter (drop-shadow triggers Raster::gradient on the display list).
    let filt_body = format!(
        "<div style='margin: 16px 0 0 20px; filter: drop-shadow(3px 3px 2px rgba(0,0,0,0.4)); width: 140px;'>{svg}</div>"
    );
    let filt_out = rendered(&page_html(&filt_body, 200, 130), &RenderOptions::default());
    assert!(filt_out.warnings.is_empty(), "{:?}", filt_out.warnings);
    assert_eq!(filt_out.svg_fallbacks.count, 0);
    // Unconditional in-process check: host CSS drop-shadow rasterises non-white gradient pixels.
    assert!(
        image_count(&filt_out.pdf) >= 1 && pdf_has_non_white_image_pixels(&filt_out.pdf),
        "host CSS filter must emit a non-white rasterised image even without external rasteriser"
    );
    let filt_px_body = format!(
        "<div style='margin: 16px 0 0 20px; filter: drop-shadow(3px 3px 2px rgba(0,0,0,0.4)); width: 140px;'>{}</div>",
        force_pixel_route(svg)
    );
    let filt_px_out = rendered(
        &page_html(&filt_px_body, 200, 130),
        &RenderOptions::default(),
    );
    if let (Some(vec_img), Some(px_img)) = (
        rasterize_pdf_page1(&filt_out.pdf, "host-filter-vec"),
        rasterize_pdf_page1(&filt_px_out.pdf, "host-filter-px"),
    ) {
        let stats = compare_rgb(&vec_img, &px_img, 16, 6);
        assert!(
            stats.mean_abs <= 1.5
                && stats.outlier_fraction <= 0.02
                && stats.interior_strict_fraction <= 0.005,
            "host filter mismatch: mean_abs={:.3}, outlier_frac={:.4}, strict_interior_frac={:.4}",
            stats.mean_abs,
            stats.outlier_fraction,
            stats.interior_strict_fraction
        );
    }
}

#[test]
fn native_gradient_embedded_as_img_inline_and_css_background() {
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='60' viewBox='0 0 120 60'>\
        <defs><linearGradient id='g'>\
          <stop offset='0%' stop-color='#d32f2f'/>\
          <stop offset='100%' stop-color='#1976d2'/>\
        </linearGradient></defs>\
        <rect width='120' height='60' fill='url(#g)'/>\
        <text x='10' y='36' font-size='14' fill='#ffffff'>Embed</text>\
      </svg>";

    // 1. Asset file in <img>.
    let mut opts = RenderOptions::default();
    opts.assets
        .files
        .insert("grad.svg".into(), svg.as_bytes().to_vec());
    let img_out = rendered("<img src='grad.svg' width='120' height='60'>", &opts);
    assert!(img_out.warnings.is_empty(), "{:?}", img_out.warnings);
    assert_eq!(image_count(&img_out.pdf), 0);
    assert_eq!(img_out.svg_fallbacks.count, 0);
    assert!(shading_object_count(&img_out.pdf) >= 1);
    assert!(page1_text(&img_out.pdf).contains("Embed"));

    // 1b. Percent-encoded data: URI in <img>.
    let encoded: String = svg
        .bytes()
        .map(|b| match b {
            b'#' => "%23".to_owned(),
            b'%' => "%25".to_owned(),
            b'"' => "%22".to_owned(),
            b'\'' => "%27".to_owned(),
            _ => (b as char).to_string(),
        })
        .collect();
    let data_out = rendered(
        &format!("<img src=\"data:image/svg+xml,{encoded}\" width='120' height='60'>"),
        &RenderOptions::default(),
    );
    assert!(data_out.warnings.is_empty(), "{:?}", data_out.warnings);
    assert_eq!(image_count(&data_out.pdf), 0);
    assert_eq!(data_out.svg_fallbacks.count, 0);
    assert!(shading_object_count(&data_out.pdf) >= 1);
    assert!(page1_text(&data_out.pdf).contains("Embed"));

    // 2. Inline <svg>.
    let inline_out = rendered(svg, &RenderOptions::default());
    assert!(inline_out.warnings.is_empty(), "{:?}", inline_out.warnings);
    assert_eq!(image_count(&inline_out.pdf), 0);
    assert_eq!(inline_out.svg_fallbacks.count, 0);
    assert!(shading_object_count(&inline_out.pdf) >= 1);
    assert!(page1_text(&inline_out.pdf).contains("Embed"));

    // 3. CSS background-image.
    let bg_html = "<div style=\"width:120px;height:60px;background-image:url('grad.svg');\
                   background-size:120px 60px;background-repeat:no-repeat\"></div>";
    let bg_out = rendered(bg_html, &opts);
    assert!(bg_out.warnings.is_empty(), "{:?}", bg_out.warnings);
    assert_eq!(image_count(&bg_out.pdf), 0);
    assert_eq!(bg_out.svg_fallbacks.count, 0);
    assert!(shading_object_count(&bg_out.pdf) >= 1);
    assert!(page1_text(&bg_out.pdf).contains("Embed"));
}

#[test]
fn shared_svg_gradient_reuses_pdf_shading_object() {
    let mut rects = String::new();
    for i in 0..20 {
        let x = (i % 5) * 35;
        let y = (i / 5) * 25;
        rects.push_str(&format!(
            "<rect x='{x}' y='{y}' width='30' height='20' fill='url(#shared)'/>"
        ));
    }
    let svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='120' viewBox='0 0 200 120'>\
           <defs><linearGradient id='shared'>\
             <stop offset='0%' stop-color='#ff5722'/>\
             <stop offset='100%' stop-color='#3f51b5'/>\
           </linearGradient></defs>\
           {rects}\
         </svg>"
    );
    let out = rendered(&svg, &RenderOptions::default());
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    assert_eq!(image_count(&out.pdf), 0);
    assert_eq!(out.svg_fallbacks.count, 0);
    assert_eq!(
        shading_object_count(&out.pdf),
        1,
        "20 shapes using one SVG gradient should share 1 PDF /Shading object"
    );
    assert_eq!(shading_operator_count(&out.pdf), 20);
}

#[test]
fn excluded_gradient_cases_stay_on_pixel_route_and_obey_strict_mode() {
    let cases: &[(&str, &str)] = &[
        (
            "stop-opacity-translucent",
            "<svg xmlns='http://www.w3.org/2000/svg' width='80' height='40'>\
               <defs><linearGradient id='g'>\
                 <stop offset='0%' stop-color='#ff0000' stop-opacity='0.5'/>\
                 <stop offset='100%' stop-color='#0000ff'/>\
               </linearGradient></defs>\
               <rect width='80' height='40' fill='url(#g)'/>\
             </svg>",
        ),
        (
            "stop-color-rgba-translucent",
            "<svg xmlns='http://www.w3.org/2000/svg' width='80' height='40'>\
               <defs><radialGradient id='g'>\
                 <stop offset='0%' stop-color='rgba(255, 0, 0, 0.4)'/>\
                 <stop offset='100%' stop-color='#0000ff'/>\
               </radialGradient></defs>\
               <rect width='80' height='40' fill='url(#g)'/>\
             </svg>",
        ),
        (
            "gradient-stroke-linear",
            "<svg xmlns='http://www.w3.org/2000/svg' width='80' height='40'>\
               <defs><linearGradient id='g'>\
                 <stop offset='0%' stop-color='#ff0000'/>\
                 <stop offset='100%' stop-color='#0000ff'/>\
               </linearGradient></defs>\
               <rect x='6' y='6' width='68' height='28' fill='none' stroke='url(#g)' stroke-width='6'/>\
             </svg>",
        ),
        (
            "gradient-stroke-radial",
            "<svg xmlns='http://www.w3.org/2000/svg' width='80' height='40'>\
               <defs><radialGradient id='g'>\
                 <stop offset='0%' stop-color='#ff0000'/>\
                 <stop offset='100%' stop-color='#0000ff'/>\
               </radialGradient></defs>\
               <rect x='6' y='6' width='68' height='28' fill='none' stroke='url(#g)' stroke-width='6'/>\
             </svg>",
        ),
        (
            "spread-reflect",
            "<svg xmlns='http://www.w3.org/2000/svg' width='80' height='40'>\
               <defs><linearGradient id='g' x1='0.2' x2='0.6' spreadMethod='reflect'>\
                 <stop offset='0%' stop-color='#ff0000'/>\
                 <stop offset='100%' stop-color='#0000ff'/>\
               </linearGradient></defs>\
               <rect width='80' height='40' fill='url(#g)'/>\
             </svg>",
        ),
        (
            "spread-repeat",
            "<svg xmlns='http://www.w3.org/2000/svg' width='80' height='40'>\
               <defs><radialGradient id='g' r='0.25' spreadMethod='repeat'>\
                 <stop offset='0%' stop-color='#ff0000'/>\
                 <stop offset='100%' stop-color='#0000ff'/>\
               </radialGradient></defs>\
               <rect width='80' height='40' fill='url(#g)'/>\
             </svg>",
        ),
        (
            "gradient-on-text",
            "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='40'>\
               <defs><linearGradient id='g'>\
                 <stop offset='0%' stop-color='#ff0000'/>\
                 <stop offset='100%' stop-color='#0000ff'/>\
               </linearGradient></defs>\
               <text x='5' y='30' font-size='24' fill='url(#g)'>Hello</text>\
             </svg>",
        ),
        (
            "mixed-opaque-and-translucent-falls-back-wholly",
            "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='40'>\
               <defs>\
                 <linearGradient id='ok'>\
                   <stop offset='0%' stop-color='#ff0000'/>\
                   <stop offset='100%' stop-color='#0000ff'/>\
                 </linearGradient>\
                 <linearGradient id='trans'>\
                   <stop offset='0%' stop-color='#00ff00' stop-opacity='0.4'/>\
                   <stop offset='100%' stop-color='#000000'/>\
                 </linearGradient>\
               </defs>\
               <rect x='0' y='0' width='60' height='40' fill='url(#ok)'/>\
               <rect x='60' y='0' width='60' height='40' fill='url(#trans)'/>\
             </svg>",
        ),
    ];

    for &(name, svg) in cases {
        let out = rendered(svg, &RenderOptions::default());
        assert!(
            out.warnings.is_empty(),
            "{name}: normal mode should not warn: {:?}",
            out.warnings
        );
        assert_eq!(
            out.svg_fallbacks.count, 1,
            "{name}: excluded gradient must stay on pixel route"
        );
        assert!(out.svg_fallbacks.pixels > 0);
        assert!(image_count(&out.pdf) >= 1, "{name}: expected image XObject");
        assert_eq!(
            shading_object_count(&out.pdf),
            0,
            "{name}: excluded case must not emit half-drawn shading"
        );

        let strict = RenderOptions {
            svg_vector_only: true,
            ..Default::default()
        };
        let strict_out = rendered(svg, &strict);
        assert_eq!(strict_out.svg_fallbacks.count, 0, "{name}: strict count");
        assert_eq!(image_count(&strict_out.pdf), 0, "{name}: strict images");
        assert!(
            strict_out
                .warnings
                .iter()
                .any(|w| w.contains("svg_vector_only") && w.contains("gradient")),
            "{name}: expected svg_vector_only gradient warning, got {:?}",
            strict_out.warnings
        );
    }
}

/// Checks whether any DeviceRGB image stream in `pdf` contains at least one non-white pixel.
fn pdf_has_non_white_image_pixels(pdf: &[u8]) -> bool {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    for obj in doc.objects.values() {
        let Ok(stream) = obj.as_stream() else {
            continue;
        };
        let is_img = stream
            .dict
            .get(b"Subtype")
            .and_then(|s| s.as_name())
            .is_ok_and(|n| n == b"Image");
        let is_rgb = stream
            .dict
            .get(b"ColorSpace")
            .and_then(|s| s.as_name())
            .is_ok_and(|n| n == b"DeviceRGB");
        if is_img
            && is_rgb
            && let Ok(bytes) = stream.decompressed_content()
            && bytes
                .as_chunks::<3>()
                .0
                .iter()
                .any(|px| *px != [255, 255, 255])
        {
            return true;
        }
    }
    false
}

/// Every RGB fill colour (`rg`) painted on page 1.
fn page1_fill_colors(pdf: &[u8]) -> Vec<[u8; 3]> {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    let page_id = *doc.get_pages().get(&1).expect("page 1");
    let ops = lopdf::content::Content::decode(&doc.get_page_content(page_id))
        .expect("page content")
        .operations;
    ops.iter()
        .filter(|op| op.operator == "rg" && op.operands.len() == 3)
        .map(|op| {
            [
                (obj_f64(&op.operands[0]) * 255.0).round() as u8,
                (obj_f64(&op.operands[1]) * 255.0).round() as u8,
                (obj_f64(&op.operands[2]) * 255.0).round() as u8,
            ]
        })
        .collect()
}

/// Extracts `(x_css, y_css)` text-origin coordinates for every `BT...ET` text run on page 1.
fn page1_text_positions(pdf: &[u8]) -> Vec<(f64, f64)> {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    let page_id = *doc.get_pages().get(&1).expect("page 1");
    let page_dict = doc
        .get_object(page_id)
        .expect("page obj")
        .as_dict()
        .expect("page dict");
    let media_box = page_dict
        .get(b"MediaBox")
        .expect("MediaBox")
        .as_array()
        .expect("MediaBox array");
    let page_height_pt = obj_f64(&media_box[3]) - obj_f64(&media_box[1]);
    let ops = lopdf::content::Content::decode(&doc.get_page_content(page_id))
        .expect("decode page content")
        .operations;

    let mut stack = vec![[1.0_f64, 0.0, 0.0, 1.0, 0.0, 0.0]];
    let mut tm = [1.0_f64, 0.0, 0.0, 1.0, 0.0, 0.0];
    let mut in_text = false;
    let mut positions = Vec::new();
    for op in ops {
        match op.operator.as_str() {
            "q" => {
                let top = *stack.last().expect("ctm stack");
                stack.push(top);
            }
            "Q" => {
                stack.pop();
            }
            "cm" if op.operands.len() == 6 => {
                let m = [
                    obj_f64(&op.operands[0]),
                    obj_f64(&op.operands[1]),
                    obj_f64(&op.operands[2]),
                    obj_f64(&op.operands[3]),
                    obj_f64(&op.operands[4]),
                    obj_f64(&op.operands[5]),
                ];
                let top = stack.last_mut().expect("ctm stack");
                *top = mul_mat64(*top, m);
            }
            "BT" => {
                in_text = true;
                tm = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
            }
            "ET" => in_text = false,
            "Tm" if in_text && op.operands.len() == 6 => {
                tm = [
                    obj_f64(&op.operands[0]),
                    obj_f64(&op.operands[1]),
                    obj_f64(&op.operands[2]),
                    obj_f64(&op.operands[3]),
                    obj_f64(&op.operands[4]),
                    obj_f64(&op.operands[5]),
                ];
            }
            "Td" | "TD" if in_text && op.operands.len() == 2 => {
                let tx = obj_f64(&op.operands[0]);
                let ty = obj_f64(&op.operands[1]);
                tm = mul_mat64(tm, [1.0, 0.0, 0.0, 1.0, tx, ty]);
            }
            "Tj" | "TJ" if in_text => {
                let eff = mul_mat64(*stack.last().expect("ctm"), tm);
                let x_css = eff[4] / 0.75;
                let y_css = (page_height_pt - eff[5]) / 0.75;
                positions.push((x_css, y_css));
            }
            _ => {}
        }
    }
    positions
}

#[test]
fn degenerate_svg_gradients_follow_svg_rules_and_match_pixel_route() {
    // Solid-color degenerate cases: `(name, svg, expected_solid_rgb)`
    let solid_cases: &[(&str, &str, [u8; 3])] = &[
        (
            "single-stop-linear",
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='60' viewBox='0 0 100 60'>\
               <defs><linearGradient id='g'><stop offset='0.5' stop-color='#2e7d32'/></linearGradient></defs>\
               <rect x='10' y='10' width='80' height='40' fill='url(#g)'/>\
             </svg>",
            [0x2E, 0x7D, 0x32],
        ),
        (
            "single-stop-radial",
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='60' viewBox='0 0 100 60'>\
               <defs><radialGradient id='g'><stop offset='0.2' stop-color='#6a1b9a'/></radialGradient></defs>\
               <rect x='10' y='10' width='80' height='40' fill='url(#g)'/>\
             </svg>",
            [0x6A, 0x1B, 0x9A],
        ),
        (
            "coincident-linear-endpoints",
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='60' viewBox='0 0 100 60'>\
               <defs><linearGradient id='g' x1='0.5' y1='0.5' x2='0.5' y2='0.5'>\
                 <stop offset='0%' stop-color='#d32f2f'/>\
                 <stop offset='100%' stop-color='#1565c0'/>\
               </linearGradient></defs>\
               <rect x='10' y='10' width='80' height='40' fill='url(#g)'/>\
             </svg>",
            [0x15, 0x65, 0xC0],
        ),
        (
            "zero-radius-radial",
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='60' viewBox='0 0 100 60'>\
               <defs><radialGradient id='g' cx='0.5' cy='0.5' r='0'>\
                 <stop offset='0%' stop-color='#d32f2f'/>\
                 <stop offset='100%' stop-color='#6a1b9a'/>\
               </radialGradient></defs>\
               <rect x='10' y='10' width='80' height='40' fill='url(#g)'/>\
             </svg>",
            [0x6A, 0x1B, 0x9A],
        ),
    ];

    for &(name, svg, expected_rgb) in solid_cases {
        let html = page_html(svg, 100, 60);
        let out = rendered(&html, &RenderOptions::default());
        assert!(out.warnings.is_empty(), "{name}: {:?}", out.warnings);
        assert_eq!(image_count(&out.pdf), 0, "{name}: stays vector");
        assert_eq!(out.svg_fallbacks.count, 0, "{name}: fallback count");
        let fills = page1_fill_colors(&out.pdf);
        let matched = fills
            .iter()
            .any(|c| c.iter().zip(expected_rgb).all(|(a, b)| a.abs_diff(b) <= 1));
        assert!(
            matched,
            "{name}: expected solid fallback fill {expected_rgb:?} in {fills:?}"
        );

        // One compact optional visual spot-check on coincident linear endpoints.
        if name == "coincident-linear-endpoints" {
            let px_out = rendered(
                &page_html(&force_pixel_route(svg), 100, 60),
                &RenderOptions::default(),
            );
            if let (Some(vec_img), Some(px_img)) = (
                rasterize_pdf_page1(&out.pdf, "degen-coincident-vec"),
                rasterize_pdf_page1(&px_out.pdf, "degen-coincident-px"),
            ) {
                assert_interior_samples_match(name, &vec_img, &px_img, &[(50.0, 30.0)], 3);
            }
        }
    }

    // Concentric equal-radii radial (`r == fr > 0`, `cx == fx`, `cy == fy`): emits a native
    // radial step shading centered at the shape center `(50, 30)`.
    {
        let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='60' viewBox='0 0 100 60'>\
               <defs><radialGradient id='g' cx='0.5' cy='0.5' r='0.4' fx='0.5' fy='0.5' fr='0.4'>\
                 <stop offset='0%' stop-color='#ef6c00'/>\
                 <stop offset='100%' stop-color='#283593'/>\
               </radialGradient></defs>\
               <rect x='10' y='10' width='80' height='40' fill='url(#g)'/>\
             </svg>";
        let out = rendered(&page_html(svg, 100, 60), &RenderOptions::default());
        assert!(
            out.warnings.is_empty(),
            "concentric-equal-radii-radial: {:?}",
            out.warnings
        );
        assert_eq!(image_count(&out.pdf), 0);
        assert_eq!(out.svg_fallbacks.count, 0);
        let calls = extract_page1_shadings(&out.pdf);
        assert_eq!(calls.len(), 1, "concentric-equal-radii-radial shading");
        assert_eq!(calls[0].shading_type, 3);
        assert_point_close(
            "concentric-equal-radii-radial center",
            calls[0].map_to_css(calls[0].coords[0], calls[0].coords[1]),
            (50.0, 30.0),
            0.05,
        );
    }

    // No-paint degenerate cases: `(name, svg, expect_no_warnings)`
    let blank_cases: &[(&str, &str, bool)] = &[
        (
            "obb-on-zero-width-and-height-shapes",
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='60' viewBox='0 0 100 60'>\
               <defs><linearGradient id='g'>\
                 <stop offset='0%' stop-color='#d32f2f'/>\
                 <stop offset='100%' stop-color='#1565c0'/>\
               </linearGradient></defs>\
               <rect x='10' y='20' width='80' height='0' fill='url(#g)'/>\
               <rect x='20' y='10' width='0' height='40' fill='url(#g)'/>\
               <path d='M 10 30 L 90 30' fill='url(#g)'/>\
               <path d='M 50 5 L 50 55' fill='url(#g)'/>\
             </svg>",
            true,
        ),
        (
            "zero-stop-gradient",
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='60' viewBox='0 0 100 60'>\
               <defs><linearGradient id='g'/></defs>\
               <rect x='10' y='10' width='80' height='40' fill='url(#g)'/>\
             </svg>",
            true,
        ),
    ];

    for &(name, svg, expect_no_warnings) in blank_cases {
        let html = page_html(svg, 100, 60);
        let out = rendered(&html, &RenderOptions::default());
        if expect_no_warnings {
            assert!(out.warnings.is_empty(), "{name}: {:?}", out.warnings);
        }
        assert_eq!(image_count(&out.pdf), 0, "{name}: stays vector");
        assert_eq!(out.svg_fallbacks.count, 0, "{name}: fallback count");
        assert_eq!(
            shading_operator_count(&out.pdf),
            0,
            "{name}: must not emit shading operator"
        );
        // Only the white page background (#ffffff) may be filled.
        let non_white: Vec<_> = page1_fill_colors(&out.pdf)
            .into_iter()
            .filter(|c| *c != [255, 255, 255])
            .collect();
        assert!(
            non_white.is_empty(),
            "{name}: expected no painted shape fill, got {non_white:?}"
        );
    }

    // Singular `gradientTransform='scale(0)'`: `usvg` ignores the invalid transform and falls
    // back to identity, emitting the unmodified axial shading across the rect `(10, 10) -> (90, 10)`.
    {
        let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='60' viewBox='0 0 100 60'>\
               <defs><linearGradient id='g' gradientTransform='scale(0)'>\
                 <stop offset='0%' stop-color='#d32f2f'/>\
                 <stop offset='100%' stop-color='#1565c0'/>\
               </linearGradient></defs>\
               <rect x='10' y='10' width='80' height='40' fill='url(#g)'/>\
             </svg>";
        let out = rendered(&page_html(svg, 100, 60), &RenderOptions::default());
        assert_eq!(image_count(&out.pdf), 0);
        assert_eq!(out.svg_fallbacks.count, 0);
        let calls = extract_page1_shadings(&out.pdf);
        assert_eq!(calls.len(), 1, "singular-gradient-transform shading");
        assert_eq!(calls[0].shading_type, 2);
        assert_point_close(
            "singular-gradient-transform start",
            calls[0].map_to_css(calls[0].coords[0], calls[0].coords[1]),
            (10.0, 10.0),
            0.05,
        );
        assert_point_close(
            "singular-gradient-transform end",
            calls[0].map_to_css(calls[0].coords[2], calls[0].coords[3]),
            (90.0, 10.0),
            0.05,
        );
    }
}

#[test]
fn css_gradients_emit_native_shadings_without_svg_fallback() {
    let html = "<!doctype html>\n\
        <html>\n\
        <head><style>\n\
        @page { size: 240px 220px; margin: 0; }\n\
        body { margin: 20px; }\n\
        .a { width: 120px; height: 60px; background: linear-gradient(90deg, #c0392b 0%, #27ae60 100%); }\n\
        .b { width: 140px; height: 80px; margin-top: 12px; background: radial-gradient(circle at 30% 40%, #ffc800, #8e44ad 70%); }\n\
        </style></head>\n\
        <body><div class=\"a\"></div><div class=\"b\"></div></body>\n\
        </html>\n";
    let out = rendered(html, &RenderOptions::default());
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    assert_eq!(out.svg_fallbacks.count, 0);
    assert_eq!(out.svg_fallbacks.pixels, 0);
    assert_eq!(image_count(&out.pdf), 0);
    assert!(
        shading_object_count(&out.pdf) >= 2,
        "expected both linear and radial CSS shading objects"
    );
    let calls = extract_page1_shadings(&out.pdf);
    let linear = calls
        .iter()
        .find(|c| c.shading_type == 2)
        .expect("CSS linear gradient shading");
    // CSS linear gradients extend 1 CSS px past each end so sharp edge stops stay in-domain.
    assert_point_close(
        "CSS linear start",
        linear.map_to_css(linear.coords[0], linear.coords[1]),
        (19.0, 50.0),
        0.5,
    );
    assert_point_close(
        "CSS linear end",
        linear.map_to_css(linear.coords[2], linear.coords[3]),
        (141.0, 50.0),
        0.5,
    );
    let radial = calls
        .iter()
        .find(|c| c.shading_type == 3)
        .expect("CSS radial gradient shading (ShadingType 3)");
    assert_point_close(
        "CSS radial center",
        radial.map_to_css(radial.coords[0], radial.coords[1]),
        (62.0, 124.0),
        0.5,
    );
}

#[test]
fn shape_outside_svg_gradient_matches_pixel_route_silhouette() {
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='220' height='140' viewBox='0 0 220 140'>\
        <defs>\
          <linearGradient id='g'>\
            <stop stop-color='#ff0020'/>\
            <stop offset='.42' stop-color='#10eb29'/>\
            <stop offset='1' stop-color='#1618ff'/>\
          </linearGradient>\
        </defs>\
        <circle cx='110' cy='70' r='62' fill='url(#g)'/>\
      </svg>";
    let words = vec!["word"; 42].join(" ");
    let make_html = |shape_css: &str| {
        format!(
            "<!doctype html>\
             <style>@page{{size:260px 190px;margin:0}}body{{margin:13px 15px}}</style>\
             <div style='float:left;width:110px;height:70px;{shape_css}background:#ffeecc'></div>\
             <p style='margin:0;font:12px/14px serif'>{words}</p>"
        )
    };
    let shaped_html = make_html("shape-outside:url(shape.svg);shape-image-threshold:.45;");
    let no_shape_html = make_html("");

    let mut vec_opts = RenderOptions::default();
    vec_opts
        .assets
        .files
        .insert("shape.svg".into(), svg.as_bytes().to_vec());
    let vec_out = rendered(&shaped_html, &vec_opts);
    assert!(vec_out.warnings.is_empty(), "{:?}", vec_out.warnings);
    assert_eq!(vec_out.svg_fallbacks.count, 0);
    assert_eq!(image_count(&vec_out.pdf), 0);

    let mut px_opts = RenderOptions::default();
    px_opts
        .assets
        .files
        .insert("shape.svg".into(), force_pixel_route(svg).into_bytes());
    let px_out = rendered(&shaped_html, &px_opts);
    assert!(px_out.warnings.is_empty(), "{:?}", px_out.warnings);

    let none_out = rendered(&no_shape_html, &RenderOptions::default());
    assert!(none_out.warnings.is_empty(), "{:?}", none_out.warnings);

    let vec_pos = page1_text_positions(&vec_out.pdf);
    let px_pos = page1_text_positions(&px_out.pdf);
    let none_pos = page1_text_positions(&none_out.pdf);
    assert!(!vec_pos.is_empty(), "expected wrapped text runs");
    assert_eq!(
        vec_pos.len(),
        px_pos.len(),
        "vector and pixel shape-outside must produce identical line/run counts"
    );
    for (i, (&vp, &pp)) in vec_pos.iter().zip(px_pos.iter()).enumerate() {
        assert_point_close(&format!("shape-outside run[{i}]"), vp, pp, 0.25);
    }

    // With the circular silhouette, the first wrapped line starts strictly left of the
    // rectangular no-shape float box (15px margin + 110px float = 125px).
    assert!(
        vec_pos[0].0 < none_pos[0].0 - 10.0,
        "circular shape-outside must wrap first line left of rectangular float: shaped={:?}, no_shape={:?}",
        vec_pos[0],
        none_pos[0]
    );

    // Strict svg_vector_only mode must wrap identically without warning.
    let mut strict_opts = vec_opts.clone();
    strict_opts.svg_vector_only = true;
    let strict_out = rendered(&shaped_html, &strict_opts);
    assert!(strict_out.warnings.is_empty(), "{:?}", strict_out.warnings);
    let strict_pos = page1_text_positions(&strict_out.pdf);
    assert_eq!(strict_pos.len(), vec_pos.len());
    for (i, (&sp, &vp)) in strict_pos.iter().zip(vec_pos.iter()).enumerate() {
        assert_point_close(&format!("strict shape-outside run[{i}]"), sp, vp, 0.25);
    }

    // When the same SVG is also painted on the page via <img>, the image still takes the
    // native shading route (0 fallback images) while the float still wraps around the circle.
    let both_html = format!(
        "<!doctype html>\
         <style>@page{{size:260px 260px;margin:0}}body{{margin:13px 15px}}</style>\
         <div style='float:left;width:110px;height:70px;shape-outside:url(shape.svg);\
                     shape-image-threshold:.45;background:#ffeecc'></div>\
         <p style='margin:0;font:12px/14px serif'>{words}</p>\
         <img src='shape.svg' width='110' height='70' style='clear:both;display:block'>"
    );
    let both_out = rendered(&both_html, &vec_opts);
    assert!(both_out.warnings.is_empty(), "{:?}", both_out.warnings);
    assert_eq!(both_out.svg_fallbacks.count, 0);
    assert_eq!(image_count(&both_out.pdf), 0);
    assert!(shading_object_count(&both_out.pdf) >= 1);
    let both_pos = page1_text_positions(&both_out.pdf);
    assert!(
        both_pos[0].0 < none_pos[0].0 - 10.0,
        "combined shape-outside + <img> must keep circular silhouette wrap: got {:?} vs no_shape {:?}",
        both_pos[0],
        none_pos[0]
    );
}

#[test]
fn out_of_range_gradient_transform_falls_back_to_pixels_without_warning() {
    // `(name, svg, expect_no_warnings)`: when raw `gradientTransform` entries stay within
    // `MAX_COORDINATE` (e.g. `2e13`) and only the resolved bounding-box composition exceeds
    // it, normal mode must take the pixel route with zero warnings. When a raw attribute
    // entry itself exceeds `MAX_COORDINATE` (`2e15`), `loss.rs` already emits the pre-existing
    // coordinate warning, and the SVG must still take the pixel route rather than leaving
    // the shape unpainted.
    let cases: &[(&str, &str, bool)] = &[
        (
            "obb-shear-exceeds-drawable-range",
            "<svg xmlns='http://www.w3.org/2000/svg' width='220' height='140' viewBox='0 0 220 140'>\
               <defs>\
                 <linearGradient id='g' gradientTransform='matrix(1 0 20000000000000 1 0 0)'>\
                   <stop stop-color='#ff0020'/>\
                   <stop offset='1' stop-color='#1618ff'/>\
                 </linearGradient>\
               </defs>\
               <rect x='15' y='14' width='181' height='96' fill='url(#g)'/>\
             </svg>",
            true,
        ),
        (
            "userspace-shear-exceeds-drawable-range",
            "<svg xmlns='http://www.w3.org/2000/svg' width='220' height='140' viewBox='0 0 220 140'>\
               <defs>\
                 <linearGradient id='g' gradientUnits='userSpaceOnUse' x1='0' y1='0' x2='200' y2='0' \
                                 gradientTransform='matrix(1 0 2000000000000000 1 0 0)'>\
                   <stop stop-color='#ff0020'/>\
                   <stop offset='1' stop-color='#1618ff'/>\
                 </linearGradient>\
               </defs>\
               <rect x='15' y='14' width='181' height='96' fill='url(#g)'/>\
             </svg>",
            false,
        ),
        (
            "radial-shear-exceeds-drawable-range",
            "<svg xmlns='http://www.w3.org/2000/svg' width='220' height='140' viewBox='0 0 220 140'>\
               <defs>\
                 <radialGradient id='g' gradientTransform='matrix(1 0 20000000000000 1 0 0)'>\
                   <stop stop-color='#ff0020'/>\
                   <stop offset='1' stop-color='#1618ff'/>\
                 </radialGradient>\
               </defs>\
               <rect x='15' y='14' width='181' height='96' fill='url(#g)'/>\
             </svg>",
            true,
        ),
    ];

    for &(name, svg, expect_no_warnings) in cases {
        let html = page_html(svg, 220, 140);
        let out = rendered(&html, &RenderOptions::default());
        if expect_no_warnings {
            assert!(
                out.warnings.is_empty(),
                "{name}: normal mode should fall back without warning, got {:?}",
                out.warnings
            );
        }
        assert_eq!(
            out.svg_fallbacks.count, 1,
            "{name}: non-drawable gradient transform must take the pixel route"
        );
        assert!(
            image_count(&out.pdf) >= 1,
            "{name}: expected rasterised image in PDF"
        );
        assert_eq!(
            shading_object_count(&out.pdf),
            0,
            "{name}: must not emit partial shading"
        );

        let strict = RenderOptions {
            svg_vector_only: true,
            ..Default::default()
        };
        let strict_out = rendered(&html, &strict);
        assert_eq!(strict_out.svg_fallbacks.count, 0, "{name}: strict count");
        assert!(
            strict_out
                .warnings
                .iter()
                .any(|w| w.contains("svg_vector_only") && w.contains("gradient")),
            "{name}: expected svg_vector_only gradient warning, got {:?}",
            strict_out.warnings
        );
    }
}

/// A PDF shading invocation extracted directly from page 1's content stream and `/Shading`
/// dictionary, without invoking any external renderer.
struct PdfShadingCall {
    shading_type: i64,
    coords: Vec<f64>,
    ctm: [f64; 6],
    page_height_pt: f64,
    /// The `(ca, BM)` of each graphics state set with `gs` on the way to the call, outermost
    /// first, including those set before drawing an enclosing Form XObject.
    states: Vec<(f64, Vec<u8>)>,
    /// The colour at the start and at the end of the shading's function (`C0` of its first
    /// segment and `C1` of its last).
    end_colors: (Vec<f64>, Vec<f64>),
}

impl PdfShadingCall {
    /// Maps a point `(x, y)` in shading coordinates through the active PDF CTM into CSS page
    /// pixels `(x_css, y_css)` (origin top-left, 96 dpi).
    fn map_to_css(&self, x: f64, y: f64) -> (f64, f64) {
        let [a, b, c, d, e, f] = self.ctm;
        let x_pt = a * x + c * y + e;
        let y_pt = b * x + d * y + f;
        (x_pt / 0.75, (self.page_height_pt - y_pt) / 0.75)
    }
}

fn obj_f64(obj: &lopdf::Object) -> f64 {
    match obj {
        lopdf::Object::Real(v) => f64::from(*v),
        lopdf::Object::Integer(v) => *v as f64,
        other => panic!("expected PDF number, got {other:?}"),
    }
}

fn mul_mat64(m: [f64; 6], n: [f64; 6]) -> [f64; 6] {
    [
        m[0] * n[0] + m[2] * n[1],
        m[1] * n[0] + m[3] * n[1],
        m[0] * n[2] + m[2] * n[3],
        m[1] * n[2] + m[3] * n[3],
        m[0] * n[4] + m[2] * n[5] + m[4],
        m[1] * n[4] + m[3] * n[5] + m[5],
    ]
}

fn apply_mat64(m: [f64; 6], (x, y): (f64, f64)) -> (f64, f64) {
    (m[0] * x + m[2] * y + m[4], m[1] * x + m[3] * y + m[5])
}

fn resolve_dict<'a>(doc: &'a lopdf::Document, obj: &'a lopdf::Object) -> &'a lopdf::Dictionary {
    match obj {
        lopdf::Object::Reference(id) => {
            doc.get_object(*id).expect("dict ref").as_dict().expect("d")
        }
        lopdf::Object::Dictionary(d) => d,
        other => panic!("unexpected dict object: {other:?}"),
    }
}

fn walk_shading_stream(
    doc: &lopdf::Document,
    bytes: &[u8],
    res_dict: &lopdf::Dictionary,
    initial_ctm: [f64; 6],
    initial_states: Vec<(f64, Vec<u8>)>,
    page_height_pt: f64,
    calls: &mut Vec<PdfShadingCall>,
) {
    let shadings_dict = res_dict.get(b"Shading").ok().map(|o| resolve_dict(doc, o));
    let xobjects_dict = res_dict.get(b"XObject").ok().map(|o| resolve_dict(doc, o));
    let states_dict = res_dict
        .get(b"ExtGState")
        .ok()
        .map(|o| resolve_dict(doc, o));
    let mut state_stack: Vec<Vec<(f64, Vec<u8>)>> = vec![initial_states];

    let ops = lopdf::content::Content::decode(bytes)
        .expect("decode content stream")
        .operations;
    let mut stack: Vec<[f64; 6]> = vec![initial_ctm];
    for op in ops {
        match op.operator.as_str() {
            "q" => {
                let top = *stack.last().expect("non-empty CTM stack");
                stack.push(top);
                let states = state_stack.last().expect("non-empty state stack").clone();
                state_stack.push(states);
            }
            "Q" => {
                assert!(stack.len() > 1, "unbalanced Q in PDF content stream");
                stack.pop();
                state_stack.pop();
            }
            "gs" => {
                let name = op.operands[0].as_name().expect("graphics state name");
                let state = resolve_dict(
                    doc,
                    states_dict
                        .expect("ExtGState resources")
                        .get(name)
                        .expect("graphics state entry"),
                );
                let alpha = state.get(b"ca").map(obj_f64).unwrap_or(1.0);
                let blend = state
                    .get(b"BM")
                    .and_then(|b| b.as_name())
                    .map(<[u8]>::to_vec)
                    .unwrap_or_else(|_| b"Normal".to_vec());
                state_stack
                    .last_mut()
                    .expect("non-empty state stack")
                    .push((alpha, blend));
            }
            "cm" => {
                assert_eq!(op.operands.len(), 6, "cm expects 6 operands");
                let m = [
                    obj_f64(&op.operands[0]),
                    obj_f64(&op.operands[1]),
                    obj_f64(&op.operands[2]),
                    obj_f64(&op.operands[3]),
                    obj_f64(&op.operands[4]),
                    obj_f64(&op.operands[5]),
                ];
                let top = stack.last_mut().expect("non-empty CTM stack");
                *top = mul_mat64(*top, m);
            }
            "sh" => {
                let name = op.operands[0].as_name().expect("shading name");
                let sh_ref = shadings_dict
                    .expect("Shading resources")
                    .get(name)
                    .expect("shading resource entry")
                    .as_reference()
                    .expect("shading ref");
                let sh_dict = doc
                    .get_object(sh_ref)
                    .expect("shading object")
                    .as_dict()
                    .expect("shading dict");
                let shading_type = sh_dict
                    .get(b"ShadingType")
                    .expect("ShadingType")
                    .as_i64()
                    .expect("ShadingType int");
                let coords: Vec<f64> = sh_dict
                    .get(b"Coords")
                    .expect("Coords")
                    .as_array()
                    .expect("Coords array")
                    .iter()
                    .map(obj_f64)
                    .collect();
                let end_colors = shading_end_colors(doc, sh_dict);
                calls.push(PdfShadingCall {
                    end_colors,
                    shading_type,
                    coords,
                    ctm: *stack.last().expect("non-empty CTM stack"),
                    page_height_pt,
                    states: state_stack.last().expect("non-empty state stack").clone(),
                });
            }
            "Do" => {
                let name = op.operands[0].as_name().expect("xobject name");
                let Some(xobjs) = xobjects_dict else {
                    continue;
                };
                let Ok(obj_ref) = xobjs.get(name).and_then(|o| o.as_reference()) else {
                    continue;
                };
                let Ok(stream) = doc.get_object(obj_ref).and_then(|o| o.as_stream()) else {
                    continue;
                };
                let is_form = stream
                    .dict
                    .get(b"Subtype")
                    .and_then(|s| s.as_name())
                    .is_ok_and(|n| n == b"Form");
                if !is_form {
                    continue;
                }
                let form_mat = stream
                    .dict
                    .get(b"Matrix")
                    .ok()
                    .and_then(|m| m.as_array().ok())
                    .filter(|a| a.len() == 6)
                    .map(|a| {
                        [
                            obj_f64(&a[0]),
                            obj_f64(&a[1]),
                            obj_f64(&a[2]),
                            obj_f64(&a[3]),
                            obj_f64(&a[4]),
                            obj_f64(&a[5]),
                        ]
                    })
                    .unwrap_or([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
                let form_ctm = mul_mat64(*stack.last().expect("non-empty CTM stack"), form_mat);
                let form_res = stream
                    .dict
                    .get(b"Resources")
                    .ok()
                    .map(|o| resolve_dict(doc, o))
                    .unwrap_or(res_dict);
                let form_bytes = stream
                    .decompressed_content()
                    .unwrap_or_else(|_| stream.content.clone());
                let states = state_stack.last().expect("non-empty state stack").clone();
                walk_shading_stream(
                    doc,
                    &form_bytes,
                    form_res,
                    form_ctm,
                    states,
                    page_height_pt,
                    calls,
                );
            }
            _ => {}
        }
    }
}

/// `C0` of the first and `C1` of the last exponential segment of a shading's `/Function`
/// (type 2, or type 3 stitching type 2 segments).
fn shading_end_colors(doc: &lopdf::Document, sh_dict: &lopdf::Dictionary) -> (Vec<f64>, Vec<f64>) {
    let resolve = |obj: &lopdf::Object| -> lopdf::Dictionary {
        match obj {
            lopdf::Object::Reference(id) => {
                let o = doc.get_object(*id).expect("function ref");
                o.as_dict()
                    .cloned()
                    .or_else(|_| o.as_stream().map(|s| s.dict.clone()))
                    .expect("function dict")
            }
            lopdf::Object::Dictionary(d) => d.clone(),
            other => panic!("unexpected function object: {other:?}"),
        }
    };
    let colors = |d: &lopdf::Dictionary, key: &[u8]| -> Vec<f64> {
        d.get(key)
            .expect("function color")
            .as_array()
            .expect("color array")
            .iter()
            .map(obj_f64)
            .collect()
    };
    let function = resolve(sh_dict.get(b"Function").expect("shading function"));
    match function
        .get(b"FunctionType")
        .and_then(|t| t.as_i64())
        .expect("FunctionType")
    {
        2 => (colors(&function, b"C0"), colors(&function, b"C1")),
        3 => {
            let parts = function
                .get(b"Functions")
                .expect("stitched functions")
                .as_array()
                .expect("functions array");
            let first = resolve(parts.first().expect("first segment"));
            let last = resolve(parts.last().expect("last segment"));
            (colors(&first, b"C0"), colors(&last, b"C1"))
        }
        other => panic!("unexpected FunctionType {other}"),
    }
}

fn extract_page1_shadings(pdf: &[u8]) -> Vec<PdfShadingCall> {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    let page_id = *doc.get_pages().get(&1).expect("page 1");
    let page_dict = doc
        .get_object(page_id)
        .expect("page object")
        .as_dict()
        .expect("page dict");
    let media_box = page_dict
        .get(b"MediaBox")
        .expect("MediaBox")
        .as_array()
        .expect("MediaBox array");
    let page_height_pt = obj_f64(&media_box[3]) - obj_f64(&media_box[1]);
    let res_dict = resolve_dict(&doc, page_dict.get(b"Resources").expect("Resources"));
    let content = doc.get_page_content(page_id);
    let mut calls = Vec::new();
    walk_shading_stream(
        &doc,
        &content,
        res_dict,
        [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
        Vec::new(),
        page_height_pt,
        &mut calls,
    );
    calls
}

fn assert_point_close(label: &str, got: (f64, f64), expected: (f64, f64), tol: f64) {
    let dx = (got.0 - expected.0).abs();
    let dy = (got.1 - expected.1).abs();
    assert!(
        dx <= tol && dy <= tol,
        "{label}: got ({:.4}, {:.4}), expected ({:.4}, {:.4}), tol={tol}",
        got.0,
        got.1,
        expected.0,
        expected.1
    );
}

#[test]
fn pdf_shading_geometry_matches_svg_math_without_external_renderer() {
    let tol = 0.02;

    // 1. objectBoundingBox on a non-square shape.
    {
        let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='120' viewBox='0 0 200 120'>\
            <defs><linearGradient id='g' x1='0' y1='0' x2='1' y2='1'>\
              <stop offset='0' stop-color='#ff0000'/><stop offset='1' stop-color='#0000ff'/>\
            </linearGradient></defs>\
            <rect x='10' y='20' width='180' height='45' fill='url(#g)'/>\
          </svg>";
        let out = rendered(&page_html(svg, 200, 120), &RenderOptions::default());
        let calls = extract_page1_shadings(&out.pdf);
        assert_eq!(calls.len(), 1);
        let call = &calls[0];
        assert_eq!(call.shading_type, 2);
        assert_point_close(
            "nonsquare-obb start",
            call.map_to_css(call.coords[0], call.coords[1]),
            (10.0, 20.0),
            tol,
        );
        assert_point_close(
            "nonsquare-obb end",
            call.map_to_css(call.coords[2], call.coords[3]),
            (190.0, 65.0),
            tol,
        );
        // Check off-axis basis vector to confirm non-square stretch in the CTM.
        assert_point_close(
            "nonsquare-obb basis (1,0)",
            call.map_to_css(1.0, 0.0),
            (190.0, 20.0),
            tol,
        );
        assert_point_close(
            "nonsquare-obb basis (0,1)",
            call.map_to_css(0.0, 1.0),
            (10.0, 65.0),
            tol,
        );
    }

    // 2. objectBoundingBox on a rotated shape.
    {
        let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='120' viewBox='0 0 200 120'>\
            <defs><linearGradient id='g' x1='0' y1='0' x2='1' y2='0'>\
              <stop offset='0' stop-color='#ff0000'/><stop offset='1' stop-color='#0000ff'/>\
            </linearGradient></defs>\
            <rect x='20' y='15' width='120' height='50' transform='translate(80 40) rotate(30)' fill='url(#g)'/>\
          </svg>";
        let out = rendered(&page_html(svg, 200, 120), &RenderOptions::default());
        let calls = extract_page1_shadings(&out.pdf);
        assert_eq!(calls.len(), 1);
        let call = &calls[0];
        assert_eq!(call.shading_type, 2);
        let (s, c) = 30.0_f64.to_radians().sin_cos();
        let shape_tx = [c, s, -s, c, 80.0, 40.0];
        assert_point_close(
            "rotated-shape-obb start",
            call.map_to_css(call.coords[0], call.coords[1]),
            apply_mat64(shape_tx, (20.0, 15.0)),
            tol,
        );
        assert_point_close(
            "rotated-shape-obb end",
            call.map_to_css(call.coords[2], call.coords[3]),
            apply_mat64(shape_tx, (140.0, 15.0)),
            tol,
        );
        assert_point_close(
            "rotated-shape-obb cross",
            call.map_to_css(0.0, 1.0),
            apply_mat64(shape_tx, (20.0, 65.0)),
            tol,
        );
    }

    // 3. userSpaceOnUse under a group transform (translate + rotate + non-uniform scale).
    {
        let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='120' viewBox='0 0 200 120'>\
            <defs><linearGradient id='g' gradientUnits='userSpaceOnUse' x1='10' y1='5' x2='90' y2='45'>\
              <stop offset='0' stop-color='#2ca02c'/><stop offset='1' stop-color='#ff7f0e'/>\
            </linearGradient></defs>\
            <g transform='translate(50 25) rotate(20) scale(1.2 0.8)'>\
              <rect x='0' y='0' width='100' height='60' fill='url(#g)'/>\
            </g>\
          </svg>";
        let out = rendered(&page_html(svg, 200, 120), &RenderOptions::default());
        let calls = extract_page1_shadings(&out.pdf);
        assert_eq!(calls.len(), 1);
        let call = &calls[0];
        assert_eq!(call.shading_type, 2);
        let (s, c) = 20.0_f64.to_radians().sin_cos();
        let group_tx = mul_mat64([c, s, -s, c, 50.0, 25.0], [1.2, 0.0, 0.0, 0.8, 0.0, 0.0]);
        assert_point_close(
            "userspace-group start",
            call.map_to_css(call.coords[0], call.coords[1]),
            apply_mat64(group_tx, (10.0, 5.0)),
            tol,
        );
        assert_point_close(
            "userspace-group end",
            call.map_to_css(call.coords[2], call.coords[3]),
            apply_mat64(group_tx, (90.0, 45.0)),
            tol,
        );
        assert_point_close(
            "userspace-group off-axis",
            call.map_to_css(10.0, 45.0),
            apply_mat64(group_tx, (10.0, 45.0)),
            tol,
        );
    }

    // 4. gradientTransform with rotation around (0.5, 0.5) on a non-square OBB rect.
    {
        let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='120' viewBox='0 0 200 120'>\
            <defs><linearGradient id='g' x1='0' y1='0' x2='1' y2='0' gradientTransform='rotate(45 0.5 0.5)'>\
              <stop offset='0' stop-color='#e74c3c'/><stop offset='1' stop-color='#2ecc71'/>\
            </linearGradient></defs>\
            <rect x='15' y='10' width='170' height='70' fill='url(#g)'/>\
          </svg>";
        let out = rendered(&page_html(svg, 200, 120), &RenderOptions::default());
        let calls = extract_page1_shadings(&out.pdf);
        assert_eq!(calls.len(), 1);
        let call = &calls[0];
        assert_eq!(call.shading_type, 2);
        let (s, c) = 45.0_f64.to_radians().sin_cos();
        let rot = mul_mat64(
            mul_mat64([1.0, 0.0, 0.0, 1.0, 0.5, 0.5], [c, s, -s, c, 0.0, 0.0]),
            [1.0, 0.0, 0.0, 1.0, -0.5, -0.5],
        );
        let obb = [170.0, 0.0, 0.0, 70.0, 15.0, 10.0];
        let full = mul_mat64(obb, rot);
        assert_point_close(
            "rotated-gt start",
            call.map_to_css(call.coords[0], call.coords[1]),
            apply_mat64(full, (0.0, 0.0)),
            tol,
        );
        assert_point_close(
            "rotated-gt end",
            call.map_to_css(call.coords[2], call.coords[3]),
            apply_mat64(full, (1.0, 0.0)),
            tol,
        );
        assert_point_close(
            "rotated-gt cross",
            call.map_to_css(0.0, 1.0),
            apply_mat64(full, (0.0, 1.0)),
            tol,
        );
    }

    // 5. Radial gradient with off-centre focal point (fx, fy) and start radius fr on a non-square rect.
    {
        let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='120' viewBox='0 0 200 120'>\
            <defs><radialGradient id='g' cx='0.5' cy='0.5' r='0.5' fx='0.25' fy='0.3' fr='0.1'>\
              <stop offset='0' stop-color='#fff59d'/><stop offset='1' stop-color='#1a237e'/>\
            </radialGradient></defs>\
            <rect x='20' y='10' width='160' height='80' fill='url(#g)'/>\
          </svg>";
        let out = rendered(&page_html(svg, 200, 120), &RenderOptions::default());
        let calls = extract_page1_shadings(&out.pdf);
        assert_eq!(calls.len(), 1);
        let call = &calls[0];
        assert_eq!(call.shading_type, 3);
        let (x0, y0, r0, x1, y1, r1) = (
            call.coords[0],
            call.coords[1],
            call.coords[2],
            call.coords[3],
            call.coords[4],
            call.coords[5],
        );
        assert_point_close(
            "radial-focal start center",
            call.map_to_css(x0, y0),
            (60.0, 34.0),
            tol,
        );
        assert_point_close(
            "radial-focal start +rx",
            call.map_to_css(x0 + r0, y0),
            (76.0, 34.0),
            tol,
        );
        assert_point_close(
            "radial-focal start +ry",
            call.map_to_css(x0, y0 + r0),
            (60.0, 42.0),
            tol,
        );
        assert_point_close(
            "radial-focal end center",
            call.map_to_css(x1, y1),
            (100.0, 50.0),
            tol,
        );
        assert_point_close(
            "radial-focal end +rx",
            call.map_to_css(x1 + r1, y1),
            (180.0, 50.0),
            tol,
        );
        assert_point_close(
            "radial-focal end +ry",
            call.map_to_css(x1, y1 + r1),
            (100.0, 90.0),
            tol,
        );
    }
}
