//! Caller-settable SVG limits, cumulative per-document charging, whole-SVG refusal,
//! `svg_vector_only` strict mode, and JSON/schema option validation.

mod svg_support;

use std::path::PathBuf;

use rustyprint::{Error, Limits, RenderOptions, render};
use svg_support::{
    MARK, MARK_COLOR, base64_encode, count_color, image_count, image_draws, solid_png,
};

const COLOR_A: [u8; 3] = [0xD0, 0x20, 0x20];
const COLOR_B: [u8; 3] = [0x20, 0xA0, 0x30];
const COLOR_C: [u8; 3] = [0x20, 0x40, 0xD0];

fn page_text(pdf: &[u8]) -> String {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    let pages: Vec<u32> = doc.get_pages().keys().copied().collect();
    doc.extract_text(&pages).unwrap_or_default()
}

fn rect_svg(hex: &str, pad: &str) -> Vec<u8> {
    format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>{pad}\
         <rect width='20' height='20' fill='{hex}'/></svg>"
    )
    .into_bytes()
}

fn svg_of_exact_bytes(hex: &str, len: usize, tag: &str) -> Vec<u8> {
    let head = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>\
         <rect width='20' height='20' fill='{hex}'/><!--{tag}"
    );
    let tail = "--></svg>";
    assert!(len >= head.len() + tail.len(), "len {len} too small");
    let mut bytes = head.into_bytes();
    bytes.resize(len - tail.len(), b'x');
    bytes.extend_from_slice(tail.as_bytes());
    assert_eq!(bytes.len(), len);
    bytes
}

fn nested_depth_svg(hex: &str, depth: usize) -> Vec<u8> {
    // <svg> (1) + (depth - 2) <g> + <rect> (depth)
    assert!(depth >= 2);
    let groups = depth - 2;
    let mut s = String::from("<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>");
    for _ in 0..groups {
        s.push_str("<g>");
    }
    s.push_str(&format!("<rect width='20' height='20' fill='{hex}'/>"));
    for _ in 0..groups {
        s.push_str("</g>");
    }
    s.push_str("</svg>");
    s.into_bytes()
}

fn elements_svg(hex: &str, count: usize, id_salt: &str) -> Vec<u8> {
    // <svg> (1) + <rect> (1) + (count - 2) <g/>
    assert!(count >= 2);
    let mut s = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'><!--{id_salt}-->\
         <rect width='20' height='20' fill='{hex}'/>"
    );
    for _ in 0..(count - 2) {
        s.push_str("<g/>");
    }
    s.push_str("</svg>");
    s.into_bytes()
}

fn use_svg(hex: &str, uses: usize, id_salt: &str) -> Vec<u8> {
    // Each <use href='#s'/> instantiates 1 <rect> element.
    let mut s = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'><!--{id_salt}-->\
         <defs><rect id='s' width='20' height='20' fill='{hex}'/></defs>"
    );
    for _ in 0..uses {
        s.push_str("<use href='#s'/>");
    }
    s.push_str("</svg>");
    s.into_bytes()
}

fn path_segments_svg(hex: &str, segments: usize, id_salt: &str) -> Vec<u8> {
    // M 0 0 (1) + (segments - 2) L + Z (1) = segments segments.
    assert!(segments >= 3);
    let mut d = String::from("M0 0");
    for i in 1..=(segments - 2) {
        d.push_str(&format!(" L{i} 10"));
    }
    d.push_str(" Z");
    format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'><!--{id_salt}-->\
         <path d='{d}' fill='{hex}'/></svg>"
    )
    .into_bytes()
}

fn glyph_svg(hex: &str, text: &str, id_salt: &str) -> Vec<u8> {
    // Includes a marker rect before the text to verify whole-SVG refusal (nothing partial).
    format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='80' height='20'><!--{id_salt}-->\
         <rect width='10' height='10' fill='{hex}'/>\
         <text x='2' y='15' font-size='12'>{text}</text></svg>"
    )
    .into_bytes()
}

fn gradient_svg(hex: &str, id_salt: &str) -> Vec<u8> {
    // 40x10 CSS px -> 160x40 = 6400 raster pixels at SCALE=4.0.
    format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='10'><!--{id_salt}-->\
         <defs><linearGradient id='g' spreadMethod='repeat'><stop offset='0' stop-color='{hex}'/>\
         <stop offset='1' stop-color='#000000'/></linearGradient></defs>\
         <rect width='40' height='10' fill='url(#g)'/></svg>"
    )
    .into_bytes()
}

fn filter_svg(hex: &str) -> Vec<u8> {
    format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='10'>\
         <defs><filter id='f'><feGaussianBlur stdDeviation='1'/></filter></defs>\
         <rect width='40' height='10' fill='{hex}' filter='url(#f)'/></svg>"
    )
    .into_bytes()
}

// ---------------------------------------------------------------------------
// 1. Defaults match the documented values
// ---------------------------------------------------------------------------

#[test]
fn svg_limit_defaults_match_specification() {
    let options = RenderOptions::default();
    assert!(!options.svg_vector_only);
    assert_eq!(options.limits.max_svg_bytes, 8 * 1024 * 1024);
    assert_eq!(options.limits.max_svg_depth, 256);
    assert_eq!(options.limits.max_svg_elements, 100_000);
    assert_eq!(options.limits.max_svg_use_elements, 100_000);
    assert_eq!(options.limits.max_svg_path_segments, 2_000_000);
    assert_eq!(options.limits.max_svg_glyphs, 500_000);
    assert_eq!(options.limits.max_svg_pixels, 64_000_000);
}

// ---------------------------------------------------------------------------
// 2. max_svg_bytes: single, repeat (cache hit), aliased URLs, distinct cumulative, rollback
// ---------------------------------------------------------------------------

#[test]
fn max_svg_bytes_boundaries_cache_and_cumulative_rollback() {
    let a = svg_of_exact_bytes("#D02020", 160, "a");
    let b_over = svg_of_exact_bytes("#20A030", 161, "b");
    let c_small = svg_of_exact_bytes("#2040D0", 130, "c");

    // Single SVG: at limit succeeds, one byte over fails.
    let mut opts = RenderOptions::default();
    opts.limits.max_svg_bytes = 160;
    opts.assets.files.insert("a.svg".into(), a.clone());
    let ok = render(&format!("<img src='a.svg'>{MARK}"), &opts).unwrap();
    assert!(ok.warnings.is_empty(), "{:?}", ok.warnings);
    assert_eq!(count_color(&ok.pdf, COLOR_A), 1);
    assert_eq!(count_color(&ok.pdf, MARK_COLOR), 1);

    opts.assets.files.insert("b.svg".into(), b_over.clone());
    let over = render(&format!("<img src='b.svg'>{MARK}"), &opts).unwrap();
    assert_eq!(over.warnings.len(), 1, "{:?}", over.warnings);
    assert!(
        over.warnings[0].contains("max_svg_bytes"),
        "{:?}",
        over.warnings
    );
    assert_eq!(count_color(&over.pdf, COLOR_B), 0);
    assert_eq!(count_color(&over.pdf, MARK_COLOR), 1);

    // Same SVG repeated (cache hit): 5 copies of 160B still fit in max_svg_bytes = 160.
    let repeat = render(
        &format!("<img src='a.svg'><img src='a.svg'><img src='a.svg'>{MARK}"),
        &opts,
    )
    .unwrap();
    assert!(repeat.warnings.is_empty(), "{:?}", repeat.warnings);
    assert_eq!(count_color(&repeat.pdf, COLOR_A), 3);

    // Same bytes under two different URLs: prepared once, fits in max_svg_bytes = 160.
    opts.assets.files.insert("a_alias.svg".into(), a.clone());
    let alias = render(
        &format!("<img src='a.svg'><img src='a_alias.svg'>{MARK}"),
        &opts,
    )
    .unwrap();
    assert!(alias.warnings.is_empty(), "{:?}", alias.warnings);
    assert_eq!(count_color(&alias.pdf, COLOR_A), 2);

    // Many distinct SVGs together past the limit + rollback allowing a later smaller SVG:
    // budget = 290; a (160) fits (130 left), b_over (161) refused (130 still left), c_small (130) fits!
    let mut cum = RenderOptions::default();
    cum.limits.max_svg_bytes = 290;
    cum.assets.files.insert("a.svg".into(), a);
    cum.assets.files.insert("b.svg".into(), b_over);
    cum.assets.files.insert("c.svg".into(), c_small);
    let out = render(
        &format!("<img src='a.svg'><img src='b.svg'><img src='c.svg'>{MARK}"),
        &cum,
    )
    .unwrap();
    assert_eq!(out.warnings.len(), 1, "{:?}", out.warnings);
    assert!(
        out.warnings[0].contains("max_svg_bytes"),
        "{:?}",
        out.warnings
    );
    assert_eq!(count_color(&out.pdf, COLOR_A), 1, "earlier SVG drawn");
    assert_eq!(count_color(&out.pdf, COLOR_B), 0, "over-limit SVG absent");
    assert_eq!(
        count_color(&out.pdf, COLOR_C),
        1,
        "later fitting SVG drawn after rollback"
    );
    assert_eq!(count_color(&out.pdf, MARK_COLOR), 1, "HTML marker painted");
}

// ---------------------------------------------------------------------------
// 3. max_svg_depth: per-SVG (independent shallow copies stay valid)
// ---------------------------------------------------------------------------

#[test]
fn max_svg_depth_is_per_svg_and_shallow_copies_stay_valid() {
    let shallow_a = nested_depth_svg("#D02020", 4);
    let shallow_b = nested_depth_svg("#20A030", 4);
    let deep = nested_depth_svg("#2040D0", 5);

    let mut opts = RenderOptions::default();
    opts.limits.max_svg_depth = 4;
    opts.assets.files.insert("a.svg".into(), shallow_a.clone());
    opts.assets.files.insert("a2.svg".into(), shallow_a);
    opts.assets.files.insert("b.svg".into(), shallow_b);
    opts.assets.files.insert("deep.svg".into(), deep);

    // At limit: single, repeated, aliased, and distinct shallow SVGs all succeed.
    let ok = render(
        &format!("<img src='a.svg'><img src='a.svg'><img src='a2.svg'><img src='b.svg'>{MARK}"),
        &opts,
    )
    .unwrap();
    assert!(ok.warnings.is_empty(), "{:?}", ok.warnings);
    assert_eq!(count_color(&ok.pdf, COLOR_A), 3);
    assert_eq!(count_color(&ok.pdf, COLOR_B), 1);

    // Over limit: deep SVG refused, earlier and later shallow SVGs still drawn.
    let over = render(
        &format!("<img src='a.svg'><img src='deep.svg'><img src='b.svg'>{MARK}"),
        &opts,
    )
    .unwrap();
    assert_eq!(over.warnings.len(), 1, "{:?}", over.warnings);
    assert!(
        over.warnings[0].contains("max_svg_depth"),
        "{:?}",
        over.warnings
    );
    assert_eq!(count_color(&over.pdf, COLOR_A), 1);
    assert_eq!(count_color(&over.pdf, COLOR_C), 0);
    assert_eq!(count_color(&over.pdf, COLOR_B), 1);
    assert_eq!(count_color(&over.pdf, MARK_COLOR), 1);

    // Hard implementation ceiling (256) applies even if caller sets a larger value.
    let mut high = RenderOptions::default();
    high.limits.max_svg_depth = 500;
    high.assets
        .files
        .insert("too_deep.svg".into(), nested_depth_svg("#D02020", 257));
    let capped = render(&format!("<img src='too_deep.svg'>{MARK}"), &high).unwrap();
    assert_eq!(capped.warnings.len(), 1, "{:?}", capped.warnings);
    assert!(
        capped.warnings[0].contains("max_svg_depth"),
        "{:?}",
        capped.warnings
    );
    assert_eq!(count_color(&capped.pdf, COLOR_A), 0);
    assert_eq!(count_color(&capped.pdf, MARK_COLOR), 1);

    // Chained <use> depth respects caller-configured max_svg_depth while independent shallow
    // <use> copies stay valid.
    let use_chain = "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>\
        <defs><rect id='r' width='10' height='10' fill='#D02020'/>\
        <use id='u1' href='#r'/><use id='u2' href='#u1'/></defs>\
        <use href='#u2'/></svg>";
    let mut uopts = RenderOptions::default();
    uopts.limits.max_svg_depth = 4;
    uopts
        .assets
        .files
        .insert("chain.svg".into(), use_chain.as_bytes().to_vec());
    let chain_over = render(&format!("<img src='chain.svg'>{MARK}"), &uopts).unwrap();
    assert_eq!(chain_over.warnings.len(), 1, "{:?}", chain_over.warnings);
    assert!(
        chain_over.warnings[0].contains("max_svg_depth"),
        "{:?}",
        chain_over.warnings
    );
    assert_eq!(count_color(&chain_over.pdf, COLOR_A), 0);
    assert_eq!(count_color(&chain_over.pdf, MARK_COLOR), 1);
}

// ---------------------------------------------------------------------------
// 4. max_svg_elements: single, repeat, alias, cumulative, rollback, nested clone
// ---------------------------------------------------------------------------

#[test]
fn max_svg_elements_boundaries_cache_and_cumulative_rollback() {
    let a = elements_svg("#D02020", 5, "a");
    let b_over = elements_svg("#20A030", 6, "b");
    let c_small = elements_svg("#2040D0", 3, "c");

    let mut opts = RenderOptions::default();
    opts.limits.max_svg_elements = 5;
    opts.assets.files.insert("a.svg".into(), a.clone());
    opts.assets.files.insert("a_alias.svg".into(), a.clone());
    opts.assets.files.insert("b.svg".into(), b_over.clone());

    // Single at limit + repeated same URL + aliased URL all fit in 5.
    let ok = render(
        &format!("<img src='a.svg'><img src='a.svg'><img src='a_alias.svg'>{MARK}"),
        &opts,
    )
    .unwrap();
    assert!(ok.warnings.is_empty(), "{:?}", ok.warnings);
    assert_eq!(count_color(&ok.pdf, COLOR_A), 3);

    // Single over limit (6 > 5) refused.
    let over = render(&format!("<img src='b.svg'>{MARK}"), &opts).unwrap();
    assert_eq!(over.warnings.len(), 1, "{:?}", over.warnings);
    assert!(
        over.warnings[0].contains("max_svg_elements"),
        "{:?}",
        over.warnings
    );
    assert_eq!(count_color(&over.pdf, COLOR_B), 0);
    assert_eq!(count_color(&over.pdf, MARK_COLOR), 1);

    // Cumulative with rollback: budget = 8; a (5) fits (3 left), b (6) refused (3 left), c (3) fits.
    let mut cum = RenderOptions::default();
    cum.limits.max_svg_elements = 8;
    cum.assets.files.insert("a.svg".into(), a);
    cum.assets.files.insert("b.svg".into(), b_over);
    cum.assets.files.insert("c.svg".into(), c_small);
    let out = render(
        &format!("<img src='a.svg'><img src='b.svg'><img src='c.svg'>{MARK}"),
        &cum,
    )
    .unwrap();
    assert_eq!(out.warnings.len(), 1, "{:?}", out.warnings);
    assert!(
        out.warnings[0].contains("max_svg_elements"),
        "{:?}",
        out.warnings
    );
    assert_eq!(count_color(&out.pdf, COLOR_A), 1);
    assert_eq!(count_color(&out.pdf, COLOR_B), 0);
    assert_eq!(count_color(&out.pdf, COLOR_C), 1);
    assert_eq!(count_color(&out.pdf, MARK_COLOR), 1);
}

#[test]
fn cloning_a_cached_nested_svg_is_charged_against_max_svg_elements() {
    // Inner SVG has 10 elements; outer SVG embeds the same inner data: SVG 5 times.
    // Outer itself has 6 elements (<svg> + 5 <image>); first inner parse = 10; 4 clones = 40.
    // Total = 56 elements. With max_svg_elements = 25, reuse past the budget is refused.
    let inner = elements_svg("#D02020", 10, "inner");
    let data_uri = format!("data:image/svg+xml;base64,{}", base64_encode(&inner));
    let outer = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='20'>\
         <image href='{data_uri}' width='20' height='20' x='0'/>\
         <image href='{data_uri}' width='20' height='20' x='20'/>\
         <image href='{data_uri}' width='20' height='20' x='40'/>\
         <image href='{data_uri}' width='20' height='20' x='60'/>\
         <image href='{data_uri}' width='20' height='20' x='80'/></svg>"
    );
    let mut opts = RenderOptions::default();
    opts.limits.max_svg_elements = 25;
    opts.assets
        .files
        .insert("outer.svg".into(), outer.into_bytes());
    let out = render(&format!("<img src='outer.svg'>{MARK}"), &opts).unwrap();
    assert_eq!(out.warnings.len(), 1, "{:?}", out.warnings);
    assert!(
        out.warnings[0].contains("max_svg_elements"),
        "reusing cached nested SVG past element budget must warn: {:?}",
        out.warnings
    );
    assert_eq!(
        count_color(&out.pdf, COLOR_A),
        1,
        "first nested SVG draws while over-budget clones are refused"
    );
    assert_eq!(count_color(&out.pdf, MARK_COLOR), 1);
}

// ---------------------------------------------------------------------------
// 5. max_svg_use_elements: single, repeat, alias, cumulative, rollback
// ---------------------------------------------------------------------------

#[test]
fn max_svg_use_elements_boundaries_cache_and_cumulative_rollback() {
    let a = use_svg("#D02020", 4, "a");
    let b_over = use_svg("#20A030", 5, "b");
    let c_small = use_svg("#2040D0", 2, "c");

    let mut opts = RenderOptions::default();
    opts.limits.max_svg_use_elements = 4;
    opts.assets.files.insert("a.svg".into(), a.clone());
    opts.assets.files.insert("a_alias.svg".into(), a.clone());
    opts.assets.files.insert("b.svg".into(), b_over.clone());

    // At limit: single, repeated same URL, and aliased URL all fit (prepared once).
    let ok = render(
        &format!("<img src='a.svg'><img src='a.svg'><img src='a_alias.svg'>{MARK}"),
        &opts,
    )
    .unwrap();
    assert!(ok.warnings.is_empty(), "{:?}", ok.warnings);
    assert_eq!(count_color(&ok.pdf, COLOR_A), 12); // 4 rects * 3 placements

    // Over limit: refused whole.
    let over = render(&format!("<img src='b.svg'>{MARK}"), &opts).unwrap();
    assert_eq!(over.warnings.len(), 1, "{:?}", over.warnings);
    assert!(
        over.warnings[0].contains("max_svg_use_elements"),
        "{:?}",
        over.warnings
    );
    assert_eq!(count_color(&over.pdf, COLOR_B), 0);
    assert_eq!(count_color(&over.pdf, MARK_COLOR), 1);

    // Cumulative + rollback: budget = 6; a (4) fits (2 left), b (5) refused (2 left), c (2) fits.
    let mut cum = RenderOptions::default();
    cum.limits.max_svg_use_elements = 6;
    cum.assets.files.insert("a.svg".into(), a);
    cum.assets.files.insert("b.svg".into(), b_over);
    cum.assets.files.insert("c.svg".into(), c_small);
    let out = render(
        &format!("<img src='a.svg'><img src='b.svg'><img src='c.svg'>{MARK}"),
        &cum,
    )
    .unwrap();
    assert_eq!(out.warnings.len(), 1, "{:?}", out.warnings);
    assert!(
        out.warnings[0].contains("max_svg_use_elements"),
        "{:?}",
        out.warnings
    );
    assert_eq!(count_color(&out.pdf, COLOR_A), 4);
    assert_eq!(count_color(&out.pdf, COLOR_B), 0);
    assert_eq!(count_color(&out.pdf, COLOR_C), 2);
    assert_eq!(count_color(&out.pdf, MARK_COLOR), 1);
}

// ---------------------------------------------------------------------------
// 6. max_svg_path_segments: single, repeat (per-placement), alias, cumulative, rollback
// ---------------------------------------------------------------------------

#[test]
fn max_svg_path_segments_boundaries_cache_and_cumulative_rollback() {
    let a = path_segments_svg("#D02020", 6, "a");
    let b_over = path_segments_svg("#20A030", 7, "b");
    let c_small = path_segments_svg("#2040D0", 4, "c");

    // Single SVG: at limit (6) passes, over limit (7) fails.
    let mut opts = RenderOptions::default();
    opts.limits.max_svg_path_segments = 6;
    opts.assets.files.insert("a.svg".into(), a.clone());
    opts.assets.files.insert("b.svg".into(), b_over.clone());

    let ok = render(&format!("<img src='a.svg'>{MARK}"), &opts).unwrap();
    assert!(ok.warnings.is_empty(), "{:?}", ok.warnings);
    assert_eq!(count_color(&ok.pdf, COLOR_A), 1);

    let over = render(&format!("<img src='b.svg'>{MARK}"), &opts).unwrap();
    assert_eq!(over.warnings.len(), 1, "{:?}", over.warnings);
    assert!(
        over.warnings[0].contains("max_svg_path_segments"),
        "{:?}",
        over.warnings
    );
    assert_eq!(count_color(&over.pdf, COLOR_B), 0);
    assert_eq!(count_color(&over.pdf, MARK_COLOR), 1);

    // Same SVG repeated (cache hit): each vector placement clones segments into the PDF.
    // Budget = 12 allows 2 placements (6+6=12) and refuses the 3rd with 1 warning.
    let mut rep = RenderOptions::default();
    rep.limits.max_svg_path_segments = 12;
    rep.assets.files.insert("a.svg".into(), a.clone());
    rep.assets.files.insert("a_alias.svg".into(), a.clone());
    let two_ok = render(
        &format!("<img src='a.svg'><img src='a_alias.svg'>{MARK}"),
        &rep,
    )
    .unwrap();
    assert!(two_ok.warnings.is_empty(), "{:?}", two_ok.warnings);
    assert_eq!(count_color(&two_ok.pdf, COLOR_A), 2);

    let third_over = render(
        &format!("<img src='a.svg'><img src='a.svg'><img src='a.svg'>{MARK}"),
        &rep,
    )
    .unwrap();
    assert_eq!(third_over.warnings.len(), 1, "{:?}", third_over.warnings);
    assert!(
        third_over.warnings[0].contains("max_svg_path_segments"),
        "{:?}",
        third_over.warnings
    );
    assert_eq!(count_color(&third_over.pdf, COLOR_A), 2);
    assert_eq!(count_color(&third_over.pdf, MARK_COLOR), 1);

    // Same bytes under a third distinct URL still count per vector placement.
    rep.assets.files.insert("a_alias2.svg".into(), a.clone());
    let third_alias_over = render(
        &format!("<img src='a.svg'><img src='a_alias.svg'><img src='a_alias2.svg'>{MARK}"),
        &rep,
    )
    .unwrap();
    assert_eq!(
        third_alias_over.warnings.len(),
        1,
        "{:?}",
        third_alias_over.warnings
    );
    assert!(
        third_alias_over.warnings[0].contains("max_svg_path_segments"),
        "{:?}",
        third_alias_over.warnings
    );
    assert_eq!(count_color(&third_alias_over.pdf, COLOR_A), 2);
    assert_eq!(count_color(&third_alias_over.pdf, MARK_COLOR), 1);

    // Many distinct SVGs + rollback: budget = 10; a (6) fits (4 left), b (7) refused (4 left), c (4) fits.
    let mut cum = RenderOptions::default();
    cum.limits.max_svg_path_segments = 10;
    cum.assets.files.insert("a.svg".into(), a);
    cum.assets.files.insert("b.svg".into(), b_over);
    cum.assets.files.insert("c.svg".into(), c_small);
    let out = render(
        &format!("<img src='a.svg'><img src='b.svg'><img src='c.svg'>{MARK}"),
        &cum,
    )
    .unwrap();
    assert_eq!(out.warnings.len(), 1, "{:?}", out.warnings);
    assert!(
        out.warnings[0].contains("max_svg_path_segments"),
        "{:?}",
        out.warnings
    );
    assert_eq!(count_color(&out.pdf, COLOR_A), 1);
    assert_eq!(count_color(&out.pdf, COLOR_B), 0);
    assert_eq!(count_color(&out.pdf, COLOR_C), 1);
    assert_eq!(count_color(&out.pdf, MARK_COLOR), 1);

    // Three distinct colors where both the second and third exceed the remaining budget:
    // the first stays drawn while both later SVGs are refused.
    let c_over = path_segments_svg("#2040D0", 7, "c2");
    cum.assets.files.insert("c_over.svg".into(), c_over);
    let out_both = render(
        &format!("<img src='a.svg'><img src='b.svg'><img src='c_over.svg'>{MARK}"),
        &cum,
    )
    .unwrap();
    assert!(
        out_both
            .warnings
            .iter()
            .any(|w| w.contains("max_svg_path_segments")),
        "{:?}",
        out_both.warnings
    );
    assert_eq!(count_color(&out_both.pdf, COLOR_A), 1);
    assert_eq!(count_color(&out_both.pdf, COLOR_B), 0);
    assert_eq!(count_color(&out_both.pdf, COLOR_C), 0);
    assert_eq!(count_color(&out_both.pdf, MARK_COLOR), 1);
}

// ---------------------------------------------------------------------------
// 7. max_svg_glyphs: single, repeat (per-placement), alias, cumulative, whole-SVG refusal & rollback
// ---------------------------------------------------------------------------

#[test]
fn max_svg_glyphs_boundaries_cache_and_cumulative_rollback() {
    let a = glyph_svg("#D02020", "Hello", "a"); // 5 glyphs
    let b_over = glyph_svg("#20A030", "World!", "b"); // 6 glyphs
    let c_small = glyph_svg("#2040D0", "Ok", "c"); // 2 glyphs

    // Single SVG: at limit (5) passes, over limit (6) fails WHOLE SVG (neither rect nor text drawn).
    let mut opts = RenderOptions::default();
    opts.limits.max_svg_glyphs = 5;
    opts.assets.files.insert("a.svg".into(), a.clone());
    opts.assets.files.insert("b.svg".into(), b_over.clone());

    let ok = render(&format!("<img src='a.svg'>{MARK}"), &opts).unwrap();
    assert!(ok.warnings.is_empty(), "{:?}", ok.warnings);
    assert_eq!(count_color(&ok.pdf, COLOR_A), 1);
    assert!(page_text(&ok.pdf).contains("Hello"));

    let over = render(&format!("<img src='b.svg'>{MARK}"), &opts).unwrap();
    assert_eq!(over.warnings.len(), 1, "{:?}", over.warnings);
    assert!(
        over.warnings[0].contains("max_svg_glyphs"),
        "{:?}",
        over.warnings
    );
    assert_eq!(
        count_color(&over.pdf, COLOR_B),
        0,
        "whole-SVG refusal: no partial rect"
    );
    assert!(!page_text(&over.pdf).contains("World"));
    assert_eq!(count_color(&over.pdf, MARK_COLOR), 1);

    // Repeated same SVG and aliased URL: budget = 10 allows 2 placements (5+5=10), 3rd refused.
    let mut rep = RenderOptions::default();
    rep.limits.max_svg_glyphs = 10;
    rep.assets.files.insert("a.svg".into(), a.clone());
    rep.assets.files.insert("a_alias.svg".into(), a.clone());
    let two_ok = render(
        &format!("<img src='a.svg'><img src='a_alias.svg'>{MARK}"),
        &rep,
    )
    .unwrap();
    assert!(two_ok.warnings.is_empty(), "{:?}", two_ok.warnings);
    assert_eq!(count_color(&two_ok.pdf, COLOR_A), 2);

    let third_over = render(
        &format!("<img src='a.svg'><img src='a.svg'><img src='a.svg'>{MARK}"),
        &rep,
    )
    .unwrap();
    assert_eq!(third_over.warnings.len(), 1, "{:?}", third_over.warnings);
    assert!(
        third_over.warnings[0].contains("max_svg_glyphs"),
        "{:?}",
        third_over.warnings
    );
    assert_eq!(count_color(&third_over.pdf, COLOR_A), 2);
    assert_eq!(count_color(&third_over.pdf, MARK_COLOR), 1);

    // Distinct SVGs + rollback: budget = 7; a (5) fits (2 left), b (6) refused (2 left), c (2) fits.
    let mut cum = RenderOptions::default();
    cum.limits.max_svg_glyphs = 7;
    cum.assets.files.insert("a.svg".into(), a);
    cum.assets.files.insert("b.svg".into(), b_over);
    cum.assets.files.insert("c.svg".into(), c_small);
    let out = render(
        &format!("<img src='a.svg'><img src='b.svg'><img src='c.svg'>{MARK}"),
        &cum,
    )
    .unwrap();
    assert_eq!(out.warnings.len(), 1, "{:?}", out.warnings);
    assert!(
        out.warnings[0].contains("max_svg_glyphs"),
        "{:?}",
        out.warnings
    );
    assert_eq!(count_color(&out.pdf, COLOR_A), 1);
    assert_eq!(count_color(&out.pdf, COLOR_B), 0);
    assert_eq!(count_color(&out.pdf, COLOR_C), 1);
    assert_eq!(count_color(&out.pdf, MARK_COLOR), 1);
}

#[test]
fn max_svg_glyphs_enforces_outlined_text_and_pixel_fallback_text() {
    // Stroked text takes the outlined-glyph path in `svg/draw.rs`.
    let outlined = "<svg xmlns='http://www.w3.org/2000/svg' width='80' height='20'>\
        <rect width='10' height='10' fill='#D02020'/>\
        <text x='2' y='15' font-size='12' fill='#000' stroke='#000'>Hello</text></svg>";
    let mut opts = RenderOptions::default();
    opts.limits.max_svg_glyphs = 3;
    opts.assets
        .files
        .insert("outlined.svg".into(), outlined.as_bytes().to_vec());
    let out = render(&format!("<img src='outlined.svg'>{MARK}"), &opts).unwrap();
    assert_eq!(out.warnings.len(), 1, "{:?}", out.warnings);
    assert!(
        out.warnings[0].contains("max_svg_glyphs"),
        "{:?}",
        out.warnings
    );
    assert_eq!(
        count_color(&out.pdf, COLOR_A),
        0,
        "whole-SVG refusal on outlined text"
    );
    assert_eq!(count_color(&out.pdf, MARK_COLOR), 1);

    // Gradient + text takes the pixel-fallback path (`count_tree_glyphs`).
    let grad_text = "<svg xmlns='http://www.w3.org/2000/svg' width='80' height='20'>\
        <defs><linearGradient id='g' spreadMethod='repeat'><stop offset='0' stop-color='#f00'/>\
        <stop offset='1' stop-color='#00f'/></linearGradient></defs>\
        <rect width='80' height='20' fill='url(#g)'/>\
        <text x='2' y='15' font-size='12' fill='#fff'>Hello</text></svg>";
    opts.assets
        .files
        .insert("grad_text.svg".into(), grad_text.as_bytes().to_vec());
    let out = render(&format!("<img src='grad_text.svg'>{MARK}"), &opts).unwrap();
    assert_eq!(out.warnings.len(), 1, "{:?}", out.warnings);
    assert!(
        out.warnings[0].contains("max_svg_glyphs"),
        "{:?}",
        out.warnings
    );
    assert_eq!(
        image_count(&out.pdf),
        0,
        "whole-SVG refusal on pixel-fallback text"
    );
    assert_eq!(count_color(&out.pdf, MARK_COLOR), 1);
}

// ---------------------------------------------------------------------------
// 8. max_svg_pixels: single, repeat (cache hit at same size), alias, distinct cumulative
// ---------------------------------------------------------------------------

#[test]
fn max_svg_pixels_boundaries_cache_and_cumulative_warning_names_option() {
    let g1 = gradient_svg("#D02020", "1"); // 40x10 CSS -> 160x40 = 6400 px
    let g2 = gradient_svg("#20A030", "2"); // 160x40 = 6400 px

    // Single SVG: at limit (6400) passes, one pixel under (6399) fails with max_svg_pixels.
    let mut opts = RenderOptions::default();
    opts.limits.max_svg_pixels = 6400;
    opts.assets.files.insert("g1.svg".into(), g1.clone());
    opts.assets.files.insert("g1_alias.svg".into(), g1.clone());
    opts.assets.files.insert("g2.svg".into(), g2);

    let ok = render(&format!("<img src='g1.svg'>{MARK}"), &opts).unwrap();
    assert!(ok.warnings.is_empty(), "{:?}", ok.warnings);
    assert_eq!(image_count(&ok.pdf), 1);

    // Same SVG repeated at same size (cache hit) and aliased URL: still 1 raster = 6400 px.
    let cached = render(
        &format!("<img src='g1.svg'><img src='g1.svg'><img src='g1_alias.svg'>{MARK}"),
        &opts,
    )
    .unwrap();
    assert!(cached.warnings.is_empty(), "{:?}", cached.warnings);
    assert_eq!(image_count(&cached.pdf), 1);

    // Distinct second gradient SVG pushes past 6400 -> 1st drawn, 2nd absent, 1 warning naming max_svg_pixels.
    let cum = render(
        &format!("<img src='g1.svg'><img src='g2.svg'>{MARK}"),
        &opts,
    )
    .unwrap();
    assert_eq!(cum.warnings.len(), 1, "{:?}", cum.warnings);
    assert!(
        cum.warnings[0].contains("max_svg_pixels"),
        "{:?}",
        cum.warnings
    );
    assert_eq!(image_count(&cum.pdf), 1);
    assert_eq!(count_color(&cum.pdf, MARK_COLOR), 1);

    // Single over limit (6399 < 6400).
    opts.limits.max_svg_pixels = 6399;
    let over = render(&format!("<img src='g1.svg'>{MARK}"), &opts).unwrap();
    assert_eq!(over.warnings.len(), 1, "{:?}", over.warnings);
    assert!(
        over.warnings[0].contains("max_svg_pixels"),
        "{:?}",
        over.warnings
    );
    assert_eq!(image_count(&over.pdf), 0);
    assert_eq!(count_color(&over.pdf, MARK_COLOR), 1);

    // Same SVG placed at a second distinct display size requires a new raster and charges pixels.
    opts.limits.max_svg_pixels = 6400;
    let two_sizes = render(
        &format!("<img src='g1.svg' width='40' height='10'><img src='g1.svg' width='80' height='20'>{MARK}"),
        &opts,
    )
    .unwrap();
    assert_eq!(two_sizes.warnings.len(), 1, "{:?}", two_sizes.warnings);
    assert!(
        two_sizes.warnings[0].contains("max_svg_pixels"),
        "{:?}",
        two_sizes.warnings
    );
    assert_eq!(image_count(&two_sizes.pdf), 1);
    assert_eq!(count_color(&two_sizes.pdf, MARK_COLOR), 1);

    // Rollback: an oversized gradient SVG (80x20 -> 320x80 = 25600 px > 6400) is refused without
    // consuming budget, so a later smaller fitting gradient SVG (40x10 -> 6400 px) still draws.
    let g_big = "<svg xmlns='http://www.w3.org/2000/svg' width='80' height='20'>\
        <defs><linearGradient id='g' spreadMethod='repeat'><stop offset='0' stop-color='#2040D0'/>\
        <stop offset='1' stop-color='#000000'/></linearGradient></defs>\
        <rect width='80' height='20' fill='url(#g)'/></svg>";
    opts.assets
        .files
        .insert("g_big.svg".into(), g_big.as_bytes().to_vec());
    let rollback = render(
        &format!("<img src='g_big.svg'><img src='g1.svg'>{MARK}"),
        &opts,
    )
    .unwrap();
    assert_eq!(rollback.warnings.len(), 1, "{:?}", rollback.warnings);
    assert!(
        rollback.warnings[0].contains("max_svg_pixels"),
        "{:?}",
        rollback.warnings
    );
    assert_eq!(
        image_count(&rollback.pdf),
        1,
        "later fitting gradient SVG draws after oversized one is refused"
    );
    assert_eq!(count_color(&rollback.pdf, MARK_COLOR), 1);
}

#[test]
fn raster_svg_route_deduplicates_bytes_and_honours_svg_vector_only() {
    // CSS media fragment `#xywh=` takes the direct rasterisation route (`Images::get`).
    let svg = svg_of_exact_bytes("#D02020", 160, "frag");
    let mut opts = RenderOptions::default();
    opts.limits.max_svg_bytes = 160;
    opts.assets.files.insert("f1.svg".into(), svg.clone());
    opts.assets.files.insert("f2.svg".into(), svg);

    // Same SVG bytes under two distinct URLs share one raster cache entry (0 extra bytes/pixels).
    let html = format!(
        "<div style=\"width:20px;height:20px;background-image:url('f1.svg#xywh=0,0,10,10')\"></div>\
         <div style=\"width:20px;height:20px;background-image:url('f2.svg#xywh=0,0,10,10')\"></div>\
         {MARK}"
    );
    let ok = render(&html, &opts).unwrap();
    assert!(ok.warnings.is_empty(), "{:?}", ok.warnings);
    assert_eq!(count_color(&ok.pdf, MARK_COLOR), 1);
    // Both aliases paint, each as often as one alone does.
    let one = render(
        "<div style=\"width:20px;height:20px;background-image:url('f1.svg#xywh=0,0,10,10')\"></div>",
        &opts,
    )
    .unwrap();
    assert!(one.warnings.is_empty(), "{:?}", one.warnings);
    let single = image_draws(&one.pdf);
    assert!(single >= 1, "one alias paints");
    assert_eq!(image_draws(&ok.pdf), 2 * single, "both aliases paint");
    assert!(image_count(&ok.pdf) >= 1);
    // The byte allowance admits one preparation only: other bytes of the same length under a
    // third URL are refused, naming the limit, while both aliases still paint.
    opts.assets
        .files
        .insert("f3.svg".into(), svg_of_exact_bytes("#20A030", 160, "frg2"));
    let third = render(
        &format!(
            "{html}<div style=\"width:20px;height:20px;\
             background-image:url('f3.svg#xywh=0,0,10,10')\"></div>"
        ),
        &opts,
    )
    .unwrap();
    assert_eq!(third.warnings.len(), 1, "{:?}", third.warnings);
    assert!(
        third.warnings[0].contains("max_svg_bytes"),
        "{:?}",
        third.warnings
    );
    assert_eq!(image_draws(&third.pdf), 2 * single);

    // Under `svg_vector_only`, direct SVG rasterisation is refused with 1 warning and 0 images.
    opts.svg_vector_only = true;
    let strict = render(&html, &opts).unwrap();
    assert_eq!(strict.warnings.len(), 1, "{:?}", strict.warnings);
    assert!(
        strict.warnings[0].contains("svg_vector_only"),
        "{:?}",
        strict.warnings
    );
    assert_eq!(image_count(&strict.pdf), 0);
    assert_eq!(count_color(&strict.pdf, MARK_COLOR), 1);
}

// ---------------------------------------------------------------------------
// 9. svg_vector_only: reaches SVG code and applies to current rasterisation
// ---------------------------------------------------------------------------

#[test]
fn svg_vector_only_refuses_raster_fallbacks_and_embedded_rasters() {
    let vec_svg = rect_svg("#D02020", "");
    let grad = gradient_svg("#20A030", "v");
    let filt = filter_svg("#2040D0");
    let embedded = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>\
         <rect width='20' height='20' fill='#D02020'/>\
         <image href='data:image/png;base64,{}' width='10' height='10'/></svg>",
        base64_encode(&solid_png(1, 1, [255, 0, 0]))
    )
    .into_bytes();

    let mut base = RenderOptions::default();
    base.assets.files.insert("vec.svg".into(), vec_svg);
    base.assets.files.insert("grad.svg".into(), grad);
    base.assets.files.insert("filt.svg".into(), filt);
    base.assets.files.insert("emb.svg".into(), embedded);

    // Default (false): gradient and filter render as images with zero warnings.
    let default_grad = render(&format!("<img src='grad.svg'>{MARK}"), &base).unwrap();
    assert!(
        default_grad.warnings.is_empty(),
        "{:?}",
        default_grad.warnings
    );
    assert_eq!(image_count(&default_grad.pdf), 1);

    let default_emb = render(&format!("<img src='emb.svg'>{MARK}"), &base).unwrap();
    assert!(
        default_emb.warnings.is_empty(),
        "{:?}",
        default_emb.warnings
    );
    assert_eq!(image_count(&default_emb.pdf), 1);

    // Strict (true): pure vector still renders cleanly with 0 warnings and 0 images.
    let mut strict = base.clone();
    strict.svg_vector_only = true;

    let strict_vec = render(&format!("<img src='vec.svg'>{MARK}"), &strict).unwrap();
    assert!(strict_vec.warnings.is_empty(), "{:?}", strict_vec.warnings);
    assert_eq!(image_count(&strict_vec.pdf), 0);
    assert_eq!(count_color(&strict_vec.pdf, COLOR_A), 1);

    // Strict (true): gradient and filter are NOT rasterised, emit 1 warning naming svg_vector_only.
    for (file, label) in [("grad.svg", "gradient"), ("filt.svg", "filter")] {
        let out = render(&format!("<img src='{file}'>{MARK}"), &strict).unwrap();
        assert_eq!(out.warnings.len(), 1, "{label}: {:?}", out.warnings);
        assert!(
            out.warnings[0].contains("svg_vector_only"),
            "{label}: {:?}",
            out.warnings
        );
        assert_eq!(
            image_count(&out.pdf),
            0,
            "{label}: zero images in strict mode"
        );
        assert_eq!(count_color(&out.pdf, MARK_COLOR), 1);
    }

    // Strict (true): embedded raster <image> is not drawn, emits warning, 0 images in PDF.
    let strict_emb = render(&format!("<img src='emb.svg'>{MARK}"), &strict).unwrap();
    assert_eq!(strict_emb.warnings.len(), 1, "{:?}", strict_emb.warnings);
    assert!(
        strict_emb.warnings[0].contains("svg_vector_only"),
        "{:?}",
        strict_emb.warnings
    );
    assert_eq!(image_count(&strict_emb.pdf), 0);
    assert_eq!(count_color(&strict_emb.pdf, MARK_COLOR), 1);

    // Refusing a gradient SVG under `svg_vector_only` must not consume `max_svg_bytes` from a
    // subsequent valid vector SVG.
    let grad_strict = gradient_svg("#20A030", "strict");
    let small_vec = svg_of_exact_bytes("#D02020", 160, "v");
    let mut budget_strict = RenderOptions {
        svg_vector_only: true,
        ..RenderOptions::default()
    };
    // Enough for either SVG alone, but NOT both together (`grad_strict.len() + 160 > max`).
    budget_strict.limits.max_svg_bytes = grad_strict.len();
    budget_strict
        .assets
        .files
        .insert("grad.svg".into(), grad_strict);
    budget_strict
        .assets
        .files
        .insert("vec.svg".into(), small_vec);
    let out = render(
        &format!("<img src='grad.svg'><img src='vec.svg'>{MARK}"),
        &budget_strict,
    )
    .unwrap();
    assert_eq!(out.warnings.len(), 1, "{:?}", out.warnings);
    assert!(
        out.warnings[0].contains("svg_vector_only"),
        "{:?}",
        out.warnings
    );
    assert_eq!(image_count(&out.pdf), 0);
    assert_eq!(
        count_color(&out.pdf, COLOR_A),
        1,
        "valid vector SVG still draws after refused gradient SVG"
    );
    assert_eq!(count_color(&out.pdf, MARK_COLOR), 1);
}

// ---------------------------------------------------------------------------
// 10. JSON options & schema validation (semantic behaviour + rejection of bad inputs)
// ---------------------------------------------------------------------------

#[test]
fn json_options_round_trip_and_change_render_behaviour() {
    let parsed = RenderOptions::from_json(
        r#"{
            "svg_vector_only": true,
            "limits": {
                "max_svg_bytes": 1234,
                "max_svg_depth": 12,
                "max_svg_elements": 34,
                "max_svg_use_elements": 56,
                "max_svg_path_segments": 78,
                "max_svg_glyphs": 90,
                "max_svg_pixels": 12345
            }
        }"#,
    )
    .expect("valid JSON");
    assert!(parsed.svg_vector_only);
    assert_eq!(parsed.limits.max_svg_bytes, 1234);
    assert_eq!(parsed.limits.max_svg_depth, 12);
    assert_eq!(parsed.limits.max_svg_elements, 34);
    assert_eq!(parsed.limits.max_svg_use_elements, 56);
    assert_eq!(parsed.limits.max_svg_path_segments, 78);
    assert_eq!(parsed.limits.max_svg_glyphs, 90);
    assert_eq!(parsed.limits.max_svg_pixels, 12345);

    // Verify each JSON option actually alters rendering behaviour.
    let cases: &[(&str, Vec<u8>, &str)] = &[
        (
            r#"{"limits":{"max_svg_bytes":50}}"#,
            svg_of_exact_bytes("#D02020", 140, "j"),
            "max_svg_bytes",
        ),
        (
            r#"{"limits":{"max_svg_depth":3}}"#,
            nested_depth_svg("#D02020", 4),
            "max_svg_depth",
        ),
        (
            r#"{"limits":{"max_svg_elements":3}}"#,
            elements_svg("#D02020", 4, "j"),
            "max_svg_elements",
        ),
        (
            r#"{"limits":{"max_svg_use_elements":2}}"#,
            use_svg("#D02020", 3, "j"),
            "max_svg_use_elements",
        ),
        (
            r#"{"limits":{"max_svg_path_segments":4}}"#,
            path_segments_svg("#D02020", 5, "j"),
            "max_svg_path_segments",
        ),
        (
            r#"{"limits":{"max_svg_glyphs":3}}"#,
            glyph_svg("#D02020", "Hello", "j"),
            "max_svg_glyphs",
        ),
        (
            r#"{"limits":{"max_svg_pixels":100}}"#,
            gradient_svg("#D02020", "j"),
            "max_svg_pixels",
        ),
        (
            r#"{"svg_vector_only":true}"#,
            gradient_svg("#D02020", "v"),
            "svg_vector_only",
        ),
    ];

    for (json_str, bytes, expected) in cases {
        let mut opts = RenderOptions::from_json(json_str).expect(json_str);
        opts.assets.files.insert("t.svg".into(), bytes.clone());
        let out = render(&format!("<img src='t.svg'>{MARK}"), &opts).unwrap();
        assert_eq!(out.warnings.len(), 1, "{json_str}: {:?}", out.warnings);
        assert!(
            out.warnings[0].contains(expected),
            "{json_str}: expected {expected} in {:?}",
            out.warnings
        );
        assert_eq!(count_color(&out.pdf, MARK_COLOR), 1);
    }
}

#[test]
fn invalid_svg_json_options_are_rejected() {
    let invalid_cases = [
        (r#"{"svg_vector_only": "yes"}"#, "svg_vector_only"),
        (r#"{"svg_vector_only": 1}"#, "svg_vector_only"),
        (r#"{"svg_vector_onli": true}"#, "svg_vector_onli"),
        (r#"{"limits": {"max_svg_bytes": -1}}"#, "max_svg_bytes"),
        (r#"{"limits": {"max_svg_bytes": "100"}}"#, "max_svg_bytes"),
        (r#"{"limits": {"max_svg_depth": -1}}"#, "max_svg_depth"),
        (
            r#"{"limits": {"max_svg_elements": -1}}"#,
            "max_svg_elements",
        ),
        (
            r#"{"limits": {"max_svg_use_elements": -1}}"#,
            "max_svg_use_elements",
        ),
        (
            r#"{"limits": {"max_svg_path_segments": -1}}"#,
            "max_svg_path_segments",
        ),
        (r#"{"limits": {"max_svg_glyphs": -1}}"#, "max_svg_glyphs"),
        (r#"{"limits": {"max_svg_bytez": 100}}"#, "max_svg_bytez"),
    ];
    for (text, mentions) in invalid_cases {
        match RenderOptions::from_json(text) {
            Err(Error::InvalidOptions(msg)) => {
                assert!(
                    msg.contains(mentions),
                    "{text}: {msg:?} should mention {mentions:?}"
                );
            }
            other => panic!("{text}: expected InvalidOptions, got {other:?}"),
        }
    }
}

#[test]
fn schema_documents_all_svg_options_and_types() {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../schema/render-options.schema.json");
    let schema: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(schema["properties"]["svg_vector_only"]["type"], "boolean");
    let limits = &schema["properties"]["limits"]["properties"];
    for name in [
        "max_svg_bytes",
        "max_svg_depth",
        "max_svg_elements",
        "max_svg_use_elements",
        "max_svg_path_segments",
        "max_svg_glyphs",
        "max_svg_pixels",
    ] {
        assert_eq!(limits[name]["type"], "integer", "{name}");
        assert_eq!(limits[name]["minimum"], 0, "{name}");
    }
    let default = Limits::default();
    assert_eq!(default.max_svg_bytes, 8_388_608);
}

// ---------------------------------------------------------------------------
// 11. Glyphs in effect subtrees (clip paths, masks, patterns, filter images, markers)
// ---------------------------------------------------------------------------

/// An SVG of a solid `COLOR_B` rectangle whose effect, set up by `defs` and `effect` (an
/// attribute on the rectangle's group), holds the five glyphs of "Hello" and no others.
fn effect_glyph_svg(defs: &str, effect: &str) -> String {
    format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='80' height='20'><defs>{defs}</defs>\
         <g {effect}><rect width='80' height='20' fill='#20A030'/></g></svg>"
    )
}

const HELLO: &str = "<text x='2' y='15' font-size='12' fill='white'>Hello</text>";

/// Renders `svg` with `max_svg_glyphs` at 5 and at 4. At 5 it draws, as `drawn` says, with
/// no warning; at 4 it is skipped as a whole, with one warning naming the limit, and the
/// HTML marker still drawn.
fn assert_effect_glyphs_counted(name: &str, svg: &str, drawn: impl Fn(&[u8]) -> bool) {
    let mut opts = RenderOptions::default();
    opts.assets
        .files
        .insert("effect.svg".into(), svg.as_bytes().to_vec());
    let html = format!("<img src='effect.svg'>{MARK}");

    opts.limits.max_svg_glyphs = 5;
    let fits = render(&html, &opts).unwrap();
    assert!(fits.warnings.is_empty(), "{name}: {:?}", fits.warnings);
    assert!(drawn(&fits.pdf), "{name}: drawn when its glyphs fit");

    opts.limits.max_svg_glyphs = 4;
    let over = render(&html, &opts).unwrap();
    assert_eq!(over.warnings.len(), 1, "{name}: {:?}", over.warnings);
    assert!(
        over.warnings[0].contains("max_svg_glyphs"),
        "{name}: {:?}",
        over.warnings
    );
    assert!(!drawn(&over.pdf), "{name}: nothing of it drawn");
    assert_eq!(image_count(&over.pdf), 0, "{name}");
    assert_eq!(count_color(&over.pdf, COLOR_B), 0, "{name}");
    assert_eq!(count_color(&over.pdf, MARK_COLOR), 1, "{name}");

    opts.limits.max_svg_glyphs = 0;
    let none = render(&html, &opts).unwrap();
    assert_eq!(none.warnings.len(), 1, "{name}: {:?}", none.warnings);
    assert!(none.warnings[0].contains("max_svg_glyphs"), "{name}");
    assert!(!drawn(&none.pdf), "{name}: nothing of it drawn at 0");
}

#[test]
fn max_svg_glyphs_counts_text_in_clip_paths_drawn_as_shapes() {
    let direct = effect_glyph_svg(
        &format!("<clipPath id='c'>{HELLO}</clipPath>"),
        "clip-path='url(#c)'",
    );
    assert_effect_glyphs_counted("clip path", &direct, |pdf| {
        count_color(pdf, COLOR_B) == 1 && image_count(pdf) == 0
    });
    // Text inside a clip path's own `clip-path`.
    let nested = effect_glyph_svg(
        &format!(
            "<clipPath id='inner'>{HELLO}</clipPath>\
             <clipPath id='c' clip-path='url(#inner)'><rect width='80' height='20'/></clipPath>"
        ),
        "clip-path='url(#c)'",
    );
    assert_effect_glyphs_counted("clip path of a clip path", &nested, |pdf| {
        count_color(pdf, COLOR_B) == 1
    });
}

#[test]
fn max_svg_glyphs_counts_text_in_masks_drawn_to_pixels() {
    let direct = effect_glyph_svg(
        &format!(
            "<mask id='m' maskUnits='userSpaceOnUse' x='0' y='0' width='80' height='20'>\
             {HELLO}</mask>"
        ),
        "mask='url(#m)'",
    );
    assert_effect_glyphs_counted("mask", &direct, |pdf| image_count(pdf) > 0);
    // Text inside a mask's own `mask`.
    let nested = effect_glyph_svg(
        &format!(
            "<mask id='inner' maskUnits='userSpaceOnUse' x='0' y='0' width='80' height='20'>\
             {HELLO}</mask>\
             <mask id='m' maskUnits='userSpaceOnUse' x='0' y='0' width='80' height='20' \
             mask='url(#inner)'><rect width='80' height='20' fill='white'/></mask>"
        ),
        "mask='url(#m)'",
    );
    assert_effect_glyphs_counted("mask of a mask", &nested, |pdf| image_count(pdf) > 0);
}

#[test]
fn max_svg_glyphs_counts_text_in_patterns() {
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='80' height='20'><defs>\
               <pattern id='p' patternUnits='userSpaceOnUse' width='80' height='20'>\
               <rect width='80' height='20' fill='#20A030'/>\
               <text x='2' y='15' font-size='12' fill='white'>Hello</text></pattern></defs>\
               <rect width='80' height='20' fill='url(#p)'/></svg>";
    assert_effect_glyphs_counted("pattern", svg, |pdf| image_count(pdf) > 0);
}

#[test]
fn max_svg_glyphs_counts_text_in_filter_images() {
    // `feImage` drawing an element of the document.
    let svg = effect_glyph_svg(
        "<text id='t' x='2' y='15' font-size='12' fill='white'>Hello</text>\
         <filter id='f' x='0' y='0' width='1' height='1'><feImage href='#t'/></filter>",
        "filter='url(#f)'",
    );
    assert_effect_glyphs_counted("filter image", &svg, |pdf| image_count(pdf) > 0);
}

#[test]
fn max_svg_glyphs_counts_text_in_markers() {
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='80' height='20'><defs>\
               <marker id='k' markerUnits='userSpaceOnUse' markerWidth='80' markerHeight='20' \
               refX='0' refY='0' overflow='visible'>\
               <text x='2' y='15' font-size='12' fill='#000'>Hello</text></marker></defs>\
               <rect width='80' height='20' fill='#20A030'/>\
               <path d='M0 0 L1 0' stroke='#20A030' marker-start='url(#k)'/></svg>";
    assert_effect_glyphs_counted("marker", svg, |pdf| count_color(pdf, COLOR_B) >= 1);
}

/// An SVG drawn to pixels (a gradient) with a shape that is not drawn, `hidden`, painted
/// with a pattern of five glyphs, which is therefore never drawn either.
fn hidden_pattern_svg(hidden: &str) -> String {
    format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='80' height='20'><defs>\
         <pattern id='p' patternUnits='userSpaceOnUse' width='80' height='20'>{HELLO}</pattern>\
         <linearGradient id='g' spreadMethod='repeat'><stop offset='0' stop-color='#2040D0'/>\
         <stop offset='1' stop-color='#000000'/></linearGradient></defs>\
         <rect width='80' height='20' fill='url(#g)'/>{hidden}</svg>"
    )
}

#[test]
fn max_svg_glyphs_skips_patterns_of_shapes_that_are_not_drawn() {
    let hidden_shapes = [
        "<rect width='80' height='20' visibility='hidden' fill='url(#p)'/>",
        "<rect width='80' height='20' visibility='hidden' fill='none' stroke='url(#p)'/>",
        "<text x='2' y='15' font-size='12' visibility='hidden' fill='url(#p)'>Hi</text>",
    ];
    // Five glyphs in a mask, drawn to pixels.
    let mask = effect_glyph_svg(
        &format!(
            "<mask id='m' maskUnits='userSpaceOnUse' x='0' y='0' width='80' height='20'>{HELLO}</mask>"
        ),
        "mask='url(#m)'",
    );
    for hidden in hidden_shapes {
        let mut opts = RenderOptions::default();
        opts.limits.max_svg_glyphs = 5;
        opts.assets
            .files
            .insert("hidden.svg".into(), hidden_pattern_svg(hidden).into_bytes());
        opts.assets
            .files
            .insert("mask.svg".into(), mask.clone().into_bytes());

        // Drawn to pixels as an image: the first takes no glyphs, the second its five.
        let out = render(
            &format!("<img src='hidden.svg'><img src='mask.svg'>{MARK}"),
            &opts,
        )
        .unwrap();
        assert!(out.warnings.is_empty(), "{hidden}: {:?}", out.warnings);
        assert_eq!(image_draws(&out.pdf), 2, "{hidden}");

        // Drawn to pixels for a media fragment, with no glyphs left.
        opts.limits.max_svg_glyphs = 0;
        let out = render(
            &format!(
                "<div style=\"width:80px;height:20px;\
                 background-image:url('hidden.svg#xywh=0,0,80,20')\"></div>{MARK}"
            ),
            &opts,
        )
        .unwrap();
        assert!(out.warnings.is_empty(), "{hidden}: {:?}", out.warnings);
        assert_eq!(image_draws(&out.pdf), 1, "{hidden}");
    }

    // A pattern on a shape that is drawn is still counted.
    let mut opts = RenderOptions::default();
    opts.limits.max_svg_glyphs = 4;
    opts.assets.files.insert(
        "shown.svg".into(),
        hidden_pattern_svg("<rect width='80' height='20' fill='url(#p)'/>").into_bytes(),
    );
    let out = render(&format!("<img src='shown.svg'>{MARK}"), &opts).unwrap();
    assert_eq!(out.warnings.len(), 1, "{:?}", out.warnings);
    assert!(
        out.warnings[0].contains("max_svg_glyphs"),
        "{:?}",
        out.warnings
    );
    assert_eq!(image_draws(&out.pdf), 0);
}

// ---------------------------------------------------------------------------
// 12. A refused raster request leaves the ordinary use of the same file alone
// ---------------------------------------------------------------------------

#[test]
fn svg_vector_only_raster_refusal_does_not_block_the_ordinary_use_of_the_file() {
    let mut opts = RenderOptions::default();
    opts.assets
        .files
        .insert("s.svg".into(), rect_svg("#20A030", ""));
    opts.assets
        .files
        .insert("p.png".into(), solid_png(1, 1, [255, 0, 0]));
    let background = |url: &str| {
        format!(
            "<div style=\"width:20px;height:20px;background-image:url('{url}');\
             background-size:100% 100%;background-repeat:no-repeat\"></div>"
        )
    };
    let html = format!(
        "{}{}{MARK}",
        background("s.svg#xywh=0,0,10,10"),
        background("s.svg")
    );

    // With the option off, the cropped `#xywh=` use draws as pixels while the ordinary
    // uncropped use shares preparation and stays crisp vector shapes.
    let default = render(&html, &opts).unwrap();
    assert!(default.warnings.is_empty(), "{:?}", default.warnings);
    assert_eq!(image_draws(&default.pdf), 1);
    assert_eq!(count_color(&default.pdf, COLOR_B), 1);

    // With it on, the raster request is refused and the ordinary use draws as shapes.
    opts.svg_vector_only = true;
    let strict = render(&html, &opts).unwrap();
    assert_eq!(strict.warnings.len(), 1, "{:?}", strict.warnings);
    assert!(
        strict.warnings[0].contains("svg_vector_only"),
        "{:?}",
        strict.warnings
    );
    assert_eq!(image_draws(&strict.pdf), 0);
    assert_eq!(count_color(&strict.pdf, COLOR_B), 1);
    assert_eq!(count_color(&strict.pdf, MARK_COLOR), 1);

    // The other way round, the ordinary use draws and the raster request is refused.
    let reversed = format!(
        "{}{}{MARK}",
        background("s.svg"),
        background("s.svg#xywh=0,0,10,10")
    );
    let strict = render(&reversed, &opts).unwrap();
    assert_eq!(strict.warnings.len(), 1, "{:?}", strict.warnings);
    assert_eq!(count_color(&strict.pdf, COLOR_B), 1);

    // A raster image file is shared by both uses, as before.
    let png = format!(
        "{}{}{MARK}",
        background("p.png#xywh=0,0,1,1"),
        background("p.png")
    );
    let strict = render(&png, &opts).unwrap();
    assert!(strict.warnings.is_empty(), "{:?}", strict.warnings);
    assert_eq!(image_draws(&strict.pdf), 2);
    assert_eq!(image_count(&strict.pdf), 1);
}

// ---------------------------------------------------------------------------
// 13. An SVG drawn to pixels: charged when prepared, given back when refused for pixels,
// and its warnings reported only once drawn
// ---------------------------------------------------------------------------

/// A gradient SVG of six elements, drawn to pixels, with `extra` markup inside.
fn fallback_svg(extra: &str) -> String {
    format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='10'>\
         <defs><linearGradient id='g' spreadMethod='repeat'><stop offset='0' stop-color='#D02020'/>\
         <stop offset='1' stop-color='#000000'/></linearGradient></defs>\
         <rect width='40' height='10' fill='url(#g)'/>{extra}</svg>"
    )
}

const FOREIGN: &str = "<foreignObject width='1' height='1'/>";

#[test]
fn a_fallback_refused_for_pixels_leaves_its_preparation_charges_to_later_svgs() {
    let mut opts = RenderOptions::default();
    opts.limits.max_svg_pixels = 0;
    opts.limits.max_svg_elements = 6;
    opts.assets
        .files
        .insert("grad.svg".into(), fallback_svg("").into_bytes());
    opts.assets
        .files
        .insert("green.svg".into(), rect_svg("#20A030", ""));
    let files = render(
        &format!("<img src='grad.svg'><img src='green.svg'>{MARK}"),
        &opts,
    )
    .unwrap();
    assert_eq!(files.warnings.len(), 1, "{:?}", files.warnings);
    assert!(
        files.warnings[0].contains("max_svg_pixels"),
        "{:?}",
        files.warnings
    );
    assert_eq!(image_count(&files.pdf), 0);
    assert_eq!(count_color(&files.pdf, COLOR_B), 1);
    assert_eq!(count_color(&files.pdf, MARK_COLOR), 1);

    // The same for `<svg>` elements.
    let inline = render(
        &format!(
            "{}{}{MARK}",
            fallback_svg(""),
            String::from_utf8(rect_svg("#20A030", "")).unwrap()
        ),
        &opts,
    )
    .unwrap();
    assert_eq!(inline.warnings.len(), 1, "{:?}", inline.warnings);
    assert!(inline.warnings[0].contains("max_svg_pixels"));
    assert_eq!(image_count(&inline.pdf), 0);
    assert_eq!(count_color(&inline.pdf, COLOR_B), 1);
    assert_eq!(count_color(&inline.pdf, MARK_COLOR), 1);
}

#[test]
fn a_fallback_refused_for_pixels_gives_only_the_warning_naming_the_limit() {
    let mut opts = RenderOptions::default();
    opts.assets
        .files
        .insert("warned.svg".into(), fallback_svg(FOREIGN).into_bytes());
    let html = format!("<img src='warned.svg'>{MARK}");

    // Drawn, it warns of what was left out of it.
    let drawn = render(&html, &opts).unwrap();
    assert_eq!(drawn.warnings.len(), 1, "{:?}", drawn.warnings);
    assert!(
        drawn.warnings[0].contains("foreignObject"),
        "{:?}",
        drawn.warnings
    );
    assert_eq!(image_count(&drawn.pdf), 1);

    // Refused, it warns of the limit alone.
    opts.limits.max_svg_pixels = 0;
    let refused = render(&html, &opts).unwrap();
    assert_eq!(refused.warnings.len(), 1, "{:?}", refused.warnings);
    assert!(
        refused.warnings[0].contains("max_svg_pixels"),
        "{:?}",
        refused.warnings
    );
    assert_eq!(image_count(&refused.pdf), 0);
    assert_eq!(count_color(&refused.pdf, MARK_COLOR), 1);

    // The same for an `<svg>` element.
    let inline = render(&format!("{}{MARK}", fallback_svg(FOREIGN)), &opts).unwrap();
    assert_eq!(inline.warnings.len(), 1, "{:?}", inline.warnings);
    assert!(inline.warnings[0].contains("max_svg_pixels"));

    // Dual refusal: refused for `max_svg_pixels` at one size (giving preparation charges back),
    // then refused for `max_svg_path_segments` at another size emits a coherent draw warning
    // (`could not draw image`, not `could not decode image`).
    let mut dual = RenderOptions::default();
    dual.limits.max_svg_path_segments = 12;
    dual.limits.max_svg_pixels = 6400;
    dual.assets
        .files
        .insert("a.svg".into(), gradient_svg("#D02020", "co"));
    dual.assets
        .files
        .insert("green.svg".into(), rect_svg("#20A030", ""));
    let dual_out = render(
        &format!(
            "<img src='a.svg' width='400' height='100'>\
             <img src='green.svg'><img src='green.svg'>\
             <img src='a.svg' width='40' height='10'>{MARK}"
        ),
        &dual,
    )
    .unwrap();
    assert_eq!(dual_out.warnings.len(), 2, "{:?}", dual_out.warnings);
    assert!(
        dual_out
            .warnings
            .iter()
            .any(|w| w.contains("`a.svg`") && w.contains("max_svg_pixels")),
        "{:?}",
        dual_out.warnings
    );
    assert!(
        dual_out.warnings.iter().any(|w| {
            w.contains("could not draw image `a.svg`") && w.contains("max_svg_path_segments")
        }),
        "{:?}",
        dual_out.warnings
    );
    assert!(
        !dual_out
            .warnings
            .iter()
            .any(|w| w.contains("could not decode")),
        "draw-time refusal must not say could not decode: {:?}",
        dual_out.warnings
    );
    assert_eq!(dual_out.svg_fallbacks.count, 0);
    assert_eq!(dual_out.svg_fallbacks.pixels, 0);
}

#[test]
fn a_fallback_is_charged_when_prepared_so_the_svgs_prepared_after_it_see_its_charges() {
    // The fallback (seven elements) is prepared first and charged then: the vector SVG after
    // it (two elements) no longer fits in eight. In the other order the fallback is refused.
    let mut opts = RenderOptions::default();
    opts.limits.max_svg_elements = 8;
    opts.assets
        .files
        .insert("warned.svg".into(), fallback_svg(FOREIGN).into_bytes());
    opts.assets
        .files
        .insert("green.svg".into(), rect_svg("#20A030", ""));
    let out = render(
        &format!("<img src='warned.svg'><img src='green.svg'>{MARK}"),
        &opts,
    )
    .unwrap();
    assert_eq!(out.warnings.len(), 2, "{:?}", out.warnings);
    assert!(
        out.warnings[0].contains("foreignObject"),
        "{:?}",
        out.warnings
    );
    assert!(
        out.warnings[1].contains("`green.svg`") && out.warnings[1].contains("max_svg_elements"),
        "{:?}",
        out.warnings
    );
    assert_eq!(image_count(&out.pdf), 1);
    assert_eq!(count_color(&out.pdf, COLOR_B), 0);
    assert_eq!(count_color(&out.pdf, MARK_COLOR), 1);

    let out = render(
        &format!("<img src='green.svg'><img src='warned.svg'>{MARK}"),
        &opts,
    )
    .unwrap();
    assert_eq!(out.warnings.len(), 1, "{:?}", out.warnings);
    assert!(
        out.warnings[0].contains("`warned.svg`") && out.warnings[0].contains("max_svg_elements"),
        "{:?}",
        out.warnings
    );
    assert_eq!(image_count(&out.pdf), 0);
    assert_eq!(count_color(&out.pdf, COLOR_B), 1);
    assert_eq!(count_color(&out.pdf, MARK_COLOR), 1);
}

#[test]
fn fallbacks_that_are_never_drawn_are_charged_for_their_preparation() {
    // Two hidden SVGs drawn to pixels, of six and seven elements. Preparing both would take
    // thirteen of seven, so the second is refused, as it would be if both were shown.
    let mut opts = RenderOptions::default();
    opts.limits.max_svg_elements = 7;
    opts.assets
        .files
        .insert("grad.svg".into(), fallback_svg("").into_bytes());
    opts.assets
        .files
        .insert("tall.svg".into(), fallback_svg(FOREIGN).into_bytes());
    let hidden = |url: &str| format!("<img src='{url}' style='visibility:hidden'>");
    let out = render(
        &format!("{}{}{MARK}", hidden("grad.svg"), hidden("tall.svg")),
        &opts,
    )
    .unwrap();
    assert_eq!(out.warnings.len(), 1, "{:?}", out.warnings);
    assert!(
        out.warnings[0].contains("`tall.svg`") && out.warnings[0].contains("max_svg_elements"),
        "{:?}",
        out.warnings
    );
    assert_eq!(image_count(&out.pdf), 0);
    assert_eq!(count_color(&out.pdf, MARK_COLOR), 1);

    // Each fits alone, and one never drawn reports nothing of its own.
    for url in ["grad.svg", "tall.svg"] {
        let out = render(&format!("{}{MARK}", hidden(url)), &opts).unwrap();
        assert!(out.warnings.is_empty(), "{url}: {:?}", out.warnings);
    }
}

#[test]
fn a_fallback_refused_for_pixels_when_drawn_gives_its_charges_back() {
    // There are pixels left when the fallback is prepared, so it is charged, but too few
    // when it is drawn. Twelve path segments admit the preparations of both SVGs, and the
    // second placement of the vector SVG, charged as it is painted, only once the fallback
    // has given its charges back.
    let mut opts = RenderOptions::default();
    opts.limits.max_svg_path_segments = 12;
    opts.limits.max_svg_pixels = 6399;
    opts.assets
        .files
        .insert("grad.svg".into(), fallback_svg("").into_bytes());
    opts.assets
        .files
        .insert("green.svg".into(), rect_svg("#20A030", ""));
    let out = render(
        &format!("<img src='grad.svg'><img src='green.svg'><img src='green.svg'>{MARK}"),
        &opts,
    )
    .unwrap();
    assert_eq!(out.warnings.len(), 1, "{:?}", out.warnings);
    assert!(
        out.warnings[0].contains("max_svg_pixels"),
        "{:?}",
        out.warnings
    );
    assert_eq!(image_count(&out.pdf), 0);
    assert_eq!(count_color(&out.pdf, COLOR_B), 2);
    assert_eq!(count_color(&out.pdf, MARK_COLOR), 1);
}

#[test]
fn a_fallback_refused_for_pixels_at_one_size_is_charged_when_drawn_at_another() {
    let mut opts = RenderOptions::default();
    opts.limits.max_svg_pixels = 6400;
    opts.assets
        .files
        .insert("warned.svg".into(), fallback_svg(FOREIGN).into_bytes());
    let out = render(
        &format!("<img src='warned.svg' width='400' height='100'><img src='warned.svg'>{MARK}"),
        &opts,
    )
    .unwrap();
    assert_eq!(out.warnings.len(), 2, "{:?}", out.warnings);
    assert!(
        out.warnings.iter().any(|w| w.contains("foreignObject")),
        "{:?}",
        out.warnings
    );
    assert!(
        out.warnings.iter().any(|w| w.contains("max_svg_pixels")),
        "{:?}",
        out.warnings
    );
    assert_eq!(image_count(&out.pdf), 1);
}

#[test]
fn a_fallback_refused_when_drawn_is_reported_for_each_url_it_was_refused_at() {
    // One fallback at two URLs, prepared once. Its large drawing is left blank for want of
    // pixels, which gives its charges back; the second placement of the vector SVG takes
    // part of them, so the fallback no longer fits when it is to be drawn at its own size.
    let mut opts = RenderOptions::default();
    opts.limits.max_svg_path_segments = 12;
    opts.limits.max_svg_pixels = 6400;
    for url in ["a.svg", "b.svg"] {
        opts.assets
            .files
            .insert(url.into(), fallback_svg("").into_bytes());
    }
    opts.assets
        .files
        .insert("green.svg".into(), rect_svg("#20A030", ""));
    let refused = |warnings: &[String], url: &str| {
        warnings
            .iter()
            .filter(|w| w.contains(&format!("`{url}`")) && w.contains("max_svg_path_segments"))
            .count()
    };
    let greens = "<img src='green.svg'><img src='green.svg'>";

    // Both URLs drawn after the refusal: one warning for each.
    let out = render(
        &format!(
            "<img src='a.svg' width='400' height='100'>{greens}\
             <img src='a.svg'><img src='b.svg'><img src='b.svg'>{MARK}"
        ),
        &opts,
    )
    .unwrap();
    assert_eq!(out.warnings.len(), 3, "{:?}", out.warnings);
    assert_eq!(refused(&out.warnings, "a.svg"), 1, "{:?}", out.warnings);
    assert_eq!(refused(&out.warnings, "b.svg"), 1, "{:?}", out.warnings);
    assert!(
        out.warnings.iter().any(|w| w.contains("max_svg_pixels")),
        "{:?}",
        out.warnings
    );
    assert_eq!(image_count(&out.pdf), 0);
    assert_eq!(count_color(&out.pdf, COLOR_B), 2);
    assert_eq!(count_color(&out.pdf, MARK_COLOR), 1);

    // Prepared under a hidden URL, refused under the other: the warning names the URL
    // that was refused, and only that one.
    let out = render(
        &format!(
            "<img src='a.svg' style='visibility:hidden'>\
             <img src='b.svg' width='400' height='100'>{greens}<img src='b.svg'>{MARK}"
        ),
        &opts,
    )
    .unwrap();
    assert_eq!(out.warnings.len(), 2, "{:?}", out.warnings);
    assert_eq!(refused(&out.warnings, "b.svg"), 1, "{:?}", out.warnings);
    assert_eq!(refused(&out.warnings, "a.svg"), 0, "{:?}", out.warnings);
    assert_eq!(image_count(&out.pdf), 0);
    assert_eq!(count_color(&out.pdf, COLOR_B), 2);

    // The refused drawing gives its pixels back: another fallback, with room for its
    // preparation, then takes them all for its own drawing.
    opts.limits.max_svg_path_segments = 18;
    opts.assets
        .files
        .insert("other.svg".into(), gradient_svg("#2040D0", "o"));
    let out = render(
        &format!(
            "<img src='a.svg' width='400' height='100'>{greens}\
             <img src='a.svg'><img src='other.svg'>{MARK}"
        ),
        &opts,
    )
    .unwrap();
    assert_eq!(out.warnings.len(), 2, "{:?}", out.warnings);
    assert_eq!(refused(&out.warnings, "a.svg"), 1, "{:?}", out.warnings);
    assert_eq!(
        image_count(&out.pdf),
        1,
        "other.svg drawn with the pixels given back"
    );
    assert_eq!(count_color(&out.pdf, COLOR_B), 2);

    // `max_svg_pixels = 0`: repeated refused URL warns once, distinct URL warns separately.
    let mut zero = RenderOptions::default();
    zero.limits.max_svg_pixels = 0;
    zero.assets
        .files
        .insert("alpha.svg".into(), gradient_svg("#D02020", "alpha"));
    zero.assets
        .files
        .insert("beta.svg".into(), gradient_svg("#20A030", "beta"));
    let zero_out = render(
        &format!("<img src='alpha.svg'><img src='alpha.svg'><img src='beta.svg'>{MARK}"),
        &zero,
    )
    .unwrap();
    assert_eq!(zero_out.warnings.len(), 2, "{:?}", zero_out.warnings);
    assert!(
        zero_out
            .warnings
            .iter()
            .any(|w| w.contains("max_svg_pixels") && w.contains("alpha.svg")),
        "{:?}",
        zero_out.warnings
    );
    assert!(
        zero_out
            .warnings
            .iter()
            .any(|w| w.contains("max_svg_pixels") && w.contains("beta.svg")),
        "{:?}",
        zero_out.warnings
    );
    assert_eq!(image_count(&zero_out.pdf), 0);

    // Aliased URLs sharing one fallback source both emit `max_svg_glyphs` warnings when a
    // second distinct size exceeds `max_svg_glyphs`.
    let txt_svg = b"<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
        <defs><linearGradient id='tg' spreadMethod='repeat'><stop offset='0' stop-color='#D02020'/>\
        <stop offset='1' stop-color='#2040D0'/></linearGradient></defs>\
        <rect width='40' height='20' fill='url(#tg)'/>\
        <text x='2' y='15' font-size='12' fill='#FFFFFF'>Hello</text></svg>"
        .to_vec();
    let mut g_opts = RenderOptions::default();
    g_opts.limits.max_svg_glyphs = 9;
    g_opts.assets.files.insert("ga.svg".into(), txt_svg.clone());
    g_opts.assets.files.insert("gb.svg".into(), txt_svg);
    let aliased = render(
        &format!(
            "<img src='ga.svg' width='40' height='20'>\
             <img src='ga.svg' width='80' height='40'>\
             <img src='gb.svg' width='80' height='40'>{MARK}"
        ),
        &g_opts,
    )
    .unwrap();
    assert!(
        aliased
            .warnings
            .iter()
            .any(|w| w.contains("`ga.svg`") && w.contains("max_svg_glyphs")),
        "{:?}",
        aliased.warnings
    );
    assert!(
        aliased
            .warnings
            .iter()
            .any(|w| w.contains("`gb.svg`") && w.contains("max_svg_glyphs")),
        "{:?}",
        aliased.warnings
    );
}

#[test]
fn a_fallback_refused_when_prepared_is_reported_for_each_url() {
    // The vector SVG is prepared first, so the fallback (seven elements) no longer fits in
    // eight at either of its URLs; each URL is refused with its own warning, a hidden use
    // as well, since it is prepared all the same.
    let mut opts = RenderOptions::default();
    opts.limits.max_svg_elements = 8;
    for url in ["a.svg", "b.svg"] {
        opts.assets
            .files
            .insert(url.into(), fallback_svg(FOREIGN).into_bytes());
    }
    opts.assets
        .files
        .insert("green.svg".into(), rect_svg("#20A030", ""));
    for first in ["", " style='visibility:hidden'"] {
        let out = render(
            &format!("<img src='green.svg'><img src='a.svg'{first}><img src='b.svg'>{MARK}"),
            &opts,
        )
        .unwrap();
        assert_eq!(out.warnings.len(), 2, "{:?}", out.warnings);
        for url in ["a.svg", "b.svg"] {
            assert!(
                out.warnings
                    .iter()
                    .any(|w| w.contains(&format!("`{url}`")) && w.contains("max_svg_elements")),
                "{url}: {:?}",
                out.warnings
            );
        }
        assert_eq!(image_count(&out.pdf), 0);
        assert_eq!(count_color(&out.pdf, COLOR_B), 1);
    }
}

// ---------------------------------------------------------------------------
// 14. CSS `element()` copies of SVG content are charged as placements
// ---------------------------------------------------------------------------

/// `count` boxes painted with `element(#id)`.
fn element_copies(id: &str, count: usize) -> String {
    format!("<div style='width:20px;height:20px;background-image:element(#{id})'></div>")
        .repeat(count)
}

#[test]
fn element_copies_of_an_svg_are_charged_against_max_svg_path_segments() {
    // The path is five segments. Preparing it charges its first painting, which is the
    // one `element()` records; the page's own painting of it and each copy are charged again.
    let mut opts = RenderOptions::default();
    opts.assets
        .files
        .insert("s.svg".into(), path_segments_svg("#20A030", 5, "s"));
    let html = format!(
        "<div id='sample' style='width:20px;height:20px'><img src='s.svg'></div>{}{MARK}",
        element_copies("sample", 3)
    );

    opts.limits.max_svg_path_segments = 25;
    let all = render(&html, &opts).unwrap();
    assert!(all.warnings.is_empty(), "{:?}", all.warnings);
    assert_eq!(count_color(&all.pdf, COLOR_B), 4);

    opts.limits.max_svg_path_segments = 20;
    let fewer = render(&html, &opts).unwrap();
    assert_eq!(fewer.warnings.len(), 1, "{:?}", fewer.warnings);
    assert!(
        fewer.warnings[0].contains("max_svg_path_segments"),
        "{:?}",
        fewer.warnings
    );
    assert_eq!(count_color(&fewer.pdf, COLOR_B), 3);
    assert_eq!(count_color(&fewer.pdf, MARK_COLOR), 1);
}

#[test]
fn element_copies_of_svg_text_are_charged_against_max_svg_glyphs() {
    let mut opts = RenderOptions::default();
    opts.assets
        .files
        .insert("t.svg".into(), glyph_svg("#20A030", "Hello", "t"));
    let html = format!(
        "<div id='sample' style='width:80px;height:20px'><img src='t.svg'></div>{}{MARK}",
        element_copies("sample", 3)
    );
    // Five glyphs: one recorded painting, the page's own and three copies.
    opts.limits.max_svg_glyphs = 25;
    let all = render(&html, &opts).unwrap();
    assert!(all.warnings.is_empty(), "{:?}", all.warnings);
    assert_eq!(count_color(&all.pdf, COLOR_B), 4);

    opts.limits.max_svg_glyphs = 24;
    let fewer = render(&html, &opts).unwrap();
    assert_eq!(fewer.warnings.len(), 1, "{:?}", fewer.warnings);
    assert!(
        fewer.warnings[0].contains("max_svg_glyphs"),
        "{:?}",
        fewer.warnings
    );
    assert_eq!(count_color(&fewer.pdf, COLOR_B), 3);
}

#[test]
fn element_copies_carry_the_svg_cost_of_element_copies_they_hold() {
    // `#outer` holds a copy of `#inner`, and is copied twice in turn. Charged: the inner
    // path's preparation (its recorded painting), the copy recorded in `#outer`, the
    // page's own painting of `#inner`, the page's own painting of `#outer`'s copy, and the
    // two copies of `#outer`: six of five segments.
    let mut opts = RenderOptions::default();
    opts.assets
        .files
        .insert("s.svg".into(), path_segments_svg("#20A030", 5, "s"));
    let html = format!(
        "<div id='inner' style='width:20px;height:20px'><img src='s.svg'></div>\
         <div id='outer' style='width:20px;height:20px'>{}</div>{}{MARK}",
        element_copies("inner", 1),
        element_copies("outer", 2)
    );

    opts.limits.max_svg_path_segments = 30;
    let all = render(&html, &opts).unwrap();
    assert!(all.warnings.is_empty(), "{:?}", all.warnings);
    assert_eq!(count_color(&all.pdf, COLOR_B), 4);

    opts.limits.max_svg_path_segments = 25;
    let fewer = render(&html, &opts).unwrap();
    assert_eq!(fewer.warnings.len(), 1, "{:?}", fewer.warnings);
    assert!(fewer.warnings[0].contains("max_svg_path_segments"));
    assert_eq!(count_color(&fewer.pdf, COLOR_B), 3);
}

#[test]
fn element_copies_without_svg_are_not_charged() {
    let mut opts = RenderOptions::default();
    opts.limits.max_svg_path_segments = 0;
    opts.limits.max_svg_glyphs = 0;
    let html = format!(
        "<div id='sample' style='width:20px;height:20px;background:#20A030'>Hi</div>{}{MARK}",
        element_copies("sample", 3)
    );
    let out = render(&html, &opts).unwrap();
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    assert_eq!(count_color(&out.pdf, COLOR_B), 4);
}
