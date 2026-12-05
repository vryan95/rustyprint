//! `<svg>` elements in the PDF: shapes and text, and pixels only where shapes cannot say it.

mod common;

use common::image_count;
use rustyprint::{RenderOptions, render};

/// The operators of each page's content, in order, and optionally extracted page text.
fn page_ops(pdf: &[u8]) -> Vec<Vec<String>> {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    doc.get_pages()
        .into_values()
        .map(|id| {
            let content = doc.get_page_content(id);
            lopdf::content::Content::decode(&content)
                .expect("content operators")
                .operations
                .into_iter()
                .map(|operation| operation.operator)
                .collect()
        })
        .collect()
}

fn page_text(pdf: &[u8], page_num: u32) -> String {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    doc.extract_text(&[page_num]).expect("page text")
}

fn count(operators: &[String], operator: &str) -> usize {
    operators.iter().filter(|found| *found == operator).count()
}

/// Every RGB fill (`rg`) or stroke (`RG`) colour set in page 1's content stream.
fn page1_colors(pdf: &[u8], operator: &str) -> Vec<[u8; 3]> {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    let page = *doc.get_pages().values().next().expect("a page");
    let content = lopdf::content::Content::decode(&doc.get_page_content(page)).expect("ops");
    let num = |o: &lopdf::Object| match o {
        lopdf::Object::Real(r) => Some(*r),
        lopdf::Object::Integer(i) => Some(*i as f32),
        _ => None,
    };
    content
        .operations
        .iter()
        .filter(|op| op.operator == operator && op.operands.len() == 3)
        .filter_map(|op| {
            Some([
                (num(&op.operands[0])? * 255.0).round() as u8,
                (num(&op.operands[1])? * 255.0).round() as u8,
                (num(&op.operands[2])? * 255.0).round() as u8,
            ])
        })
        .collect()
}

/// Checks that every numeric operand in page 1's content stream is finite.
fn assert_page1_numbers_finite(pdf: &[u8], label: &str) {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    let page = *doc.get_pages().values().next().expect("a page");
    let raw = doc.get_page_content(page);
    let content = lopdf::content::Content::decode(&raw).expect("content ops");
    for op in &content.operations {
        for operand in &op.operands {
            if let lopdf::Object::Real(v) = operand {
                assert!(
                    v.is_finite(),
                    "{label}: non-finite operand {v} in `{}`",
                    op.operator
                );
            }
        }
    }
}

/// A chart as a charting library writes it: axes, grid lines, bars, a line and labels.
const CHART: &str = "<svg width='400' height='200'>
  <style>.axis path { fill: none; stroke: #000000 } .grid line { stroke: #aaaaaa; stroke-dasharray: 3 3 }</style>
  <defs><clipPath id='plot'><rect width='360' height='160'/></clipPath></defs>
  <g transform='translate(30 10)'>
    <g class='grid'><line x1='0' x2='360' y1='40' y2='40'/><line x1='0' x2='360' y1='80' y2='80'/></g>
    <g clip-path='url(#plot)'>
      <rect x='20' y='60' width='40' height='100' fill='#1f77b4'/>
      <rect x='100' y='20' width='40' height='140' fill='#ff7f0e'/>
      <path d='M 0 120 C 60 20 120 140 360 30' fill='none' stroke='#2ca02c' stroke-width='2'/>
    </g>
    <g class='axis'><path d='M 0 0 V 160 H 360'/>
      <text x='40' y='175' text-anchor='middle' font-size='10'>January</text>
      <text x='120' y='175' text-anchor='middle' font-size='10'>February</text>
      <text transform='rotate(-90)' x='-80' y='-12' text-anchor='middle' font-size='10'>Volume</text>
    </g>
  </g>
</svg>";

#[test]
fn a_chart_is_shapes_and_text_in_the_pdf() {
    let output = render(CHART, &RenderOptions::default()).expect("chart renders");
    assert!(output.warnings.is_empty(), "{:?}", output.warnings);
    assert_eq!(image_count(&output.pdf), 0, "no picture of the chart");
    let operators = &page_ops(&output.pdf)[0];
    // Two bars are filled; two grid lines, the curve and the axes are stroked, the grid
    // lines with dashes; the plot is clipped to its area.
    assert_eq!(count(operators, "f"), 2, "{operators:?}");
    assert_eq!(count(operators, "S"), 4, "{operators:?}");
    assert_eq!(count(operators, "c"), 1, "the curve stays a curve");
    assert!(count(operators, "d") >= 2, "{operators:?}");
    assert!(count(operators, "W") >= 2, "{operators:?}");
    // The labels are text that can be found and copied.
    let text = page_text(&output.pdf, 1);
    for label in ["January", "February", "Volume"] {
        assert!(text.contains(label), "{label} in {text:?}");
    }

    // Multiple varying inline sparklines inside a table also stay pure vector strokes.
    let rows: String = (0..8)
        .map(|i| {
            let mid_x = 5 + i * 4;
            let mid_y = 1 + (i % 8);
            format!(
                "<tr><td>row-{i}</td><td><svg width='40' height='10'>\
                 <path d='M 0 5 L {mid_x} {mid_y} L 40 5' fill='none' stroke='#1f77b4'/></svg></td></tr>"
            )
        })
        .collect();
    let table_out = render(&format!("<table>{rows}</table>"), &RenderOptions::default())
        .expect("table renders");
    assert!(
        table_out.warnings.is_empty(),
        "sparklines table: {:?}",
        table_out.warnings
    );
    assert_eq!(
        image_count(&table_out.pdf),
        0,
        "sparklines table must stay vector"
    );
    let strokes: usize = page_ops(&table_out.pdf)
        .iter()
        .map(|ops| count(ops, "S"))
        .sum();
    assert_eq!(strokes, 8, "expected 8 inline sparkline strokes");
}

#[test]
fn drawings_in_pixels_past_the_limit_are_left_blank_with_a_warning() {
    // Three distinct fallback drawings (40×10 CSS px -> 160×40 = 6,400 device px each).
    let drawings: String = ["#ff0000", "#008000", "#0000ff"]
        .into_iter()
        .enumerate()
        .map(|(i, color)| {
            format!(
                "<svg width='40' height='10'>\
                 <defs><linearGradient id='g{i}' spreadMethod='repeat'>\
                   <stop offset='0' stop-color='{color}'/>\
                   <stop offset='1' stop-color='#000000'/>\
                 </linearGradient></defs>\
                 <rect width='40' height='10' fill='url(#g{i})'/></svg>"
            )
        })
        .collect();
    let html = format!("{drawings}<p>trailing-marker</p>");

    // Budget for all three drawings: all 3 draw with zero warnings.
    let mut options = RenderOptions::default();
    options.limits.max_svg_pixels = 3 * 160 * 40;
    let fit = render(&html, &options).expect("three drawings fit");
    assert!(fit.warnings.is_empty(), "fit: {:?}", fit.warnings);
    assert_eq!(image_count(&fit.pdf), 3, "fit: expected 3 fallback images");
    assert_eq!(fit.svg_fallbacks.count, 3);
    assert_eq!(fit.svg_fallbacks.pixels, 3 * 160 * 40);

    // Budget for two drawings: 3rd is left blank with a warning naming `max_svg_pixels`,
    // and trailing content still renders.
    options.limits.max_svg_pixels = 2 * 160 * 40;
    let limited = render(&html, &options).expect("two drawings fit, third blank");
    assert_eq!(image_count(&limited.pdf), 2, "limited: expected 2 images");
    assert_eq!(limited.svg_fallbacks.count, 2);
    assert_eq!(limited.warnings.len(), 1, "{:?}", limited.warnings);
    assert!(
        limited.warnings[0].contains("max_svg_pixels"),
        "expected max_svg_pixels warning, got {:?}",
        limited.warnings
    );
    let text = page_text(&limited.pdf, 1);
    assert!(
        text.contains("trailing-marker"),
        "trailing content missing: {text:?}"
    );
}

/// The bounding box and the content of each transparency group of a PDF.
fn groups(pdf: &[u8]) -> Vec<([f32; 4], lopdf::content::Content)> {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    let number = |object: &lopdf::Object| object.as_float().expect("a number");
    doc.objects
        .values()
        .filter_map(|object| object.as_stream().ok())
        .filter(|stream| {
            let subtype = stream.dict.get(b"Subtype").and_then(|s| s.as_name());
            subtype.is_ok_and(|name| name == b"Form")
        })
        .map(|stream| {
            let bbox = stream.dict.get(b"BBox").and_then(|b| b.as_array());
            let bbox: Vec<f32> = bbox.expect("a bounding box").iter().map(number).collect();
            let content = stream.decompressed_content().expect("content");
            let content = lopdf::content::Content::decode(&content).expect("operators");
            ([bbox[0], bbox[1], bbox[2], bbox[3]], content)
        })
        .collect()
}

#[test]
fn a_group_of_a_drawing_with_a_large_view_box_is_not_cut_off() {
    // The drawing is scaled down a thousand times, so its shapes are far from the corner
    // in their own coordinates; the group's box has to reach them there.
    let output = render(
        "<svg width='400' height='400' viewBox='0 0 400000 400000'><g opacity='0.5'>\
         <rect x='300000' y='300000' width='50000' height='50000' fill='#ff0000'/>\
         <rect x='320000' y='320000' width='50000' height='50000' fill='#0000ff'/></g></svg>",
        &RenderOptions::default(),
    )
    .expect("renders");
    assert!(output.warnings.is_empty(), "{:?}", output.warnings);
    let groups = groups(&output.pdf);
    assert_eq!(groups.len(), 1);
    let ([left, bottom, right, top], content) = &groups[0];
    // The corners of its two rectangles, in the group's coordinates, are inside its box.
    let corners: Vec<(f32, f32)> = content
        .operations
        .iter()
        .filter(|operation| matches!(&*operation.operator, "m" | "l"))
        .map(|operation| {
            let at = |index: usize| operation.operands[index].as_float().expect("a number");
            (at(0), at(1))
        })
        .collect();
    assert!(corners.len() >= 8, "{corners:?}");
    for (x, y) in corners {
        assert!(
            *left <= x && x <= *right && *bottom <= y && y <= *top,
            "({x}, {y}) in {:?}",
            groups[0].0
        );
    }
}

#[test]
fn a_shape_whose_coordinates_overflow_is_left_out_of_a_valid_pdf() {
    const BLUE: [u8; 3] = [0x00, 0x00, 0xFF];
    const RED: [u8; 3] = [0xFF, 0x00, 0x00];

    // `(name, broken_shape, expected_warning_substring, expect_blue_absent)`
    let cases: &[(&str, &str, Option<&str>, bool)] = &[
        (
            "rect-x-1e39",
            "<rect x='1e39' width='10' height='10' fill='#0000ff'/>",
            None,
            true,
        ),
        (
            "path-1e39",
            "<path d='M 0 0 L 1e39 0 L 5 5 Z' fill='#0000ff'/>",
            None,
            true,
        ),
        (
            "transform-scale-1e30-huge-rect",
            "<g transform='scale(1e30)'><rect width='1e30' height='1e30' fill='#0000ff'/></g>",
            Some("part of an SVG was left out"),
            true,
        ),
        (
            "stroke-width-1e30",
            "<path d='M 0 0 L 5 0 L 5 5 Z' fill='none' stroke='#0000ff' stroke-width='1e30'/>",
            Some("part of an SVG was left out"),
            true,
        ),
        (
            "transform-translate-1e30",
            "<rect width='20' height='20' fill='#0000ff' transform='translate(1e30, 0)'/>",
            Some("too large to draw"),
            true,
        ),
        (
            "transform-nan",
            "<rect width='20' height='20' fill='#0000ff' transform='translate(NaN, 10)'/>",
            Some("could not be read"),
            false,
        ),
        (
            "transform-infinity",
            "<rect width='20' height='20' fill='#0000ff' transform='scale(Infinity)'/>",
            Some("could not be read"),
            false,
        ),
    ];

    for &(name, broken, expected_warning, expect_blue_absent) in cases {
        let output = render(
            &format!(
                "<svg width='40' height='40'>{broken}\
                 <rect width='20' height='20' fill='#ff0000'/></svg>"
            ),
            &RenderOptions::default(),
        )
        .expect("renders valid PDF");

        match expected_warning {
            Some(substr) => assert!(
                output.warnings.iter().any(|w| w.contains(substr)),
                "{name}: expected warning containing {substr:?}, got {:?}",
                output.warnings
            ),
            None => assert!(
                !output
                    .warnings
                    .iter()
                    .any(|w| w.contains("part of an SVG was left out")),
                "{name}: unexpected left-out warning: {:?}",
                output.warnings
            ),
        }

        assert_page1_numbers_finite(&output.pdf, name);
        let fills = page1_colors(&output.pdf, "rg");
        let strokes = page1_colors(&output.pdf, "RG");
        assert!(
            fills.contains(&RED),
            "{name}: safe red sibling must still paint (fills={fills:?})"
        );
        if expect_blue_absent {
            assert!(
                !fills.contains(&BLUE) && !strokes.contains(&BLUE),
                "{name}: overflowing blue shape must be omitted (fills={fills:?}, strokes={strokes:?})"
            );
        }
    }
}

#[test]
fn dashes_too_short_to_see_are_a_solid_line() {
    let dashes = |svg: &str| {
        let output = render(svg, &RenderOptions::default()).expect("renders");
        assert!(output.warnings.is_empty(), "{:?}", output.warnings);
        let operators = &page_ops(&output.pdf)[0];
        assert_eq!(count(operators, "S"), 1, "{operators:?}");
        count(operators, "d")
    };
    let line = |attributes: &str, dashes: &str| {
        format!(
            "<svg width='400' height='20' {attributes}>\
             <path d='M 0 10 H 400' stroke='#000000' stroke-dasharray='{dashes}'/></svg>"
        )
    };
    assert_eq!(dashes(&line("", "3 3")), 1);
    // A viewer would have to make millions of these along the line.
    assert_eq!(dashes(&line("", "0.0001")), 0);
    // What counts is the length on the page: this drawing is a thousandth of its size.
    assert_eq!(dashes(&line("viewBox='0 0 400000 20000'", "3 3")), 0);
    assert_eq!(dashes(&line("viewBox='0 0 400000 20000'", "3000 3000")), 1);
}

#[test]
fn a_path_that_use_repeats_past_the_limit_on_shapes_is_left_blank_with_a_warning() {
    // 21-segment path `#p` (`M` + 20 `l`) repeated by `<use>`, plus a 2-segment control drawing.
    // Under `max_svg_path_segments = 50`: 1 `<use>` fits; 2 `<use>` exceeds the limit.
    let path = " l1 1".repeat(20);
    let doc = |uses: usize| {
        let clones: String = (0..uses)
            .map(|i| format!("<use href='#p' x='{}' y='0'/>", i * 10))
            .collect();
        format!(
            "<p>before</p><svg width='60' height='20'><defs>\
             <path id='p' d='M0 0{path}' fill='none' stroke='#000000'/>\
             </defs>{clones}</svg>\
             <svg width='40' height='10'><path d='M 0 5 L 40 5' stroke='#000000'/></svg>\
             <p>after</p>"
        )
    };

    let mut options = RenderOptions::default();
    options.limits.max_svg_path_segments = 50;

    let fit = render(&doc(1), &options).expect("one clone fits");
    assert!(fit.warnings.is_empty(), "fit: {:?}", fit.warnings);
    let fit_ops = &page_ops(&fit.pdf)[0];
    assert_eq!(count(fit_ops, "S"), 2, "fit: clone and small drawing");
    assert_eq!(count(fit_ops, "l"), 21, "fit: 20 + 1 line segments");

    let over = render(&doc(2), &options).expect("two clones exceed limit");
    assert_eq!(over.warnings.len(), 1, "{:?}", over.warnings);
    assert!(
        over.warnings[0].contains("max_svg_path_segments"),
        "{:?}",
        over.warnings
    );
    let over_ops = &page_ops(&over.pdf)[0];
    assert_eq!(count(over_ops, "S"), 1, "only the small drawing survives");
    assert_eq!(count(over_ops, "l"), 1, "only the small drawing's line");
    let text = page_text(&over.pdf, 1);
    assert!(
        text.contains("before") && text.contains("after"),
        "{text:?}"
    );
}
