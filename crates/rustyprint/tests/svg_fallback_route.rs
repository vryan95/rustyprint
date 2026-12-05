//! Tests for the unified SVG pixel fallback route: single preparation identity across routes,
//! resolution rule, image/document pixel bounds, intermediate memory and filter cost ceilings,
//! per-rasterisation glyph charging, renderer failure warnings, and `overflow: visible`.

mod svg_support;

use std::io::Cursor;

use rustyprint::{RenderOptions, SvgFallbacks, render};
use svg_support::{
    MARK, MARK_COLOR, base64_encode, count_color, data_uri_png, image_count, page_image_placements,
    page_referenced_rgb_images, solid_png,
};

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
// 1. One route & preparation identity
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

    // Mixed document: an ordinary vector SVG and a pixel-fallback SVG alongside a cropped PNG
    // render cleanly, each drawn once on the page.
    let mut mixed_opts = RenderOptions::default();
    mixed_opts
        .assets
        .files
        .insert("vec.svg".into(), rect_svg(20, 20, "#20A030"));
    mixed_opts
        .assets
        .files
        .insert("grad.svg".into(), gradient_svg(40, 20, "#20A030", "g"));
    mixed_opts.assets.files.insert(
        "split.png".into(),
        two_half_png(20, 10, [0xE0, 0x10, 0x10], [0x10, 0x10, 0xE0]),
    );
    let mixed = render(
        &format!(
            "<img src='vec.svg' width='20' height='20'>\
             <img src='grad.svg' width='40' height='20'>\
             <div style=\"width:10px;height:10px;\
             background-image:url('split.png#xywh=10,0,10,10');background-repeat:no-repeat\"></div>\
             {MARK}"
        ),
        &mixed_opts,
    )
    .unwrap();
    assert!(mixed.warnings.is_empty(), "{:?}", mixed.warnings);
    assert_eq!(count_color(&mixed.pdf, [0x20, 0xA0, 0x30]), 1);
    let mut dims = primary_image_dimensions(&mixed.pdf);
    dims.sort_unstable();
    assert_eq!(
        dims,
        vec![(20, 10), (160, 80)],
        "the PNG crop at its own size and the SVG fallback at 4x"
    );
    let placed: Vec<(u32, u32)> = page_referenced_rgb_images(&mixed.pdf)
        .iter()
        .map(|(w, h, _)| (*w, *h))
        .collect();
    assert_eq!(
        placed.len(),
        2,
        "both images are drawn on the page: {placed:?}"
    );
    assert_eq!(
        mixed.svg_fallbacks,
        SvgFallbacks {
            count: 1,
            pixels: 160 * 80,
        }
    );
    assert_eq!(count_color(&mixed.pdf, MARK_COLOR), 1);
}

// ---------------------------------------------------------------------------
// 2. Resolution rule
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

    // 40×10 -> 160×40 (scale 4.0); 4,096 side-cap arithmetic is covered in fallback.rs.
    let out = render("<img src='g.svg' width='40' height='10'>", &opts).unwrap();
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    assert_eq!(primary_image_dimensions(&out.pdf), vec![(160, 40)]);

    // Cropped CSS image uses the same 4× rule derived from displayed size (30×30 -> 120×120),
    // and enforces `max_svg_pixels` at that exact pixel budget.
    let cropped_html = format!(
        "<div style=\"width:30px;height:30px;\
         background-image:url('split.svg#xywh=0,0,20,20');\
         background-size:30px 30px;background-repeat:no-repeat\"></div>{MARK}"
    );
    opts.limits.max_svg_pixels = 120 * 120;
    let cropped = render(&cropped_html, &opts).unwrap();
    assert!(cropped.warnings.is_empty(), "{:?}", cropped.warnings);
    assert_eq!(primary_image_dimensions(&cropped.pdf), vec![(120, 120)]);
    assert_eq!(cropped.svg_fallbacks.pixels, 120 * 120);

    opts.limits.max_svg_pixels = 120 * 120 - 1;
    let over = render(&cropped_html, &opts).unwrap();
    assert_eq!(over.warnings.len(), 1, "{:?}", over.warnings);
    assert!(
        over.warnings[0].contains("max_svg_pixels"),
        "{:?}",
        over.warnings
    );
    assert_eq!(image_count(&over.pdf), 0);
    assert_eq!(count_color(&over.pdf, MARK_COLOR), 1);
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
    assert_eq!(
        out.svg_fallbacks,
        SvgFallbacks {
            count: 1,
            pixels: 160 * 40,
        }
    );
    // All three page placements must be drawn, each referencing the single reusable Image XObject
    // at three distinct page positions.
    let placements = page_image_placements(&out.pdf);
    assert_eq!(
        placements.len(),
        3,
        "expected 3 image Do placements, got {placements:?}"
    );
    assert!(
        placements.iter().all(|(id, _)| *id == placements[0].0),
        "all 3 placements must reuse one Image XObject: {placements:?}"
    );
    let mut distinct_positions = 0usize;
    for i in 0..placements.len() {
        for j in (i + 1)..placements.len() {
            let dx = (placements[i].1[4] - placements[j].1[4]).abs();
            let dy = (placements[i].1[5] - placements[j].1[5]).abs();
            if dx > 1.0 || dy > 1.0 {
                distinct_positions += 1;
            }
        }
    }
    assert_eq!(
        distinct_positions, 3,
        "all 3 placements must be at distinct positions: {placements:?}"
    );

    // Distinct sizes of the same SVG rasterize separately and sum both pixel counts.
    let mut two_opts = RenderOptions::default();
    two_opts
        .assets
        .files
        .insert("g.svg".into(), gradient_svg(40, 10, "#20A030", "g2"));
    let two_sizes = render(
        "<img src='g.svg' width='40' height='10'><img src='g.svg' width='80' height='20'>",
        &two_opts,
    )
    .unwrap();
    assert!(two_sizes.warnings.is_empty(), "{:?}", two_sizes.warnings);
    assert_eq!(
        two_sizes.svg_fallbacks,
        SvgFallbacks {
            count: 2,
            pixels: 160 * 40 + 320 * 80,
        }
    );
    assert_eq!(page_image_placements(&two_sizes.pdf).len(), 2);
}

// ---------------------------------------------------------------------------
// 3. Bounds: max_image_pixels, max_svg_pixels, glyphs, ceilings
// ---------------------------------------------------------------------------

#[test]
fn image_pixel_limit_refuses_100x1_under_10_and_any_fallback_under_0() {
    let mut opts = RenderOptions::default();
    opts.assets
        .files
        .insert("thin.svg".into(), gradient_svg(100, 1, "#D02020", "t"));

    // Positive control: a 400×100 fallback scales down to fit within `max_image_pixels = 10_000`.
    let mut scaled_opts = RenderOptions::default();
    scaled_opts.limits.max_image_pixels = 10_000;
    scaled_opts
        .assets
        .files
        .insert("wide.svg".into(), gradient_svg(400, 100, "#20A030", "w"));
    let scaled = render(
        &format!("<img src='wide.svg' width='400' height='100'>{MARK}"),
        &scaled_opts,
    )
    .unwrap();
    assert!(scaled.warnings.is_empty(), "{:?}", scaled.warnings);
    let dims = primary_image_dimensions(&scaled.pdf);
    assert_eq!(dims.len(), 1);
    assert!(
        dims[0].0 * dims[0].1 <= 10_000 && dims[0].0 > 0 && dims[0].1 > 0,
        "scaled fallback must fit within 10,000 px: {dims:?}"
    );
    assert_eq!(count_color(&scaled.pdf, MARK_COLOR), 1);

    // The same inline: the 400×100 box is drawn at its displayed size from a raster bounded by
    // `max_image_pixels`, and the raster holds the drawing's green ink.
    let inline = render(
        &format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='400' height='100'>\
             <defs><linearGradient id='flat' spreadMethod='repeat'>\
             <stop offset='0' stop-color='#20A030'/><stop offset='1' stop-color='#20A030'/>\
             </linearGradient></defs>\
             <rect width='400' height='100' fill='url(#flat)'/></svg>{MARK}"
        ),
        &scaled_opts,
    )
    .unwrap();
    assert!(inline.warnings.is_empty(), "inline: {:?}", inline.warnings);
    let placements = page_image_placements(&inline.pdf);
    assert_eq!(placements.len(), 1, "inline: one image placed");
    let ctm = placements[0].1;
    assert!(
        (ctm[0] - 300.0).abs() < 0.01 && (ctm[3] - 75.0).abs() < 0.01,
        "inline: drawn at 400×100 CSS px (300×75 pt), got {ctm:?}"
    );
    let imgs = page_referenced_rgb_images(&inline.pdf);
    assert_eq!(imgs.len(), 1);
    let (w, h, ref rgb) = imgs[0];
    assert!(
        u64::from(w) * u64::from(h) <= 10_000 && w > h,
        "inline: raster {w}x{h} bounded by max_image_pixels"
    );
    let centre = (((h / 2) * w + w / 2) * 3) as usize;
    assert_eq!(
        &rgb[centre..centre + 3],
        &[0x20, 0xA0, 0x30],
        "inline: green ink at the centre"
    );
    assert_eq!(count_color(&inline.pdf, MARK_COLOR), 1);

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
fn filter_count_and_convolution_ceilings_accept_at_and_refuse_past_their_numbers() {
    /// `n` filters of one `feOffset` each, all chained on one rectangle.
    fn chained(n: usize) -> String {
        let defs: String = (0..n)
            .map(|i| format!("<filter id='f{i}'><feOffset/></filter>"))
            .collect();
        let list: Vec<String> = (0..n).map(|i| format!("url(#f{i})")).collect();
        format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'><defs>{defs}</defs>\
             <rect width='20' height='20' fill='#D02020' filter='{}'/></svg>",
            list.join(" ")
        )
    }
    /// Rectangles with one filter each, holding `primitives[i]` `feOffset` primitives.
    fn spread(primitives: &[usize]) -> String {
        let mut body = String::new();
        for (i, &n) in primitives.iter().enumerate() {
            body.push_str(&format!(
                "<filter id='f{i}'>{}</filter><rect y='{i}' width='20' height='1' fill='#D02020' \
                 filter='url(#f{i})'/>",
                "<feOffset/>".repeat(n)
            ));
        }
        format!("<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>{body}</svg>")
    }
    /// One `feConvolveMatrix` of `cols` by `rows` entries.
    fn convolve(cols: usize, rows: usize) -> String {
        let mut kernel = vec!["0"; cols * rows];
        kernel[0] = "1";
        format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'><defs><filter id='f'>\
             <feConvolveMatrix order='{cols} {rows}' kernelMatrix='{}'/></filter></defs>\
             <rect width='20' height='20' fill='#D02020' filter='url(#f)'/></svg>",
            kernel.join(" ")
        )
    }

    // `(label, svg, refusal reason, or None when the SVG draws)`
    let cases: Vec<(&str, String, Option<&str>)> = vec![
        ("8-filters-on-one-group", chained(8), None),
        (
            "9-filters-on-one-group",
            chained(9),
            Some("more than 8 filters chained on one group"),
        ),
        ("64-primitives-in-one-svg", spread(&[16, 16, 16, 16]), None),
        (
            "65-primitives-in-one-svg",
            spread(&[16, 16, 16, 16, 1]),
            Some("more than 64 filter primitives in one svg"),
        ),
        ("convolution-9x9-81-entries", convolve(9, 9), None),
        (
            // Both sides within 15, so only the entry count is over.
            "convolution-12x7-84-entries",
            convolve(12, 7),
            Some("at most 81 entries"),
        ),
    ];
    for (label, svg, refusal) in cases {
        let mut opts = RenderOptions::default();
        opts.assets
            .files
            .insert(format!("{label}.svg"), svg.into_bytes());
        let out = render(&format!("<img src='{label}.svg'>{MARK}"), &opts).expect("renders");
        assert_eq!(
            count_color(&out.pdf, MARK_COLOR),
            1,
            "{label}: rest of page must still render"
        );
        match refusal {
            None => {
                assert!(out.warnings.is_empty(), "{label}: {:?}", out.warnings);
                assert_eq!(
                    out.svg_fallbacks.count, 1,
                    "{label}: the filtered SVG is drawn as one pixel fallback"
                );
            }
            Some(reason) => {
                assert_eq!(out.warnings.len(), 1, "{label}: {:?}", out.warnings);
                assert!(
                    out.warnings[0].to_ascii_lowercase().contains(reason),
                    "{label}: expected `{reason}` in {:?}",
                    out.warnings
                );
                assert_eq!(image_count(&out.pdf), 0, "{label}: nothing is drawn");
            }
        }
    }
}

#[test]
fn expensive_patterns_and_filters_are_refused_before_rendering() {
    let cases: &[(&str, &str, String)] = &[
        (
            "huge-pattern-tile",
            "pattern tile",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40'>\
             <defs><pattern id='p' width='10000' height='10000' patternUnits='userSpaceOnUse'>\
             <rect width='10000' height='10000' fill='#D02020'/></pattern></defs>\
             <rect width='40' height='40' fill='url(#p)'/></svg>"
                .to_owned(),
        ),
        (
            "huge-blur-radius",
            "blur",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40'>\
             <defs><filter id='f'><feGaussianBlur stdDeviation='5000'/></filter></defs>\
             <rect width='40' height='40' fill='#D02020' filter='url(#f)'/></svg>"
                .to_owned(),
        ),
        (
            "huge-filter-region",
            "filter",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40'>\
             <defs><filter id='f' filterUnits='userSpaceOnUse' x='-5000' y='-5000' width='10000' height='10000'>\
             <feFlood flood-color='#D02020'/></filter></defs>\
             <rect width='40' height='40' filter='url(#f)'/></svg>"
                .to_owned(),
        ),
        (
            "huge-morphology-radius",
            "morphology",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40'>\
             <defs><filter id='f'><feMorphology operator='dilate' radius='500'/></filter></defs>\
             <rect width='40' height='40' fill='#D02020' filter='url(#f)'/></svg>"
                .to_owned(),
        ),
        (
            "oversized-convolve-matrix",
            "convolve",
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
            "octaves",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40'>\
             <defs><filter id='f'><feTurbulence baseFrequency='0.05' numOctaves='50'/></filter></defs>\
             <rect width='40' height='40' filter='url(#f)'/></svg>"
                .to_owned(),
        ),
        (
            "long-filter-chain",
            "primitives",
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

    for (name, reason, svg) in cases {
        let mut opts = RenderOptions::default();
        opts.assets
            .files
            .insert(format!("{name}.svg"), svg.as_bytes().to_vec());
        let out = render(&format!("<img src='{name}.svg'>{MARK}"), &opts).unwrap();
        assert_eq!(out.warnings.len(), 1, "{name}: {:?}", out.warnings);
        assert!(
            out.warnings[0].to_ascii_lowercase().contains(reason),
            "{name}: expected `{reason}` in {:?}",
            out.warnings
        );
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

    // Paired ordinary pattern and blur controls render cleanly with visible ink.
    for (name, svg) in [
        (
            "ok-pattern.svg",
            "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>\
             <defs><pattern id='p' width='4' height='4' patternUnits='userSpaceOnUse'>\
             <rect width='4' height='4' fill='#20A030'/></pattern></defs>\
             <rect width='20' height='20' fill='url(#p)'/></svg>",
        ),
        (
            "ok-blur.svg",
            "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>\
             <defs><filter id='f'><feGaussianBlur stdDeviation='1'/></filter></defs>\
             <rect x='4' y='4' width='12' height='12' fill='#D02020' filter='url(#f)'/></svg>",
        ),
    ] {
        let mut opts = RenderOptions::default();
        opts.assets
            .files
            .insert(name.into(), svg.as_bytes().to_vec());
        let out = render(&format!("<img src='{name}'>{MARK}"), &opts).unwrap();
        assert!(out.warnings.is_empty(), "{name}: {:?}", out.warnings);
        assert_eq!(out.svg_fallbacks.count, 1, "{name}");
        assert!(!page_referenced_rgb_images(&out.pdf).is_empty(), "{name}");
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
// 4. Renderer failures and transparent / off-canvas controls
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

    // Controls: deliberately transparent, off-canvas, clipped-away and display:none effects give
    // NO warning. `(label, svg, the fallback's dimensions when checked)`
    type SilentControl<'a> = (&'a str, &'a str, Option<(i64, i64)>);
    let silent_controls: &[SilentControl] = &[
        (
            "zero-opacity-blur",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40'>\
             <defs><filter id='f'><feGaussianBlur stdDeviation='1'/></filter></defs>\
             <rect width='40' height='40' fill='#D02020' opacity='0' filter='url(#f)'/></svg>",
            None,
        ),
        (
            "transparent-flood",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40'>\
             <defs><filter id='f'><feFlood flood-color='#D02020' flood-opacity='0'/></filter></defs>\
             <rect width='40' height='40' filter='url(#f)'/></svg>",
            None,
        ),
        (
            "off-canvas-drop-shadow",
            "<svg xmlns='http://www.w3.org/2000/svg' width='60' height='30' viewBox='0 0 60 30'>\
             <defs><filter id='shadow'><feDropShadow dx='1' dy='1' stdDeviation='1'/></filter></defs>\
             <rect width='60' height='30' fill='red'/>\
             <rect x='80' y='5' width='12' height='12' fill='blue' filter='url(#shadow)'/></svg>",
            Some((240, 120)),
        ),
        (
            "off-canvas-tiny-pattern",
            "<svg xmlns='http://www.w3.org/2000/svg' width='60' height='30' viewBox='0 0 60 30'>\
             <defs><pattern id='p' width='0.001' height='0.001' patternUnits='userSpaceOnUse'>\
             <rect width='1' height='1' fill='blue'/></pattern></defs>\
             <rect width='60' height='30' fill='red'/>\
             <rect x='80' y='5' width='12' height='12' fill='url(#p)'/></svg>",
            None,
        ),
        (
            "off-canvas-tiny-filter-subregion",
            "<svg xmlns='http://www.w3.org/2000/svg' width='60' height='30' viewBox='0 0 60 30'>\
             <defs><filter id='f'>\
             <feGaussianBlur x='0' y='0' width='0.001' height='0.001' stdDeviation='1'/>\
             </filter></defs>\
             <rect width='60' height='30' fill='red'/>\
             <rect x='80' y='5' width='12' height='12' fill='blue' filter='url(#f)'/></svg>",
            None,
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
            None,
        ),
        (
            "zero-fill-opacity-tiny-pattern",
            "<svg xmlns='http://www.w3.org/2000/svg' width='60' height='30' viewBox='0 0 60 30'>\
             <defs><pattern id='p' width='0.001' height='0.001' patternUnits='userSpaceOnUse'>\
             <rect width='1' height='1' fill='blue'/></pattern></defs>\
             <rect width='60' height='30' fill='red'/>\
             <rect width='20' height='20' fill='url(#p)' fill-opacity='0'/></svg>",
            None,
        ),
        (
            "tiny-pattern-paint-inside-clip-path",
            "<svg xmlns='http://www.w3.org/2000/svg' width='60' height='30' viewBox='0 0 60 30'>\
             <defs>\
             <pattern id='p' width='0.001' height='0.001' patternUnits='userSpaceOnUse'>\
             <rect width='1' height='1' fill='blue'/></pattern>\
             <clipPath id='c'><rect width='30' height='30' fill='url(#p)'/>\
             <circle cx='40' cy='15' r='10' fill='url(#p)'/></clipPath></defs>\
             <rect width='60' height='30' fill='red' clip-path='url(#c)'/></svg>",
            None,
        ),
        (
            "display-none-and-zero-opacity-outside-filter",
            "<svg xmlns='http://www.w3.org/2000/svg' width='60' height='30' viewBox='0 0 60 30'>\
             <defs><filter id='f' filterUnits='userSpaceOnUse' x='500' y='500' width='20' height='20'>\
             <feFlood flood-color='blue'/></filter></defs>\
             <rect width='60' height='30' fill='red'/>\
             <rect width='20' height='20' fill='blue' display='none' filter='url(#f)'/>\
             <rect width='20' height='20' fill='blue' opacity='0' filter='url(#f)'/></svg>",
            None,
        ),
    ];
    for (label, svg, dims) in silent_controls {
        let mut opts = RenderOptions::default();
        opts.assets
            .files
            .insert("ctrl.svg".into(), svg.as_bytes().to_vec());
        let out = render(&format!("<img src='ctrl.svg'>{MARK}"), &opts).unwrap();
        assert!(
            out.warnings.is_empty(),
            "silent control `{label}` must give no warning: {:?}",
            out.warnings
        );
        assert_eq!(count_color(&out.pdf, MARK_COLOR), 1, "{label}");
        if let Some(dims) = dims {
            assert_eq!(
                primary_image_dimensions(&out.pdf),
                vec![*dims],
                "{label}: fallback raster size"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// 5. Inline <svg> with overflow: visible drawn as pixels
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
// 6. Fallback reporting and strict vector-only mode
// ---------------------------------------------------------------------------

#[test]
fn output_svg_fallbacks_reports_vector_fallback_and_feimage_counts() {
    let png = solid_png(2, 2, [20, 140, 220]);
    let png_uri = data_uri_png(&png);

    // No SVG -> (0, 0).
    let plain = render("<p>Hello world</p>", &RenderOptions::default()).unwrap();
    assert!(plain.warnings.is_empty());
    assert_eq!(plain.svg_fallbacks, SvgFallbacks::default());

    // Vector SVGs (including vector-supported marker and paint-order) -> (0, 0).
    for (label, svg) in [
        (
            "plain-rect",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='10'>\
             <rect width='40' height='10' fill='#20A030'/></svg>",
        ),
        (
            "marker-and-paint-order",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
             <defs><marker id='m' markerWidth='6' markerHeight='6' refX='3' refY='3'>\
             <circle cx='3' cy='3' r='2' fill='#D02020'/></marker></defs>\
             <path d='M5 10 L35 10' stroke='#2040D0' stroke-width='2' marker-end='url(#m)'/>\
             <rect x='4' y='4' width='12' height='12' fill='#20A030' stroke='#D02020' \
              stroke-width='2' paint-order='stroke fill'/></svg>",
        ),
    ] {
        let out = render(&format!("{svg}{MARK}"), &RenderOptions::default()).unwrap();
        assert!(out.warnings.is_empty(), "{label}: {:?}", out.warnings);
        assert_eq!(out.svg_fallbacks, SvgFallbacks::default(), "{label}");
        assert_eq!(image_count(&out.pdf), 0, "{label}");
        // The drawing is on the page as vector paint.
        assert!(
            count_color(&out.pdf, [0x20, 0xA0, 0x30]) >= 1,
            "{label}: green vector fill not drawn"
        );
    }

    // Pixel-fallback features (repeat gradient, pattern, multi-shape clip, mask, filter, and
    // `<feImage>` not double-counted against the fallback canvas) -> (1, 160 * 40).
    let fallbacks: &[(&str, String)] = &[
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

    for (label, svg) in fallbacks {
        let normal = render(&format!("{svg}{MARK}"), &RenderOptions::default()).unwrap();
        assert!(normal.warnings.is_empty(), "{label}: {:?}", normal.warnings);
        assert_eq!(
            normal.svg_fallbacks,
            SvgFallbacks {
                count: 1,
                pixels: 160 * 40,
            },
            "{label}"
        );
        assert_eq!(
            primary_image_dimensions(&normal.pdf),
            vec![(160, 40)],
            "{label}"
        );

        // Under `svg_vector_only` the same SVG is refused by name, and nothing is committed.
        let strict_opts = RenderOptions {
            svg_vector_only: true,
            ..RenderOptions::default()
        };
        let strict = render(&format!("{svg}{MARK}"), &strict_opts).unwrap();
        assert_eq!(
            strict.warnings.len(),
            1,
            "{label} strict: {:?}",
            strict.warnings
        );
        assert!(
            strict.warnings[0].contains("svg_vector_only"),
            "{label} strict: {:?}",
            strict.warnings
        );
        assert_eq!(
            strict.svg_fallbacks,
            SvgFallbacks::default(),
            "{label} strict"
        );
        assert_eq!(image_count(&strict.pdf), 0, "{label} strict");
        assert_eq!(count_color(&strict.pdf, MARK_COLOR), 1, "{label} strict");
    }

    // Embedded raster inside a vector SVG reports its deduplicated raster pixels once.
    let embedded_svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>\
         <image href='{png_uri}' width='20' height='20'/></svg>"
    );
    let emb_normal = render(
        &format!("{embedded_svg}{embedded_svg}{MARK}"),
        &RenderOptions::default(),
    )
    .unwrap();
    assert!(emb_normal.warnings.is_empty(), "{:?}", emb_normal.warnings);
    assert_eq!(
        emb_normal.svg_fallbacks,
        SvgFallbacks {
            count: 1,
            pixels: 4,
        }
    );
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
    assert_eq!(emb_strict.svg_fallbacks, SvgFallbacks::default());
    assert_eq!(image_count(&emb_strict.pdf), 0);

    // Hidden fallback is never committed -> (0, 0).
    let mut opts = RenderOptions::default();
    opts.assets
        .files
        .insert("g.svg".into(), gradient_svg(40, 10, "#D02020", "rep"));
    let hidden = render("<img src='g.svg' style='visibility:hidden'>", &opts).unwrap();
    assert!(hidden.warnings.is_empty());
    assert_eq!(hidden.svg_fallbacks, SvgFallbacks::default());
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

    // 3. Vector SVG holding an embedded 10×10 PNG cropped via `#xywh=` at 20×20 CSS px
    //    (80×80 = 6400 px) must NOT double-charge the 100 px embedded PNG against `max_svg_pixels`.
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

    // 4. Overflowing isolated `<g opacity="0.5">` whose `5w × 5h` layer exceeds the intermediate
    //    buffer ceiling under a small configured pixel budget is refused before rendering.
    let huge_layer = "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='200'>\
        <defs><linearGradient id='hl' spreadMethod='repeat'><stop offset='0' stop-color='#D02020'/>\
        <stop offset='1' stop-color='#2040D0'/></linearGradient></defs>\
        <g opacity='0.5'><rect x='-2000' y='-2000' width='5000' height='5000' fill='url(#hl)'/></g></svg>";
    let mut layer_opts = RenderOptions::default();
    layer_opts.limits.max_svg_pixels = 1_000_000;
    let layer_out = render(&format!("{huge_layer}{MARK}"), &layer_opts).unwrap();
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
fn ordinary_drop_shadow_draws_without_warning() {
    // Compact 60×60 rounded rectangle with drop shadow; page-scale acceptance lives in the
    // filter inspector tests in fallback.rs.
    let svg =
        b"<svg xmlns='http://www.w3.org/2000/svg' width='60' height='60' viewBox='0 0 60 60'>\
        <defs><filter id='shadow'><feDropShadow dx='4' dy='4' stdDeviation='2' \
        flood-opacity='.5'/></filter></defs>\
        <rect width='60' height='60' fill='#ffffff'/>\
        <rect x='10' y='10' width='32' height='32' rx='4' fill='#dd1122' filter='url(#shadow)'/>\
        </svg>"
            .to_vec();
    let mut opts = RenderOptions::default();
    opts.assets.files.insert("shadow.svg".into(), svg);
    let out = render(&format!("<img src='shadow.svg'>{MARK}"), &opts).unwrap();
    assert!(
        out.warnings.is_empty(),
        "ordinary drop shadow must draw without warning: {:?}",
        out.warnings
    );
    assert_eq!(primary_image_dimensions(&out.pdf), vec![(240, 240)]);
    assert_eq!(
        out.svg_fallbacks,
        SvgFallbacks {
            count: 1,
            pixels: 240 * 240,
        }
    );
    assert_eq!(count_color(&out.pdf, MARK_COLOR), 1);

    // Sample decoded RGB image: red interior at (26, 26) -> (104, 104), shadow ink just outside
    // the bottom-right corner at (45, 45) -> (180, 180), and white background at (2, 2) -> (8, 8).
    let imgs = page_referenced_rgb_images(&out.pdf);
    assert_eq!(imgs.len(), 1);
    let (w, _, ref rgb) = imgs[0];
    let px = |x: u32, y: u32| -> [u8; 3] {
        let i = ((y * w + x) * 3) as usize;
        [rgb[i], rgb[i + 1], rgb[i + 2]]
    };
    let interior = px(104, 104);
    assert!(
        interior[0] > 200 && interior[1] < 40 && interior[2] < 50,
        "expected red shape interior, got {interior:?}"
    );
    let shadow = px(180, 180);
    assert!(
        shadow[0] < 245 && shadow[1] < 245 && shadow[2] < 245,
        "expected visible drop shadow ink, got {shadow:?}"
    );
    let bg = px(8, 8);
    assert_eq!(bg, [255, 255, 255], "expected clean white margin");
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

    // 1. Ordinary nested SVG inside an isolated layer draws cleanly with zero warnings.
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
    let mut low_opts = RenderOptions::default();
    low_opts.limits.max_svg_pixels = 200_000;
    low_opts.limits.max_image_pixels = 200_000;

    // 1. Isolated layer inside a 1×1 pattern retains the parent clamp and is refused.
    let pattern_layer = b"<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100' \
        viewBox='0 0 100 100'>\
        <defs><pattern id='p' width='1' height='1' patternUnits='userSpaceOnUse'>\
        <g opacity='0.5'><g opacity='0.5'>\
        <rect x='-10000' y='-10000' width='20000' height='20000' fill='red'/>\
        </g></g></pattern></defs>\
        <rect width='100' height='100' fill='url(#p)'/></svg>"
        .to_vec();

    // 2. Nested rotated filtered groups expand the clamp at every level and are refused.
    let rotated_groups = b"<svg xmlns='http://www.w3.org/2000/svg' width='80' height='80' \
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

    // 3. Skewed filtered group (`skewX(85)`) expands its intermediate buffer and is refused.
    let skewed_group = b"<svg xmlns='http://www.w3.org/2000/svg' width='80' height='80' \
        viewBox='0 0 80 80'>\
        <defs><filter id='f' filterUnits='userSpaceOnUse' x='0' y='0' width='10' height='10'>\
        <feOffset dx='0' dy='0'/></filter></defs>\
        <g filter='url(#f)' transform='skewX(85)'>\
        <g opacity='0.5'><rect x='-10000' y='-10000' width='20000' height='20000' fill='green'/>\
        </g></g></svg>"
        .to_vec();

    for (name, bytes) in [
        ("pattern-layer.svg", pattern_layer),
        ("rotated-groups.svg", rotated_groups),
        ("skewed-group.svg", skewed_group),
    ] {
        let mut opts = low_opts.clone();
        opts.assets.files.insert(name.into(), bytes);
        let out = render(
            &format!(
                "<style>@page{{size:200px 200px;margin:0}}body{{margin:0}}</style>\
                 <img src='{name}'>{MARK}"
            ),
            &opts,
        )
        .unwrap();
        assert_eq!(out.svg_fallbacks.count, 0, "{name}: {:?}", out.warnings);
        assert_eq!(image_count(&out.pdf), 0, "{name}");
        assert!(
            out.warnings
                .iter()
                .any(|w| w.contains("intermediate rendering buffers")),
            "{name}: expected intermediate buffer refusal: {:?}",
            out.warnings
        );
        assert_eq!(count_color(&out.pdf, MARK_COLOR), 1, "{name}");
    }

    // Paired ordinary controls under the same low pixel budget render cleanly.
    let ok_controls: &[(&str, &[u8])] = &[
        (
            "ok-pattern-layer.svg",
            b"<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40'>\
              <defs><pattern id='p' width='10' height='10' patternUnits='userSpaceOnUse'>\
              <g opacity='0.5'><rect width='10' height='10' fill='red'/></g></pattern></defs>\
              <rect width='40' height='40' fill='url(#p)'/></svg>",
        ),
        (
            "ok-rotated-filter.svg",
            b"<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40'>\
              <defs><filter id='f'><feOffset dx='1' dy='1'/></filter></defs>\
              <g filter='url(#f)' transform='rotate(15 20 20)'>\
              <rect x='10' y='10' width='20' height='20' fill='blue'/></g></svg>",
        ),
    ];
    for (name, bytes) in ok_controls {
        let mut opts = low_opts.clone();
        opts.assets.files.insert((*name).into(), bytes.to_vec());
        let out = render(&format!("<img src='{name}'>{MARK}"), &opts).unwrap();
        assert!(out.warnings.is_empty(), "{name}: {:?}", out.warnings);
        assert_eq!(out.svg_fallbacks.count, 1, "{name}");
    }
}

#[test]
fn repeated_and_nested_patterns_are_refused_before_rendering() {
    // 1. Flat sibling uses of a large pattern exceeding cumulative pattern work.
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

    // 2. Three-level nested pattern fan-out exceeding cumulative pattern work.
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
        opts.assets.files.insert(name.into(), bytes);
        let out = render(
            &format!(
                "<style>@page{{size:600px 600px;margin:0}}body{{margin:0}}</style>\
                 <img src='{name}'>{MARK}"
            ),
            &opts,
        )
        .unwrap();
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

    // 1. High-segment clipPath inside a 10×10 pattern used repeatedly.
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

    // 2. High-segment round-stroked path inside a 10×10 pattern used repeatedly.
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
        opts.assets.files.insert(name.into(), bytes);
        let out = render(
            &format!(
                "<style>@page{{size:240px 240px;margin:0}}body{{margin:0}}</style>\
                 <img src='{name}'>{MARK}"
            ),
            &opts,
        )
        .unwrap();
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

    // Paired ordinary control: small patterned curve renders cleanly with visible ink.
    let ok_pat = b"<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40'><defs>\
        <pattern id='p' width='10' height='10' patternUnits='userSpaceOnUse'>\
        <path d='M1 5 C3 1 7 9 9 5' fill='none' stroke='#d02020' stroke-width='2' \
        stroke-linecap='round'/></pattern></defs>\
        <rect width='40' height='40' fill='url(#p)'/></svg>"
        .to_vec();
    let mut ok_opts = RenderOptions::default();
    ok_opts.assets.files.insert("ok-pat.svg".into(), ok_pat);
    let ok = render(&format!("<img src='ok-pat.svg'>{MARK}"), &ok_opts).unwrap();
    assert!(ok.warnings.is_empty(), "{:?}", ok.warnings);
    assert_eq!(ok.svg_fallbacks.count, 1);
    assert!(!page_referenced_rgb_images(&ok.pdf).is_empty());
}

#[test]
fn oversized_stroked_curves_are_refused_and_ordinary_curves_render() {
    // 1. Stroked curves far exceeding the 65,536-pixel device cap are refused before rendering.
    let huge_curve = b"<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>\
        <defs><linearGradient id='g'><stop offset='0%' stop-color='red'/>\
        <stop offset='100%' stop-color='blue'/></linearGradient></defs>\
        <g transform='scale(1000000)'><path d='M0 0 C10 0 10 10 0 10' fill='none' \
        stroke='url(#g)' stroke-width='2'/></g></svg>"
        .to_vec();
    let mut opts_refuse = RenderOptions::default();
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
    .unwrap();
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

    // 2. Ordinary stroked curve renders cleanly with visible ink.
    let ok_curve = b"<svg xmlns='http://www.w3.org/2000/svg' width='60' height='60'>\
        <defs><linearGradient id='g'><stop offset='0%' stop-color='#224488'/>\
        <stop offset='100%' stop-color='#448822'/></linearGradient></defs>\
        <rect width='60' height='60' fill='#ffffff'/>\
        <path d='M6 30 C20 6 40 54 54 30' fill='none' stroke='url(#g)' \
        stroke-width='6' stroke-linecap='round'/></svg>"
        .to_vec();
    let mut opts_ok = RenderOptions::default();
    opts_ok.assets.files.insert("ok-curve.svg".into(), ok_curve);
    let out_ok = render(&format!("<img src='ok-curve.svg'>{MARK}"), &opts_ok).unwrap();
    assert!(out_ok.warnings.is_empty(), "{:?}", out_ok.warnings);
    assert_eq!(out_ok.svg_fallbacks.count, 1);
    let imgs = page_referenced_rgb_images(&out_ok.pdf);
    assert_eq!(imgs.len(), 1);
    assert!(
        imgs[0]
            .2
            .as_chunks::<3>()
            .0
            .iter()
            .any(|px| px[0] < 150 && (px[1] > 60 || px[2] > 100)),
        "ordinary curve must paint visible ink"
    );
}

#[test]
fn per_contour_dash_patterns_are_refused_before_rendering() {
    let grad = "<defs><linearGradient id='g'><stop offset='0%' stop-color='red'/>\
        <stop offset='100%' stop-color='blue'/></linearGradient></defs>";

    let mut opts_low = RenderOptions::default();
    opts_low.limits.max_image_pixels = 200_000;
    opts_low.limits.max_svg_pixels = 200_000;

    // 1. Lowered limits + butt-cap tiny dasharray: refused on intermediate buffer ceiling.
    let butt_low = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>{grad}\
         <path d='M0 0 L140 140' stroke='url(#g)' stroke-width='4' \
         stroke-dasharray='0.0001 0.0001'/></svg>"
    );

    // 2. Many short contours with a long dash period under lowered limits.
    let mut short_contours = String::with_capacity(25_000 * 18);
    for _ in 0..25_000 {
        short_contours.push_str("M10 10 L10.01 10.01 ");
    }
    let short_svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>{grad}\
         <path d='{short_contours}' fill='none' stroke='url(#g)' stroke-width='4' \
         stroke-dasharray='0.001 1000000'/></svg>"
    );

    for (name, content) in [
        ("dash-butt-low.svg", butt_low),
        ("short-contours.svg", short_svg),
    ] {
        let mut opts = opts_low.clone();
        opts.assets.files.insert(name.into(), content.into_bytes());
        let out = render(
            &format!(
                "<style>@page{{size:160px 160px;margin:0}}body{{margin:0}}</style>\
                 <img src='{name}'>{MARK}"
            ),
            &opts,
        )
        .unwrap();
        assert_eq!(out.svg_fallbacks.count, 0, "{name}: {:?}", out.warnings);
        assert_eq!(image_count(&out.pdf), 0, "{name}");
        assert!(
            out.warnings
                .iter()
                .any(|w| w.contains("intermediate rendering buffers")),
            "{name}: expected intermediate buffer warning: {:?}",
            out.warnings
        );
        assert_eq!(count_color(&out.pdf, MARK_COLOR), 1, "{name}");
    }

    // 3. Tiny dash entries inside a long period across multiple contours at default limits.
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
    .unwrap();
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

    // 4. Control: compact ordinary dashed border with round caps renders cleanly with ink.
    let dotted = b"<svg xmlns='http://www.w3.org/2000/svg' width='60' height='40'>\
        <defs><linearGradient id='g' spreadMethod='repeat'><stop offset='0%' stop-color='#224488'/>\
        <stop offset='100%' stop-color='#448822'/></linearGradient></defs>\
        <rect width='60' height='40' fill='#ffffff'/>\
        <rect x='6' y='6' width='48' height='28' fill='url(#g)' fill-opacity='0.1' \
        stroke='#222222' stroke-width='3' stroke-linecap='round' stroke-dasharray='4 3'/></svg>"
        .to_vec();
    let mut opts_ok = RenderOptions::default();
    opts_ok
        .assets
        .files
        .insert("dotted-border.svg".into(), dotted);
    let out_ok = render(&format!("<img src='dotted-border.svg'>{MARK}"), &opts_ok).unwrap();
    assert!(out_ok.warnings.is_empty(), "{:?}", out_ok.warnings);
    assert_eq!(out_ok.svg_fallbacks.count, 1);
    let imgs = page_referenced_rgb_images(&out_ok.pdf);
    assert_eq!(imgs.len(), 1);
    assert!(
        imgs[0]
            .2
            .as_chunks::<3>()
            .0
            .iter()
            .any(|px| px[0] < 60 && px[1] < 60 && px[2] < 60),
        "dashed border control must paint dark stroke ink"
    );
}

#[test]
fn inline_overflow_visible_checks_stroked_curves_before_bounding_box() {
    // 1. Inline <svg style="overflow:visible"> with oversized stroked cubics must be refused
    //    before `usvg` computes `abs_layer_bounding_box()`.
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
    let out = render(&html, &RenderOptions::default()).unwrap();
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
fn compact_dashed_and_blurred_drawing_renders_with_zero_warnings() {
    // An opaque orange rectangle blurred by 1.5 px and a straight blue line dashed `6 4`,
    // drawn through the pixel route at 4 device pixels per CSS pixel. Page-scale inspector
    // ceilings are validated cheaply in fallback.rs.
    let svg = b"<svg xmlns='http://www.w3.org/2000/svg' width='80' height='60'>\
        <defs><filter id='b'><feGaussianBlur stdDeviation='1.5'/></filter></defs>\
        <rect width='80' height='60' fill='#ffffff'/>\
        <rect x='8' y='8' width='30' height='16' fill='#cc4422' filter='url(#b)'/>\
        <path d='M8 45 H72' fill='none' stroke='#224488' stroke-width='3' \
        stroke-dasharray='6 4'/></svg>"
        .to_vec();
    let mut opts = RenderOptions::default();
    opts.assets.files.insert("drawing.svg".into(), svg);
    let out = render(&format!("<img src='drawing.svg'>{MARK}"), &opts).unwrap();
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    assert_eq!(out.svg_fallbacks.count, 1);
    assert_eq!(primary_image_dimensions(&out.pdf), vec![(320, 240)]);
    let imgs = page_referenced_rgb_images(&out.pdf);
    assert_eq!(imgs.len(), 1);
    let (w, _, ref rgb) = imgs[0];
    // The pixel at CSS point `(x, y)`.
    let px = |x: f32, y: f32| -> [u8; 3] {
        let i = (((y * 4.0) as u32 * w + (x * 4.0) as u32) * 3) as usize;
        [rgb[i], rgb[i + 1], rgb[i + 2]]
    };
    let is_blue = |p: [u8; 3]| p[2] > 110 && p[0] < 70;
    // Dashes cover x = 8..14, 18..24, …; gaps x = 14..18, 24..28, ….
    for x in [11.0, 21.0] {
        assert!(is_blue(px(x, 45.0)), "dash at x={x}: {:?}", px(x, 45.0));
    }
    for x in [16.0, 26.0] {
        assert_eq!(px(x, 45.0), [255, 255, 255], "gap at x={x} must be blank");
    }
    let inside = px(23.0, 16.0);
    assert!(
        inside[0] > 180 && inside[1] < 100 && inside[2] < 60,
        "orange inside the blurred rectangle, got {inside:?}"
    );
    // 1.5 CSS px outside the right edge, the blur spreads orange onto the white background.
    let outside = px(39.5, 16.0);
    assert!(
        outside[2] < 245 && i16::from(outside[0]) - i16::from(outside[2]) > 20,
        "expected blurred orange outside the shape edge, got {outside:?}"
    );
}
