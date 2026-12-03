//! Relocated SVG fixture assertions moved from tag-existing
//! `tests/fixtures/html-elements/img.html`, `tests/fixtures/css-properties/border-image-slice.html`,
//! and `crates/rustyprint-tests/tests/fixtures.rs` to preserve C1.

use std::fs;
use std::path::{Path, PathBuf};

use rustyprint_css::StyleOptions;
use rustyprint_dom::{Document, NodeId};
use rustyprint_layout::fragment::{BoxFragment, ElementBox};
use rustyprint_layout::picture::Picture;
use rustyprint_layout::{
    DisplayItem, Images, PageOptions, Rect, Sides, Size, layout_tree, paint_fragment,
};

const PAGE: (f32, f32) = (210.0 * 96.0 / 25.4, 297.0 * 96.0 / 25.4);

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn find_by_id(doc: &Document, id: &str) -> NodeId {
    doc.descendants(doc.root())
        .find(|&node| doc.element(node).and_then(|el| el.attr("id")) == Some(id))
        .unwrap_or_else(|| panic!("element #{id} not found"))
}

/// Extracts the drawn SVG rectangle from the painted display list, mirroring the
/// `Picture::Svg` inspection originally added to `fixtures.rs`.
fn svg_drawing_rect(block: &BoxFragment, painted: &[DisplayItem]) -> Option<Rect> {
    let drawing = match block.replaced.as_ref().and_then(|r| r.picture.as_ref()) {
        Some(Picture::Svg(svg)) => painted.windows(2).find_map(|pair| match pair {
            [
                DisplayItem::PushClip(_),
                DisplayItem::PushTransform([sx, _, _, sy, x, y]),
            ] => {
                let (width, height) = svg.size();
                Some(Rect::new(*x, *y, sx * width, sy * height))
            }
            _ => None,
        }),
        _ => None,
    };
    let raster = painted.iter().find_map(|item| match item {
        DisplayItem::Image { rect, .. } => Some(*rect),
        _ => None,
    });
    raster.or(drawing)
}

#[test]
fn svg_img_and_object_sizing_and_placement() {
    let base_dir = repo_root().join("tests/fixtures/html-elements");
    let html = r#"<!DOCTYPE html>
<meta charset="utf-8">
<style>body { margin: 0; }</style>
<body>
<p><img id=o src="assets/shape.svg" width=100 height=75>
<img id=p src="assets/shape-stretched.svg" width=100 height=100> <img id=q src="assets/shape-sized.svg"></p>
<div style="width: 400px"><img id=n src="assets/shape.svg"></div>
<span style="display: inline-block"><img id=r src="assets/shape.svg"></span>
<div style="display: flex; width: 300px"><img id=s src="assets/shape.svg"></div>
<p><img id=t src="assets/shape.svg" height=30></p>
<table><tr><td style="width: 150px; padding: 0"><img id=u src="assets/shape.svg"></td></tr></table>
<p><img id=v src="assets/shape.svg" width=100 height=100 style="object-fit: cover">
<img id=w src="assets/shape.svg" width=100 height=100 style="object-fit: contain; object-position: top">
<object id=x data="assets/shape.svg" type="image/svg+xml" style="width: 100px; height: 100px; object-fit: cover"></object></p>
</body>"#;

    let doc = Document::parse(html);
    let load_str = |url: &str| fs::read_to_string(base_dir.join(url)).ok();
    let load_bytes = |url: &str| fs::read(base_dir.join(url)).ok();
    let page = PageOptions {
        size: Size::new(PAGE.0, PAGE.1),
        margin: Sides::default(),
    };
    let images = Images::new(&load_bytes);
    let styles = rustyprint_layout::style(
        &doc,
        &StyleOptions {
            page_size: PAGE,
            stylesheet: None,
            load: &load_str,
            font_metrics: Some(&rustyprint_layout::font_metrics),
            load_font: Some(&load_bytes),
        },
        &page,
        &images,
    );
    let tree = layout_tree(&doc, &styles, &page, &images).expect("layout tree");
    let boxes = tree.element_boxes();
    assert!(images.warnings().is_empty(), "{:?}", images.warnings());

    struct PlacementCase {
        id: &'static str,
        size: Option<(f32, f32)>,
        image: Option<[i32; 4]>,
    }

    let cases = [
        PlacementCase {
            id: "n",
            size: Some((400.0, 100.0)),
            image: Some([0, 0, 400, 100]),
        },
        PlacementCase {
            id: "o",
            size: Some((100.0, 75.0)),
            image: Some([0, 25, 100, 25]),
        },
        PlacementCase {
            id: "p",
            size: Some((100.0, 100.0)),
            image: Some([0, 0, 100, 100]),
        },
        PlacementCase {
            id: "q",
            size: Some((200.0, 50.0)),
            image: Some([0, 0, 200, 50]),
        },
        PlacementCase {
            id: "r",
            size: Some((0.0, 0.0)),
            image: None,
        },
        PlacementCase {
            id: "s",
            size: Some((300.0, 75.0)),
            image: None,
        },
        PlacementCase {
            id: "t",
            size: Some((120.0, 30.0)),
            image: None,
        },
        PlacementCase {
            id: "u",
            size: Some((150.0, 37.5)),
            image: None,
        },
        PlacementCase {
            id: "v",
            size: Some((100.0, 100.0)),
            image: Some([-150, 0, 400, 100]),
        },
        PlacementCase {
            id: "w",
            size: None,
            image: Some([0, 0, 100, 25]),
        },
        PlacementCase {
            id: "x",
            size: Some((100.0, 100.0)),
            image: Some([-150, 0, 400, 100]),
        },
    ];

    for PlacementCase {
        id,
        size: expected_size,
        image: expected_image,
    } in cases
    {
        let node = find_by_id(&doc, id);
        let (_, _, ElementBox::Block(block)) = boxes
            .iter()
            .find(|(n, _, _)| *n == node)
            .unwrap_or_else(|| panic!("#{id} has no box"))
        else {
            panic!("#{id} is not a block box");
        };
        if let Some((w, h)) = expected_size {
            assert!(
                (block.rect.width - w).abs() <= 0.01,
                "#{id} width: expected {w}, got {}",
                block.rect.width
            );
            assert!(
                (block.rect.height - h).abs() <= 0.01,
                "#{id} height: expected {h}, got {}",
                block.rect.height
            );
        }
        if let Some([ex, ey, ew, eh]) = expected_image {
            let painted = paint_fragment(block, &images);
            let rect = svg_drawing_rect(block, &painted)
                .unwrap_or_else(|| panic!("#{id}: expected drawn SVG rect"));
            let actual = [
                (rect.x - block.rect.x).round() as i32,
                (rect.y - block.rect.y).round() as i32,
                rect.width.round() as i32,
                rect.height.round() as i32,
            ];
            assert_eq!(actual, [ex, ey, ew, eh], "#{id} layout-image mismatch");
        }
    }
}

#[test]
fn svg_border_image_slice_draws_as_vector_paths() {
    let base_dir = repo_root().join("tests/fixtures/css-properties");
    let html = r#"<!DOCTYPE html>
<meta charset="utf-8">
<style>
div { width: 60px; height: 60px; border: 10px solid transparent; }
</style>
<body>
<div id=svg style="border-image: url(assets/square.svg) 25%; border-width: 20px 10px"></div>
</body>"#;

    let doc = Document::parse(html);
    let load_str = |url: &str| fs::read_to_string(base_dir.join(url)).ok();
    let load_bytes = |url: &str| fs::read(base_dir.join(url)).ok();
    let page = PageOptions {
        size: Size::new(PAGE.0, PAGE.1),
        margin: Sides::default(),
    };
    let images = Images::new(&load_bytes);
    let styles = rustyprint_layout::style(
        &doc,
        &StyleOptions {
            page_size: PAGE,
            stylesheet: None,
            load: &load_str,
            font_metrics: Some(&rustyprint_layout::font_metrics),
            load_font: Some(&load_bytes),
        },
        &page,
        &images,
    );
    let tree = layout_tree(&doc, &styles, &page, &images).expect("layout tree");
    let boxes = tree.element_boxes();
    assert!(images.warnings().is_empty(), "{:?}", images.warnings());

    let node = find_by_id(&doc, "svg");
    let (_, _, ElementBox::Block(block)) = boxes
        .iter()
        .find(|(n, _, _)| *n == node)
        .expect("#svg has a box")
    else {
        panic!("#svg is not a block box");
    };
    let painted = paint_fragment(block, &images);
    let paths = painted
        .iter()
        .filter(|i| matches!(i, DisplayItem::Path { .. }))
        .count();
    let transforms = painted
        .iter()
        .filter(|i| matches!(i, DisplayItem::PushTransform(_)))
        .count();
    let images_count = painted
        .iter()
        .filter(|i| matches!(i, DisplayItem::Image { .. }))
        .count();
    assert_eq!(paths, 8, "border-image-slice SVG should emit 8 path slices");
    assert_eq!(
        transforms, 8,
        "border-image-slice SVG should emit 8 transforms"
    );
    assert_eq!(
        images_count, 0,
        "border-image-slice SVG should emit no raster image items"
    );
}
