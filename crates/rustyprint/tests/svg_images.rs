//! SVG image embedding, raster fallback sizing, and default pixel limit tests.

use rustyprint::{Limits, RenderOptions, render};

fn base64_encode(bytes: &[u8]) -> String {
    const DIGITS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n =
            chunk.iter().fold(0u32, |n, &byte| n << 8 | u32::from(byte)) << (8 * (3 - chunk.len()));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(DIGITS[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// The width and height of each image of a PDF.
fn image_sizes(doc: &lopdf::Document) -> Vec<(i64, i64)> {
    doc.objects
        .values()
        .filter_map(|object| object.as_stream().ok())
        .filter(|stream| {
            stream
                .dict
                .get(b"Subtype")
                .and_then(|s| s.as_name())
                .is_ok_and(|name| name == b"Image")
        })
        .map(|stream| {
            let side = |key: &[u8]| stream.dict.get(key).and_then(|n| n.as_i64()).unwrap();
            (side(b"Width"), side(b"Height"))
        })
        .collect()
}

#[test]
fn default_svg_pixel_limit() {
    assert_eq!(Limits::default().max_svg_pixels, 64_000_000);
}

#[test]
fn embeds_svg_images() {
    let raw = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 40 10"><path fill="#1F4E9C" d="M0,0h40v10H0z"/></svg>"##;
    let svg = format!(
        "data:image/svg+xml;base64,{}",
        base64_encode(raw.as_bytes())
    );
    let output = render(
        &format!("<img src='{svg}' width='80' height='20'>"),
        &RenderOptions::default(),
    )
    .unwrap();
    assert!(output.warnings.is_empty(), "{:?}", output.warnings);
    let doc = lopdf::Document::load_mem(&output.pdf).expect("valid PDF");
    // The SVG is its shape, filled with its color, and no picture of it.
    assert_eq!(image_sizes(&doc), []);
    let page = *doc.get_pages().values().next().unwrap();
    let content = lopdf::content::Content::decode(&doc.get_page_content(page)).unwrap();
    let color = content.operations.iter().find(|o| o.operator == "rg");
    let color: Vec<f32> = color
        .expect("a fill color")
        .operands
        .iter()
        .map(|operand| operand.as_float().unwrap())
        .collect();
    assert_eq!(color.len(), 3, "expected RGB fill operands: {color:?}");
    let expected = [0x1F, 0x4E, 0x9C].map(|channel| f32::from(channel as u8) / 255.0);
    assert!(
        color
            .iter()
            .zip(expected)
            .all(|(c, e)| (c - e).abs() < 0.01),
        "{color:?}"
    );
    assert_eq!(
        content
            .operations
            .iter()
            .filter(|o| o.operator == "f")
            .count(),
        1
    );
}

#[test]
fn embeds_svg_images_that_are_not_shapes_as_pictures_of_the_size_shown() {
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 40 10'>\
               <linearGradient id='g' spreadMethod='repeat'><stop offset='0' stop-color='#1F4E9C'/>\
               <stop offset='1' stop-color='#000000'/></linearGradient>\
               <path fill='url(#g)' d='M0,0h40v10H0z'/></svg>";
    let mut options = RenderOptions::default();
    options
        .assets
        .files
        .insert("fade.svg".into(), svg.as_bytes().to_vec());
    let output = render("<img src='fade.svg' width='80' height='20'>", &options).unwrap();
    assert!(output.warnings.is_empty(), "{:?}", output.warnings);
    let doc = lopdf::Document::load_mem(&output.pdf).expect("valid PDF");
    // Opaque, so there is no soft mask: the SVG alone, four pixels to a CSS pixel.
    assert_eq!(image_sizes(&doc), [(320, 80)]);
}

#[test]
fn embeds_svg_elements() {
    let output = render(
        "<p>before</p><svg width='200' height='120' viewBox='0 0 200 120'>\
         <rect width='200' height='120' fill='#ff0000'/>\
         <text x='120' y='60' font-size='20'>12%</text></svg>\
         <svg width='20' height='20'><rect \"x='1' width='9' height='9'/></svg><p>after</p>",
        &RenderOptions::default(),
    )
    .unwrap();
    // A name that HTML allows and SVG does not is left out, and nothing is said of it.
    assert!(output.warnings.is_empty(), "{:?}", output.warnings);
    let doc = lopdf::Document::load_mem(&output.pdf).expect("valid PDF");
    assert!(
        image_sizes(&doc).is_empty(),
        "the SVG is shapes, not a picture"
    );
    // Its label is text of the page.
    let text = doc.extract_text(&[1]).unwrap();
    assert!(text.contains("before"), "{text:?}");
    assert!(text.contains("12%"), "{text:?}");
    assert!(text.contains("after"), "{text:?}");
}
