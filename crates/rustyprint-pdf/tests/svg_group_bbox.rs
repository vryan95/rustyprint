//! Tests scoping of transparency group `/BBox` and writer-side `is_drawable` filtering
//! to SVG-originated content so non-SVG display lists emit exact `v1.2.0` bytes.

use std::sync::Arc;

use rustyprint_layout::display::{
    BlendMode, Color, DisplayItem, Document, Group, LineCap, LineJoin, LineStyle, Page, Path,
    Point, Rect, Size, StrokeShape,
};

fn doc_with(items: Vec<DisplayItem>) -> Vec<u8> {
    rustyprint_pdf::write(&Document {
        title: None,
        pages: vec![Page::new(Size::new(200.0, 200.0), items)],
        bookmarks: Vec::new(),
        color_profiles: Vec::new(),
        device_cmyk: None,
    })
    .expect("PDF writes")
}

fn form_bboxes(pdf: &[u8]) -> Vec<[f32; 4]> {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    doc.objects
        .values()
        .filter_map(|object| object.as_stream().ok())
        .filter(|stream| {
            stream
                .dict
                .get(b"Subtype")
                .and_then(|s| s.as_name())
                .is_ok_and(|name| name == b"Form")
        })
        .map(|stream| {
            let bbox = stream
                .dict
                .get(b"BBox")
                .and_then(|b| b.as_array())
                .expect("BBox");
            let at = |i: usize| bbox[i].as_float().expect("number");
            [at(0), at(1), at(2), at(3)]
        })
        .collect()
}

#[test]
fn non_svg_group_uses_fixed_bbox_while_svg_group_uses_transform_scoped_bbox() {
    let make = |svg_scoped_bbox: bool| {
        doc_with(vec![
            DisplayItem::PushTransform([0.001, 0.0, 0.0, 0.001, 0.0, 0.0]),
            DisplayItem::PushGroup(Group {
                opacity: 0.5,
                blend: BlendMode::Normal,
                isolated: true,
                mask: None,
                svg_scoped_bbox,
            }),
            DisplayItem::Rect {
                rect: Rect::new(0.0, 0.0, 1000.0, 1000.0),
                color: Color::rgb(255, 0, 0),
            },
            DisplayItem::PopGroup,
            DisplayItem::PopClip,
        ])
    };

    let non_svg_bboxes = form_bboxes(&make(false));
    assert_eq!(
        non_svg_bboxes,
        vec![[-100_000.0, -100_000.0, 100_000.0, 100_000.0]]
    );

    let svg_bboxes = form_bboxes(&make(true));
    assert_eq!(svg_bboxes.len(), 1);
    assert!(
        svg_bboxes[0][2] > 1_000_000.0,
        "SVG group BBox should expand under 0.001 scale: {:?}",
        svg_bboxes[0]
    );
}

#[test]
fn writer_drawable_filter_applies_only_to_svg_content() {
    let huge_non_svg = doc_with(vec![
        DisplayItem::Rect {
            rect: Rect::new(2.0e15, 0.0, 10.0, 10.0),
            color: Color::rgb(255, 0, 0),
        },
        DisplayItem::PushGroup(Group {
            opacity: 0.5,
            blend: BlendMode::Normal,
            isolated: true,
            mask: None,
            svg_scoped_bbox: false,
        }),
        DisplayItem::Rect {
            rect: Rect::new(2.0e15, 0.0, 10.0, 10.0),
            color: Color::rgb(0, 0, 255),
        },
        DisplayItem::PopGroup,
    ]);
    let doc = lopdf::Document::load_mem(&huge_non_svg).expect("valid PDF");
    let page = *doc.get_pages().values().next().expect("page");
    let content = lopdf::content::Content::decode(&doc.get_page_content(page)).expect("ops");
    assert!(
        content.operations.iter().any(|op| op.operator == "re"),
        "non-SVG page items must not be filtered by the SVG drawable guard"
    );
    let non_svg_form_has_re = doc
        .objects
        .values()
        .filter_map(|object| object.as_stream().ok())
        .filter(|stream| {
            stream
                .dict
                .get(b"Subtype")
                .and_then(|s| s.as_name())
                .is_ok_and(|name| name == b"Form")
        })
        .any(|stream| {
            let ops =
                lopdf::content::Content::decode(&stream.decompressed_content().expect("stream"))
                    .expect("ops");
            ops.operations.iter().any(|op| op.operator == "re")
        });
    assert!(
        non_svg_form_has_re,
        "non-SVG group items must not be filtered by the SVG drawable guard"
    );

    let huge_in_svg_group = doc_with(vec![
        DisplayItem::PushGroup(Group {
            opacity: 0.5,
            blend: BlendMode::Normal,
            isolated: true,
            mask: None,
            svg_scoped_bbox: true,
        }),
        DisplayItem::Rect {
            rect: Rect::new(f32::INFINITY, 0.0, 10.0, 10.0),
            color: Color::rgb(255, 0, 0),
        },
        DisplayItem::PopGroup,
    ]);
    let svg_doc = lopdf::Document::load_mem(&huge_in_svg_group).expect("valid PDF");
    for stream in svg_doc
        .objects
        .values()
        .filter_map(|object| object.as_stream().ok())
    {
        if stream
            .dict
            .get(b"Subtype")
            .and_then(|s| s.as_name())
            .is_ok_and(|name| name == b"Form")
        {
            let text = String::from_utf8_lossy(&stream.decompressed_content().expect("stream"))
                .to_ascii_lowercase();
            assert!(!text.contains("inf") && !text.contains("nan"), "{text}");
            assert!(
                !text.contains(" re"),
                "overflowing SVG item should be skipped"
            );
        }
    }

    let huge_svg_stroke = doc_with(vec![DisplayItem::StrokePath {
        path: Path::polygon(&[Point::new(0.0, 0.0), Point::new(10.0, 10.0)]),
        width: 1.0e30,
        color: Color::rgb(0, 0, 0),
        style: LineStyle::Solid,
        shape: Some(Arc::new(StrokeShape {
            cap: LineCap::Butt,
            join: LineJoin::Miter,
            miter_limit: 4.0,
            dashes: Vec::new(),
            dash_offset: 0.0,
        })),
    }]);
    let stroke_doc = lopdf::Document::load_mem(&huge_svg_stroke).expect("valid PDF");
    let page = *stroke_doc.get_pages().values().next().expect("page");
    let content = lopdf::content::Content::decode(&stroke_doc.get_page_content(page)).expect("ops");
    assert!(
        !content.operations.iter().any(|op| op.operator == "S"),
        "overflowing SVG stroke must be skipped"
    );
}

#[test]
fn filtered_svg_clip_and_transform_keep_graphics_state_stack_balanced() {
    let pdf = doc_with(vec![
        DisplayItem::PushGroup(Group {
            opacity: 0.5,
            blend: BlendMode::Normal,
            isolated: true,
            mask: None,
            svg_scoped_bbox: true,
        }),
        DisplayItem::PushClip(Rect::new(f32::NAN, 0.0, 10.0, 10.0)),
        DisplayItem::Rect {
            rect: Rect::new(0.0, 0.0, 5.0, 5.0),
            color: Color::rgb(255, 0, 0),
        },
        DisplayItem::PopClip,
        DisplayItem::PushTransform([f32::INFINITY, 0.0, 0.0, 1.0, 0.0, 0.0]),
        DisplayItem::Rect {
            rect: Rect::new(0.0, 0.0, 5.0, 5.0),
            color: Color::rgb(0, 255, 0),
        },
        DisplayItem::PopClip,
        DisplayItem::PopGroup,
    ]);
    let doc = lopdf::Document::load_mem(&pdf).expect("valid PDF");
    let form = doc
        .objects
        .values()
        .filter_map(|object| object.as_stream().ok())
        .find(|stream| {
            stream
                .dict
                .get(b"Subtype")
                .and_then(|s| s.as_name())
                .is_ok_and(|name| name == b"Form")
        })
        .expect("SVG group Form XObject");
    let ops = lopdf::content::Content::decode(&form.decompressed_content().expect("stream"))
        .expect("ops");
    let saves = ops
        .operations
        .iter()
        .filter(|op| op.operator == "q")
        .count();
    let restores = ops
        .operations
        .iter()
        .filter(|op| op.operator == "Q")
        .count();
    let clips = ops
        .operations
        .iter()
        .filter(|op| op.operator == "W")
        .count();
    assert_eq!(saves, restores, "q/Q operators must stay balanced");
    assert_eq!(clips, 2, "each filtered open item must emit an empty clip");
}
