//! Tests for the unified SVG pixel fallback route: single preparation identity across routes,
//! resolution rule, image/document pixel bounds, intermediate memory and filter cost ceilings,
//! per-rasterisation glyph charging, renderer failure warnings, and `overflow: visible`.

mod common;

use std::io::Cursor;
use std::time::Instant;

use common::image_count;
use rustyprint::{RenderOptions, render};

const MARK: &str = "<div style='width:10px;height:10px;background:#123456'></div>";
const MARK_COLOR: [u8; 3] = [0x12, 0x34, 0x56];

fn fill_colors(pdf: &[u8]) -> Vec<[u8; 3]> {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    let mut colors = Vec::new();
    for page in doc.get_pages().values() {
        let content = doc.get_page_content(*page);
        let content = lopdf::content::Content::decode(&content).expect("operations");
        for operation in content.operations {
            if operation.operator == "rg" && operation.operands.len() == 3 {
                let channel = |i: usize| {
                    let value = operation.operands[i].as_float().unwrap_or(-1.0);
                    (value * 255.0).round() as u8
                };
                colors.push([channel(0), channel(1), channel(2)]);
            }
        }
    }
    colors
}

fn count_color(pdf: &[u8], color: [u8; 3]) -> usize {
    fill_colors(pdf).into_iter().filter(|&c| c == color).count()
}

/// Dimensions `(width, height)` of every non-SMask Image XObject in `pdf`.
fn primary_image_dimensions(pdf: &[u8]) -> Vec<(i64, i64)> {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    let mut smasks = std::collections::HashSet::new();
    for object in doc.objects.values() {
        if let Ok(stream) = object.as_stream()
            && stream
                .dict
                .get(b"Subtype")
                .and_then(|s| s.as_name())
                .is_ok_and(|n| n == b"Image")
            && let Ok(lopdf::Object::Reference(smask_id)) = stream.dict.get(b"SMask")
        {
            smasks.insert(*smask_id);
        }
    }
    let mut dims = Vec::new();
    for (id, object) in &doc.objects {
        if smasks.contains(id) {
            continue;
        }
        if let Ok(stream) = object.as_stream()
            && stream
                .dict
                .get(b"Subtype")
                .and_then(|s| s.as_name())
                .is_ok_and(|n| n == b"Image")
        {
            let w = stream
                .dict
                .get(b"Width")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let h = stream
                .dict
                .get(b"Height")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            dims.push((w, h));
        }
    }
    dims
}

/// First RGB pixel triple from each non-SMask RGB Image XObject in `pdf`.
fn primary_image_first_pixels(pdf: &[u8]) -> Vec<[u8; 3]> {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    let mut smasks = std::collections::HashSet::new();
    for object in doc.objects.values() {
        if let Ok(stream) = object.as_stream()
            && stream
                .dict
                .get(b"Subtype")
                .and_then(|s| s.as_name())
                .is_ok_and(|n| n == b"Image")
            && let Ok(lopdf::Object::Reference(smask_id)) = stream.dict.get(b"SMask")
        {
            smasks.insert(*smask_id);
        }
    }
    let mut pixels = Vec::new();
    for (id, object) in &doc.objects {
        if smasks.contains(id) {
            continue;
        }
        if let Ok(stream) = object.as_stream()
            && stream
                .dict
                .get(b"Subtype")
                .and_then(|s| s.as_name())
                .is_ok_and(|n| n == b"Image")
        {
            let mut decoded = stream.clone();
            let _ = decoded.decompress();
            if decoded.content.len() >= 3 {
                pixels.push([decoded.content[0], decoded.content[1], decoded.content[2]]);
            }
        }
    }
    pixels
}

fn solid_png(width: u32, height: u32, rgb: [u8; 3]) -> Vec<u8> {
    let img = image::RgbImage::from_pixel(width, height, image::Rgb(rgb));
    let mut out = Vec::new();
    img.write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
        .expect("PNG encodes");
    out
}

fn two_half_png(width: u32, height: u32, left: [u8; 3], right: [u8; 3]) -> Vec<u8> {
    let mut img = image::RgbImage::new(width, height);
    for y in 0..height {
        for x in 0..width {
            let rgb = if x < width / 2 { left } else { right };
            img.put_pixel(x, y, image::Rgb(rgb));
        }
    }
    let mut out = Vec::new();
    img.write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
        .expect("PNG encodes");
    out
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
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

fn data_uri_png(bytes: &[u8]) -> String {
    format!("data:image/png;base64,{}", base64_encode(bytes))
}

fn rect_svg(w: u32, h: u32, color: &str) -> Vec<u8> {
    format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='{w}' height='{h}'>\
         <rect width='{w}' height='{h}' fill='{color}'/></svg>"
    )
    .into_bytes()
}

fn gradient_svg(w: u32, h: u32, color: &str, id: &str) -> Vec<u8> {
    format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='{w}' height='{h}'>\
         <defs><linearGradient id='{id}' spreadMethod='repeat'><stop offset='0' stop-color='{color}'/>\
         <stop offset='1' stop-color='#000000'/></linearGradient></defs>\
         <rect width='{w}' height='{h}' fill='url(#{id})'/></svg>"
    )
    .into_bytes()
}

// ---------------------------------------------------------------------------
// 1. One route & preparation identity (S6, L6)
// ---------------------------------------------------------------------------

#[test]
fn cropped_css_and_img_share_preparation_in_either_order() {
    let svg = b"<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
        <rect width='20' height='20' fill='#D02020'/>\
        <rect x='20' width='20' height='20' fill='#2040D0'/></svg>"
        .to_vec();
    let mut opts = RenderOptions::default();
    // Exact byte allowance for ONE preparation only.
    opts.limits.max_svg_bytes = svg.len();
    opts.assets.files.insert("first.svg".into(), svg.clone());
    opts.assets.files.insert("second.svg".into(), svg);

    // Order A: cropped CSS image first, then uncropped CSS image under another URL (both
    // resolved during painting, so the cropped route runs strictly before the ordinary route).
    let crop_then_plain = format!(
        "<div style=\"width:20px;height:20px;\
         background-image:url('first.svg#xywh=0,0,20,20');background-repeat:no-repeat\"></div>\
         <div style=\"width:40px;height:20px;\
         background-image:url('second.svg');background-repeat:no-repeat\"></div>{MARK}"
    );
    let out_a = render(&crop_then_plain, &opts).unwrap();
    assert!(
        out_a.warnings.is_empty(),
        "crop-then-plain must prepare and charge once: {:?}",
        out_a.warnings
    );
    assert_eq!(count_color(&out_a.pdf, MARK_COLOR), 1);
    assert_eq!(primary_image_dimensions(&out_a.pdf).len(), 1);
    // The uncropped use draws as vector shapes, so both vector fills appear.
    assert!(count_color(&out_a.pdf, [0xD0, 0x20, 0x20]) >= 1);
    assert!(count_color(&out_a.pdf, [0x20, 0x40, 0xD0]) >= 1);

    // Order B: <img> first, then cropped CSS image under another URL.
    let img_then_crop = format!(
        "<img src='first.svg' width='40' height='20'>\
         <div style=\"width:20px;height:20px;\
         background-image:url('second.svg#xywh=20,0,20,20');background-repeat:no-repeat\"></div>\
         {MARK}"
    );
    let out_b = render(&img_then_crop, &opts).unwrap();
    assert!(
        out_b.warnings.is_empty(),
        "img-then-crop must prepare and charge once: {:?}",
        out_b.warnings
    );
    assert_eq!(count_color(&out_b.pdf, MARK_COLOR), 1);
    assert_eq!(primary_image_dimensions(&out_b.pdf).len(), 1);

    // Order C: cropped CSS image first, then <img> under another URL.
    let crop_then_img = format!(
        "<div style=\"width:20px;height:20px;\
         background-image:url('first.svg#xywh=0,0,20,20');background-repeat:no-repeat\"></div>\
         <img src='second.svg' width='40' height='20'>{MARK}"
    );
    let out_c = render(&crop_then_img, &opts).unwrap();
    assert!(
        out_c.warnings.is_empty(),
        "crop-then-img must prepare and charge once: {:?}",
        out_c.warnings
    );
    assert_eq!(count_color(&out_c.pdf, MARK_COLOR), 1);
    assert_eq!(primary_image_dimensions(&out_c.pdf).len(), 1);
}

#[test]
fn two_different_same_size_crops_give_two_distinct_images() {
    let svg = b"<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
        <rect width='20' height='20' fill='#D02020'/>\
        <rect x='20' width='20' height='20' fill='#2040D0'/></svg>"
        .to_vec();
    let mut opts = RenderOptions::default();
    opts.assets.files.insert("sprite.svg".into(), svg);

    let html = "<div style=\"width:20px;height:20px;\
        background-image:url('sprite.svg#xywh=0,0,20,20');background-repeat:no-repeat\"></div>\
        <div style=\"width:20px;height:20px;\
        background-image:url('sprite.svg#xywh=20,0,20,20');background-repeat:no-repeat\"></div>";
    let out = render(html, &opts).unwrap();
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    let dims = primary_image_dimensions(&out.pdf);
    assert_eq!(
        dims.len(),
        2,
        "two distinct crops must produce two images: {dims:?}"
    );
    let pixels = primary_image_first_pixels(&out.pdf);
    assert!(
        pixels.contains(&[0xD0, 0x20, 0x20]) && pixels.contains(&[0x20, 0x40, 0xD0]),
        "crops must render distinct halves: {pixels:?}"
    );
}

#[test]
fn svg_and_cropped_png_in_one_document_behave_as_before() {
    let mut opts = RenderOptions::default();
    opts.assets
        .files
        .insert("grad.svg".into(), gradient_svg(40, 20, "#20A030", "g"));
    opts.assets.files.insert(
        "split.png".into(),
        two_half_png(20, 10, [0xE0, 0x10, 0x10], [0x10, 0x10, 0xE0]),
    );

    let html = format!(
        "<img src='grad.svg' width='40' height='20'>\
         <div style=\"width:10px;height:10px;\
         background-image:url('split.png#xywh=10,0,10,10');background-repeat:no-repeat\"></div>\
         {MARK}"
    );
    let out = render(&html, &opts).unwrap();
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    let dims = primary_image_dimensions(&out.pdf);
    assert!(
        dims.contains(&(160, 80)) && dims.contains(&(20, 10)),
        "expected SVG fallback 160x80 and PNG 20x10, got {dims:?}"
    );
    assert_eq!(count_color(&out.pdf, MARK_COLOR), 1);
}

// ---------------------------------------------------------------------------
// 2. Resolution rule (B3)
// ---------------------------------------------------------------------------

#[test]
fn fallback_resolution_follows_documented_rule_across_routes_and_sizes() {
    let mut opts = RenderOptions::default();
    opts.assets
        .files
        .insert("g.svg".into(), gradient_svg(40, 20, "#D02020", "g1"));
    opts.assets.files.insert(
        "split.svg".into(),
        b"<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
          <rect width='20' height='20' fill='#D02020'/>\
          <rect x='20' width='20' height='20' fill='#2040D0'/></svg>"
            .to_vec(),
    );

    // 40x10 -> 160x40 (scale 4.0); 1200x600 -> 4096x2048 (capped at MAX_LONG_SIDE = 4096).
    let html = "<img src='g.svg' width='40' height='10'>\
                <img src='g.svg' width='1200' height='600'>";
    let out = render(html, &opts).unwrap();
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    let dims = primary_image_dimensions(&out.pdf);
    assert!(dims.contains(&(160, 40)), "40x10 at 4x -> 160x40: {dims:?}");
    assert!(
        dims.contains(&(4096, 2048)),
        "1200x600 capped at 4096 -> 4096x2048: {dims:?}"
    );

    // Cropped CSS image uses the same rule derived from its displayed size (30x30 -> 120x120),
    // not the old MIN_LONG_SIDE=1024 rule.
    let cropped_html = "<div style=\"width:30px;height:30px;\
        background-image:url('split.svg#xywh=0,0,20,20');\
        background-size:30px 30px;background-repeat:no-repeat\"></div>";
    let cropped = render(cropped_html, &opts).unwrap();
    assert!(cropped.warnings.is_empty(), "{:?}", cropped.warnings);
    assert_eq!(primary_image_dimensions(&cropped.pdf), vec![(120, 120)]);
}

#[test]
fn same_svg_at_same_size_at_different_page_positions_renders_once() {
    let mut opts = RenderOptions::default();
    opts.assets
        .files
        .insert("g.svg".into(), gradient_svg(40, 10, "#20A030", "g2"));
    // Exactly enough pixels for one 160x40 rendering.
    opts.limits.max_svg_pixels = 160 * 40;

    let html = "<div style='position:relative;height:200px'>\
        <img src='g.svg' width='40' height='10' style='position:absolute;left:0px;top:0px'>\
        <img src='g.svg' width='40' height='10' style='position:absolute;left:13.3px;top:47.7px'>\
        <img src='g.svg' width='40' height='10' style='position:absolute;left:90.5px;top:120.25px'>\
        </div>";
    let out = render(html, &opts).unwrap();
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    assert_eq!(primary_image_dimensions(&out.pdf), vec![(160, 40)]);
}

// ---------------------------------------------------------------------------
// 3. Bounds: max_image_pixels (L1), max_svg_pixels (L3/L4), glyphs, ceilings
// ---------------------------------------------------------------------------

#[test]
fn image_pixel_limit_refuses_100x1_under_10_and_any_fallback_under_0() {
    let mut opts = RenderOptions::default();
    opts.assets
        .files
        .insert("thin.svg".into(), gradient_svg(100, 1, "#D02020", "t"));

    // 100x1 under max_image_pixels=10: after rounding down and clamping to >=1, 31x1 = 31 > 10.
    opts.limits.max_image_pixels = 10;
    let thin = render(
        &format!("<img src='thin.svg' width='100' height='1'>{MARK}"),
        &opts,
    )
    .unwrap();
    assert_eq!(thin.warnings.len(), 1, "{:?}", thin.warnings);
    assert!(
        thin.warnings[0].contains("max_image_pixels"),
        "warning must name max_image_pixels: {:?}",
        thin.warnings
    );
    assert_eq!(image_count(&thin.pdf), 0);
    assert_eq!(count_color(&thin.pdf, MARK_COLOR), 1);

    // max_image_pixels=0 refuses every fallback.
    opts.limits.max_image_pixels = 0;
    opts.assets
        .files
        .insert("small.svg".into(), gradient_svg(10, 10, "#20A030", "s"));
    let zero = render(
        &format!("<img src='small.svg' width='10' height='10'>{MARK}"),
        &opts,
    )
    .unwrap();
    assert_eq!(zero.warnings.len(), 1, "{:?}", zero.warnings);
    assert!(
        zero.warnings[0].contains("max_image_pixels"),
        "warning must name max_image_pixels: {:?}",
        zero.warnings
    );
    assert_eq!(image_count(&zero.pdf), 0);
    assert_eq!(count_color(&zero.pdf, MARK_COLOR), 1);
}

#[test]
fn max_svg_pixels_warning_names_each_refused_url_once() {
    let mut opts = RenderOptions::default();
    opts.limits.max_svg_pixels = 0;
    opts.assets
        .files
        .insert("alpha.svg".into(), gradient_svg(40, 10, "#D02020", "a"));
    opts.assets
        .files
        .insert("beta.svg".into(), gradient_svg(40, 10, "#20A030", "b"));

    let html = format!("<img src='alpha.svg'><img src='alpha.svg'><img src='beta.svg'>{MARK}");
    let out = render(&html, &opts).unwrap();
    assert_eq!(out.warnings.len(), 2, "{:?}", out.warnings);
    assert!(
        out.warnings
            .iter()
            .any(|w| w.contains("max_svg_pixels") && w.contains("alpha.svg")),
        "{:?}",
        out.warnings
    );
    assert!(
        out.warnings
            .iter()
            .any(|w| w.contains("max_svg_pixels") && w.contains("beta.svg")),
        "{:?}",
        out.warnings
    );
    assert_eq!(image_count(&out.pdf), 0);
    assert_eq!(count_color(&out.pdf, MARK_COLOR), 1);
}

#[test]
fn per_rasterisation_glyph_charging_charges_each_distinct_size_and_rolls_back() {
    // A filtered SVG with 5 glyphs ("Hello"): preparation covers the 1st rasterisation;
    // a 2nd distinct pixel size charges 5 more glyphs, while repeating the same size charges 0.
    let svg = b"<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
        <defs><filter id='f'><feGaussianBlur stdDeviation='0.5'/></filter></defs>\
        <g filter='url(#f)'><text x='2' y='15' font-size='12'>Hello</text></g></svg>"
        .to_vec();
    let mut opts = RenderOptions::default();
    opts.assets.files.insert("txt.svg".into(), svg);

    // Same size twice: 5 glyphs charged once.
    opts.limits.max_svg_glyphs = 5;
    let repeat = render(
        "<img src='txt.svg' width='40' height='20'><img src='txt.svg' width='40' height='20'>",
        &opts,
    )
    .unwrap();
    assert!(repeat.warnings.is_empty(), "{:?}", repeat.warnings);
    assert_eq!(primary_image_dimensions(&repeat.pdf).len(), 1);

    // Two distinct sizes: requires 10 glyphs (5 + 5). Fits at 10, refuses 2nd size at 9.
    let two_sizes_html = format!(
        "<img src='txt.svg' width='40' height='20'><img src='txt.svg' width='80' height='40'>{MARK}"
    );
    opts.limits.max_svg_glyphs = 10;
    let fits = render(&two_sizes_html, &opts).unwrap();
    assert!(fits.warnings.is_empty(), "{:?}", fits.warnings);
    assert_eq!(primary_image_dimensions(&fits.pdf).len(), 2);

    opts.limits.max_svg_glyphs = 9;
    // Also verify pixel budget is released when the 2nd rasterisation fails for glyphs:
    // 1st size takes 160*80 = 12_800 px; 2nd size reserves 320*160 = 51_200 px, then fails
    // glyph charging and must release those 51_200 px so `after.svg` (100x32 -> 400*128 = 51_200 px)
    // still fits.
    opts.limits.max_svg_pixels = 12_800 + 51_200;
    opts.assets
        .files
        .insert("after.svg".into(), gradient_svg(100, 32, "#20A030", "af"));
    let over = render(
        &format!(
            "<img src='txt.svg' width='40' height='20'>\
             <img src='txt.svg' width='80' height='40'>\
             <img src='after.svg' width='100' height='32'>{MARK}"
        ),
        &opts,
    )
    .unwrap();
    assert_eq!(over.warnings.len(), 1, "{:?}", over.warnings);
    assert!(
        over.warnings[0].contains("max_svg_glyphs"),
        "{:?}",
        over.warnings
    );
    let dims = primary_image_dimensions(&over.pdf);
    assert!(
        dims.contains(&(160, 80)) && dims.contains(&(400, 128)),
        "1st size and later fitting SVG must both draw (pixels released on glyph refusal): {dims:?}"
    );
    assert!(
        !dims.contains(&(320, 160)),
        "2nd size must not draw: {dims:?}"
    );
}

#[test]
fn expensive_patterns_and_filters_are_refused_before_rendering() {
    let cases: &[(&str, String)] = &[
        (
            "huge-pattern-tile",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40'>\
             <defs><pattern id='p' width='10000' height='10000' patternUnits='userSpaceOnUse'>\
             <rect width='10000' height='10000' fill='#D02020'/></pattern></defs>\
             <rect width='40' height='40' fill='url(#p)'/></svg>"
                .to_owned(),
        ),
        (
            "huge-blur-radius",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40'>\
             <defs><filter id='f'><feGaussianBlur stdDeviation='5000'/></filter></defs>\
             <rect width='40' height='40' fill='#D02020' filter='url(#f)'/></svg>"
                .to_owned(),
        ),
        (
            "huge-filter-region",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40'>\
             <defs><filter id='f' filterUnits='userSpaceOnUse' x='-5000' y='-5000' width='10000' height='10000'>\
             <feFlood flood-color='#D02020'/></filter></defs>\
             <rect width='40' height='40' filter='url(#f)'/></svg>"
                .to_owned(),
        ),
        (
            "huge-morphology-radius",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40'>\
             <defs><filter id='f'><feMorphology operator='dilate' radius='500'/></filter></defs>\
             <rect width='40' height='40' fill='#D02020' filter='url(#f)'/></svg>"
                .to_owned(),
        ),
        (
            "oversized-convolve-matrix",
            {
                let kernel = vec!["1"; 16 * 16].join(" ");
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40'>\
                     <defs><filter id='f'><feConvolveMatrix order='16 16' kernelMatrix='{kernel}'/>\
                     </filter></defs><rect width='40' height='40' fill='#D02020' filter='url(#f)'/></svg>"
                )
            },
        ),
        (
            "many-turbulence-octaves",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40'>\
             <defs><filter id='f'><feTurbulence baseFrequency='0.05' numOctaves='50'/></filter></defs>\
             <rect width='40' height='40' filter='url(#f)'/></svg>"
                .to_owned(),
        ),
        (
            "long-filter-chain",
            {
                let chain = "<feOffset dx='1' dy='1'/>".repeat(20);
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40'>\
                     <defs><filter id='f'>{chain}</filter></defs>\
                     <rect width='40' height='40' fill='#D02020' filter='url(#f)'/></svg>"
                )
            },
        ),
    ];

    for (name, svg) in cases {
        let mut opts = RenderOptions::default();
        opts.assets
            .files
            .insert(format!("{name}.svg"), svg.as_bytes().to_vec());
        let started = Instant::now();
        let out = render(&format!("<img src='{name}.svg'>{MARK}"), &opts).unwrap();
        let elapsed = started.elapsed();
        assert!(
            elapsed.as_secs() < 5,
            "{name} took too long ({elapsed:?}); should refuse before rendering"
        );
        assert!(!out.warnings.is_empty(), "{name} must emit a named warning");
        assert_eq!(
            image_count(&out.pdf),
            0,
            "{name} must not draw an image: {:?}",
            out.warnings
        );
        assert_eq!(
            count_color(&out.pdf, MARK_COLOR),
            1,
            "{name}: rest of page must still render"
        );
    }
}

#[test]
fn multiple_individually_legal_embedded_rasters_exceeding_max_svg_pixels_are_refused() {
    let p1 = base64_encode(&solid_png(50, 50, [0xD0, 0x20, 0x20]));
    let p2 = base64_encode(&solid_png(50, 50, [0x20, 0xA0, 0x30]));
    let p3 = base64_encode(&solid_png(50, 50, [0x20, 0x40, 0xD0]));
    let p4 = base64_encode(&solid_png(50, 50, [0xA0, 0xA0, 0x10]));
    // 3 distinct 50x50 rasters = 7,500 px total; each is under max_image_pixels=10,000.
    let over_svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='60' height='20'>\
         <image href='data:image/png;base64,{p1}' x='0' y='0' width='20' height='20'/>\
         <image href='data:image/png;base64,{p2}' x='20' y='0' width='20' height='20'/>\
         <image href='data:image/png;base64,{p3}' x='40' y='0' width='20' height='20'/></svg>"
    )
    .into_bytes();
    // 1 distinct 50x50 raster = 2,500 px <= 5,000.
    let fits_svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>\
         <image href='data:image/png;base64,{p4}' width='20' height='20'/></svg>"
    )
    .into_bytes();

    let mut opts = RenderOptions::default();
    opts.limits.max_image_pixels = 10_000;
    opts.limits.max_svg_pixels = 5_000;
    opts.assets.files.insert("over.svg".into(), over_svg);
    opts.assets.files.insert("fits.svg".into(), fits_svg);

    let out = render(
        &format!("<img src='over.svg'><img src='fits.svg'>{MARK}"),
        &opts,
    )
    .unwrap();
    assert_eq!(out.warnings.len(), 1, "{:?}", out.warnings);
    assert!(
        out.warnings[0].contains("max_svg_pixels") && out.warnings[0].contains("over.svg"),
        "{:?}",
        out.warnings
    );
    // Only fits.svg's single 50x50 image should be emitted (over.svg rolled back completely).
    assert_eq!(primary_image_dimensions(&out.pdf), vec![(50, 50)]);
    assert_eq!(count_color(&out.pdf, MARK_COLOR), 1);
}

// ---------------------------------------------------------------------------
// 4. Renderer failures (B1) and transparent control
// ---------------------------------------------------------------------------

#[test]
fn renderer_failures_warn_and_deliberately_transparent_control_does_not() {
    let cases: &[(&str, &str)] = &[
        (
            "zero-size-pattern-tile",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40'>\
             <defs><pattern id='p' width='0.001' height='0.001' patternUnits='userSpaceOnUse'>\
             <rect width='1' height='1' fill='#D02020'/></pattern></defs>\
             <rect width='40' height='40' fill='url(#p)'/></svg>",
        ),
        (
            "filter-no-primitives",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40'>\
             <defs><filter id='f'/></defs>\
             <rect width='40' height='40' fill='#D02020' filter='url(#f)'/></svg>",
        ),
        (
            "filter-missing-result-ref",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40'>\
             <defs><filter id='f'><feGaussianBlur in='doesNotExist' stdDeviation='1'/></filter></defs>\
             <rect width='40' height='40' fill='#D02020' filter='url(#f)'/></svg>",
        ),
        (
            "filter-zero-region",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40'>\
             <defs><filter id='f' width='0' height='0'><feGaussianBlur stdDeviation='1'/></filter></defs>\
             <rect width='40' height='40' fill='#D02020' filter='url(#f)'/></svg>",
        ),
        (
            "filter-outside-image",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40'>\
             <defs><filter id='f' filterUnits='userSpaceOnUse' x='500' y='500' width='40' height='40'>\
             <feFlood flood-color='#D02020'/></filter></defs>\
             <rect width='40' height='40' fill='#D02020' filter='url(#f)'/></svg>",
        ),
    ];

    for (name, svg) in cases {
        let mut opts = RenderOptions::default();
        opts.assets
            .files
            .insert(format!("{name}.svg"), svg.as_bytes().to_vec());
        let out = render(&format!("<img src='{name}.svg'>{MARK}"), &opts).unwrap();
        assert!(
            !out.warnings.is_empty(),
            "renderer failure case `{name}` must emit a warning"
        );
        assert_eq!(count_color(&out.pdf, MARK_COLOR), 1, "{name}");
    }

    // Control: deliberately transparent results give NO warning.
    let transparent_controls = [
        "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40'>\
         <defs><filter id='f'><feGaussianBlur stdDeviation='1'/></filter></defs>\
         <rect width='40' height='40' fill='#D02020' opacity='0' filter='url(#f)'/></svg>",
        "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40'>\
         <defs><filter id='f'><feFlood flood-color='#D02020' flood-opacity='0'/></filter></defs>\
         <rect width='40' height='40' filter='url(#f)'/></svg>",
    ];
    for (i, svg) in transparent_controls.iter().enumerate() {
        let mut opts = RenderOptions::default();
        opts.assets
            .files
            .insert("ctrl.svg".into(), svg.as_bytes().to_vec());
        let out = render(&format!("<img src='ctrl.svg'>{MARK}"), &opts).unwrap();
        assert!(
            out.warnings.is_empty(),
            "transparent control {i} must give no warning: {:?}",
            out.warnings
        );
    }
}

// ---------------------------------------------------------------------------
// 5. Inline <svg> with overflow: visible drawn as pixels (Phase 9 owed)
// ---------------------------------------------------------------------------

#[test]
fn inline_svg_overflow_visible_drawn_as_pixels_paints_outside_viewport() {
    // A 40x40 inline SVG with overflow:visible whose gradient rect extends to 80x40.
    let html = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40' style='overflow:visible'>\
         <defs><linearGradient id='ov' spreadMethod='repeat'><stop offset='0' stop-color='#D02020'/>\
         <stop offset='1' stop-color='#2040D0'/></linearGradient></defs>\
         <rect x='0' y='0' width='80' height='40' fill='url(#ov)'/></svg>{MARK}"
    );
    let out = render(&html, &RenderOptions::default()).unwrap();
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    // Painted extent is 80x40 -> 320x160 pixels (not clipped to 160x160).
    let dims = primary_image_dimensions(&out.pdf);
    assert_eq!(
        dims,
        vec![(320, 160)],
        "overflow:visible pixel fallback must rasterise painted extent 80x40 -> 320x160: {dims:?}"
    );

    // Charged according to painted extent (51,200 px): fits at 51,200, refused at 51,199.
    let mut opts = RenderOptions::default();
    opts.limits.max_svg_pixels = 320 * 160;
    let fits = render(&html, &opts).unwrap();
    assert!(fits.warnings.is_empty(), "{:?}", fits.warnings);
    assert_eq!(primary_image_dimensions(&fits.pdf), vec![(320, 160)]);

    opts.limits.max_svg_pixels = 320 * 160 - 1;
    let over = render(&html, &opts).unwrap();
    assert_eq!(over.warnings.len(), 1, "{:?}", over.warnings);
    assert!(
        over.warnings[0].contains("max_svg_pixels"),
        "{:?}",
        over.warnings
    );
    assert_eq!(image_count(&over.pdf), 0);
}

// ---------------------------------------------------------------------------
// 6. Reporting (B4), A12/A13 coverage, strict mode (B5), and coherent warnings
// ---------------------------------------------------------------------------

#[test]
fn output_svg_fallbacks_covers_no_svg_vector_a12_a13_dedup_feimage_and_strict() {
    let png = solid_png(2, 2, [20, 140, 220]);
    let png_uri = data_uri_png(&png);

    // No SVG -> (0, 0).
    let plain = render("<p>Hello world</p>", &RenderOptions::default()).unwrap();
    assert!(plain.warnings.is_empty());
    assert_eq!(plain.svg_fallbacks, rustyprint::SvgFallbacks::default());

    // Pure vector SVGs (including vector-supported A12 features: marker and paint-order) -> (0, 0).
    let vector_cases: &[(&str, &str)] = &[
        (
            "plain-rect",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='10'>\
             <rect width='40' height='10' fill='#20A030'/></svg>",
        ),
        (
            "marker",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
             <defs><marker id='m' markerWidth='6' markerHeight='6' refX='3' refY='3'>\
             <circle cx='3' cy='3' r='2' fill='#D02020'/></marker></defs>\
             <path d='M5 10 L35 10' stroke='#2040D0' stroke-width='2' marker-end='url(#m)'/></svg>",
        ),
        (
            "paint-order",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
             <rect x='4' y='4' width='32' height='12' fill='#20A030' stroke='#D02020' \
              stroke-width='3' paint-order='stroke fill'/></svg>",
        ),
    ];
    for (label, svg) in vector_cases {
        let out = render(&format!("{svg}{MARK}"), &RenderOptions::default()).unwrap();
        assert!(out.warnings.is_empty(), "{label}: {:?}", out.warnings);
        assert_eq!(out.svg_fallbacks.count, 0, "{label}");
        assert_eq!(out.svg_fallbacks.pixels, 0, "{label}");
        assert_eq!(image_count(&out.pdf), 0, "{label}");
    }

    // A12 pixel-fallback features: each renders cleanly in normal mode with count=1 and exact
    // pixels, and refuses cleanly under `svg_vector_only` with count=0, 0 images, and warning.
    let a12_fallbacks: &[(&str, String)] = &[
        (
            "linear-gradient-repeat",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='10'>\
             <defs><linearGradient id='lg' spreadMethod='repeat'><stop offset='0' stop-color='#D02020'/>\
             <stop offset='1' stop-color='#2040D0'/></linearGradient></defs>\
             <rect width='40' height='10' fill='url(#lg)'/></svg>"
                .to_owned(),
        ),
        (
            "radial-gradient-repeat",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='10'>\
             <defs><radialGradient id='rg' spreadMethod='repeat'><stop offset='0' stop-color='#D02020'/>\
             <stop offset='1' stop-color='#20A030'/></radialGradient></defs>\
             <rect width='40' height='10' fill='url(#rg)'/></svg>"
                .to_owned(),
        ),
        (
            "pattern",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='10'>\
             <defs><pattern id='pat' width='5' height='5' patternUnits='userSpaceOnUse'>\
             <rect width='5' height='5' fill='#D02020'/></pattern></defs>\
             <rect width='40' height='10' fill='url(#pat)'/></svg>"
                .to_owned(),
        ),
        (
            "multi-shape-clip-path",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='10'>\
             <defs><clipPath id='cp'><rect x='0' y='0' width='20' height='10'/>\
             <circle cx='30' cy='5' r='5'/></clipPath></defs>\
             <rect width='40' height='10' fill='#2040D0' clip-path='url(#cp)'/></svg>"
                .to_owned(),
        ),
        (
            "mask",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='10'>\
             <defs><mask id='mk'><rect width='40' height='10' fill='white'/></mask></defs>\
             <rect width='40' height='10' fill='#D02020' mask='url(#mk)'/></svg>"
                .to_owned(),
        ),
        (
            "filter-blur",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='10'>\
             <defs><filter id='fl'><feGaussianBlur stdDeviation='1'/></filter></defs>\
             <rect width='40' height='10' fill='#D02020' filter='url(#fl)'/></svg>"
                .to_owned(),
        ),
        (
            "filter-feimage-not-double-counted",
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='10'>\
                 <defs><filter id='fi'><feImage href='{png_uri}' width='40' height='10'/>\
                 </filter></defs>\
                 <rect width='40' height='10' filter='url(#fi)'/></svg>"
            ),
        ),
    ];

    for (label, svg) in a12_fallbacks {
        let normal = render(&format!("{svg}{MARK}"), &RenderOptions::default()).unwrap();
        assert!(normal.warnings.is_empty(), "{label}: {:?}", normal.warnings);
        assert_eq!(normal.svg_fallbacks.count, 1, "{label}");
        assert_eq!(normal.svg_fallbacks.pixels, 160 * 40, "{label}");
        assert_eq!(
            primary_image_dimensions(&normal.pdf),
            vec![(160, 40)],
            "{label}"
        );

        let strict_opts = RenderOptions {
            svg_vector_only: true,
            ..RenderOptions::default()
        };
        let strict = render(&format!("{svg}{MARK}"), &strict_opts).unwrap();
        assert_eq!(strict.warnings.len(), 1, "{label}: {:?}", strict.warnings);
        assert!(
            strict.warnings[0].contains("svg_vector_only"),
            "{label}: {:?}",
            strict.warnings
        );
        assert_eq!(strict.svg_fallbacks.count, 0, "{label}");
        assert_eq!(strict.svg_fallbacks.pixels, 0, "{label}");
        assert_eq!(image_count(&strict.pdf), 0, "{label}");
    }

    // A13: embedded raster `data:` URI inside a vector SVG.
    let embedded_svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>\
         <image href='{png_uri}' width='20' height='20'/></svg>"
    );
    let emb_normal = render(
        &format!("{embedded_svg}{embedded_svg}{embedded_svg}{MARK}"),
        &RenderOptions::default(),
    )
    .unwrap();
    assert!(emb_normal.warnings.is_empty(), "{:?}", emb_normal.warnings);
    assert_eq!(emb_normal.svg_fallbacks.count, 1);
    assert_eq!(emb_normal.svg_fallbacks.pixels, 4);
    assert_eq!(primary_image_dimensions(&emb_normal.pdf), vec![(2, 2)]);

    let emb_strict = render(
        &format!("{embedded_svg}{MARK}"),
        &RenderOptions {
            svg_vector_only: true,
            ..RenderOptions::default()
        },
    )
    .unwrap();
    assert_eq!(emb_strict.warnings.len(), 1, "{:?}", emb_strict.warnings);
    assert!(emb_strict.warnings[0].contains("svg_vector_only"));
    assert_eq!(emb_strict.svg_fallbacks.count, 0);
    assert_eq!(emb_strict.svg_fallbacks.pixels, 0);
    assert_eq!(image_count(&emb_strict.pdf), 0);

    // Deduplication across placements vs distinct sizes:
    let mut opts = RenderOptions::default();
    opts.assets
        .files
        .insert("g.svg".into(), gradient_svg(40, 10, "#D02020", "rep"));
    let three_same = render(
        "<img src='g.svg' width='40' height='10'>\
         <img src='g.svg' width='40' height='10'>\
         <img src='g.svg' width='40' height='10'>",
        &opts,
    )
    .unwrap();
    assert_eq!(three_same.svg_fallbacks.count, 1);
    assert_eq!(three_same.svg_fallbacks.pixels, 160 * 40);

    let two_sizes = render(
        "<img src='g.svg' width='40' height='10'>\
         <img src='g.svg' width='80' height='20'>",
        &opts,
    )
    .unwrap();
    assert_eq!(two_sizes.svg_fallbacks.count, 2);
    assert_eq!(two_sizes.svg_fallbacks.pixels, 160 * 40 + 320 * 80);

    // Hidden fallback is never committed -> (0, 0).
    let hidden = render("<img src='g.svg' style='visibility:hidden'>", &opts).unwrap();
    assert!(hidden.warnings.is_empty());
    assert_eq!(hidden.svg_fallbacks.count, 0);
    assert_eq!(hidden.svg_fallbacks.pixels, 0);
}

#[test]
fn rtl_image_function_on_svg_routes_through_fallback_and_obeys_strict_mode() {
    let mut opts = RenderOptions::default();
    opts.assets
        .files
        .insert("arrow.svg".into(), rect_svg(20, 20, "#2040D0"));
    let html = format!(
        "<div style=\"width:20px;height:20px;\
         background-image:image(rtl 'arrow.svg');\
         background-size:20px 20px;background-repeat:no-repeat\"></div>{MARK}"
    );
    // In LTR container, `image(rtl ...)` flips horizontally -> uses unified pixel route.
    let normal = render(&html, &opts).unwrap();
    assert!(normal.warnings.is_empty(), "{:?}", normal.warnings);
    assert_eq!(normal.svg_fallbacks.count, 1);
    assert_eq!(normal.svg_fallbacks.pixels, 80 * 80);
    assert_eq!(primary_image_dimensions(&normal.pdf), vec![(80, 80)]);

    // Under `svg_vector_only`, refused with warning and 0 images.
    opts.svg_vector_only = true;
    let strict = render(&html, &opts).unwrap();
    assert_eq!(strict.warnings.len(), 1, "{:?}", strict.warnings);
    assert!(strict.warnings[0].contains("svg_vector_only"));
    assert_eq!(strict.svg_fallbacks.count, 0);
    assert_eq!(strict.svg_fallbacks.pixels, 0);
    assert_eq!(image_count(&strict.pdf), 0);
}

#[test]
fn dual_refusal_for_pixels_and_path_segments_emits_coherent_draw_warning() {
    // Phase 7 owed item: when a fallback is refused for `max_svg_pixels` at one size (giving
    // its charges back) and then refused for another limit at another size, the draw-time
    // warning says `could not draw image` (not `could not decode image`) and both warnings are
    // coherent and distinct.
    let mut opts = RenderOptions::default();
    opts.limits.max_svg_path_segments = 12;
    opts.limits.max_svg_pixels = 6400;
    opts.assets
        .files
        .insert("a.svg".into(), gradient_svg(40, 10, "#D02020", "co"));
    opts.assets
        .files
        .insert("green.svg".into(), rect_svg(20, 20, "#20A030"));
    let out = render(
        &format!(
            "<img src='a.svg' width='400' height='100'>\
             <img src='green.svg'><img src='green.svg'>\
             <img src='a.svg' width='40' height='10'>{MARK}"
        ),
        &opts,
    )
    .unwrap();
    assert_eq!(out.warnings.len(), 2, "{:?}", out.warnings);
    assert!(
        out.warnings
            .iter()
            .any(|w| w.contains("`a.svg`") && w.contains("max_svg_pixels")),
        "{:?}",
        out.warnings
    );
    assert!(
        out.warnings.iter().any(|w| {
            w.contains("could not draw image `a.svg`") && w.contains("max_svg_path_segments")
        }),
        "{:?}",
        out.warnings
    );
    assert!(
        !out.warnings.iter().any(|w| w.contains("could not decode")),
        "draw-time refusal must not contradict decoding: {:?}",
        out.warnings
    );
    assert_eq!(out.svg_fallbacks.count, 0);
    assert_eq!(out.svg_fallbacks.pixels, 0);
}

#[test]
fn crop_excludes_offscreen_filter_pattern_warning_names_actual_limit_and_aliases_warn_glyphs() {
    // 1. A `#xywh=` crop showing only the left half of an SVG must NOT emit a false-positive
    //    "filter lies outside the image" warning for a valid filter in the uncropped right half.
    let sheet = b"<svg xmlns='http://www.w3.org/2000/svg' width='100' height='50'>\
        <defs><filter id='b'><feGaussianBlur stdDeviation='1'/></filter></defs>\
        <rect x='0' y='0' width='40' height='50' fill='#20A030'/>\
        <rect x='60' y='10' width='30' height='30' fill='#D02020' filter='url(#b)'/></svg>"
        .to_vec();
    let mut opts = RenderOptions::default();
    opts.assets.files.insert("sheet.svg".into(), sheet);
    let cropped = render(
        &format!(
            "<div style=\"width:40px;height:50px;\
             background-image:url('sheet.svg#xywh=0,0,40,50');\
             background-size:40px 50px;background-repeat:no-repeat\"></div>{MARK}"
        ),
        &opts,
    )
    .unwrap();
    assert!(
        cropped.warnings.is_empty(),
        "valid filter outside crop window must not warn: {:?}",
        cropped.warnings
    );
    assert_eq!(cropped.svg_fallbacks.count, 1);

    // 2. Pattern tile warning names `pattern tile limit` when the internal 16,777,216-pixel cap
    //    is tighter than `max_image_pixels`, and names `max_image_pixels` when that is tighter.
    let pat_svg = "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40'>\
        <defs><pattern id='p' width='1500' height='1500' patternUnits='userSpaceOnUse'>\
        <rect width='1500' height='1500' fill='#D02020'/></pattern></defs>\
        <rect width='40' height='40' fill='url(#p)'/></svg>";
    // At 4x scale, 1500x1500 -> 6000x6000 = 36,000,000 px: > 16,777,216 internal cap, < 100M default.
    let under_default = render(&format!("{pat_svg}{MARK}"), &RenderOptions::default()).unwrap();
    assert_eq!(
        under_default.warnings.len(),
        1,
        "{:?}",
        under_default.warnings
    );
    assert!(
        under_default.warnings[0].contains("pattern tile limit of 16777216"),
        "{:?}",
        under_default.warnings
    );
    let mut tight_img = RenderOptions::default();
    tight_img.limits.max_image_pixels = 1_000_000;
    let under_tight = render(&format!("{pat_svg}{MARK}"), &tight_img).unwrap();
    assert_eq!(under_tight.warnings.len(), 1, "{:?}", under_tight.warnings);
    assert!(
        under_tight.warnings[0].contains("`max_image_pixels` of 1000000"),
        "{:?}",
        under_tight.warnings
    );

    // 3. Aliased URLs sharing one RasterSource BOTH emit `max_svg_glyphs` warnings when a 2nd
    //    distinct size exceeds `max_svg_glyphs`.
    let txt_svg = b"<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
        <defs><linearGradient id='tg' spreadMethod='repeat'><stop offset='0' stop-color='#D02020'/>\
        <stop offset='1' stop-color='#2040D0'/></linearGradient></defs>\
        <rect width='40' height='20' fill='url(#tg)'/>\
        <text x='2' y='15' font-size='12' fill='#FFFFFF'>Hello</text></svg>"
        .to_vec();
    let mut g_opts = RenderOptions::default();
    g_opts.limits.max_svg_glyphs = 9;
    g_opts.assets.files.insert("a.svg".into(), txt_svg.clone());
    g_opts.assets.files.insert("b.svg".into(), txt_svg);
    let aliased = render(
        &format!(
            "<img src='a.svg' width='40' height='20'>\
             <img src='a.svg' width='80' height='40'>\
             <img src='b.svg' width='80' height='40'>{MARK}"
        ),
        &g_opts,
    )
    .unwrap();
    assert!(
        aliased
            .warnings
            .iter()
            .any(|w| w.contains("`a.svg`") && w.contains("max_svg_glyphs")),
        "{:?}",
        aliased.warnings
    );
    assert!(
        aliased
            .warnings
            .iter()
            .any(|w| w.contains("`b.svg`") && w.contains("max_svg_glyphs")),
        "{:?}",
        aliased.warnings
    );

    // 4. Vector SVG holding an embedded 10x10 PNG (100 px) cropped via `#xywh=` at 20x20 CSS px
    //    (80x80 = 6400 px) must NOT double-charge the 100 px embedded PNG against `max_svg_pixels`.
    let png10 = solid_png(10, 10, [40, 160, 80]);
    let emb_svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>\
         <image href='{}' width='20' height='20'/></svg>",
        data_uri_png(&png10)
    )
    .into_bytes();
    let mut e_opts = RenderOptions::default();
    e_opts.limits.max_svg_pixels = 100 + 6400;
    e_opts.assets.files.insert("emb.svg".into(), emb_svg);
    let emb_crop = render(
        &format!(
            "<div style=\"width:20px;height:20px;\
             background-image:url('emb.svg#xywh=0,0,10,10');\
             background-size:20px 20px;background-repeat:no-repeat\"></div>{MARK}"
        ),
        &e_opts,
    )
    .unwrap();
    assert!(
        emb_crop.warnings.is_empty(),
        "embedded raster must not be double-charged on #xywh= crop: {:?}",
        emb_crop.warnings
    );
    assert_eq!(emb_crop.svg_fallbacks.count, 1);

    // 5. Overflowing isolated `<g opacity="0.5">` whose `5w x 5h` layer exceeds 256M intermediate
    //    pixels is refused before rendering.
    let huge_layer = "<svg xmlns='http://www.w3.org/2000/svg' width='1000' height='1000'>\
        <defs><linearGradient id='hl' spreadMethod='repeat'><stop offset='0' stop-color='#D02020'/>\
        <stop offset='1' stop-color='#2040D0'/></linearGradient></defs>\
        <g opacity='0.5'><rect x='-4000' y='-4000' width='10000' height='10000' fill='url(#hl)'/></g></svg>";
    let layer_out = render(&format!("{huge_layer}{MARK}"), &RenderOptions::default()).unwrap();
    assert_eq!(layer_out.warnings.len(), 1, "{:?}", layer_out.warnings);
    assert!(
        layer_out.warnings[0].contains("intermediate rendering buffers"),
        "{:?}",
        layer_out.warnings
    );
    assert_eq!(image_count(&layer_out.pdf), 0);
    assert_eq!(count_color(&layer_out.pdf, MARK_COLOR), 1);
}

#[test]
fn ordinary_page_size_drop_shadow_draws_without_warning() {
    let svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"690\" height=\"660\" \
        viewBox=\"0 0 690 660\">\
        <defs><filter id=\"shadow\"><feDropShadow dx=\"4\" dy=\"4\" stdDeviation=\"4\" \
        flood-opacity=\".4\"/></filter></defs>\
        <rect x=\"20\" y=\"25\" width=\"650\" height=\"600\" rx=\"12\" fill=\"#dd1122\" \
        filter=\"url(#shadow)\"/>\
        </svg>"
        .to_vec();
    let mut opts = RenderOptions::default();
    opts.assets
        .files
        .insert("large-ordinary-shadow.svg".into(), svg);
    let html = format!(
        "<!doctype html><style>@page{{size:790px 900px;margin:20px}}body{{margin:0}}</style>\
         <p>Unrelated content</p><img src=\"large-ordinary-shadow.svg\">{MARK}"
    );
    let out = render(&html, &opts).unwrap();
    assert!(
        out.warnings.is_empty(),
        "ordinary page-size drop shadow must draw without warning: {:?}",
        out.warnings
    );
    assert_eq!(primary_image_dimensions(&out.pdf), vec![(2760, 2640)]);
    assert_eq!(out.svg_fallbacks.count, 1);
    assert_eq!(out.svg_fallbacks.pixels, 2760 * 2640);
    assert_eq!(count_color(&out.pdf, MARK_COLOR), 1);
}

#[test]
fn invisible_or_off_canvas_elements_do_not_trigger_renderer_failure_warnings() {
    // 1. Reviewer's off-canvas filtered shape: must draw with zero warnings.
    let off_canvas = b"<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"60\" height=\"30\" \
        viewBox=\"0 0 60 30\">\
        <defs><filter id=\"shadow\"><feDropShadow dx=\"1\" dy=\"1\" stdDeviation=\"1\"/></filter></defs>\
        <rect width=\"60\" height=\"30\" fill=\"red\"/>\
        <rect x=\"80\" y=\"5\" width=\"12\" height=\"12\" fill=\"blue\" filter=\"url(#shadow)\"/>\
        </svg>"
        .to_vec();
    let mut opts = RenderOptions::default();
    opts.assets
        .files
        .insert("off-canvas.svg".into(), off_canvas);
    let out = render(
        &format!(
            "<!doctype html><style>@page{{size:80px 50px;margin:0}}body{{margin:0}}</style>\
             <img src=\"off-canvas.svg\">{MARK}"
        ),
        &opts,
    )
    .unwrap();
    assert!(
        out.warnings.is_empty(),
        "off-canvas filtered element must emit no warning: {:?}",
        out.warnings
    );
    assert_eq!(primary_image_dimensions(&out.pdf), vec![(240, 120)]);

    // 2. Other invisible cases: off-canvas tiny pattern, off-canvas tiny filter subregion,
    //    fully clipped tiny pattern & outside filter, fill-opacity=0 tiny pattern, and
    //    pattern inside a clipPath (where paints are ignored).
    let silent_cases: &[(&str, &str)] = &[
        (
            "off-canvas-tiny-pattern",
            "<svg xmlns='http://www.w3.org/2000/svg' width='60' height='30' viewBox='0 0 60 30'>\
             <defs><pattern id='p' width='0.001' height='0.001' patternUnits='userSpaceOnUse'>\
             <rect width='1' height='1' fill='blue'/></pattern></defs>\
             <rect width='60' height='30' fill='red'/>\
             <rect x='80' y='5' width='12' height='12' fill='url(#p)'/></svg>",
        ),
        (
            "off-canvas-tiny-subregion",
            "<svg xmlns='http://www.w3.org/2000/svg' width='60' height='30' viewBox='0 0 60 30'>\
             <defs><filter id='f'>\
             <feGaussianBlur x='0' y='0' width='0.001' height='0.001' stdDeviation='1'/>\
             </filter></defs>\
             <rect width='60' height='30' fill='red'/>\
             <rect x='80' y='5' width='12' height='12' fill='blue' filter='url(#f)'/></svg>",
        ),
        (
            "fully-clipped-pattern-and-filter",
            "<svg xmlns='http://www.w3.org/2000/svg' width='60' height='30' viewBox='0 0 60 30'>\
             <defs>\
             <clipPath id='c'><rect x='0' y='0' width='10' height='10'/></clipPath>\
             <pattern id='p' width='0.001' height='0.001' patternUnits='userSpaceOnUse'>\
             <rect width='1' height='1' fill='blue'/></pattern>\
             <filter id='f' filterUnits='userSpaceOnUse' x='500' y='500' width='20' height='20'>\
             <feFlood flood-color='blue'/></filter></defs>\
             <rect width='60' height='30' fill='red'/>\
             <g clip-path='url(#c)'>\
             <rect x='30' y='15' width='10' height='10' fill='url(#p)'/>\
             <rect x='30' y='15' width='10' height='10' fill='green' filter='url(#f)'/>\
             </g></svg>",
        ),
        (
            "zero-fill-opacity-tiny-pattern",
            "<svg xmlns='http://www.w3.org/2000/svg' width='60' height='30' viewBox='0 0 60 30'>\
             <defs><pattern id='p' width='0.001' height='0.001' patternUnits='userSpaceOnUse'>\
             <rect width='1' height='1' fill='blue'/></pattern></defs>\
             <rect width='60' height='30' fill='red'/>\
             <rect width='20' height='20' fill='url(#p)' fill-opacity='0'/></svg>",
        ),
        (
            "pattern-inside-clip-path",
            "<svg xmlns='http://www.w3.org/2000/svg' width='60' height='30' viewBox='0 0 60 30'>\
             <defs>\
             <pattern id='p' width='0.001' height='0.001' patternUnits='userSpaceOnUse'>\
             <rect width='1' height='1' fill='blue'/></pattern>\
             <clipPath id='c'><rect width='30' height='30' fill='url(#p)'/>\
             <circle cx='40' cy='15' r='10' fill='url(#p)'/></clipPath></defs>\
             <rect width='60' height='30' fill='red' clip-path='url(#c)'/></svg>",
        ),
        (
            "display-none-and-zero-opacity-filter",
            "<svg xmlns='http://www.w3.org/2000/svg' width='60' height='30' viewBox='0 0 60 30'>\
             <defs><filter id='f' filterUnits='userSpaceOnUse' x='500' y='500' width='20' height='20'>\
             <feFlood flood-color='blue'/></filter></defs>\
             <rect width='60' height='30' fill='red'/>\
             <rect width='20' height='20' fill='blue' display='none' filter='url(#f)'/>\
             <rect width='20' height='20' fill='blue' opacity='0' filter='url(#f)'/></svg>",
        ),
    ];

    for (name, svg) in silent_cases {
        let mut case_opts = RenderOptions::default();
        case_opts
            .assets
            .files
            .insert(format!("{name}.svg"), svg.as_bytes().to_vec());
        let res = render(&format!("<img src='{name}.svg'>{MARK}"), &case_opts).unwrap();
        assert!(
            res.warnings.is_empty(),
            "invisible case `{name}` must emit no warning: {:?}",
            res.warnings
        );
    }
}

#[test]
fn over_limit_embedded_raster_refuses_entire_svg_on_vector_and_pixel_routes() {
    let png4 = base64_encode(&solid_png(4, 4, [0xD0, 0x20, 0x20]));
    let vector_svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>\
         <rect width='20' height='20' fill='#10B040'/>\
         <image href='data:image/png;base64,{png4}' width='10' height='10'/></svg>"
    );
    let pixel_svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>\
         <defs><linearGradient id='g' spreadMethod='repeat'><stop stop-color='#10B040'/>\
         <stop offset='1' stop-color='#2040D0'/></linearGradient></defs>\
         <rect width='20' height='20' fill='url(#g)'/>\
         <image href='data:image/png;base64,{png4}' width='10' height='10'/></svg>"
    );

    let mut opts = RenderOptions::default();
    opts.limits.max_image_pixels = 15;
    opts.assets
        .files
        .insert("embedded-vec.svg".into(), vector_svg.as_bytes().to_vec());
    opts.assets
        .files
        .insert("embedded-pix.svg".into(), pixel_svg.as_bytes().to_vec());

    // 1. Vector route (external <img>).
    let out_vec = render(&format!("<img src='embedded-vec.svg'>{MARK}"), &opts).unwrap();
    assert_eq!(out_vec.warnings.len(), 1, "{:?}", out_vec.warnings);
    assert!(
        out_vec.warnings[0].contains("max_image_pixels"),
        "{:?}",
        out_vec.warnings
    );
    assert_eq!(
        count_color(&out_vec.pdf, [0x10, 0xB0, 0x40]),
        0,
        "vector SVG with over-limit embedded raster must draw nothing of that SVG"
    );
    assert_eq!(image_count(&out_vec.pdf), 0);
    assert_eq!(out_vec.svg_fallbacks.count, 0);
    assert_eq!(count_color(&out_vec.pdf, MARK_COLOR), 1);

    // 2. Pixel route (external <img>).
    let out_pix = render(&format!("<img src='embedded-pix.svg'>{MARK}"), &opts).unwrap();
    assert_eq!(out_pix.warnings.len(), 1, "{:?}", out_pix.warnings);
    assert!(
        out_pix.warnings[0].contains("max_image_pixels"),
        "{:?}",
        out_pix.warnings
    );
    assert_eq!(
        image_count(&out_pix.pdf),
        0,
        "pixel-fallback SVG with over-limit embedded raster must draw nothing of that SVG"
    );
    assert_eq!(out_pix.svg_fallbacks.count, 0);
    assert_eq!(count_color(&out_pix.pdf, MARK_COLOR), 1);

    // 3. Inline <svg> (vector route and pixel route).
    let out_inline_vec = render(&format!("{vector_svg}{MARK}"), &opts).unwrap();
    assert_eq!(
        out_inline_vec.warnings.len(),
        1,
        "{:?}",
        out_inline_vec.warnings
    );
    assert!(out_inline_vec.warnings[0].contains("max_image_pixels"));
    assert_eq!(count_color(&out_inline_vec.pdf, [0x10, 0xB0, 0x40]), 0);
    assert_eq!(image_count(&out_inline_vec.pdf), 0);
    assert_eq!(count_color(&out_inline_vec.pdf, MARK_COLOR), 1);

    let out_inline_pix = render(&format!("{pixel_svg}{MARK}"), &opts).unwrap();
    assert_eq!(
        out_inline_pix.warnings.len(),
        1,
        "{:?}",
        out_inline_pix.warnings
    );
    assert!(out_inline_pix.warnings[0].contains("max_image_pixels"));
    assert_eq!(image_count(&out_inline_pix.pdf), 0);
    assert_eq!(count_color(&out_inline_pix.pdf, MARK_COLOR), 1);
}

#[test]
fn embedded_raster_reserves_svg_pixels_before_decoding() {
    // Build a PNG with a valid 4×4 header (16 pixels) and corrupted IDAT bytes so any call to
    // the full decoder fails with an invalid-image warning.
    let mut corrupt_png = solid_png(4, 4, [0xD0, 0x20, 0x20]);
    let len = corrupt_png.len();
    for byte in &mut corrupt_png[len - 20..len - 12] {
        *byte ^= 0xFF;
    }
    let corrupt_b64 = base64_encode(&corrupt_png);
    let valid_b64 = base64_encode(&solid_png(4, 4, [0x20, 0xA0, 0x30]));

    let corrupt_svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>\
         <rect width='20' height='20' fill='#10B040'/>\
         <image href='data:image/png;base64,{corrupt_b64}' width='10' height='10'/></svg>"
    )
    .into_bytes();
    let valid_svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>\
         <image href='data:image/png;base64,{valid_b64}' width='10' height='10'/></svg>"
    )
    .into_bytes();

    // 1. With max_svg_pixels = 0, header reservation (16 > 0) must fail BEFORE decoding, so no
    //    decode-error warning is produced and the entire SVG is refused for `max_svg_pixels`.
    let mut zero_opts = RenderOptions::default();
    zero_opts.limits.max_svg_pixels = 0;
    zero_opts
        .assets
        .files
        .insert("corrupt.svg".into(), corrupt_svg.clone());
    let zero_out = render(&format!("<img src='corrupt.svg'>{MARK}"), &zero_opts).unwrap();
    assert_eq!(zero_out.warnings.len(), 1, "{:?}", zero_out.warnings);
    assert!(
        zero_out.warnings[0].contains("max_svg_pixels"),
        "expected max_svg_pixels refusal before decode, got: {:?}",
        zero_out.warnings
    );
    assert!(
        !zero_out
            .warnings
            .iter()
            .any(|w| w.contains("could not decode")),
        "corrupt payload must not have been decoded when budget is 0: {:?}",
        zero_out.warnings
    );
    assert_eq!(count_color(&zero_out.pdf, [0x10, 0xB0, 0x40]), 0);
    assert_eq!(image_count(&zero_out.pdf), 0);
    assert_eq!(count_color(&zero_out.pdf, MARK_COLOR), 1);

    // 2. With max_svg_pixels = 16, the reservation succeeds so decoding runs and reports the
    //    corrupt image, then releases the unused 16 pixels so a subsequent valid 4×4 SVG fits.
    let mut fits_opts = RenderOptions::default();
    fits_opts.limits.max_svg_pixels = 16;
    fits_opts
        .assets
        .files
        .insert("corrupt.svg".into(), corrupt_svg);
    fits_opts.assets.files.insert("valid.svg".into(), valid_svg);
    let fits_out = render(
        &format!("<img src='corrupt.svg'><img src='valid.svg'>{MARK}"),
        &fits_opts,
    )
    .unwrap();
    assert!(
        fits_out
            .warnings
            .iter()
            .any(|w| w.contains("could not decode")),
        "corrupt PNG should be decoded and warned when budget allows: {:?}",
        fits_out.warnings
    );
    assert!(
        !fits_out
            .warnings
            .iter()
            .any(|w| w.contains("max_svg_pixels")),
        "unused pixels from failed decode must be released for valid.svg: {:?}",
        fits_out.warnings
    );
    assert_eq!(primary_image_dimensions(&fits_out.pdf), vec![(4, 4)]);
    assert_eq!(count_color(&fits_out.pdf, MARK_COLOR), 1);
}

#[test]
fn nested_svg_inside_isolated_layer_charges_active_layer_pixels() {
    let leaf_svg = b"<svg xmlns='http://www.w3.org/2000/svg' width='12' height='12'>\
        <rect width='12' height='12' fill='lime'/></svg>";
    let leaf_b64 = base64_encode(leaf_svg);
    let depth2_svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40'>\
         <rect width='40' height='40' fill='blue'/>\
         <image width='20' height='20' href='data:image/svg+xml;base64,{leaf_b64}'/></svg>"
    );
    let depth2_b64 = base64_encode(depth2_svg.as_bytes());

    // 1. Ordinary reviewer `nested.html` (40×40 -> 160×160, layer 244×244) must still draw
    //    cleanly with zero warnings.
    let ordinary_nested = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40' viewBox='0 0 40 40'>\
         <defs><linearGradient id='g' spreadMethod='repeat'><stop stop-color='red'/>\
         <stop offset='1' stop-color='blue'/></linearGradient></defs>\
         <g opacity='.6'><rect width='60' height='60' fill='url(#g)'/>\
         <image x='3' y='4' width='12' height='12' href='data:image/svg+xml;base64,{leaf_b64}'/>\
         </g></svg>"
    )
    .into_bytes();
    let mut ord_opts = RenderOptions::default();
    ord_opts
        .assets
        .files
        .insert("nested.svg".into(), ordinary_nested);
    let ord_out = render(&format!("<img src='nested.svg'>{MARK}"), &ord_opts).unwrap();
    assert!(ord_out.warnings.is_empty(), "{:?}", ord_out.warnings);
    assert_eq!(primary_image_dimensions(&ord_out.pdf), vec![(160, 160)]);
    assert_eq!(ord_out.svg_fallbacks.count, 1);

    // 2. Large overflowing isolated layer (700×700 -> 2800×2800 output, 14000×14000 = 196 MP
    //    layer) containing a nested SVG (depth 1 and depth 2) must be refused BEFORE rendering
    //    because each nested SVG allocates a layer-sized pixmap (196 MP each, > ceiling).
    for (name, inner_b64) in [
        ("nested-700-d1.svg", &leaf_b64),
        ("nested-700-d2.svg", &depth2_b64),
    ] {
        let large_nested = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='700' height='700' \
             viewBox='0 0 700 700'>\
             <defs><linearGradient id='g' spreadMethod='repeat'><stop stop-color='red'/>\
             <stop offset='1' stop-color='blue'/></linearGradient></defs>\
             <g opacity='.6'><rect x='-2000' y='-2000' width='5000' height='5000' fill='url(#g)'/>\
             <image x='3' y='4' width='12' height='12' \
             href='data:image/svg+xml;base64,{inner_b64}'/></g></svg>"
        )
        .into_bytes();
        let mut opts = RenderOptions::default();
        opts.assets.files.insert(name.into(), large_nested);
        let out = render(
            &format!(
                "<style>@page{{size:800px 800px;margin:0}}body{{margin:0}}</style>\
                 <img src='{name}'>{MARK}"
            ),
            &opts,
        )
        .unwrap();
        assert_eq!(out.warnings.len(), 1, "{name}: {:?}", out.warnings);
        assert!(
            out.warnings[0].contains("intermediate rendering buffers"),
            "{name}: {:?}",
            out.warnings
        );
        assert_eq!(image_count(&out.pdf), 0, "{name} must not render");
        assert_eq!(out.svg_fallbacks.count, 0, "{name}");
        assert_eq!(count_color(&out.pdf, MARK_COLOR), 1, "{name}");
    }
}

#[test]
fn lowering_pixel_limits_scales_down_intermediate_buffer_ceiling() {
    // 300×300 -> 1200×1200 = 1.44 MP output (fits under 4 MP), but the overflowing isolated
    // group allocates a 5w×5h = 6000×6000 = 36 MP layer (37.44 MP total).
    let svg = b"<svg xmlns='http://www.w3.org/2000/svg' width='300' height='300'>\
        <defs><linearGradient id='g' spreadMethod='repeat'><stop stop-color='#D02020'/>\
        <stop offset='1' stop-color='#2040D0'/></linearGradient></defs>\
        <g opacity='0.5'><rect x='-2000' y='-2000' width='5000' height='5000' fill='url(#g)'/>\
        </g></svg>"
        .to_vec();

    // 1. Lowering max_svg_pixels to 4,000,000 scales the intermediate ceiling to 16,000,000.
    let mut svg_cap_opts = RenderOptions::default();
    svg_cap_opts.limits.max_svg_pixels = 4_000_000;
    svg_cap_opts
        .assets
        .files
        .insert("layer36m.svg".into(), svg.clone());
    let out_svg = render(&format!("<img src='layer36m.svg'>{MARK}"), &svg_cap_opts).unwrap();
    assert_eq!(out_svg.warnings.len(), 1, "{:?}", out_svg.warnings);
    assert!(
        out_svg.warnings[0].contains("intermediate rendering buffers")
            && out_svg.warnings[0].contains("16000000"),
        "lowering max_svg_pixels must scale intermediate ceiling to 16000000: {:?}",
        out_svg.warnings
    );
    assert_eq!(image_count(&out_svg.pdf), 0);
    assert_eq!(count_color(&out_svg.pdf, MARK_COLOR), 1);

    // 2. Lowering max_image_pixels to 4,000,000 likewise scales the intermediate ceiling to 16,000,000.
    let mut img_cap_opts = RenderOptions::default();
    img_cap_opts.limits.max_image_pixels = 4_000_000;
    img_cap_opts.assets.files.insert("layer36m.svg".into(), svg);
    let out_img = render(&format!("<img src='layer36m.svg'>{MARK}"), &img_cap_opts).unwrap();
    assert_eq!(out_img.warnings.len(), 1, "{:?}", out_img.warnings);
    assert!(
        out_img.warnings[0].contains("intermediate rendering buffers")
            && out_img.warnings[0].contains("16000000"),
        "lowering max_image_pixels must scale intermediate ceiling to 16000000: {:?}",
        out_img.warnings
    );
    assert_eq!(image_count(&out_img.pdf), 0);
    assert_eq!(count_color(&out_img.pdf, MARK_COLOR), 1);

    // 3. Control: a small filtered icon (60×60 -> 240×240 = 57,600 px) still draws under a
    //    tight max_svg_pixels = 100,000 budget thanks to the small-icon allowance floor.
    let small_icon = b"<svg xmlns='http://www.w3.org/2000/svg' width='60' height='60'>\
        <defs><filter id='s'><feDropShadow dx='2' dy='2' stdDeviation='2'/></filter></defs>\
        <rect x='10' y='10' width='40' height='40' fill='#D02020' filter='url(#s)'/></svg>"
        .to_vec();
    let mut small_opts = RenderOptions::default();
    small_opts.limits.max_svg_pixels = 100_000;
    small_opts
        .assets
        .files
        .insert("small.svg".into(), small_icon);
    let out_small = render(&format!("<img src='small.svg'>{MARK}"), &small_opts).unwrap();
    assert!(
        out_small.warnings.is_empty(),
        "small filtered icon under tight budget must draw: {:?}",
        out_small.warnings
    );
    assert_eq!(primary_image_dimensions(&out_small.pdf), vec![(240, 240)]);
}

#[test]
fn isolated_layer_inside_pattern_and_rotated_filter_groups_are_refused() {
    // Finding 1: isolated layer inside a 1×1 pattern retains the parent clamp and must be refused
    // at default limits (419.4 MP > 256 MP) and at lowered limits (144 MP > 24 MP).
    let pattern_1024 = b"<svg xmlns='http://www.w3.org/2000/svg' width='1024' height='1024' \
        viewBox='0 0 1024 1024'>\
        <defs><pattern id='p' width='1' height='1' patternUnits='userSpaceOnUse'>\
        <g opacity='0.5'><rect x='-10000' y='-10000' width='20000' height='20000' fill='red'/>\
        </g></pattern></defs>\
        <rect width='1024' height='1024' fill='url(#p)'/></svg>"
        .to_vec();
    let mut opts1 = RenderOptions::default();
    opts1
        .assets
        .files
        .insert("pattern-layer-1024.svg".into(), pattern_1024);
    let out1 = render(
        &format!(
            "<style>@page{{size:1200px 1200px;margin:0}}body{{margin:0}}</style>\
             <img src='pattern-layer-1024.svg'>{MARK}"
        ),
        &opts1,
    )
    .unwrap();
    assert_eq!(
        out1.svg_fallbacks.count, 0,
        "default pattern layer: {:?}",
        out1.warnings
    );
    assert_eq!(image_count(&out1.pdf), 0);
    assert!(
        out1.warnings
            .iter()
            .any(|w| w.contains("intermediate rendering buffers")),
        "expected intermediate buffer refusal: {:?}",
        out1.warnings
    );
    assert_eq!(count_color(&out1.pdf, MARK_COLOR), 1);

    let pattern_low = b"<svg xmlns='http://www.w3.org/2000/svg' width='600' height='600' \
        viewBox='0 0 600 600'>\
        <defs><pattern id='p' width='1' height='1' patternUnits='userSpaceOnUse'>\
        <g opacity='0.5'><g opacity='0.5'>\
        <rect x='-10000' y='-10000' width='20000' height='20000' fill='red'/>\
        </g></g></pattern></defs>\
        <rect width='600' height='600' fill='url(#p)'/></svg>"
        .to_vec();
    let mut opts1_low = RenderOptions::default();
    opts1_low.limits.max_svg_pixels = 6_000_000;
    opts1_low.limits.max_image_pixels = 6_000_000;
    opts1_low
        .assets
        .files
        .insert("pattern-layer-2x.svg".into(), pattern_low);
    let out1_low = render(
        &format!(
            "<style>@page{{size:800px 800px;margin:0}}body{{margin:0}}</style>\
             <img src='pattern-layer-2x.svg'>{MARK}"
        ),
        &opts1_low,
    )
    .unwrap();
    assert_eq!(
        out1_low.svg_fallbacks.count, 0,
        "lowered pattern layer: {:?}",
        out1_low.warnings
    );
    assert_eq!(image_count(&out1_low.pdf), 0);
    assert!(
        out1_low
            .warnings
            .iter()
            .any(|w| w.contains("intermediate rendering buffers")),
        "expected intermediate buffer refusal: {:?}",
        out1_low.warnings
    );
    assert_eq!(count_color(&out1_low.pdf, MARK_COLOR), 1);

    // Finding 2: nested rotated filtered groups expand the clamp at every level and must be
    // refused both at default limits and at lowered limits (200k -> 4 MP floor).
    let rotated_low = b"<svg xmlns='http://www.w3.org/2000/svg' width='80' height='80' \
        viewBox='0 0 80 80'>\
        <defs><filter id='f' filterUnits='userSpaceOnUse' x='0' y='0' width='10' height='10'>\
        <feOffset dx='0' dy='0'/></filter></defs>\
        <g filter='url(#f)' transform='rotate(45)'>\
        <g filter='url(#f)' transform='rotate(45)'>\
        <g filter='url(#f)' transform='rotate(45)'>\
        <g filter='url(#f)' transform='rotate(45)'>\
        <g filter='url(#f)' transform='rotate(45)'>\
        <g filter='url(#f)' transform='rotate(45)'>\
        <g filter='url(#f)' transform='rotate(45)'>\
        <g opacity='0.5'><rect x='-10000' y='-10000' width='20000' height='20000' fill='blue'/>\
        </g></g></g></g></g></g></g></g></svg>"
        .to_vec();
    let mut opts2_low = RenderOptions::default();
    opts2_low.limits.max_svg_pixels = 200_000;
    opts2_low.limits.max_image_pixels = 200_000;
    opts2_low
        .assets
        .files
        .insert("rotated-maxbbox-low.svg".into(), rotated_low);
    let out2_low = render(
        &format!(
            "<style>@page{{size:200px 200px;margin:0}}body{{margin:0}}</style>\
             <img src='rotated-maxbbox-low.svg'>{MARK}"
        ),
        &opts2_low,
    )
    .unwrap();
    assert_eq!(
        out2_low.svg_fallbacks.count, 0,
        "rotated filtered groups: {:?}",
        out2_low.warnings
    );
    assert_eq!(image_count(&out2_low.pdf), 0);
    assert!(
        out2_low
            .warnings
            .iter()
            .any(|w| w.contains("intermediate rendering buffers")),
        "expected intermediate buffer refusal: {:?}",
        out2_low.warnings
    );
    assert_eq!(count_color(&out2_low.pdf, MARK_COLOR), 1);
}

#[test]
fn repeated_and_nested_patterns_are_refused_before_rendering() {
    // Finding 3a: 100 flat sibling uses of a 500×500 pattern (400 MP cumulative tiles).
    let mut flat = String::from(
        "<svg xmlns='http://www.w3.org/2000/svg' width='500' height='500'>\
         <defs><pattern id='p' width='500' height='500' patternUnits='userSpaceOnUse'>\
         <circle cx='250' cy='250' r='200' fill='rgba(255,0,0,0.3)' stroke='blue' stroke-width='4'/>\
         </pattern></defs>",
    );
    for _ in 0..100 {
        flat.push_str("<rect width='500' height='500' fill='url(#p)'/>");
    }
    flat.push_str("</svg>");

    // Finding 3b: 3-level nested pattern fan-out (20 × 10 = 200 leaf 2000×2000 tiles).
    let mut nested = String::from(
        "<svg xmlns='http://www.w3.org/2000/svg' width='500' height='500'><defs>\
         <pattern id='p3' width='500' height='500' patternUnits='userSpaceOnUse'>\
         <circle cx='250' cy='250' r='200' fill='rgba(255,0,0,0.3)' stroke='blue' stroke-width='5'/>\
         </pattern><pattern id='p2' width='10' height='10' patternUnits='userSpaceOnUse'>",
    );
    for _ in 0..10 {
        nested.push_str("<rect width='10' height='10' fill='url(#p3)'/>");
    }
    nested.push_str(
        "</pattern><pattern id='p1' width='10' height='10' patternUnits='userSpaceOnUse'>",
    );
    for _ in 0..20 {
        nested.push_str("<rect width='10' height='10' fill='url(#p2)'/>");
    }
    nested.push_str("</pattern></defs><rect width='500' height='500' fill='url(#p1)'/></svg>");

    for (name, bytes) in [
        ("flat-100.svg", flat.into_bytes()),
        ("fanout-200.svg", nested.into_bytes()),
    ] {
        let mut opts = RenderOptions::default();
        opts.limits.timeout = Some(std::time::Duration::from_secs(1));
        opts.assets.files.insert(name.into(), bytes);
        let out = render(
            &format!(
                "<style>@page{{size:600px 600px;margin:0}}body{{margin:0}}</style>\
                 <img src='{name}'>{MARK}"
            ),
            &opts,
        )
        .expect("must refuse before rendering rather than timing out");
        assert_eq!(out.svg_fallbacks.count, 0, "{name}: {:?}", out.warnings);
        assert_eq!(image_count(&out.pdf), 0, "{name}");
        assert!(
            out.warnings
                .iter()
                .any(|w| w.contains("work exceeds the limit")),
            "{name}: {:?}",
            out.warnings
        );
        assert_eq!(count_color(&out.pdf, MARK_COLOR), 1, "{name}");
    }
}

#[test]
fn pathological_dash_expansion_is_refused_before_rendering() {
    // 1. Lowered limits + butt cap tiny dasharray (reviewer probe 1): refused on intermediate mem.
    let butt_low = b"<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>\
        <defs><linearGradient id='g'><stop offset='0%' stop-color='red'/>\
        <stop offset='100%' stop-color='blue'/></linearGradient></defs>\
        <path d='M0 0 L140 140' stroke='url(#g)' stroke-width='4' \
        stroke-dasharray='0.0001 0.0001'/></svg>"
        .to_vec();
    let mut opts_low = RenderOptions::default();
    opts_low.limits.max_svg_pixels = 200_000;
    opts_low.limits.max_image_pixels = 200_000;
    opts_low
        .assets
        .files
        .insert("dash-butt-low.svg".into(), butt_low);
    let out_low = render(
        &format!(
            "<style>@page{{size:200px 200px;margin:0}}body{{margin:0}}</style>\
             <img src='dash-butt-low.svg'>{MARK}"
        ),
        &opts_low,
    )
    .unwrap();
    assert_eq!(out_low.svg_fallbacks.count, 0, "{:?}", out_low.warnings);
    assert_eq!(image_count(&out_low.pdf), 0);
    assert!(
        out_low
            .warnings
            .iter()
            .any(|w| w.contains("intermediate rendering buffers")),
        "expected intermediate buffer refusal: {:?}",
        out_low.warnings
    );
    assert_eq!(count_color(&out_low.pdf, MARK_COLOR), 1);

    // 2. Default limits + round cap tiny dasharray: refused on work budget before rendering.
    let round_def = b"<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>\
        <defs><linearGradient id='g'><stop offset='0%' stop-color='red'/>\
        <stop offset='100%' stop-color='blue'/></linearGradient></defs>\
        <path d='M0 0 L100 100' stroke='url(#g)' stroke-width='4' stroke-linecap='round' \
        stroke-dasharray='0.0004 0.0004'/></svg>"
        .to_vec();
    let mut opts_def = RenderOptions::default();
    opts_def.limits.timeout = Some(std::time::Duration::from_secs(2));
    opts_def
        .assets
        .files
        .insert("dash-round-def.svg".into(), round_def);
    let out_def = render(
        &format!(
            "<style>@page{{size:200px 200px;margin:0}}body{{margin:0}}</style>\
             <img src='dash-round-def.svg'>{MARK}"
        ),
        &opts_def,
    )
    .expect("must refuse before rendering rather than timing out");
    assert_eq!(out_def.svg_fallbacks.count, 0, "{:?}", out_def.warnings);
    assert_eq!(image_count(&out_def.pdf), 0);
    assert!(
        out_def
            .warnings
            .iter()
            .any(|w| w.contains("work exceeds the limit")),
        "expected work budget refusal: {:?}",
        out_def.warnings
    );
    assert_eq!(count_color(&out_def.pdf, MARK_COLOR), 1);

    // 3. Control: ordinary dotted page border with round caps renders with zero warnings.
    let dotted = b"<svg xmlns='http://www.w3.org/2000/svg' width='700' height='940'>\
        <defs><linearGradient id='g' spreadMethod='repeat'><stop offset='0%' stop-color='#224488'/>\
        <stop offset='100%' stop-color='#448822'/></linearGradient></defs>\
        <rect x='20' y='20' width='660' height='900' fill='url(#g)' fill-opacity='0.05' \
        stroke='#222' stroke-width='2' stroke-linecap='round' stroke-dasharray='1 3'/></svg>"
        .to_vec();
    let mut opts_ok = RenderOptions::default();
    opts_ok
        .assets
        .files
        .insert("dotted-border.svg".into(), dotted);
    let out_ok = render(
        "<style>@page{size:720px 960px;margin:0}body{margin:0}</style>\
         <img src='dotted-border.svg'>",
        &opts_ok,
    )
    .unwrap();
    assert_eq!(out_ok.svg_fallbacks.count, 1);
    assert!(out_ok.warnings.is_empty(), "{:?}", out_ok.warnings);
}

#[test]
fn high_segment_paths_in_patterns_and_clips_are_refused_before_rendering() {
    let make_curves = |n: usize| -> String {
        let mut d = String::with_capacity(n * 18 + 8);
        d.push_str("M0 0");
        for i in 0..n {
            let x = i % 10;
            let y = (i * 3) % 10;
            d.push_str(&format!(
                " C{x} {y} {} {} {} {}",
                (x + 3) % 10,
                (y + 5) % 10,
                (x + 1) % 10,
                (y + 2) % 10
            ));
        }
        d
    };

    // 1. High-segment clipPath inside a 10×10 pattern used 950 times (reviewer probe 2b).
    let curves_1950 = make_curves(1950);
    let mut clip_pat = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='200'><defs>\
         <clipPath id='c'><path d='{curves_1950}'/></clipPath>\
         <pattern id='p' width='10' height='10' patternUnits='userSpaceOnUse'>\
         <g clip-path='url(#c)'><rect width='10' height='10' fill='red'/></g>\
         </pattern></defs>"
    );
    for _ in 0..950 {
        clip_pat.push_str("<rect width='10' height='10' fill='url(#p)'/>");
    }
    clip_pat.push_str("</svg>");

    // 2. High-segment round-stroked path inside a 10×10 pattern used 1,000 times (reviewer probe 2a).
    let curves_1900 = make_curves(1900);
    let mut stroke_pat = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='200'><defs>\
         <pattern id='p' width='10' height='10' patternUnits='userSpaceOnUse'>\
         <path d='{curves_1900}' fill='none' stroke='red' stroke-width='3' \
         stroke-linejoin='round' stroke-linecap='round'/></pattern></defs>"
    );
    for _ in 0..1000 {
        stroke_pat.push_str("<rect width='10' height='10' fill='url(#p)'/>");
    }
    stroke_pat.push_str("</svg>");

    for (name, bytes) in [
        ("clip-pat-curves.svg", clip_pat.into_bytes()),
        ("stroke-pat-curves.svg", stroke_pat.into_bytes()),
    ] {
        let mut opts = RenderOptions::default();
        opts.limits.timeout = Some(std::time::Duration::from_secs(1));
        opts.assets.files.insert(name.into(), bytes);
        let out = render(
            &format!(
                "<style>@page{{size:240px 240px;margin:0}}body{{margin:0}}</style>\
                 <img src='{name}'>{MARK}"
            ),
            &opts,
        )
        .expect("must refuse before rendering rather than timing out");
        assert_eq!(out.svg_fallbacks.count, 0, "{name}: {:?}", out.warnings);
        assert_eq!(image_count(&out.pdf), 0, "{name}");
        assert!(
            out.warnings
                .iter()
                .any(|w| w.contains("work exceeds the limit")),
            "{name}: {:?}",
            out.warnings
        );
        assert_eq!(count_color(&out.pdf, MARK_COLOR), 1, "{name}");
    }
}

#[test]
fn oversized_stroked_curves_are_refused_and_ordinary_curves_render() {
    // 1. Stroked curves far exceeding 65,536 device pixels are refused quickly with work warning.
    let huge_curve = b"<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>\
        <defs><linearGradient id='g'><stop offset='0%' stop-color='red'/>\
        <stop offset='100%' stop-color='blue'/></linearGradient></defs>\
        <g transform='scale(1000000)'><path d='M0 0 C10 0 10 10 0 10' fill='none' \
        stroke='url(#g)' stroke-width='2'/></g></svg>"
        .to_vec();
    let mut opts_refuse = RenderOptions::default();
    opts_refuse.limits.timeout = Some(std::time::Duration::from_secs(1));
    opts_refuse
        .assets
        .files
        .insert("huge-stroked-curve.svg".into(), huge_curve);
    let out_refuse = render(
        &format!(
            "<style>@page{{size:160px 160px;margin:0}}body{{margin:0}}</style>\
             <img src='huge-stroked-curve.svg'>{MARK}"
        ),
        &opts_refuse,
    )
    .expect("oversized stroked curve must be refused rather than timing out");
    assert_eq!(
        out_refuse.svg_fallbacks.count, 0,
        "{:?}",
        out_refuse.warnings
    );
    assert_eq!(image_count(&out_refuse.pdf), 0);
    assert!(
        out_refuse
            .warnings
            .iter()
            .any(|w| w.contains("work exceeds the limit")),
        "expected work-limit warning: {:?}",
        out_refuse.warnings
    );
    assert_eq!(count_color(&out_refuse.pdf, MARK_COLOR), 1);

    // 2. Ordinary stroked curves at page size and at the largest fallback size render cleanly.
    let page_svg = b"<svg xmlns='http://www.w3.org/2000/svg' width='700' height='940'>\
        <defs><linearGradient id='g'><stop offset='0%' stop-color='#224488'/>\
        <stop offset='100%' stop-color='#448822'/></linearGradient></defs>\
        <path d='M20 20 C240 20 460 920 680 920 Q350 470 20 920' fill='none' \
        stroke='url(#g)' stroke-width='4' stroke-linecap='round'/></svg>"
        .to_vec();
    let max_svg = b"<svg xmlns='http://www.w3.org/2000/svg' width='1024' height='1024'>\
        <defs><linearGradient id='g'><stop offset='0%' stop-color='#224488'/>\
        <stop offset='100%' stop-color='#448822'/></linearGradient></defs>\
        <path d='M16 16 C350 16 670 1008 1008 1008 Q512 512 16 1008' fill='none' \
        stroke='url(#g)' stroke-width='8' stroke-linecap='round'/></svg>"
        .to_vec();
    for (name, page_css, bytes) in [
        ("page-curves.svg", "720px 960px", page_svg),
        ("max-curves.svg", "1040px 1040px", max_svg),
    ] {
        let mut opts = RenderOptions::default();
        opts.assets.files.insert(name.into(), bytes);
        let out = render(
            &format!(
                "<style>@page{{size:{page_css};margin:0}}body{{margin:0}}</style>\
                 <img src='{name}'>"
            ),
            &opts,
        )
        .unwrap();
        assert_eq!(out.svg_fallbacks.count, 1, "{name}: {:?}", out.warnings);
        assert!(out.warnings.is_empty(), "{name}: {:?}", out.warnings);
    }
}

#[test]
fn per_contour_dash_patterns_are_refused_before_rendering() {
    let grad = "<defs><linearGradient id='g'><stop offset='0%' stop-color='red'/>\
        <stop offset='100%' stop-color='blue'/></linearGradient></defs>";

    // 1. Many short contours with a long dash period under lowered limits.
    let mut short_100k = String::with_capacity(100_000 * 18);
    for _ in 0..100_000 {
        short_100k.push_str("M10 10 L10.01 10.01 ");
    }
    let short_svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>{grad}\
         <path d='{short_100k}' fill='none' stroke='url(#g)' stroke-width='4' \
         stroke-dasharray='0.001 1000000'/></svg>"
    );
    let mut opts_low = RenderOptions::default();
    opts_low.limits.max_image_pixels = 200_000;
    opts_low.limits.max_svg_pixels = 200_000;
    opts_low.limits.timeout = Some(std::time::Duration::from_secs(1));
    opts_low
        .assets
        .files
        .insert("short-contours.svg".into(), short_svg.into_bytes());
    let out_low = render(
        &format!(
            "<style>@page{{size:160px 160px;margin:0}}body{{margin:0}}</style>\
             <img src='short-contours.svg'>{MARK}"
        ),
        &opts_low,
    )
    .expect("short-contour dash pattern must be refused before rendering");
    assert_eq!(out_low.svg_fallbacks.count, 0, "{:?}", out_low.warnings);
    assert_eq!(image_count(&out_low.pdf), 0);
    assert!(
        out_low
            .warnings
            .iter()
            .any(|w| w.contains("intermediate rendering buffers")),
        "expected intermediate buffer warning: {:?}",
        out_low.warnings
    );
    assert_eq!(count_color(&out_low.pdf, MARK_COLOR), 1);

    // 2. Tiny dash entries inside a long period across 60 contours at default limits.
    let mut tiny_da = String::with_capacity(10_000 * 7 + 20);
    for _ in 0..10_000 {
        tiny_da.push_str("0.0001 ");
    }
    tiny_da.push_str("10000000 10000000");
    let mut c60 = String::with_capacity(60 * 14);
    for _ in 0..60 {
        c60.push_str("M10 10 L12 12 ");
    }
    let tiny_svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>{grad}\
         <path d='{c60}' fill='none' stroke='url(#g)' stroke-width='4' \
         stroke-linecap='round' stroke-dasharray='{tiny_da}'/></svg>"
    );
    let mut opts_def = RenderOptions::default();
    opts_def.limits.timeout = Some(std::time::Duration::from_secs(1));
    opts_def
        .assets
        .files
        .insert("tiny-dash-long-period.svg".into(), tiny_svg.into_bytes());
    let out_def = render(
        &format!(
            "<style>@page{{size:160px 160px;margin:0}}body{{margin:0}}</style>\
             <img src='tiny-dash-long-period.svg'>{MARK}"
        ),
        &opts_def,
    )
    .expect("tiny dash entries inside a long period must be refused before rendering");
    assert_eq!(out_def.svg_fallbacks.count, 0, "{:?}", out_def.warnings);
    assert_eq!(image_count(&out_def.pdf), 0);
    assert!(
        out_def
            .warnings
            .iter()
            .any(|w| w.contains("work exceeds the limit")),
        "expected work-limit warning: {:?}",
        out_def.warnings
    );
    assert_eq!(count_color(&out_def.pdf, MARK_COLOR), 1);
}

#[test]
fn inline_overflow_visible_checks_stroked_curves_before_bounding_box() {
    // 1. Inline <svg style="overflow:visible"> with oversized stroked cubics must be refused
    //    before `usvg` computes `abs_layer_bounding_box()` (which would otherwise stroke every
    //    curve at scale 1 before `inspect_tree` runs).
    let mut path_d = String::new();
    for _ in 0..8 {
        path_d.push_str(
            "M14400000 -97600000 C-80500000 62100000 1000000 -99400000 -5700000 -20800000 ",
        );
    }
    let html = format!(
        "<style>@page{{size:160px 160px;margin:0}}body{{margin:0}}</style>\
         <svg xmlns='http://www.w3.org/2000/svg' width='100' height='100' style='overflow:visible'>\
         <defs><linearGradient id='g'><stop offset='0%' stop-color='red'/>\
         <stop offset='100%' stop-color='blue'/></linearGradient></defs>\
         <rect width='1' height='1' fill='url(#g)'/>\
         <path d='{path_d}' fill='none' stroke='url(#g)' stroke-width='319000000'/></svg>{MARK}"
    );
    let mut opts = RenderOptions::default();
    opts.limits.timeout = Some(std::time::Duration::from_millis(500));
    let out = render(&html, &opts).expect(
        "oversized stroked curve in inline overflow:visible SVG must refuse before timeout",
    );
    assert_eq!(out.svg_fallbacks.count, 0, "{:?}", out.warnings);
    assert_eq!(image_count(&out.pdf), 0);
    assert!(
        out.warnings
            .iter()
            .any(|w| w.contains("work exceeds the limit")),
        "expected work-limit warning: {:?}",
        out.warnings
    );
    assert_eq!(count_color(&out.pdf, MARK_COLOR), 1);

    // 2. Control: ordinary inline <svg style="overflow:visible"> with an overflowing stroked curve
    //    still expands its overflow extent and renders cleanly with zero warnings.
    let ok_html = "<style>@page{size:160px 160px;margin:0}body{margin:0}</style>\
         <svg xmlns='http://www.w3.org/2000/svg' width='40' height='40' style='overflow:visible'>\
         <defs><linearGradient id='g'><stop offset='0%' stop-color='#224488'/>\
         <stop offset='100%' stop-color='#448822'/></linearGradient></defs>\
         <path d='M4 20 C30 4 60 36 80 20' fill='none' stroke='url(#g)' stroke-width='4'/></svg>";
    let out_ok = render(ok_html, &RenderOptions::default()).unwrap();
    assert_eq!(out_ok.svg_fallbacks.count, 1, "{:?}", out_ok.warnings);
    assert!(
        out_ok.svg_fallbacks.pixels > 160 * 160,
        "overflowing curve must expand fallback extent beyond 40×40 viewport: {}",
        out_ok.svg_fallbacks.pixels
    );
    assert!(out_ok.warnings.is_empty(), "{:?}", out_ok.warnings);
}

#[test]
fn page_size_real_drawings_render_with_zero_warnings() {
    let blur = "<defs><filter id='b'><feGaussianBlur stdDeviation='2'/></filter></defs>\
        <rect x='10' y='10' width='40' height='20' fill='#ccc' filter='url(#b)'/>";

    let mut dashed_curves =
        format!("<svg xmlns='http://www.w3.org/2000/svg' width='700' height='940'>{blur}");
    for p in 0..250 {
        let x0 = (p % 10) as f32 * 66.0 + 20.0;
        let y0 = (p / 10) as f32 * 35.0 + 40.0;
        dashed_curves.push_str(&format!("<path d='M{x0:.1} {y0:.1}"));
        for s in 0..10 {
            let x = x0 + s as f32 * 6.0;
            let y = y0 + if s % 2 == 0 { 8.0 } else { -8.0 };
            dashed_curves.push_str(&format!(
                " C{:.1} {:.1} {:.1} {:.1} {:.1} {:.1}",
                x + 2.0,
                y,
                x + 4.0,
                y0,
                x + 6.0,
                y0
            ));
        }
        dashed_curves.push_str(
            "' fill='none' stroke='#335577' stroke-width='1.5' \
             stroke-linecap='round' stroke-dasharray='4 2'/>",
        );
    }
    dashed_curves.push_str("</svg>");

    let mut round_polylines =
        format!("<svg xmlns='http://www.w3.org/2000/svg' width='700' height='940'>{blur}");
    for p in 0..400 {
        let x0 = (p % 20) as f32 * 33.0 + 20.0;
        let y0 = (p / 20) as f32 * 44.0 + 40.0;
        round_polylines.push_str(&format!("<path d='M{x0:.1} {y0:.1}"));
        for s in 0..50 {
            let dx = (s % 10) as f32 * 2.8;
            let dy = (s / 10) as f32 * 6.0 + (s % 2) as f32 * 1.5;
            round_polylines.push_str(&format!(" L{:.1} {:.1}", x0 + dx, y0 + dy));
        }
        round_polylines.push_str(
            "' fill='none' stroke='#333' stroke-width='1' \
             stroke-linecap='round' stroke-dasharray='4 2'/>",
        );
    }
    round_polylines.push_str("</svg>");

    let mut icons_400 = String::from(
        "<svg xmlns='http://www.w3.org/2000/svg' width='700' height='940'>\
         <defs><filter id='s'><feGaussianBlur stdDeviation='1.5'/></filter></defs>\
         <g filter='url(#s)'>",
    );
    for i in 0..400 {
        let x = (i % 20) as f32 * 33.0 + 20.0;
        let y = (i / 20) as f32 * 44.0 + 20.0;
        icons_400.push_str(&format!(
            "<rect x='{x:.1}' y='{y:.1}' width='24' height='24' rx='4' ry='4' \
             fill='#eef3f8' stroke='#224488' stroke-width='1.5'/>\
             <path d='M{:.1} {:.1} C{:.1} {:.1} {:.1} {:.1} {:.1} {:.1}' \
             fill='none' stroke='#224488' stroke-width='1.5' stroke-linecap='round'/>",
            x + 5.0,
            y + 12.0,
            x + 9.0,
            y + 5.0,
            x + 15.0,
            y + 19.0,
            x + 19.0,
            y + 12.0
        ));
    }
    icons_400.push_str("</g></svg>");

    let mut curves_5000 = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='700' height='940'>{blur}\
         <path d='M20 40"
    );
    for i in 0..5000 {
        let col = i % 100;
        let row = i / 100;
        let x = 20.0 + col as f32 * 6.5;
        let y = 40.0 + row as f32 * 17.0;
        if col == 0 && row > 0 {
            curves_5000.push_str(&format!(" M{x:.1} {y:.1}"));
        }
        curves_5000.push_str(&format!(
            " C{:.1} {:.1} {:.1} {:.1} {:.1} {:.1}",
            x + 2.0,
            y + 6.0,
            x + 4.5,
            y - 6.0,
            x + 6.5,
            y
        ));
    }
    curves_5000.push_str(
        "' fill='none' stroke='#224488' stroke-width='1.5' stroke-linecap='round'/></svg>",
    );

    for (name, svg) in [
        ("dashed-curves-250x10.svg", dashed_curves),
        ("round-polylines-400x50.svg", round_polylines),
        ("rounded-icons-400.svg", icons_400),
        ("stroked-curves-5000.svg", curves_5000),
    ] {
        let mut opts = RenderOptions::default();
        opts.assets.files.insert(name.into(), svg.into_bytes());
        let out = render(
            &format!(
                "<style>@page{{size:720px 960px;margin:0}}body{{margin:0}}</style>\
                 <img src='{name}'>"
            ),
            &opts,
        )
        .unwrap();
        assert_eq!(out.svg_fallbacks.count, 1, "{name}: {:?}", out.warnings);
        assert!(out.warnings.is_empty(), "{name}: {:?}", out.warnings);
    }
}
