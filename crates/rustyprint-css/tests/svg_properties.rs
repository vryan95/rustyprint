//! Relocated SVG CSS tests (moved from tag-existing inline `#[cfg(test)]` modules in
//! `presentational.rs` and `properties/mod.rs` to preserve C1).

use rustyprint_css::presentational::presentational_hints;
use rustyprint_css::properties::parse_declaration;
use rustyprint_css::{StyleOptions, compute_styles};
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

    let html_only = Document::parse(
        r#"<style>
            @function --pick() {
                @supports (stroke-width: 2) { result: rgb(255, 0, 0); }
                result: rgb(0, 0, 255);
            }
            @keyframes k { from { fill: red; } to { fill: blue; } }
            @page { fill: red; }
            p {
                color: rgb(0, 0, 255);
                fill: red;
                stroke: navy;
                paint-order: stroke fill;
            }
            @supports (fill: red) { p { color: rgb(255, 0, 0); } }
            @supports (stroke: red) and (paint-order: stroke fill) { .kept { opacity: 0.5; } }
            .cond { color: if(supports(fill: red): rgb(255, 0, 0); else: rgb(0, 128, 0)); }
            .fn { color: --pick(); }
        </style>
        <p style="stroke-width: 2">text</p>
        <div class="kept"></div>
        <div class="cond"></div>
        <div class="fn"></div>"#,
    );
    let styles = compute_styles(&html_only, &opts);
    let messages: Vec<&str> = styles
        .warnings
        .iter()
        .map(|w| w.warning.message.as_str())
        .collect();
    assert!(
        messages.contains(&"unsupported property `fill`"),
        "expected unsupported property `fill` warning: {messages:?}"
    );
    assert!(
        messages.contains(&"unsupported property `stroke-width`"),
        "expected unsupported property `stroke-width` warning: {messages:?}"
    );
    assert!(
        !messages
            .iter()
            .any(|m| m.contains("stroke`") || m.contains("paint-order")),
        "existing text stroke and paint-order must remain supported: {messages:?}"
    );

    let find = |doc: &Document, tag: &str, class: Option<&str>| {
        doc.descendants(doc.root())
            .find(|&n| {
                doc.element(n).is_some_and(|e| {
                    &*e.name.local == tag && class.is_none_or(|c| e.attr("class") == Some(c))
                })
            })
            .expect("element exists")
    };
    let p = styles.get(find(&html_only, "p", None)).expect("p style");
    assert_eq!(p.color.to_rgba8(), [0, 0, 255, 255]);
    let kept = styles
        .get(find(&html_only, "div", Some("kept")))
        .expect("kept style");
    assert_eq!(kept.opacity, 0.5);
    let cond = styles
        .get(find(&html_only, "div", Some("cond")))
        .expect("cond style");
    assert_eq!(cond.color.to_rgba8(), [0, 128, 0, 255]);
    let func = styles
        .get(find(&html_only, "div", Some("fn")))
        .expect("fn style");
    assert_eq!(func.color.to_rgba8(), [0, 0, 255, 255]);

    // With an inline <svg> element in the document, SVG-only properties are recognized.
    let with_svg = Document::parse(
        r#"<style>
            p { color: rgb(0, 0, 255); fill: red; }
            @supports (fill: red) { p { color: rgb(255, 0, 0); } }
            .cond { color: if(supports(fill: red): rgb(255, 0, 0); else: rgb(0, 128, 0)); }
        </style>
        <p style="stroke-width: 2">text</p>
        <div class="cond"></div>
        <svg width="10" height="10"><rect width="10" height="10"/></svg>"#,
    );
    let styles = compute_styles(&with_svg, &opts);
    assert!(styles.warnings.is_empty(), "{:?}", styles.warnings);
    let p = styles.get(find(&with_svg, "p", None)).expect("p style");
    assert_eq!(p.color.to_rgba8(), [255, 0, 0, 255]);
    let cond = styles
        .get(find(&with_svg, "div", Some("cond")))
        .expect("cond style");
    assert_eq!(cond.color.to_rgba8(), [255, 0, 0, 255]);
}
