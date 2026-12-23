//! PDF-writer tests for SVG gradient shadings: non-finite transformed matrix handling
//! and multi-page shading object sharing.

use std::sync::Arc;

use rustyprint_layout::display::{
    Color, DisplayItem, Document, IDENTITY, Page, Point, Rect, Shading, ShadingKind, Size,
    SvgShading,
};
use rustyprint_pdf::write;

fn shading_op_count(pdf: &[u8]) -> usize {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    let pages = doc.get_pages();
    assert!(!pages.is_empty(), "expected at least one page in PDF");
    let mut total = 0;
    for page_id in pages.values() {
        let content = doc.get_page_content(*page_id);
        let ops = lopdf::content::Content::decode(&content)
            .expect("valid content")
            .operations;
        total += ops.iter().filter(|op| op.operator == "sh").count();
    }
    total
}

fn shading_object_count(pdf: &[u8]) -> usize {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    let mut ids = std::collections::HashSet::new();
    for page_id in doc.get_pages().values() {
        let page = doc
            .get_object(*page_id)
            .expect("page")
            .as_dict()
            .expect("dict");
        let Ok(res) = page.get(b"Resources") else {
            continue;
        };
        let res_dict = match res {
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
        let sh_dict = match shadings {
            lopdf::Object::Reference(id) => doc.get_object(*id).ok().and_then(|o| o.as_dict().ok()),
            lopdf::Object::Dictionary(d) => Some(d),
            _ => None,
        };
        if let Some(sh_dict) = sh_dict {
            for (_, val) in sh_dict.iter() {
                if let lopdf::Object::Reference(ref_id) = val {
                    ids.insert(*ref_id);
                }
            }
        }
    }
    ids.len()
}

#[test]
fn svg_shading_with_overflowing_pdf_matrix_is_skipped_without_untransformed_paint() {
    // `c = 1e37` passes `f32::is_finite()`, but `c * page_height` overflows to `inf` inside
    // `pdf_matrix`. The writer must skip the shading rather than paint it untransformed or
    // emit a non-finite number into the PDF.
    let shading = Arc::new(Shading {
        kind: ShadingKind::Axial {
            start: Point::new(0.0, 0.0),
            end: Point::new(1.0, 0.0),
        },
        stops: vec![(0.0, Color::rgb(255, 0, 0)), (1.0, Color::rgb(0, 0, 255))],
        svg: Some(SvgShading {
            // Within f32, but overflows MAX_COORDINATE and overflows `c * height`.
            transform: [1.0, 0.0, 1.0e37, 1.0, 0.0, 0.0],
            focal: None,
            alpha: 255,
        }),
    });
    // `f = -1e15` is within `MAX_COORDINATE` (1e15), so `DisplayItem::is_drawable()` passes,
    // but on a tall page `svg_pdf_matrix` computes `h - 0.75 * f > MAX_COORDINATE`. The writer
    // must skip the shading rather than paint it with an out-of-range or missing matrix, and
    // must not allocate an unused `/Shading` resource.
    let shading_in_range = Arc::new(Shading {
        kind: ShadingKind::Axial {
            start: Point::new(0.0, 0.0),
            end: Point::new(1.0, 0.0),
        },
        stops: vec![(0.0, Color::rgb(255, 0, 0)), (1.0, Color::rgb(0, 0, 255))],
        svg: Some(SvgShading {
            transform: [1.0, 0.0, 0.0, 1.0, 0.0, -1.0e15],
            focal: None,
            alpha: 255,
        }),
    });
    let doc1 = Document {
        pages: vec![Page::new(
            Size {
                width: 200.0,
                height: 200.0,
            },
            vec![DisplayItem::Gradient {
                rect: Rect::new(0.0, 0.0, 100.0, 100.0),
                shading,
            }],
        )],
        ..Document::default()
    };
    let pdf1 = write(&doc1).expect("writes valid PDF");
    assert_eq!(shading_op_count(&pdf1), 0);
    assert_eq!(shading_object_count(&pdf1), 0);

    let doc2 = Document {
        pages: vec![Page::new(
            Size {
                width: 200.0,
                height: 1.0e15,
            },
            vec![DisplayItem::Gradient {
                rect: Rect::new(0.0, 0.0, 100.0, 100.0),
                shading: shading_in_range,
            }],
        )],
        ..Document::default()
    };
    let pdf2 = write(&doc2).expect("writes valid PDF");
    assert_eq!(
        shading_op_count(&pdf2),
        0,
        "out-of-range pdf_matrix must not paint shading"
    );
    assert_eq!(
        shading_object_count(&pdf2),
        0,
        "out-of-range pdf_matrix must not allocate an unused shading resource"
    );
}

#[test]
fn svg_shading_is_shared_across_multiple_pages_of_same_height() {
    let shading = Arc::new(Shading {
        kind: ShadingKind::Axial {
            start: Point::new(0.0, 0.0),
            end: Point::new(1.0, 0.0),
        },
        stops: vec![(0.0, Color::rgb(255, 0, 0)), (1.0, Color::rgb(0, 0, 255))],
        svg: Some(SvgShading {
            transform: IDENTITY,
            focal: None,
            alpha: 255,
        }),
    });
    let page = || {
        Page::new(
            Size {
                width: 200.0,
                height: 300.0,
            },
            vec![DisplayItem::Gradient {
                rect: Rect::new(10.0, 10.0, 80.0, 40.0),
                shading: shading.clone(),
            }],
        )
    };
    let doc = Document {
        pages: vec![page(), page()],
        ..Document::default()
    };
    let pdf = write(&doc).expect("writes valid PDF");
    assert_eq!(shading_op_count(&pdf), 2);
    assert_eq!(shading_object_count(&pdf), 1);
}
