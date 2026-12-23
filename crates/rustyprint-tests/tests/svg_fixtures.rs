//! Layout and paint integration checks for SVG images inside HTML elements
//! (`<img>`, `<object>`, flex/table containers) and CSS `border-image-slice`.

use rustyprint_css::StyleOptions;
use rustyprint_dom::{Document, NodeId};
use rustyprint_layout::fragment::{BoxFragment, ElementBox};
use rustyprint_layout::images::ImageData;
use rustyprint_layout::picture::Picture;
use rustyprint_layout::{
    DisplayItem, Images, PageOptions, Rect, Sides, Size, layout_pages, layout_tree, paint_fragment,
    rasterize,
};

const PAGE: (f32, f32) = (210.0 * 96.0 / 25.4, 297.0 * 96.0 / 25.4);
const SHAPE_SVG: &[u8] = include_bytes!("../../../tests/fixtures/html-elements/assets/shape.svg");
const SQUARE_SVG: &[u8] =
    include_bytes!("../../../tests/fixtures/css-properties/assets/square-slices.svg");

fn find_by_id(doc: &Document, id: &str) -> NodeId {
    doc.descendants(doc.root())
        .find(|&node| doc.element(node).and_then(|el| el.attr("id")) == Some(id))
        .unwrap_or_else(|| panic!("element #{id} not found"))
}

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

fn assert_near(actual: f32, expected: f32, tol: f32, context: &str) {
    assert!(
        actual.is_finite() && (actual - expected).abs() <= tol,
        "{context}: expected {expected} (±{tol}), got {actual}"
    );
}

fn assert_rect_near(actual: Rect, expected: Rect, tol: f32, context: &str) {
    assert_near(actual.x, expected.x, tol, &format!("{context}.x"));
    assert_near(actual.y, expected.y, tol, &format!("{context}.y"));
    assert_near(
        actual.width,
        expected.width,
        tol,
        &format!("{context}.width"),
    );
    assert_near(
        actual.height,
        expected.height,
        tol,
        &format!("{context}.height"),
    );
}

fn collect_warnings(styles: &rustyprint_css::Styles, images: &Images<'_>) -> Vec<String> {
    styles
        .warnings
        .iter()
        .map(|w| format!("{}:{}: {}", w.source, w.warning.line, w.warning.message))
        .chain(images.warnings())
        .collect()
}

#[test]
fn svg_img_and_object_sizing_and_placement() {
    const STRETCHED_SVG: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 200 50" preserveAspectRatio="none"><rect width="200" height="50" fill="#1F4E9C"/></svg>"##;
    const SIZED_SVG: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="50"><rect width="200" height="50" fill="#1F4E9C"/></svg>"##;

    let html = r#"<!DOCTYPE html>
<meta charset="utf-8">
<style>body { margin: 0; }</style>
<body>
<p><img id=stretched src="stretched.svg" width=100 height=100> <img id=sized src="sized.svg"></p>
<div style="width: 400px"><img id=block-ratio src="shape.svg"></div>
<span style="display: inline-block"><img id=shrinkwrap src="shape.svg"></span>
<div style="display: flex; width: 300px"><img id=flex-item src="shape.svg"></div>
<table><tr><td style="width: 150px; padding: 0"><img id=table-cell src="shape.svg"></td></tr></table>
<p><img id=cover src="shape.svg" width=100 height=100 style="object-fit: cover">
<img id=contain-top src="shape.svg" width=100 height=100 style="object-fit: contain; object-position: top">
<object id=object-cover data="shape.svg" type="image/svg+xml" style="width: 100px; height: 100px; object-fit: cover"></object></p>
</body>"#;

    let doc = Document::parse(html);
    let load_str = |_: &str| None;
    let load_bytes = |url: &str| match url {
        "shape.svg" => Some(SHAPE_SVG.to_vec()),
        "stretched.svg" => Some(STRETCHED_SVG.to_vec()),
        "sized.svg" => Some(SIZED_SVG.to_vec()),
        _ => None,
    };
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
    let pages = layout_pages(&doc, &styles, &page, &images);
    assert!(!pages.is_empty(), "document must paginate");
    rustyprint_layout::picture::register_elements(&doc, &pages, &images);
    let _ = paint_fragment(&tree, &images);
    let boxes = tree.element_boxes();

    struct PlacementCase {
        id: &'static str,
        size: (f32, f32),
        image: Option<Rect>,
    }

    let cases = [
        PlacementCase {
            id: "stretched",
            size: (100.0, 100.0),
            image: Some(Rect::new(0.0, 0.0, 100.0, 100.0)),
        },
        PlacementCase {
            id: "sized",
            size: (200.0, 50.0),
            image: Some(Rect::new(0.0, 0.0, 200.0, 50.0)),
        },
        PlacementCase {
            id: "block-ratio",
            size: (400.0, 100.0),
            image: Some(Rect::new(0.0, 0.0, 400.0, 100.0)),
        },
        PlacementCase {
            id: "shrinkwrap",
            size: (0.0, 0.0),
            image: None,
        },
        PlacementCase {
            id: "flex-item",
            size: (300.0, 75.0),
            image: Some(Rect::new(0.0, 0.0, 300.0, 75.0)),
        },
        PlacementCase {
            id: "table-cell",
            size: (150.0, 37.5),
            image: Some(Rect::new(0.0, 0.0, 150.0, 37.5)),
        },
        PlacementCase {
            id: "cover",
            size: (100.0, 100.0),
            image: Some(Rect::new(-150.0, 0.0, 400.0, 100.0)),
        },
        PlacementCase {
            id: "contain-top",
            size: (100.0, 100.0),
            image: Some(Rect::new(0.0, 0.0, 100.0, 25.0)),
        },
        PlacementCase {
            id: "object-cover",
            size: (100.0, 100.0),
            image: Some(Rect::new(-150.0, 0.0, 400.0, 100.0)),
        },
    ];

    for case in cases {
        let node = find_by_id(&doc, case.id);
        let (_, _, ElementBox::Block(block)) = boxes
            .iter()
            .find(|(n, _, _)| *n == node)
            .unwrap_or_else(|| panic!("#{} has no box", case.id))
        else {
            panic!("#{} is not a block box", case.id);
        };
        assert_near(
            block.rect.width,
            case.size.0,
            0.01,
            &format!("#{}.w", case.id),
        );
        assert_near(
            block.rect.height,
            case.size.1,
            0.01,
            &format!("#{}.h", case.id),
        );
        if let Some(expected) = case.image {
            let painted = paint_fragment(block, &images);
            let rect = svg_drawing_rect(block, &painted)
                .unwrap_or_else(|| panic!("#{}: expected drawn SVG rect", case.id));
            let relative = Rect::new(
                rect.x - block.rect.x,
                rect.y - block.rect.y,
                rect.width,
                rect.height,
            );
            assert_rect_near(relative, expected, 0.01, &format!("#{}.image", case.id));
        }
    }

    let warnings = collect_warnings(&styles, &images);
    assert!(
        warnings.is_empty(),
        "expected no stylesheet or image warnings after layout, pagination, and paint: {warnings:?}"
    );
}

fn sample_rgba(image: &rustyprint_layout::images::Image, x: f32, y: f32) -> [u8; 4] {
    let ImageData::Pixels {
        samples,
        gray: false,
        alpha,
    } = &image.data
    else {
        panic!("expected color raster");
    };
    let (nw, nh) = image
        .natural
        .unwrap_or((image.width as f32, image.height as f32));
    let px = ((x / nw) * image.width as f32).floor() as u32;
    let py = ((y / nh) * image.height as f32).floor() as u32;
    assert!(
        px < image.width && py < image.height,
        "sample ({x}, {y}) -> ({px}, {py}) out of {}x{}",
        image.width,
        image.height
    );
    let idx = (py * image.width + px) as usize;
    let a = alpha.as_ref().map_or(255, |mask| mask[idx]);
    [
        samples[idx * 3],
        samples[idx * 3 + 1],
        samples[idx * 3 + 2],
        a,
    ]
}

#[test]
fn svg_border_image_slice_draws_as_vector_paths() {
    // 60x60 content box + 20px top/bottom, 10px left/right border = 80x100 border box.
    // Source square.svg is 40x40 with 25% slice = 10px corners and 20px middle edges.
    let html = r#"<!DOCTYPE html>
<meta charset="utf-8">
<style>
body { margin: 0; }
div { width: 60px; height: 60px; border: 10px solid transparent; }
</style>
<body>
<div id=svg style="border-image: url(square.svg) 25%; border-width: 20px 10px"></div>
</body>"#;

    let doc = Document::parse(html);
    let load_str = |_: &str| None;
    let load_bytes = |url: &str| (url == "square.svg").then(|| SQUARE_SVG.to_vec());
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
    let pages = layout_pages(&doc, &styles, &page, &images);
    assert!(!pages.is_empty(), "document must paginate");
    rustyprint_layout::picture::register_elements(&doc, &pages, &images);
    let _ = paint_fragment(&tree, &images);
    let boxes = tree.element_boxes();

    let node = find_by_id(&doc, "svg");
    let (_, _, ElementBox::Block(block)) = boxes
        .iter()
        .find(|(n, _, _)| *n == node)
        .expect("#svg has a box")
    else {
        panic!("#svg is not a block box");
    };
    let painted = paint_fragment(block, &images);

    let images_count = painted
        .iter()
        .filter(|i| matches!(i, DisplayItem::Image { .. }))
        .count();
    assert_eq!(
        images_count, 0,
        "border-image-slice SVG should emit no raster image items"
    );

    // Extract every (tile_clip, transform) pair emitted for the eight slices.
    // `draw_slice` pushes the tile clip, then `paint_stretched_from` pushes the SVG viewport clip
    // and the slice transform.
    let slices: Vec<(Rect, [f32; 6])> = painted
        .windows(3)
        .filter_map(|triple| match triple {
            [
                DisplayItem::PushClip(tile_clip),
                DisplayItem::PushClip(_),
                DisplayItem::PushTransform(m),
            ] => Some((*tile_clip, *m)),
            _ => None,
        })
        .collect();
    // Each slice has clip rect (dest) and transform [sx, 0, 0, sy, dest.x - src.x * sx, dest.y - src.y * sy].
    // Border box is (0, 0, 80, 100); border widths: top=20, bottom=20, left=10, right=10.
    // Source 40x40 with 25% slice: corners 10x10 at 0 and 30; middle edges 20 wide/tall at 10.
    let expected_slices: &[(&str, Rect, [f32; 6])] = &[
        (
            "top-left",
            Rect::new(0.0, 0.0, 10.0, 20.0),
            [1.0, 0.0, 0.0, 2.0, 0.0, 0.0],
        ),
        (
            "top-right",
            Rect::new(70.0, 0.0, 10.0, 20.0),
            [1.0, 0.0, 0.0, 2.0, 40.0, 0.0],
        ),
        (
            "bottom-left",
            Rect::new(0.0, 80.0, 10.0, 20.0),
            [1.0, 0.0, 0.0, 2.0, 0.0, 20.0],
        ),
        (
            "bottom-right",
            Rect::new(70.0, 80.0, 10.0, 20.0),
            [1.0, 0.0, 0.0, 2.0, 40.0, 20.0],
        ),
        (
            "top-edge",
            Rect::new(10.0, 0.0, 60.0, 20.0),
            [3.0, 0.0, 0.0, 2.0, -20.0, 0.0],
        ),
        (
            "bottom-edge",
            Rect::new(10.0, 80.0, 60.0, 20.0),
            [3.0, 0.0, 0.0, 2.0, -20.0, 20.0],
        ),
        (
            "left-edge",
            Rect::new(0.0, 20.0, 10.0, 60.0),
            [1.0, 0.0, 0.0, 3.0, 0.0, -10.0],
        ),
        (
            "right-edge",
            Rect::new(70.0, 20.0, 10.0, 60.0),
            [1.0, 0.0, 0.0, 3.0, 40.0, -10.0],
        ),
    ];
    assert_eq!(
        slices.len(),
        expected_slices.len(),
        "border-image-slice SVG must emit 8 positioned slices"
    );
    for (name, exp_clip, exp_m) in expected_slices {
        let matched = slices.iter().find(|(clip, _)| {
            (clip.x - (block.rect.x + exp_clip.x)).abs() <= 0.01
                && (clip.y - (block.rect.y + exp_clip.y)).abs() <= 0.01
                && (clip.width - exp_clip.width).abs() <= 0.01
                && (clip.height - exp_clip.height).abs() <= 0.01
        });
        let Some((_, actual_m)) = matched else {
            panic!("missing {name} slice clip {exp_clip:?} in {slices:?}");
        };
        let expected_tx = block.rect.x + exp_m[4];
        let expected_ty = block.rect.y + exp_m[5];
        assert_near(actual_m[0], exp_m[0], 0.01, &format!("{name}.sx"));
        assert_near(actual_m[1], exp_m[1], 0.01, &format!("{name}.ky"));
        assert_near(actual_m[2], exp_m[2], 0.01, &format!("{name}.kx"));
        assert_near(actual_m[3], exp_m[3], 0.01, &format!("{name}.sy"));
        assert_near(actual_m[4], expected_tx, 0.01, &format!("{name}.tx"));
        assert_near(actual_m[5], expected_ty, 0.01, &format!("{name}.ty"));
    }

    // Also rasterize the painted vector display items and sample every corner, edge, and the
    // unfilled center to verify distinct source regions land in their exact border destinations.
    let mut rendered = rasterize(&painted, block.rect).expect("rasterizes border-image");
    rendered.natural = Some((block.rect.width, block.rect.height));
    for (label, x, y, expected) in [
        ("top-left", 5.0, 10.0, [0xE0, 0x20, 0x20, 255]),
        ("top-edge", 40.0, 10.0, [0xE0, 0x80, 0x20, 255]),
        ("top-right", 75.0, 10.0, [0x20, 0xA0, 0x30, 255]),
        ("left-edge", 5.0, 50.0, [0x20, 0xA0, 0xA0, 255]),
        ("center-empty", 40.0, 50.0, [0, 0, 0, 0]),
        ("right-edge", 75.0, 50.0, [0x20, 0x40, 0xD0, 255]),
        ("bottom-left", 5.0, 90.0, [0x90, 0x20, 0xC0, 255]),
        ("bottom-edge", 40.0, 90.0, [0xD0, 0x20, 0x80, 255]),
        ("bottom-right", 75.0, 90.0, [0xC0, 0xB0, 0x20, 255]),
    ] {
        assert_eq!(
            sample_rgba(&rendered, x, y),
            expected,
            "border-image slice `{label}` at ({x}, {y}) drew wrong source region"
        );
    }

    let warnings = collect_warnings(&styles, &images);
    assert!(
        warnings.is_empty(),
        "expected no stylesheet or image warnings after layout, pagination, and paint: {warnings:?}"
    );
}
