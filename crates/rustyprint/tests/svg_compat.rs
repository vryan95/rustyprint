//! Compatibility tests verifying that HTML-only documents keep their expected rendering,
//! CSS gating, `image-set()` candidate filtering, and non-SVG image diagnostics.

mod common;

use std::path::{Path, PathBuf};

use common::image_count;
use lopdf::{Document, Object};
use rustyprint::{RenderOptions, render};

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("data")
        .join("svg_compat")
}

fn render_fixture(file: &str) -> rustyprint::Output {
    let dir = fixtures_dir();
    let html = std::fs::read_to_string(dir.join(file)).expect("fixture file exists");
    let mut options = RenderOptions::default();
    options.assets.directory = Some(dir);
    render(&html, &options).expect("fixture renders")
}

fn number(obj: &Object) -> Option<f32> {
    match obj {
        Object::Real(r) => Some(*r),
        Object::Integer(i) => Some(*i as f32),
        _ => None,
    }
}

/// Every RGB fill colour (`rg`) appearing on page 1 or inside any Form XObject.
fn all_fill_colors(pdf: &[u8]) -> Vec<[u8; 3]> {
    let doc = Document::load_mem(pdf).expect("valid PDF");
    let mut out = Vec::new();
    let mut collect = |bytes: &[u8]| {
        let content = lopdf::content::Content::decode(bytes).expect("decode content");
        for op in content.operations {
            if op.operator == "rg"
                && op.operands.len() == 3
                && let (Some(r), Some(g), Some(b)) = (
                    number(&op.operands[0]),
                    number(&op.operands[1]),
                    number(&op.operands[2]),
                )
            {
                out.push([
                    (r * 255.0).round() as u8,
                    (g * 255.0).round() as u8,
                    (b * 255.0).round() as u8,
                ]);
            }
        }
    };
    for page in doc.get_pages().values() {
        collect(&doc.get_page_content(*page));
    }
    for obj in doc.objects.values() {
        if let Ok(stream) = obj.as_stream()
            && stream
                .dict
                .get(b"Subtype")
                .and_then(Object::as_name)
                .is_ok_and(|n| n == b"Form")
        {
            let bytes = stream
                .decompressed_content()
                .expect("Form XObject decompresses");
            collect(&bytes);
        }
    }
    out
}

/// Form XObjects in `pdf`: `(bbox, operations)` for each `/Subtype /Form` stream.
fn form_groups(pdf: &[u8]) -> Vec<([f32; 4], Vec<lopdf::content::Operation>)> {
    let doc = Document::load_mem(pdf).expect("valid PDF");
    doc.objects
        .values()
        .filter_map(|object| object.as_stream().ok())
        .filter(|stream| {
            stream
                .dict
                .get(b"Subtype")
                .and_then(Object::as_name)
                .is_ok_and(|name| name == b"Form")
        })
        .map(|stream| {
            let bbox = stream
                .dict
                .get(b"BBox")
                .and_then(Object::as_array)
                .expect("Form XObject has BBox");
            assert_eq!(bbox.len(), 4);
            let at = |i: usize| number(&bbox[i]).expect("numeric BBox entry");
            let bytes = stream
                .decompressed_content()
                .expect("Form XObject decompresses");
            let ops = lopdf::content::Content::decode(&bytes)
                .expect("Form XObject ops")
                .operations;
            ([at(0), at(1), at(2), at(3)], ops)
        })
        .collect()
}

#[test]
fn non_svg_transformed_groups_preserve_structure_and_paint() {
    let cases: &[(&str, usize, &[[u8; 3]])] = &[
        (
            "transform-nested-groups.html",
            6,
            &[
                [0xF4, 0xE8, 0xC1],
                [0xCC, 0x44, 0x22],
                [0x22, 0x66, 0xCC],
                [0x22, 0x88, 0x44],
            ],
        ),
        (
            "transform-zero-margin.html",
            5,
            &[
                [0xDD, 0xEE, 0xFF],
                [0xAA, 0x22, 0x00],
                [0x00, 0xAA, 0x55],
                [0x66, 0x22, 0xAA],
            ],
        ),
    ];

    for &(file, min_forms, expected_colors) in cases {
        let output = render_fixture(file);
        assert!(
            output.warnings.is_empty(),
            "{file} produced unexpected warnings: {:?}",
            output.warnings
        );
        let forms = form_groups(&output.pdf);
        assert!(
            forms.len() >= min_forms,
            "{file}: expected at least {min_forms} Form XObjects, got {}",
            forms.len()
        );
        for (bbox, ops) in &forms {
            assert!(
                bbox.iter().all(|v| v.is_finite()) && bbox[2] > bbox[0] && bbox[3] > bbox[1],
                "{file}: non-empty finite BBox expected, got {bbox:?}"
            );
            // Any explicit path vertex inside the Form must lie within its local BBox.
            for op in ops {
                if matches!(op.operator.as_str(), "m" | "l")
                    && let (Some(x), Some(y)) = (number(&op.operands[0]), number(&op.operands[1]))
                {
                    assert!(
                        x >= bbox[0] - 1.0
                            && x <= bbox[2] + 1.0
                            && y >= bbox[1] - 1.0
                            && y <= bbox[3] + 1.0,
                        "{file}: vertex ({x}, {y}) outside Form BBox {bbox:?}"
                    );
                }
            }
        }
        let fills = all_fill_colors(&output.pdf);
        for &color in expected_colors {
            assert!(
                fills
                    .iter()
                    .any(|c| c.iter().zip(color).all(|(a, b)| a.abs_diff(b) <= 1)),
                "{file}: expected color {color:?} in {fills:?}"
            );
        }
    }
}

#[test]
fn real_svg_variants_are_still_detected_by_content() {
    let variants: &[(&str, &[u8])] = &[
        (
            "plain.png",
            br##"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="20"><rect width="20" height="20" fill="#1F4E9C"/></svg>"##,
        ),
        (
            "prolog.jpg",
            br##"<?xml version="1.0" encoding="utf-8"?><!-- leading comment --><!DOCTYPE svg PUBLIC "-//W3C//DTD SVG 1.1//EN" "http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd"><svg xmlns="http://www.w3.org/2000/svg" width="20" height="20"><rect width="20" height="20" fill="#1F4E9C"/></svg>"##,
        ),
        (
            "bom.bin",
            b"\xEF\xBB\xBF \n<!-- comment -->\n<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"20\" height=\"20\"><rect width=\"20\" height=\"20\" fill=\"#1F4E9C\"/></svg>",
        ),
        (
            "prefixed.dat",
            br##"<s:svg xmlns:s="http://www.w3.org/2000/svg" width="20" height="20"><s:rect width="20" height="20" fill="#1F4E9C"/></s:svg>"##,
        ),
    ];

    for &(name, bytes) in variants {
        let mut options = RenderOptions::default();
        options.assets.files.insert(name.into(), bytes.to_vec());
        let output = render(&format!("<img src='{name}'>"), &options).expect("renders");
        assert!(
            output.warnings.is_empty(),
            "{name} should be detected as SVG without warnings: {:?}",
            output.warnings
        );
        assert_eq!(image_count(&output.pdf), 0, "{name}: expected vector SVG");
        assert!(
            all_fill_colors(&output.pdf).contains(&[0x1F, 0x4E, 0x9C]),
            "{name}: expected blue vector fill"
        );
    }

    // Multiple distinct SVG assets in one document keep their separate identities and stay vector.
    let mut multi_opts = RenderOptions::default();
    multi_opts.assets.files.insert(
        "icon-a.svg".into(),
        br##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16"><circle cx="8" cy="8" r="6" fill="#1F4E9C"/></svg>"##
            .to_vec(),
    );
    multi_opts.assets.files.insert(
        "icon-b.svg".into(),
        br##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16"><rect width="16" height="16" fill="#2A7F3B"/></svg>"##
            .to_vec(),
    );
    let multi = render("<img src='icon-a.svg'><img src='icon-b.svg'>", &multi_opts)
        .expect("multi-asset renders");
    assert!(multi.warnings.is_empty(), "{:?}", multi.warnings);
    assert_eq!(image_count(&multi.pdf), 0, "multi-asset must stay vector");
    let fills = all_fill_colors(&multi.pdf);
    assert!(fills.contains(&[0x1F, 0x4E, 0x9C]), "icon-a fill missing");
    assert!(fills.contains(&[0x2A, 0x7F, 0x3B]), "icon-b fill missing");
}

#[test]
fn image_set_svg_mime_hint_keeps_v1_2_0_selection_and_warnings() {
    let output = render_fixture("image-set-svg-type.html");
    assert!(
        output.warnings.is_empty(),
        "unsupported type(\"image/svg+xml\") candidates must be pre-filtered without loading or warning: {:?}",
        output.warnings
    );

    // Structurally verify that only the blue PNG was embedded (red.png was tagged with
    // unsupported type("image/svg+xml") and must not have been selected).
    let doc = Document::load_mem(&output.pdf).expect("valid PDF");
    let images: Vec<Vec<u8>> = doc
        .objects
        .values()
        .filter_map(|object| object.as_stream().ok())
        .filter(|stream| {
            stream
                .dict
                .get(b"Subtype")
                .and_then(Object::as_name)
                .is_ok_and(|name| name == b"Image")
        })
        .map(|stream| stream.decompressed_content().expect("image samples"))
        .collect();
    assert_eq!(images.len(), 1, "only blue.png should be embedded once");
    assert_eq!(
        &images[0][..3],
        &[20, 60, 220],
        "selected fallback must be blue.png, not red.png"
    );
}

#[test]
fn unhinted_image_set_svg_still_renders() {
    let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="20"><rect width="20" height="20" fill="#1F4E9C"/></svg>"##;
    let mut options = RenderOptions::default();
    options.assets.files.insert("icon.svg".into(), svg.to_vec());
    let html = r#"<div style="width: 40px; height: 40px; background-image: image-set(url('icon.svg') 2x)"></div>"#;
    let output = render(html, &options).expect("renders");
    assert!(output.warnings.is_empty(), "{:?}", output.warnings);
    assert_eq!(image_count(&output.pdf), 0, "expected vector SVG");
    assert!(
        all_fill_colors(&output.pdf).contains(&[0x1F, 0x4E, 0x9C]),
        "unhinted image-set(url('icon.svg')) must resolve and render as vector"
    );
}

#[test]
fn html_only_svg_css_surfaces_warn_on_unsupported_properties() {
    let output = render_fixture("svg-css-html-only-surfaces.html");
    // Expect warnings for `fill` across @page, @top-left, @keyframes (2 stops), regular rule,
    // ::before, ::first-line, var() after `all: initial`, inline style attribute, plus
    // `stroke-width` in the regular rule.
    let fill_style_warnings = output
        .warnings
        .iter()
        .filter(|w| w.starts_with("<style>:") && w.contains("unsupported property `fill`"))
        .count();
    assert_eq!(
        fill_style_warnings, 8,
        "expected 8 stylesheet `fill` warnings across parser surfaces, got {:?}",
        output.warnings
    );
    assert!(
        output
            .warnings
            .iter()
            .any(|w| w.starts_with("<style>:") && w.contains("unsupported property `stroke-width`")),
        "expected stylesheet `stroke-width` warning, got {:?}",
        output.warnings
    );
    assert!(
        output
            .warnings
            .iter()
            .any(|w| w.starts_with("style attribute:") && w.contains("unsupported property `fill`")),
        "expected inline style attribute `fill` warning, got {:?}",
        output.warnings
    );
}

#[test]
fn html_only_svg_css_supports_and_conditionals_evaluate_without_svg_properties() {
    let output = render_fixture("svg-css-supports-html-only.html");
    assert!(
        output.warnings.is_empty(),
        "unexpected warnings: {:?}",
        output.warnings
    );
    let fills = all_fill_colors(&output.pdf);
    // `.base` keeps blue (#0000ff), `.kept` matches `stroke`+`paint-order` -> green (#008000),
    // `.cond` takes the `else` branch -> purple (#800080); red (#ff0000) from non-matching
    // `@supports (fill: red)` / `@supports (stroke-width: 2)` / `if(supports(fill: red))` is absent.
    assert!(
        fills.contains(&[0x00, 0x00, 0xFF]),
        "base blue missing: {fills:?}"
    );
    assert!(
        fills.contains(&[0x00, 0x80, 0x00]),
        "@supports (stroke) and (paint-order) green missing: {fills:?}"
    );
    assert!(
        fills.contains(&[0x80, 0x00, 0x80]),
        "if(supports(fill)) else-branch purple missing: {fills:?}"
    );
    assert!(
        !fills.contains(&[0xFF, 0x00, 0x00]),
        "non-matching SVG-only @supports branch must not paint red: {fills:?}"
    );
}

#[test]
fn iframe_gates_svg_css_independently_of_parent_document() {
    // Parent has inline <svg>, but the child iframe is HTML-only and must still warn on `fill`.
    let html_with_svg_parent = r#"
        <svg width="10" height="10"><rect width="10" height="10" fill="green"/></svg>
        <iframe srcdoc="<style>p{fill:red}</style><p>frame text</p>"></iframe>
    "#;
    let output = render(html_with_svg_parent, &RenderOptions::default()).expect("renders");
    assert_eq!(
        output.warnings,
        ["frame <style>:1: unsupported property `fill`"]
    );

    // Parent is HTML-only (must warn on `fill`), while the child iframe has inline <svg> (no warning)
    // and paints its blue rectangle.
    let html_only_parent = r#"
        <style>p{fill:red}</style>
        <p>parent</p>
        <iframe srcdoc="<style>rect{fill:#0000ff}</style><svg width='10' height='10'><rect width='10' height='10'/></svg>"></iframe>
    "#;
    let output = render(html_only_parent, &RenderOptions::default()).expect("renders");
    assert_eq!(output.warnings, ["<style>:1: unsupported property `fill`"]);
    assert!(
        all_fill_colors(&output.pdf).contains(&[0x00, 0x00, 0xFF]),
        "child iframe SVG rect should paint blue"
    );
}

#[test]
fn non_svg_root_and_foreign_namespace_images_keep_v1_2_0_warning() {
    let cases: &[(&str, &[u8])] = &[
        ("broken.svg", b"<html><body>error</body></html>"),
        ("angle.jpg", b"<not an image at all"),
        ("bom-html.png", b"\xEF\xBB\xBF  <!DOCTYPE html><p>hi</p>"),
        ("pi-html.img", br#"<?xml version="1.0"?><html></html>"#),
        ("doctype-html.img", b"<!DOCTYPE svg><html>oops</html>"),
        (
            "foreign-prefix.img",
            br#"<p:svg xmlns:p="urn:example:other"/>"#,
        ),
        (
            "foreign-default.img",
            br#"<svg xmlns="urn:example:other"/>"#,
        ),
        (
            "foreign-malformed.img",
            br#"<svg xmlns="urn:example:other"><x></svg>"#,
        ),
        ("null-ns.img", b"<svg/>"),
        (
            "form-feed.img",
            b"\x0C<svg xmlns=\"http://www.w3.org/2000/svg\"/>",
        ),
        (
            "bad-utf8-qname.img",
            b"<\xFF:svg xmlns=\"http://www.w3.org/2000/svg\"/>",
        ),
    ];

    for &(name, bytes) in cases {
        for (mode, html) in [
            ("img", format!("<img src='{name}' alt='fallback'>")),
            (
                "crop",
                format!(
                    "<div style=\"width:20px;height:20px;background-image:url('{name}#xywh=0,0,10,10')\"></div>"
                ),
            ),
        ] {
            let mut options = RenderOptions::default();
            options.assets.files.insert(name.into(), bytes.to_vec());
            let output = render(&html, &options).expect("renders fallback");
            assert_eq!(
                output.warnings.len(),
                1,
                "{name} ({mode}): {:?}",
                output.warnings
            );
            assert!(
                output.warnings[0].contains(&format!("could not decode image `{name}`")),
                "{name} ({mode}): expected raster decode warning, got {:?}",
                output.warnings
            );
            assert!(
                !output.warnings[0].contains("SVG"),
                "{name} ({mode}): non-SVG input must not report an SVG diagnostic: {:?}",
                output.warnings
            );
        }
    }

    // Positive control alongside the negative table: genuine SVG draws cleanly with 0 warnings.
    let mut ok_opts = RenderOptions::default();
    ok_opts.assets.files.insert(
        "ok.img".into(),
        br##"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="20"><rect width="20" height="20" fill="#1F4E9C"/></svg>"##
            .to_vec(),
    );
    let ok = render("<img src='ok.img'>", &ok_opts).expect("positive SVG renders");
    assert!(ok.warnings.is_empty(), "{:?}", ok.warnings);
    assert!(all_fill_colors(&ok.pdf).contains(&[0x1F, 0x4E, 0x9C]));
}

#[test]
fn truncated_svg_prolog_preserves_svg_parse_diagnostic() {
    for (name, bytes) in [
        ("doctype-comment.img", b"<!DOCTYPE svg><!--" as &[u8]),
        ("doctype-pi.img", b"<!DOCTYPE svg><?unfinished"),
        ("doctype-only.img", b"<!DOCTYPE svg>"),
        ("prefixed-eof.img", b"<s:svg"),
        (
            "namespaced-truncated.img",
            b"<svg xmlns='http://www.w3.org/2000/svg'>",
        ),
    ] {
        let mut options = RenderOptions::default();
        options.assets.files.insert(name.into(), bytes.to_vec());
        let output = render(&format!("<img src='{name}' alt='fallback'>"), &options)
            .expect("renders fallback");
        assert_eq!(output.warnings.len(), 1, "{name}: {:?}", output.warnings);
        assert!(
            !output.warnings[0].contains("The image format could not be determined"),
            "{name} should report an SVG XML diagnostic, got {:?}",
            output.warnings[0]
        );
    }
}

/// The two ways an image is drawn: as an `<img>`, and cut out of a background via `#xywh=`.
fn image_modes(name: &str) -> [(&'static str, String); 2] {
    [
        ("img", format!("<img src='{name}' alt='fallback'>")),
        (
            "crop",
            format!(
                "<div style=\"width:20px;height:20px;background-image:url('{name}#xywh=0,0,10,10')\"></div>"
            ),
        ),
    ]
}

#[test]
fn foreign_namespace_over_svg_byte_limit_keeps_raster_warning_while_svg_reports_limit() {
    let mut options = RenderOptions::default();
    options.limits.max_svg_bytes = 256;

    // A document over `max_svg_bytes` whose root is in another namespace is not an SVG,
    // so it falls through to the raster decoder on both `img` and `#xywh=` crop paths.
    let mut foreign = Vec::from(&br#"<svg xmlns="urn:example:other"><!--"#[..]);
    foreign.resize(foreign.len() + 512, b'x');
    options.assets.files.insert("foreign.img".into(), foreign);
    for (mode, html) in image_modes("foreign.img") {
        let output = render(&html, &options).expect("foreign renders");
        assert_eq!(output.warnings.len(), 1, "{mode}: {:?}", output.warnings);
        assert!(
            output.warnings[0].contains("could not decode image `foreign.img`")
                && !output.warnings[0].contains("max_svg_bytes"),
            "{mode}: foreign namespace must keep raster decode warning, got {:?}",
            output.warnings
        );
    }

    // The same size in the SVG namespace is refused by `max_svg_bytes` before XML parsing.
    let mut oversized_svg = Vec::from(&br#"<svg xmlns="http://www.w3.org/2000/svg"><!--"#[..]);
    oversized_svg.resize(oversized_svg.len() + 512, b'x');
    options.assets.files.insert("svg.img".into(), oversized_svg);
    for (mode, html) in image_modes("svg.img") {
        let output = render(&html, &options).expect("oversized SVG renders");
        assert_eq!(output.warnings.len(), 1, "{mode}: {:?}", output.warnings);
        assert!(
            output.warnings[0].contains("max_svg_bytes"),
            "{mode}: oversized SVG must report max_svg_bytes, got {:?}",
            output.warnings
        );
    }
}

#[test]
fn valid_svg_with_long_comment_and_char_ref_namespace_renders() {
    let mut long_comment = Vec::from(&b"<!--"[..]);
    long_comment.extend(std::iter::repeat_n(b'x', 5_000));
    long_comment.extend_from_slice(
        br##"--><svg xmlns="http://www.w3.org/2000/svg" width="20" height="20"><rect width="20" height="20" fill="#1F4E9C"/></svg>"##,
    );
    let mut over_1mib_prolog = Vec::with_capacity(1_048_700);
    over_1mib_prolog.extend_from_slice(b"<!--");
    over_1mib_prolog.resize(4 + 1_048_570, b'x');
    over_1mib_prolog.extend_from_slice(
        br##"--><svg xmlns="http://www.w3.org/2000/svg" width="20" height="20"><rect width="20" height="20" fill="#1F4E9C"/></svg>"##,
    );
    let char_ref_ns = br##"<svg xmlns="&#104;ttp://www.w3.org/2000/svg" width="20" height="20"><rect width="20" height="20" fill="#1F4E9C"/></svg>"##;
    let entity_ns = br##"<!DOCTYPE svg [ <!ENTITY ns "http://www.w3.org/2000/svg"> ]><svg xmlns="&ns;" width="20" height="20"><rect width="20" height="20" fill="#1F4E9C"/></svg>"##;
    let unicode_prefix = "<?xml version='1.0'?><α:svg xmlns:α='http://www.w3.org/2000/svg' width='20' height='20'><α:rect width='20' height='20' fill='#1F4E9C'/></α:svg>".as_bytes();

    for (name, bytes) in [
        ("long-comment.img", long_comment.as_slice()),
        ("over-1mib-prolog.img", over_1mib_prolog.as_slice()),
        ("char-ref-ns.img", char_ref_ns.as_slice()),
        ("entity-ns.img", entity_ns.as_slice()),
        ("unicode-prefix.img", unicode_prefix),
    ] {
        let mut options = RenderOptions::default();
        options.assets.files.insert(name.into(), bytes.to_vec());
        let output = render(&format!("<img src='{name}'>"), &options).expect("renders");
        assert!(
            output.warnings.is_empty(),
            "{name} should render as SVG without warnings: {:?}",
            output.warnings
        );
        assert!(
            all_fill_colors(&output.pdf).contains(&[0x1F, 0x4E, 0x9C]),
            "{name} should draw vector SVG fill"
        );
    }
}
