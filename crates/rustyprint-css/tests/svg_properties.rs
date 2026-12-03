//! Relocated SVG CSS tests (moved from tag-existing inline `#[cfg(test)]` modules in
//! `presentational.rs` and `properties/mod.rs` to preserve C1).

use rustyprint_css::presentational::presentational_hints;
use rustyprint_css::properties::parse_declaration;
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
