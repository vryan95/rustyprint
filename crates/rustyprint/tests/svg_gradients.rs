//! Native PDF shadings for opaque SVG linear and radial gradient fills (S8),
//! pixel-route preservation for excluded cases, degenerate gradient rules,
//! shading object sharing, and CSS gradient byte-identity.

mod common;

use std::collections::HashSet;
use std::io::Cursor;
use std::process::Command;

use common::image_count;
use rustyprint::{Output, RenderOptions, render};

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
/// the pixel route's 4x scale 1:1 with no image-resampling blur) when `pdftoppm` is installed.
fn rasterize_pdf_page1(pdf: &[u8], tag: &str) -> Option<image::RgbImage> {
    let dir =
        std::env::temp_dir().join(format!("rustyprint-svg-grad-{}-{tag}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let pdf_path = dir.join("doc.pdf");
    let prefix = dir.join("page");
    std::fs::write(&pdf_path, pdf).expect("write temp pdf");
    let status = Command::new("pdftoppm")
        .args(["-png", "-r", "384", "-f", "1", "-l", "1"])
        .arg(&pdf_path)
        .arg(&prefix)
        .status();
    let png_path = dir.join("page-1.png");
    let img = match status {
        Ok(s) if s.success() && png_path.exists() => {
            let bytes = std::fs::read(&png_path).expect("read png");
            let decoded = image::ImageReader::new(Cursor::new(bytes))
                .with_guessed_format()
                .expect("format")
                .decode()
                .expect("decode png")
                .to_rgb8();
            Some(decoded)
        }
        _ => None,
    };
    let _ = std::fs::remove_dir_all(&dir);
    img
}

/// Pixel-comparison summary between two RGB images of the same size.
struct DiffStats {
    mean_abs: f64,
    outlier_fraction: f64,
    interior_outlier_fraction: f64,
}

/// Computes mean absolute channel difference (0..=255), fraction of pixels where any channel
/// differs by more than `channel_threshold`, and fraction of interior pixels whose channel
/// difference still exceeds `channel_threshold` across a 5x5 (2-pixel) neighborhood
/// (separating 1-2px stroke/text/clip edge anti-aliasing from true gradient color/geometry error).
fn compare_rgb(a: &image::RgbImage, b: &image::RgbImage, channel_threshold: u8) -> DiffStats {
    assert_eq!(a.dimensions(), b.dimensions(), "raster dimensions match");
    let (w, h) = a.dimensions();
    let total_pixels = u64::from(w) * u64::from(h);
    let mut sum_abs = 0u64;
    let mut outliers = 0u64;
    let mut interior_outliers = 0u64;
    for y in 0..h {
        for x in 0..w {
            let pa = a.get_pixel(x, y);
            let pb = b.get_pixel(x, y);
            let dr = pa[0].abs_diff(pb[0]);
            let dg = pa[1].abs_diff(pb[1]);
            let db = pa[2].abs_diff(pb[2]);
            sum_abs += u64::from(dr) + u64::from(dg) + u64::from(db);
            if dr.max(dg).max(db) > channel_threshold {
                outliers += 1;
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
                            if best <= channel_threshold {
                                break 'nbr;
                            }
                        }
                    }
                }
                if best > channel_threshold {
                    interior_outliers += 1;
                }
            }
        }
    }
    DiffStats {
        mean_abs: sum_abs as f64 / (total_pixels * 3) as f64,
        outlier_fraction: outliers as f64 / total_pixels as f64,
        interior_outlier_fraction: interior_outliers as f64 / total_pixels as f64,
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
/// zero warnings, real searchable text `label`), and matches the pixel-route rendering under
/// `pdftoppm` within tight tolerances (mean absolute channel diff <= 2.5/255, <= 3.5% raw
/// pixels and <= 0.5% interior pixels exceeding 14/255 channel diff).
fn assert_native_gradient_case(name: &str, svg: &str, label: &str, page_w: u32, page_h: u32) {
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

    // Compare rendered pixels against the exact same SVG drawn through the pixel route.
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
        let stats = compare_rgb(&vec_img, &px_img, 14);
        assert!(
            stats.mean_abs <= 2.5
                && stats.outlier_fraction <= 0.035
                && stats.interior_outlier_fraction <= 0.005,
            "{name}: pixel mismatch vs pixel route: mean_abs={:.3}, outlier_frac={:.4}, interior_frac={:.4}",
            stats.mean_abs,
            stats.outlier_fraction,
            stats.interior_outlier_fraction
        );
    }
}

#[test]
fn native_linear_and_radial_gradient_geometry_and_text_match_pixel_route() {
    let cases: &[(&str, &str, &str)] = &[
        (
            "linear-obb",
            "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='120' viewBox='0 0 200 120'>\
               <defs><linearGradient id='g' x1='0%' y1='0%' x2='100%' y2='100%'>\
                 <stop offset='0%' stop-color='#d62728'/>\
                 <stop offset='100%' stop-color='#1f77b4'/>\
               </linearGradient></defs>\
               <rect x='10' y='10' width='180' height='70' fill='url(#g)'/>\
               <text x='10' y='105' font-size='12' fill='#111111'>LinearOBB</text>\
             </svg>",
            "LinearOBB",
        ),
        (
            "linear-userspace",
            "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='120' viewBox='0 0 200 120'>\
               <defs><linearGradient id='g' gradientUnits='userSpaceOnUse' x1='20' y1='10' x2='170' y2='75'>\
                 <stop offset='0' stop-color='#2ca02c'/>\
                 <stop offset='1' stop-color='#ff7f0e'/>\
               </linearGradient></defs>\
               <rect x='10' y='10' width='180' height='70' fill='url(#g)'/>\
               <text x='10' y='105' font-size='12' fill='#111111'>LinearUser</text>\
             </svg>",
            "LinearUser",
        ),
        (
            "radial-obb",
            "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='120' viewBox='0 0 200 120'>\
               <defs><radialGradient id='g' cx='50%' cy='50%' r='50%'>\
                 <stop offset='0%' stop-color='#ffd700'/>\
                 <stop offset='100%' stop-color='#4b0082'/>\
               </radialGradient></defs>\
               <rect x='10' y='10' width='180' height='70' fill='url(#g)'/>\
               <text x='10' y='105' font-size='12' fill='#111111'>RadialOBB</text>\
             </svg>",
            "RadialOBB",
        ),
        (
            "radial-userspace",
            "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='120' viewBox='0 0 200 120'>\
               <defs><radialGradient id='g' gradientUnits='userSpaceOnUse' cx='90' cy='45' r='60'>\
                 <stop offset='0' stop-color='#00bfff'/>\
                 <stop offset='1' stop-color='#8b0000'/>\
               </radialGradient></defs>\
               <ellipse cx='100' cy='45' rx='85' ry='35' fill='url(#g)'/>\
               <text x='10' y='105' font-size='12' fill='#111111'>RadialUser</text>\
             </svg>",
            "RadialUser",
        ),
        (
            "rotated-gradient-transform",
            "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='120' viewBox='0 0 200 120'>\
               <defs><linearGradient id='g' gradientTransform='rotate(45 0.5 0.5)'>\
                 <stop offset='0%' stop-color='#e74c3c'/>\
                 <stop offset='50%' stop-color='#f1c40f'/>\
                 <stop offset='100%' stop-color='#2ecc71'/>\
               </linearGradient></defs>\
               <rect x='15' y='10' width='170' height='70' fill='url(#g)'/>\
               <text x='10' y='105' font-size='12' fill='#111111'>RotatedGT</text>\
             </svg>",
            "RotatedGT",
        ),
        (
            "skewed-gradient-transform",
            "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='120' viewBox='0 0 200 120'>\
               <defs><linearGradient id='g' gradientUnits='userSpaceOnUse' x1='0' y1='0' x2='100' y2='0' gradientTransform='translate(40 10) skewX(25) skewY(-15)'>\
                 <stop offset='0%' stop-color='#1abc9c'/>\
                 <stop offset='100%' stop-color='#9b59b6'/>\
               </linearGradient></defs>\
               <rect x='15' y='10' width='170' height='70' fill='url(#g)'/>\
               <text x='10' y='105' font-size='12' fill='#111111'>SkewedGT</text>\
             </svg>",
            "SkewedGT",
        ),
        (
            "nonsquare-bbox-radial",
            "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='120' viewBox='0 0 200 120'>\
               <defs><radialGradient id='g' cx='0.5' cy='0.5' r='0.5' gradientTransform='rotate(20 0.5 0.5)'>\
                 <stop offset='0%' stop-color='#ffffff'/>\
                 <stop offset='50%' stop-color='#e67e22'/>\
                 <stop offset='100%' stop-color='#2c3e50'/>\
               </radialGradient></defs>\
               <rect x='10' y='20' width='180' height='45' fill='url(#g)'/>\
               <text x='10' y='105' font-size='12' fill='#111111'>NonSquareBBox</text>\
             </svg>",
            "NonSquareBBox",
        ),
        (
            "offcenter-focal-and-fr",
            "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='120' viewBox='0 0 200 120'>\
               <defs><radialGradient id='g' cx='0.5' cy='0.5' r='0.5' fx='0.25' fy='0.3' fr='0.08'>\
                 <stop offset='0%' stop-color='#fff59d'/>\
                 <stop offset='60%' stop-color='#ef5350'/>\
                 <stop offset='100%' stop-color='#1a237e'/>\
               </radialGradient></defs>\
               <circle cx='100' cy='45' r='38' fill='url(#g)'/>\
               <text x='10' y='105' font-size='12' fill='#111111'>FocalPoint</text>\
             </svg>",
            "FocalPoint",
        ),
        (
            "href-inherited",
            "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='120' viewBox='0 0 200 120'>\
               <defs>\
                 <linearGradient id='base'>\
                   <stop offset='0%' stop-color='#0d47a1'/>\
                   <stop offset='50%' stop-color='#42a5f5'/>\
                   <stop offset='100%' stop-color='#e3f2fd'/>\
                 </linearGradient>\
                 <linearGradient id='child' href='#base' x1='0' y1='1' x2='1' y2='0'/>\
               </defs>\
               <rect x='15' y='10' width='170' height='70' fill='url(#child)'/>\
               <text x='10' y='105' font-size='12' fill='#111111'>HrefInherited</text>\
             </svg>",
            "HrefInherited",
        ),
        (
            "multistop-inset-offsets",
            "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='120' viewBox='0 0 200 120'>\
               <defs><linearGradient id='g'>\
                 <stop offset='20%' stop-color='#c0392b'/>\
                 <stop offset='45%' stop-color='#f39c12'/>\
                 <stop offset='65%' stop-color='#27ae60'/>\
                 <stop offset='85%' stop-color='#2980b9'/>\
               </linearGradient></defs>\
               <rect x='10' y='10' width='180' height='70' fill='url(#g)'/>\
               <text x='10' y='105' font-size='12' fill='#111111'>MultiStop</text>\
             </svg>",
            "MultiStop",
        ),
        (
            "hard-edge-stops",
            "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='120' viewBox='0 0 200 120'>\
               <defs><linearGradient id='g'>\
                 <stop offset='0%' stop-color='#1e88e5'/>\
                 <stop offset='50%' stop-color='#1e88e5'/>\
                 <stop offset='50%' stop-color='#d81b60'/>\
                 <stop offset='100%' stop-color='#fdd835'/>\
               </linearGradient></defs>\
               <rect x='10' y='10' width='180' height='70' fill='url(#g)'/>\
               <text x='10' y='105' font-size='12' fill='#111111'>HardEdge</text>\
             </svg>",
            "HardEdge",
        ),
        (
            "fill-opacity-and-group-transform",
            "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='120' viewBox='0 0 400 240'>\
               <defs><linearGradient id='g' gradientTransform='rotate(30 0.5 0.5)'>\
                 <stop offset='0%' stop-color='#ff0000'/>\
                 <stop offset='100%' stop-color='#0000ff'/>\
               </linearGradient></defs>\
               <rect x='20' y='20' width='360' height='140' fill='#e0e0e0'/>\
               <g transform='translate(60 30) rotate(12) scale(1.1 0.9)'>\
                 <path d='M 0 0 H 220 V 110 H 0 Z M 60 25 H 160 V 85 H 60 Z' \
                       fill='url(#g)' fill-rule='evenodd' fill-opacity='0.6' \
                       stroke='#111111' stroke-width='4'/>\
               </g>\
               <text x='20' y='210' font-size='24' fill='#111111'>TransformOpacity</text>\
             </svg>",
            "TransformOpacity",
        ),
        (
            "focal-on-circle-and-fr-gt-r",
            "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='120' viewBox='0 0 200 120'>\
               <defs>\
                 <radialGradient id='g1' cx='0.5' cy='0.5' r='0.5' fx='1.0' fy='0.5'>\
                   <stop offset='0%' stop-color='#ffeb3b'/>\
                   <stop offset='100%' stop-color='#1565c0'/>\
                 </radialGradient>\
                 <radialGradient id='g2' cx='0.5' cy='0.5' r='0.2' fx='0.5' fy='0.5' fr='0.5'>\
                   <stop offset='0%' stop-color='#e53935'/>\
                   <stop offset='100%' stop-color='#2e7d32'/>\
                 </radialGradient>\
               </defs>\
               <rect x='10' y='10' width='80' height='70' fill='url(#g1)'/>\
               <rect x='110' y='10' width='80' height='70' fill='url(#g2)'/>\
               <text x='10' y='105' font-size='12' fill='#111111'>RadialEdges</text>\
             </svg>",
            "RadialEdges",
        ),
        (
            "reflected-and-use-context-fill",
            "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='120' viewBox='0 0 200 120'>\
               <defs>\
                 <linearGradient id='g' x1='0' y1='0' x2='1' y2='0.5' gradientTransform='scale(-1 1) translate(-1 0)'>\
                   <stop offset='0%' stop-color='#43a047'/>\
                   <stop offset='100%' stop-color='#6a1b9a'/>\
                 </linearGradient>\
                 <g id='sym'><rect x='0' y='0' width='60' height='35' fill='context-fill'/>\
                   <rect x='70' y='25' width='60' height='35' fill='context-fill'/></g>\
               </defs>\
               <g transform='translate(200 0) scale(-1 1)'>\
                 <use href='#sym' x='35' y='15' fill='url(#g)'/>\
               </g>\
               <text x='10' y='105' font-size='12' fill='#111111'>ReflectedUse</text>\
             </svg>",
            "ReflectedUse",
        ),
        (
            "group-opacity-blend-and-endpoint-hard-edges",
            "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='120' viewBox='0 0 200 120'>\
               <defs><linearGradient id='g' x1='0.2' x2='0.8'>\
                 <stop offset='0' stop-color='#e53935'/>\
                 <stop offset='0' stop-color='#fdd835'/>\
                 <stop offset='1' stop-color='#43a047'/>\
                 <stop offset='1' stop-color='#1e88e5'/>\
               </linearGradient></defs>\
               <rect x='10' y='10' width='180' height='70' fill='#e0e0e0'/>\
               <g opacity='0.6' style='mix-blend-mode: multiply'>\
                 <rect x='15' y='15' width='120' height='60' fill='url(#g)'/>\
                 <circle cx='145' cy='45' r='26' fill='#ef6c00'/>\
               </g>\
               <text x='10' y='105' font-size='12' fill='#111111'>GroupBlend</text>\
             </svg>",
            "GroupBlend",
        ),
    ];

    for &(name, svg, label) in cases {
        assert_native_gradient_case(name, svg, label, 200, 120);
    }
}

#[test]
fn small_span_gradient_with_large_compensating_transform_preserves_precision() {
    let cases: &[(&str, &str, u32, u32)] = &[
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
               <text x='15' y='130' font-size='12' fill='#111111'>SmallSpanV</text>\
             </svg>",
            260,
            1000,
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
               <text x='15' y='130' font-size='12' fill='#111111'>SmallSpanH</text>\
             </svg>",
            1000,
            260,
        ),
    ];

    for &(name, svg, page_w, page_h) in cases {
        let html = format!(
            "<!doctype html><html><head><style>\
             @page {{ size: {page_w}px {page_h}px; margin: 0; }}\
             body {{ margin: 13px 15px; background: #ffffff; }}\
             svg {{ display: block; }}\
             </style></head><body>{svg}</body></html>"
        );
        let out = rendered(&html, &RenderOptions::default());
        assert!(out.warnings.is_empty(), "{name}: {:?}", out.warnings);
        assert_eq!(image_count(&out.pdf), 0, "{name}: expected 0 images");
        assert_eq!(out.svg_fallbacks.count, 0, "{name}: expected 0 fallbacks");
        assert!(
            shading_object_count(&out.pdf) >= 1,
            "{name}: expected shading"
        );

        let px_html = format!(
            "<!doctype html><html><head><style>\
             @page {{ size: {page_w}px {page_h}px; margin: 0; }}\
             body {{ margin: 13px 15px; background: #ffffff; }}\
             svg {{ display: block; }}\
             </style></head><body>{}</body></html>",
            force_pixel_route(svg)
        );
        let px_out = rendered(&px_html, &RenderOptions::default());
        assert_eq!(px_out.svg_fallbacks.count, 1, "{name}: pixel ref");

        if let (Some(vec_img), Some(px_img)) = (
            rasterize_pdf_page1(&out.pdf, &format!("{name}-vec")),
            rasterize_pdf_page1(&px_out.pdf, &format!("{name}-px")),
        ) {
            // Compare inside the painted rect so large blank page margins do not dilute the mean.
            let x0 = (15 + 15 + 4) * 4;
            let y0 = (13 + 14 + 4) * 4;
            let x1 = (15 + 15 + 181 - 4) * 4;
            let y1 = (13 + 14 + 96 - 4) * 4;
            let mut sum_abs = 0u64;
            let mut count = 0u64;
            let mut max_diff = 0u8;
            for y in y0..y1 {
                for x in x0..x1 {
                    let a = vec_img.get_pixel(x, y);
                    let b = px_img.get_pixel(x, y);
                    let d = a[0]
                        .abs_diff(b[0])
                        .max(a[1].abs_diff(b[1]))
                        .max(a[2].abs_diff(b[2]));
                    max_diff = max_diff.max(d);
                    sum_abs += u64::from(a[0].abs_diff(b[0]))
                        + u64::from(a[1].abs_diff(b[1]))
                        + u64::from(a[2].abs_diff(b[2]));
                    count += 3;
                }
            }
            let interior_mean = sum_abs as f64 / count as f64;
            let stats = compare_rgb(&vec_img, &px_img, 14);
            assert!(
                interior_mean <= 2.5
                    && max_diff <= 14
                    && stats.mean_abs <= 2.5
                    && stats.outlier_fraction <= 0.035
                    && stats.interior_outlier_fraction <= 0.005,
                "{name}: mismatch vs pixel route: interior_mean={interior_mean:.3}, max_diff={max_diff}, page_mean={:.3}, outlier_frac={:.4}, interior_frac={:.4}",
                stats.mean_abs,
                stats.outlier_fraction,
                stats.interior_outlier_fraction
            );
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
        let stats = compare_rgb(&vec_img, &px_img, 14);
        assert!(
            stats.mean_abs <= 2.0 && stats.outlier_fraction <= 0.015,
            "host transform mismatch: mean_abs={:.3}, outlier_frac={:.4}",
            stats.mean_abs,
            stats.outlier_fraction
        );
    }

    // 2. Host CSS filter (drop-shadow triggers Raster::gradient on the display list).
    let filt_body = format!(
        "<div style='margin: 16px 0 0 20px; filter: drop-shadow(3px 3px 2px rgba(0,0,0,0.4)); width: 140px;'>{svg}</div>"
    );
    let filt_out = rendered(&page_html(&filt_body, 200, 130), &RenderOptions::default());
    assert!(filt_out.warnings.is_empty(), "{:?}", filt_out.warnings);
    assert_eq!(filt_out.svg_fallbacks.count, 0);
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
        let stats = compare_rgb(&vec_img, &px_img, 16);
        assert!(
            stats.mean_abs <= 2.5 && stats.outlier_fraction <= 0.02,
            "host filter mismatch: mean_abs={:.3}, outlier_frac={:.4}",
            stats.mean_abs,
            stats.outlier_fraction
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

#[test]
fn degenerate_svg_gradients_follow_svg_rules_and_match_pixel_route() {
    let cases: &[(&str, &str, bool)] = &[
        (
            "single-stop-linear",
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='60' viewBox='0 0 100 60'>\
               <defs><linearGradient id='g'><stop offset='0.5' stop-color='#2e7d32'/></linearGradient></defs>\
               <rect x='10' y='10' width='80' height='40' fill='url(#g)'/>\
             </svg>",
            true,
        ),
        (
            "single-stop-radial",
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='60' viewBox='0 0 100 60'>\
               <defs><radialGradient id='g'><stop offset='0.2' stop-color='#6a1b9a'/></radialGradient></defs>\
               <rect x='10' y='10' width='80' height='40' fill='url(#g)'/>\
             </svg>",
            true,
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
            true,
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
            true,
        ),
        (
            "concentric-equal-radii-radial",
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='60' viewBox='0 0 100 60'>\
               <defs><radialGradient id='g' cx='0.5' cy='0.5' r='0.4' fx='0.5' fy='0.5' fr='0.4'>\
                 <stop offset='0%' stop-color='#ef6c00'/>\
                 <stop offset='100%' stop-color='#283593'/>\
               </radialGradient></defs>\
               <rect x='10' y='10' width='80' height='40' fill='url(#g)'/>\
             </svg>",
            true,
        ),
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
        (
            "singular-gradient-transform",
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='60' viewBox='0 0 100 60'>\
               <defs><linearGradient id='g' gradientTransform='scale(0)'>\
                 <stop offset='0%' stop-color='#d32f2f'/>\
                 <stop offset='100%' stop-color='#1565c0'/>\
               </linearGradient></defs>\
               <rect x='10' y='10' width='80' height='40' fill='url(#g)'/>\
             </svg>",
            false,
        ),
    ];

    for &(name, svg, expect_no_warnings) in cases {
        let html = page_html(svg, 100, 60);
        let out = rendered(&html, &RenderOptions::default());
        if expect_no_warnings {
            assert!(
                out.warnings.is_empty(),
                "{name}: unexpected warnings: {:?}",
                out.warnings
            );
        }
        assert_eq!(
            image_count(&out.pdf),
            0,
            "{name}: degenerate gradient should stay vector"
        );
        assert_eq!(out.svg_fallbacks.count, 0, "{name}: fallback count");

        let px_html = page_html(&force_pixel_route(svg), 100, 60);
        let px_out = rendered(&px_html, &RenderOptions::default());
        if let (Some(vec_img), Some(px_img)) = (
            rasterize_pdf_page1(&out.pdf, &format!("degen-{name}-vec")),
            rasterize_pdf_page1(&px_out.pdf, &format!("degen-{name}-px")),
        ) {
            let stats = compare_rgb(&vec_img, &px_img, 14);
            assert!(
                stats.mean_abs <= 2.5
                    && stats.outlier_fraction <= 0.035
                    && stats.interior_outlier_fraction <= 0.005,
                "{name}: degenerate pixel mismatch vs pixel route: mean_abs={:.3}, outlier_frac={:.4}, interior_frac={:.4}",
                stats.mean_abs,
                stats.outlier_fraction,
                stats.interior_outlier_fraction
            );
        }
    }
}

/// FNV-1a 64-bit hash for compact byte-identity probes without extra crates.
fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

#[test]
fn css_gradients_are_byte_identical_to_baseline() {
    let html = "<!doctype html>\n\
        <html>\n\
        <head><style>\n\
        body { margin: 20px; }\n\
        .a { width: 120px; height: 60px; background: linear-gradient(35deg, #c0392b 0%, rgba(41,128,185,0.5) 50%, #27ae60 100%); }\n\
        .b { width: 140px; height: 80px; margin-top: 12px; transform: rotate(10deg); background: radial-gradient(ellipse at 30% 40%, rgba(255,200,0,0.8), #8e44ad 70%, transparent 100%); }\n\
        </style></head>\n\
        <body><div class=\"a\"></div><div class=\"b\"></div></body>\n\
        </html>\n";
    let out = rendered(html, &RenderOptions::default());
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    assert_eq!(out.svg_fallbacks.count, 0);
    // Exact byte length and hash recorded from `5e184a9` on the same document.
    assert_eq!(out.pdf.len(), 24639, "CSS gradient PDF byte length changed");
    assert_eq!(
        fnv1a64(&out.pdf),
        0xa663_6ae8_96ae_46ca,
        "CSS gradient PDF bytes changed vs 5e184a9"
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
    let html = format!(
        "<!doctype html>\
         <style>@page{{size:260px 190px;margin:0}}body{{margin:13px 15px}}</style>\
         <div style='float:left;width:110px;height:70px;shape-outside:url(shape.svg);\
                     shape-image-threshold:.45;background:#ffeecc'></div>\
         <p style='margin:0;font:12px/14px serif'>{words}</p>"
    );

    let mut vec_opts = RenderOptions::default();
    vec_opts
        .assets
        .files
        .insert("shape.svg".into(), svg.as_bytes().to_vec());
    let vec_out = rendered(&html, &vec_opts);
    assert!(vec_out.warnings.is_empty(), "{:?}", vec_out.warnings);
    assert_eq!(vec_out.svg_fallbacks.count, 0);
    assert_eq!(image_count(&vec_out.pdf), 0);

    let mut px_opts = RenderOptions::default();
    px_opts
        .assets
        .files
        .insert("shape.svg".into(), force_pixel_route(svg).into_bytes());
    let px_out = rendered(&html, &px_opts);
    assert!(px_out.warnings.is_empty(), "{:?}", px_out.warnings);

    // Since shape.svg only defines the float silhouette (not painted on the page),
    // the wrapped text layout and resulting PDF must be byte-identical to the pixel route.
    assert!(
        vec_out.pdf == px_out.pdf,
        "shape-outside text wrapping with native SVG gradient must match pixel-route silhouette"
    );

    // Strict svg_vector_only mode must also wrap identically without warning.
    let mut strict_opts = vec_opts.clone();
    strict_opts.svg_vector_only = true;
    let strict_out = rendered(&html, &strict_opts);
    assert!(strict_out.warnings.is_empty(), "{:?}", strict_out.warnings);
    assert!(
        strict_out.pdf == px_out.pdf,
        "strict mode shape-outside must match pixel-route silhouette"
    );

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
