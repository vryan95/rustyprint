//! CSS parsing, presentational-attribute, and document-scope tests for SVG properties.

use rustyprint_css::page::PageKey;
use rustyprint_css::presentational::presentational_hints;
use rustyprint_css::properties::types::{PageSide, WritingMode};
use rustyprint_css::properties::{ComputedValues, parse_declaration};
use rustyprint_css::selector::PseudoElement;
use rustyprint_css::{StyleOptions, Styles, compute_styles};
use rustyprint_dom::Document;

#[test]
fn svg_presentation_attributes() {
    let document = Document::parse(
        "<svg width=200 height=50% viewBox='0 0 4 2' fill=red font-size=20>\
         <svg width=10><text font-size=1.5em stroke-width=2 x=4>a</text></svg></svg>",
    );
    let hints = |name: &str| {
        let node = document
            .descendants(document.root())
            .find(|&node| {
                document
                    .element(node)
                    .is_some_and(|element| &*element.name.local == name)
            })
            .expect("element exists");
        presentational_hints(&document, node)
    };
    // Numbers are user units. The outermost element's size is the size of its box.
    assert_eq!(
        hints("svg"),
        [
            ("fill", "red".to_owned()),
            ("font-size", "20px".to_owned()),
            ("width", "200px".to_owned()),
            ("height", "50%".to_owned()),
        ]
    );
    // Other attributes, such as positions, are not properties.
    assert_eq!(
        hints("text"),
        [
            ("font-size", "1.5em".to_owned()),
            ("stroke-width", "2".to_owned())
        ]
    );
}

#[test]
fn svg_painting_properties_parse() {
    for (name, value) in [
        ("fill", "none"),
        ("fill", "url(#gradient) red"),
        ("fill-opacity", "50%"),
        ("stroke-opacity", "0.5"),
        // A number is a length in user units.
        ("stroke-width", "2"),
        ("stroke-width", "0.5em"),
        ("stroke-dasharray", "none"),
        ("stroke-dasharray", "4 2, 1px"),
        ("stroke-linecap", "round"),
        ("stroke-linejoin", "bevel"),
        ("text-anchor", "middle"),
        ("shape-rendering", "crispEdges"),
    ] {
        assert!(parse_declaration(name, value).is_ok(), "{name}: {value}");
    }
    assert!(parse_declaration("stroke-width", "-1").is_err());
    assert!(parse_declaration("stroke-dasharray", "4 dashed").is_err());
    assert!(parse_declaration("text-anchor", "center").is_err());
}

#[test]
fn svg_only_properties_are_gated_on_inline_svg() {
    let no_load = |_: &str| None;
    let opts = StyleOptions {
        page_size: (400.0, 400.0),
        stylesheet: None,
        load: &no_load,
        font_metrics: None,
        load_font: None,
    };
    let find = |doc: &Document, tag: &str, class: Option<&str>| {
        doc.descendants(doc.root())
            .find(|&n| {
                doc.element(n).is_some_and(|e| {
                    &*e.name.local == tag && class.is_none_or(|c| e.attr("class") == Some(c))
                })
            })
            .unwrap_or_else(|| panic!("element {tag} ({class:?}) exists"))
    };

    let base_markup = r#"<style>
            @function --pick() {
                result: rgb(0, 0, 255);
                @supports (stroke-width: 2) { result: rgb(255, 0, 0); }
            }
            @keyframes k { from { fill: red; } to { fill: blue; } }
            @page { fill: red; }
            p { color: rgb(0, 0, 255); fill: red; stroke: navy; paint-order: stroke fill; }
            @supports (fill: red) { p { color: rgb(255, 0, 0); } }
            @supports (stroke: red) and (paint-order: stroke fill) { .kept { opacity: 0.5; } }
            .cond { color: if(supports(fill: red): rgb(255, 0, 0); else: rgb(0, 128, 0)); }
            .fn { color: --pick(); }
        </style>
        <p style="stroke-width: 2"><span>text</span></p>
        <div class="kept"></div>
        <div class="cond"></div>
        <div class="fn"></div>"#;

    // Case 1: HTML-only applicability — SVG-only properties warn and fail `@supports`, while
    // shared text `stroke` and `paint-order` remain supported.
    let html_only = Document::parse(base_markup);
    let html_styles = compute_styles(&html_only, &opts);
    let messages: Vec<&str> = html_styles
        .warnings
        .iter()
        .map(|w| w.warning.message.as_str())
        .collect();
    assert!(
        messages.contains(&"unsupported property `fill`"),
        "html-only: expected unsupported property `fill` warning: {messages:?}"
    );
    assert!(
        messages.contains(&"unsupported property `stroke-width`"),
        "html-only: expected unsupported property `stroke-width` warning: {messages:?}"
    );
    assert!(
        !messages
            .iter()
            .any(|m| m.contains("stroke`") || m.contains("paint-order")),
        "html-only: text stroke and paint-order must remain supported: {messages:?}"
    );
    assert_eq!(
        html_styles
            .get(find(&html_only, "p", None))
            .unwrap()
            .color
            .to_rgba8(),
        [0, 0, 255, 255],
        "html-only: @supports(fill: red) must be false"
    );
    assert_eq!(
        html_styles
            .get(find(&html_only, "div", Some("kept")))
            .unwrap()
            .opacity,
        0.5,
        "html-only: @supports(stroke/paint-order) must remain true"
    );
    assert_eq!(
        html_styles
            .get(find(&html_only, "div", Some("cond")))
            .unwrap()
            .color
            .to_rgba8(),
        [0, 128, 0, 255],
        "html-only: if(supports(fill: red)) must take else branch"
    );
    assert_eq!(
        html_styles
            .get(find(&html_only, "div", Some("fn")))
            .unwrap()
            .color
            .to_rgba8(),
        [0, 0, 255, 255],
        "html-only: @function @supports(stroke-width) must be false"
    );
    assert_eq!(
        html_styles
            .get(find(&html_only, "span", None))
            .unwrap()
            .get_property("fill"),
        None,
        "html-only: child must not inherit hidden SVG-only fill"
    );

    // Case 2: Document containing inline `<svg>` — SVG-only properties apply, pass `@supports`,
    // and inherit down the tree without warnings.
    let with_svg = Document::parse(&format!(
        r#"{base_markup}<svg width="10" height="10"><rect width="10" height="10"/></svg>"#
    ));
    let svg_styles = compute_styles(&with_svg, &opts);
    assert!(
        svg_styles.warnings.is_empty(),
        "with-inline-svg: {:?}",
        svg_styles.warnings
    );
    assert_eq!(
        svg_styles
            .get(find(&with_svg, "p", None))
            .unwrap()
            .color
            .to_rgba8(),
        [255, 0, 0, 255],
        "with-inline-svg: @supports(fill: red) must be true"
    );
    assert_eq!(
        svg_styles
            .get(find(&with_svg, "div", Some("cond")))
            .unwrap()
            .color
            .to_rgba8(),
        [255, 0, 0, 255],
        "with-inline-svg: if(supports(fill: red)) must take true branch"
    );
    assert_eq!(
        svg_styles
            .get(find(&with_svg, "div", Some("fn")))
            .unwrap()
            .color
            .to_rgba8(),
        [255, 0, 0, 255],
        "with-inline-svg: @function @supports(stroke-width) must be true"
    );
    assert_eq!(
        svg_styles
            .get(find(&with_svg, "span", None))
            .unwrap()
            .get_property("fill")
            .as_deref(),
        Some("rgb(255, 0, 0)"),
        "with-inline-svg: child must inherit declared SVG fill"
    );
}

#[test]
fn computed_style_get_property_respects_document_svg_scope() {
    const SVG_ONLY: &[&str] = &[
        "fill",
        "fill-opacity",
        "stroke-opacity",
        "stroke-width",
        "stroke-dasharray",
        "stroke-linecap",
        "stroke-linejoin",
        "text-anchor",
        "shape-rendering",
    ];
    const ALWAYS_RECOGNIZED: &[&str] = &["color", "stroke", "stroke-color", "paint-order"];

    let no_load = |_: &str| None;
    let opts = StyleOptions {
        page_size: (400.0, 400.0),
        stylesheet: None,
        load: &no_load,
        font_metrics: None,
        load_font: None,
    };
    let page_key = PageKey {
        name: None,
        first: true,
        side: PageSide::Right,
        blank: false,
    };

    // Standalone initial values and empty default Styles match v1.2.0 (HTML-only).
    let initial = ComputedValues::initial();
    for &name in SVG_ONLY {
        assert_eq!(initial.get_property(name), None, "initial: {name}");
    }
    for &name in ALWAYS_RECOGNIZED {
        assert!(initial.get_property(name).is_some(), "initial: {name}");
    }
    let default_page = Styles::default().page(&page_key);
    for &name in SVG_ONLY {
        assert_eq!(
            default_page.style.get_property(name),
            None,
            "default page: {name}"
        );
    }

    let doc_css = r#"<style>
        @page {
            fill: red;
            @top-left { content: "hdr"; fill: red; }
        }
        @position-try --alt { top: 10px; }
        p::before { content: "x"; fill: red; }
        p::first-line { color: green; fill: red; }
        .abs { position: absolute; position-try-fallbacks: --alt; fill: red; }
    </style>
    <p style="fill:red"><span>test</span></p>
    <div class="abs"></div>"#;

    let find = |doc: &Document, tag: &str| {
        doc.descendants(doc.root())
            .find(|&n| doc.element(n).is_some_and(|e| &*e.name.local == tag))
            .expect("element exists")
    };

    // 1. HTML-only document: every computed style surface hides the nine SVG-only longhands.
    let html_only = Document::parse(doc_css);
    let styles = compute_styles(&html_only, &opts);
    let p_node = find(&html_only, "p");
    let span_node = find(&html_only, "span");
    let abs_node = find(&html_only, "div");

    let p = styles.get(p_node).expect("p style");
    let span = styles.get(span_node).expect("span style");
    let before = styles
        .pseudo(p_node, &PseudoElement::Before)
        .expect("p::before style");
    let first_line = styles
        .pseudo(p_node, &PseudoElement::FirstLine)
        .expect("p::first-line style");
    let page = styles.page(&page_key);
    let (_, top_left) = page
        .margin_boxes
        .iter()
        .find(|(box_kind, _)| box_kind.name() == "top-left")
        .expect("@top-left style");
    let pos_try = styles
        .position_try(abs_node, "--alt")
        .expect("@position-try style");
    let inherited = ComputedValues::inherit_from(p);
    let rotated = p.in_line_axes(WritingMode::VerticalRl);
    let on_first_line = span.on_first_line(p, first_line);

    for (label, style) in [
        ("element", p.as_ref()),
        ("pseudo ::before", before.as_ref()),
        ("pseudo ::first-line", first_line.as_ref()),
        ("@page", page.style.as_ref()),
        ("@top-left", top_left.as_ref()),
        ("@position-try", pos_try.as_ref()),
        ("inherit_from", &inherited),
        ("in_line_axes", rotated.as_ref()),
        ("on_first_line", &on_first_line),
    ] {
        for &name in SVG_ONLY {
            assert_eq!(
                style.get_property(name),
                None,
                "HTML-only {label} must not expose SVG-only property `{name}`"
            );
        }
        for &name in ALWAYS_RECOGNIZED {
            assert!(
                style.get_property(name).is_some(),
                "HTML-only {label} must keep pre-existing property `{name}`"
            );
        }
    }

    // 2. Document with a hidden inline <svg>: all surfaces expose SVG-only properties.
    let with_svg = Document::parse(&format!(
        r#"{doc_css}<svg style="display:none" width="1" height="1"></svg>"#
    ));
    let styles = compute_styles(&with_svg, &opts);
    assert!(styles.warnings.is_empty(), "{:?}", styles.warnings);
    let p_node = find(&with_svg, "p");
    let span_node = find(&with_svg, "span");
    let abs_node = find(&with_svg, "div");

    let p = styles.get(p_node).expect("p style");
    let span = styles.get(span_node).expect("span style");
    let before = styles
        .pseudo(p_node, &PseudoElement::Before)
        .expect("p::before style");
    let first_line = styles
        .pseudo(p_node, &PseudoElement::FirstLine)
        .expect("p::first-line style");
    let page = styles.page(&page_key);
    let (_, top_left) = page
        .margin_boxes
        .iter()
        .find(|(box_kind, _)| box_kind.name() == "top-left")
        .expect("@top-left style");
    let pos_try = styles
        .position_try(abs_node, "--alt")
        .expect("@position-try style");
    let inherited = ComputedValues::inherit_from(p);
    let rotated = p.in_line_axes(WritingMode::VerticalRl);
    let on_first_line = span.on_first_line(p, first_line);

    for (label, style) in [
        ("element", p.as_ref()),
        ("pseudo ::before", before.as_ref()),
        ("pseudo ::first-line", first_line.as_ref()),
        ("@page", page.style.as_ref()),
        ("@top-left", top_left.as_ref()),
        ("@position-try", pos_try.as_ref()),
        ("inherit_from", &inherited),
        ("in_line_axes", rotated.as_ref()),
        ("on_first_line", &on_first_line),
    ] {
        assert_eq!(
            style.get_property("fill").as_deref(),
            Some("rgb(255, 0, 0)"),
            "With-SVG {label} should expose declared red fill"
        );
        for &name in SVG_ONLY {
            assert!(
                style.get_property(name).is_some(),
                "With-SVG {label} must expose SVG-only property `{name}`"
            );
        }
    }
}
