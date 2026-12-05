//! No silent loss (B1): what an SVG holds that is not drawn gives one warning for each class
//! of feature, naming the image, however often the feature occurs, whether the SVG is a file,
//! a `data:` URI or an inline `<svg>` element. What is not meant to be drawn gives none.
//!
//! Run with `cargo test -p rustyprint --test svg_loss`.

use rustyprint::{Output, RenderOptions, render};

/// A box drawn after the SVG, proving the rest of the page still renders.
const MARK: &str = "<div style='width:10px;height:10px;background:#123456'></div>";
const MARK_COLOR: [u8; 3] = [0x12, 0x34, 0x56];
/// A rectangle every test SVG draws, proving the rest of the SVG is drawn.
const SAFE: &str = "<rect width='10' height='10' fill='#1F4E9C'/>";
const SAFE_COLOR: [u8; 3] = [0x1F, 0x4E, 0x9C];

fn base64(bytes: &[u8]) -> String {
    const DIGITS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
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

/// Every RGB colour set for filling in the page content and the forms it draws, and the
/// colours of the pixels of every image.
fn colors(pdf: &[u8]) -> Vec<[u8; 3]> {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    let mut colors = Vec::new();
    let read = |content: &[u8], colors: &mut Vec<[u8; 3]>| {
        let Ok(content) = lopdf::content::Content::decode(content) else {
            return;
        };
        for op in content.operations {
            if op.operator == "rg" && op.operands.len() == 3 {
                let channel =
                    |i: usize| (op.operands[i].as_float().unwrap_or(-1.0) * 255.0).round() as u8;
                colors.push([channel(0), channel(1), channel(2)]);
            }
        }
    };
    for page in doc.get_pages().values() {
        read(&doc.get_page_content(*page), &mut colors);
    }
    for object in doc.objects.values() {
        let Ok(stream) = object.as_stream() else {
            continue;
        };
        let subtype = stream.dict.get(b"Subtype").and_then(|s| s.as_name()).ok();
        let content = stream
            .decompressed_content()
            .unwrap_or_else(|_| stream.content.clone());
        match subtype {
            Some(b"Form") => read(&content, &mut colors),
            Some(b"Image") => {
                let rgb = stream
                    .dict
                    .get(b"ColorSpace")
                    .and_then(|c| c.as_name())
                    .is_ok_and(|c| c == b"DeviceRGB");
                if rgb {
                    colors.extend(content.as_chunks::<3>().0.iter().copied());
                }
            }
            _ => {}
        }
    }
    colors
}

fn near(colors: &[[u8; 3]], target: [u8; 3]) -> bool {
    colors
        .iter()
        .any(|c| c.iter().zip(target).all(|(a, b)| a.abs_diff(b) <= 3))
}

/// The SVG `svg` rendered as a file in an `<img>`, as a `data:` URI in an `<img>` and as an
/// inline `<svg>` element, each followed by the marker, with how each names the image.
fn three_ways(svg: &str) -> Vec<(&'static str, String, Output)> {
    let mut options = RenderOptions::default();
    options
        .assets
        .files
        .insert("loss.svg".into(), svg.as_bytes().to_vec());
    let file = render(&format!("<img src='loss.svg'>{MARK}"), &options).expect("renders");
    let data = format!("data:image/svg+xml;base64,{}", base64(svg.as_bytes()));
    let uri = render(
        &format!("<img src='{data}'>{MARK}"),
        &RenderOptions::default(),
    )
    .expect("renders");
    let inline = render(&format!("{svg}{MARK}"), &RenderOptions::default()).expect("renders");
    vec![
        ("file", "`loss.svg`".to_owned(), file),
        ("data", "`data:image/svg+xml;base64,…`".to_owned(), uri),
        ("inline", "an `<svg>` element".to_owned(), inline),
    ]
}

fn svg(body: &str) -> String {
    format!(
        "<svg xmlns='http://www.w3.org/2000/svg' xmlns:xlink='http://www.w3.org/1999/xlink' \
         width='40' height='20'>{SAFE}{body}</svg>"
    )
}

/// Checks that `svg`, which has a feature twice, gives exactly one warning holding `class`,
/// that it names the image, and that the rest of the SVG and the page is drawn, for each way
/// in `ways`.
fn one_warning(svg: &str, class: &str, ways: &[&str]) {
    for (how, name, out) in three_ways(svg) {
        if !ways.contains(&how) {
            continue;
        }
        let found: Vec<&String> = out.warnings.iter().filter(|w| w.contains(class)).collect();
        assert_eq!(
            found.len(),
            1,
            "{how}: one `{class}` warning in {:?}",
            out.warnings
        );
        assert!(
            found[0].contains(&name),
            "{how}: {:?} does not name {name}",
            found[0]
        );
        let colors = colors(&out.pdf);
        assert!(
            near(&colors, SAFE_COLOR),
            "{how}: the rest of the SVG is not drawn"
        );
        assert!(
            near(&colors, MARK_COLOR),
            "{how}: the page after the SVG is not drawn"
        );
    }
}

/// Checks that `svg` renders with no warning at all, each way in.
fn no_warning(svg: &str) {
    for (how, _, out) in three_ways(svg) {
        assert!(out.warnings.is_empty(), "{how}: {:?}", out.warnings);
        let colors = colors(&out.pdf);
        assert!(near(&colors, SAFE_COLOR), "{how}: the SVG is not drawn");
        assert!(near(&colors, MARK_COLOR), "{how}");
    }
}

const ALL: &[&str] = &["file", "data", "inline"];

// ---------------------------------------------------------------------------
// One warning per class
// ---------------------------------------------------------------------------

const ANIMATION: &str = "animation in an SVG was ignored";
const HIDDEN: &str = "hidden unless animated";

#[test]
fn smil_animation_of_a_visible_element_gives_the_first_warning_only() {
    let body = "<rect x='12' width='8' height='8' fill='#2E8B57'>\
                  <animate attributeName='x' from='12' to='30' dur='2s'/></rect>\
                <set href='#c' attributeName='fill' to='red' begin='1s'/>\
                <circle id='c' cx='30' cy='10' r='4' fill='#2E8B57'>\
                  <animateTransform attributeName='transform' type='rotate' from='0' to='90' dur='1s'/>\
                  <animateMotion path='M0 0 L5 5' dur='1s'/></circle>";
    one_warning(&svg(body), ANIMATION, ALL);
    for (how, _, out) in three_ways(&svg(body)) {
        assert!(
            !out.warnings.iter().any(|w| w.contains(HIDDEN)),
            "{how}: {:?}",
            out.warnings
        );
        // The file's own values are drawn.
        assert!(near(&colors(&out.pdf), [0x2E, 0x8B, 0x57]), "{how}");
    }
}

#[test]
fn every_smil_animation_element_is_named_as_animation() {
    for element in [
        "<animate attributeName='x' to='5' dur='1s'/>",
        "<set attributeName='x' to='5'/>",
        "<animateTransform attributeName='transform' type='scale' to='2' dur='1s'/>",
        "<animateMotion path='M0 0 L5 5' dur='1s'/>",
        "<animateColor attributeName='fill' to='red' dur='1s'/>",
        "<discard begin='1s'/>",
    ] {
        let body = format!("<rect x='20' width='5' height='5'>{element}</rect>{element}");
        one_warning(&svg(&body), ANIMATION, ALL);
    }
}

#[test]
fn a_figure_hidden_unless_animated_gives_both_warnings() {
    for hidden in [
        "visibility='hidden'><set attributeName='visibility' to='visible' begin='1s'/>",
        "style='display:none'><set attributeName='display' to='inline' begin='1s'/>",
        "opacity='0'><animate attributeName='opacity' from='0' to='1' dur='1s' fill='freeze'/>",
    ] {
        let body = format!(
            "<g {hidden}<rect x='20' width='10' height='10' fill='#AA2222'/></g>\
             <g id='later' visibility='hidden'><rect x='30' width='5' height='5'/></g>\
             <set href='#later' attributeName='visibility' to='visible' begin='2s'/>"
        );
        let svg = svg(&body);
        one_warning(&svg, HIDDEN, ALL);
        one_warning(&svg, ANIMATION, ALL);
    }
}

#[test]
fn a_hidden_element_without_animation_gives_no_warning() {
    no_warning(&svg(
        "<g visibility='hidden'><rect x='20' width='10' height='10'/></g>\
         <rect x='30' width='5' height='5' style='display:none'/>\
         <rect x='30' width='5' height='5' opacity='0'/>",
    ));
}

#[test]
fn css_keyframes_and_animations_give_the_first_warning_only() {
    for style in [
        "@keyframes spin { from { opacity: 0 } to { opacity: 1 } }",
        ".spin { animation: spin 1s infinite }",
        "rect { transition: fill 1s }",
    ] {
        let body = format!(
            "<style>{style}</style><style>{style}</style>\
             <rect class='spin' x='20' width='10' height='10' fill='#2222AA'/>"
        );
        one_warning(&svg(&body), ANIMATION, &["file", "data"]);
        for (how, _, out) in three_ways(&svg(&body)) {
            assert!(!out.warnings.iter().any(|w| w.contains(HIDDEN)), "{how}");
        }
    }
    // An animation in a `style` attribute.
    one_warning(
        &svg(
            "<rect x='20' width='5' height='5' style='animation: spin 1s'/>\
              <rect x='30' width='5' height='5' style='animation-name: spin'/>",
        ),
        ANIMATION,
        ALL,
    );
}

#[test]
fn an_unknown_svg_element_is_named() {
    let body = "<blob/><wobble><rect x='20' width='10' height='10' fill='#AA2222'/></wobble>";
    one_warning(&svg(body), "an SVG element this engine does not draw", ALL);
}

#[test]
fn svg_fonts_are_named() {
    let body = "<defs><font id='f' horiz-adv-x='500'><font-face font-family='Shapes'/>\
                <glyph unicode='a' d='M0 0 L500 0 L250 500 Z'/><missing-glyph d='M0 0'/></font>\
                <font-face font-family='Other'><font-face-src><font-face-name name='x'/>\
                </font-face-src></font-face></defs>\
                <text x='20' y='15' font-family='Shapes'>a</text>";
    one_warning(&svg(body), "SVG font", ALL);
}

#[test]
fn font_face_rules_in_the_svg_are_named() {
    let body = "<style>@font-face { font-family: A; src: url(data:font/ttf;base64,AAAA) }</style>\
                <style>@font-face { font-family: B; src: local(B) }</style>\
                <text x='20' y='15' font-family='A'>x</text>";
    one_warning(
        &svg(body),
        "`@font-face` rule in an SVG was ignored",
        &["file", "data"],
    );
}

#[test]
fn references_that_lead_nowhere_are_named() {
    let body = "<rect x='20' width='5' height='5' fill='url(#none-such)'/>\
                <rect x='25' width='5' height='5' stroke='url(#none-such-either)'/>\
                <use href='#missing'/><use xlink:href='#missing-too'/>\
                <rect x='30' width='5' height='5' clip-path='url(#nothing)'/>\
                <rect x='30' width='5' height='5' mask='url(#nothing)'/>\
                <rect x='30' width='5' height='5' filter='url(#nothing)'/>\
                <path d='M30 15 L35 15' stroke='black' marker-end='url(#nothing)'/>\
                <rect x='35' width='5' height='5' fill='url(#safe)'/>";
    one_warning(&svg(body), "a reference in an SVG leads nowhere", ALL);
    // Each kind alone is enough.
    for each in [
        "<rect x='20' width='5' height='5' fill='url(#none-such)'/>",
        "<rect x='20' width='5' height='5' style='stroke: url(#none-such)'/>",
        "<use href='#missing'/>",
        "<rect x='30' width='5' height='5' clip-path='url(#nothing)'/>",
        "<rect x='30' width='5' height='5' mask='url(#nothing)'/>",
        "<rect x='30' width='5' height='5' filter='url(#nothing)'/>",
        "<path d='M30 15 L35 15' stroke='black' marker-start='url(#nothing)'/>",
        "<text><textPath href='#nothing'>x</textPath></text>",
        // A paint server named where a clip path is wanted.
        "<linearGradient id='g'/><rect x='30' width='5' height='5' clip-path='url(#g)'/>",
    ] {
        one_warning(&svg(each), "a reference in an SVG leads nowhere", ALL);
    }
}

#[test]
fn references_the_svg_library_cannot_read_are_named() {
    let filter = "<filter id='f'><feOffset dx='1'/></filter>";
    for each in [
        format!("{filter}<rect x='20' width='5' height='5' filter=\"url('#f')\"/>"),
        format!(
            "{filter}<rect x='20' width='5' height='5' filter='url(#f) /* soft */ blur(1px)'/>"
        ),
        "<linearGradient id='p'><stop stop-color='red'/></linearGradient>\
         <rect x='20' width='5' height='5' fill='url(#p) bogus'/>"
            .to_owned(),
        "<rect id='r' x='20' width='5' height='5'/>\
         <use xmlns:svg='http://www.w3.org/2000/svg' svg:href='#r' x='5'/>"
            .to_owned(),
    ] {
        one_warning(
            &svg(&each),
            "a reference in an SVG leads nowhere",
            &["file", "data"],
        );
    }
}

#[test]
fn values_the_svg_library_cannot_read_are_named() {
    for each in [
        "<rect x='20' width='10vw' height='5' fill='#AA2222'/><circle cx='30' cy='5' r='1rem'/>",
        "<rect x='20' width='5' height='5' fill='oklch(0.6 0.2 30)'/>\
         <rect x='30' width='5' height='5' fill='none' stroke='lab(50% 40 30)'/>",
        "<rect x='20' width='5' height='5' filter='blur(1px) bogus(2)'/>",
    ] {
        one_warning(
            &svg(each),
            "a value in an SVG could not be read",
            &["file", "data"],
        );
    }
}

#[test]
fn filter_inputs_that_are_not_drawn_are_named() {
    let body = "<filter id='f'><feOffset in='BackgroundImage' dx='1'/>\
                <feBlend in='SourceGraphic' in2='FillPaint'/></filter>\
                <rect x='20' width='10' height='10' fill='#AA2222' filter='url(#f)'/>\
                <filter id='g'><feFlood flood-color='red'/><feComposite in2='StrokePaint'/></filter>\
                <rect x='30' width='5' height='5' filter='url(#g)'/>";
    one_warning(
        &svg(body),
        "filter in an SVG takes an input that is not drawn",
        ALL,
    );
}

#[test]
fn embedded_images_in_a_format_that_is_not_drawn_are_named() {
    let mut bmp = Vec::new();
    image::RgbImage::from_pixel(2, 2, image::Rgb([200, 30, 30]))
        .write_to(&mut std::io::Cursor::new(&mut bmp), image::ImageFormat::Bmp)
        .expect("BMP encodes");
    let href = format!("data:image/bmp;base64,{}", base64(&bmp));
    let body = format!(
        "<image x='20' width='5' height='5' href='{href}'/>\
         <image x='30' width='5' height='5' href='{href}'/>"
    );
    one_warning(
        &svg(&body),
        "an image in an SVG is in a format that is not drawn",
        ALL,
    );
}

// ---------------------------------------------------------------------------
// What gives no warning
// ---------------------------------------------------------------------------

#[test]
fn typical_editor_output_gives_no_warning() {
    let svg = "<?xml version='1.0' encoding='UTF-8' standalone='no'?>\
        <svg xmlns='http://www.w3.org/2000/svg' xmlns:xlink='http://www.w3.org/1999/xlink' \
             xmlns:dc='http://purl.org/dc/elements/1.1/' \
             xmlns:rdf='http://www.w3.org/1999/02/22-rdf-syntax-ns#' \
             xmlns:ed='http://example.invalid/editor' \
             width='40' height='20' version='1.1' id='svg1' ed:version='1.0' ed:docname='drawing.svg'>\
          <title id='title1'>A drawing</title>\
          <desc>Made in an editor</desc>\
          <metadata><rdf:RDF><rdf:Description><dc:title>A drawing</dc:title></rdf:Description></rdf:RDF></metadata>\
          <ed:namedview id='view1' ed:zoom='2' ed:current-layer='layer1'><ed:grid/></ed:namedview>\
          <defs id='defs1'>\
            <linearGradient id='unused'><stop offset='0' stop-color='red'/></linearGradient>\
            <clipPath id='unused-clip'><rect width='1' height='1'/></clipPath>\
            <pattern id='unused-pattern' width='2' height='2'><rect width='1' height='1' fill='url(#none-such)'/></pattern>\
            <ed:path-effect id='effect1' ed:type='spiro'/>\
          </defs>\
          <g ed:label='Layer 1' ed:groupmode='layer' id='layer1' role='group' aria-label='layer'>\
            <rect width='10' height='10' fill='#1F4E9C' id='rect1' ed:rx='0' data-name='box' tabindex='0' class='box'/>\
            <a href='#rect1'><rect x='12' width='5' height='5' fill='#1F4E9C'/></a>\
          </g>\
        </svg>";
    no_warning(svg);
}

#[test]
fn hidden_content_and_non_rendering_attributes_give_no_warning() {
    no_warning(&svg(
        "<g display='none'><blob/><rect fill='url(#none-such)'/></g>\
         <rect visibility='hidden' x='20' width='5' height='5'/>\
         <rect role='img' aria-hidden='true' tabindex='-1' data-x='1' x='30' width='5' height='5'/>\
         <switch><rect x='20' width='5' height='5'/><circle requiredExtensions='x' r='2'/></switch>",
    ));
    // What is itself not drawn, by `display`, `visibility` or a zero `opacity`, gives none,
    // whatever it holds.
    no_warning(&svg(
        "<rect display='none' x='20' width='5' height='5' fill='url(#none-such)'/>\
         <rect style='display:none' x='20' width='10vw' height='5'/>\
         <rect visibility='hidden' x='20' width='5' height='5' stroke='url(#none-such)'/>\
         <blob display='none'/>\
         <g opacity='0'><blob/><rect x='20' width='5' height='5' fill='url(#none-such)'/></g>",
    ));
}

#[test]
fn geometry_in_css_that_the_svg_library_does_not_read_is_named() {
    // The SVG library takes geometry from attributes only; CSS gives it in browsers.
    for each in [
        "<rect x='20' height='5' style='width:5px' fill='#AA2222'/>\
         <circle cx='30' cy='5' style='r:2px'/>",
        "<style>.w { width: 8px }</style><rect class='w' x='20' width='4' height='5'/>",
    ] {
        one_warning(
            &svg(each),
            "a value in an SVG could not be read",
            &["file", "data"],
        );
    }
    // The same value in CSS as in the attribute changes nothing.
    no_warning(&svg(
        "<rect x='20' width='5' height='5px' style='width:5px; height: 5px'/>\
         <style>.w { width: 4px }</style><rect class='w' x='30' width='4' height='5'/>",
    ));
}

#[test]
fn scripts_and_handlers_still_warn_as_before() {
    for (how, _, out) in three_ways(&svg(
        "<script>alert(1)</script><script>alert(2)</script><rect x='20' width='5' height='5' onclick='x()'/>",
    )) {
        assert_eq!(
            out.warnings
                .iter()
                .filter(|w| w.contains("`<script>` element"))
                .count(),
            1,
            "{how}: {:?}",
            out.warnings
        );
        assert!(out.warnings.iter().any(|w| w.contains("onclick")), "{how}");
    }
}

// ---------------------------------------------------------------------------
// Never painted
// ---------------------------------------------------------------------------

#[test]
fn an_svg_never_painted_gives_no_feature_warning_and_one_painted_does() {
    let lossy = svg("<blob/>");
    for shapes in [true, false] {
        // A filter makes it be drawn to pixels.
        let lossy = if shapes {
            lossy.clone()
        } else {
            lossy.replace(
                "<blob/>",
                "<blob/><filter id='f'><feGaussianBlur stdDeviation='1'/></filter>\
                 <rect x='20' width='5' height='5' filter='url(#f)'/>",
            )
        };
        let mut options = RenderOptions::default();
        options
            .assets
            .files
            .insert("loss.svg".into(), lossy.as_bytes().to_vec());
        for (html, painted) in [
            (
                format!("<div style='visibility:hidden'><img src='loss.svg'></div>{MARK}"),
                false,
            ),
            (
                format!("<div style='visibility:hidden'>{lossy}</div>{MARK}"),
                false,
            ),
            (format!("<img src='loss.svg'>{MARK}"), true),
            (format!("{lossy}{MARK}"), true),
        ] {
            let out = render(&html, &options).expect("renders");
            let warned = out
                .warnings
                .iter()
                .any(|w| w.contains("an SVG element this engine does not draw"));
            assert_eq!(
                warned, painted,
                "shapes {shapes}, {html}: {:?}",
                out.warnings
            );
        }
    }
}

// ---------------------------------------------------------------------------
// What is drawn: definitions reached from what is drawn, in the context that draws them
// ---------------------------------------------------------------------------

const BROKEN: &str = "a reference in an SVG leads nowhere";
const UNREADABLE: &str = "a value in an SVG could not be read";

#[test]
fn definitions_reached_only_from_what_is_not_drawn_give_no_warning() {
    let chip =
        "<symbol id='chip'><rect x='20' width='5' height='5' fill='url(#missing)'/></symbol>";
    // Used only from a group that is not drawn.
    no_warning(&svg(&format!(
        "<defs>{chip}</defs><g display='none'><use href='#chip'/></g>"
    )));
    // Used only from another definition that nothing uses.
    no_warning(&svg(&format!(
        "<defs>{chip}<symbol id='unused'><use href='#chip'/></symbol></defs>"
    )));
    // Painted only by a shape that is not drawn.
    no_warning(&svg(
        "<defs><pattern id='p' width='2' height='2'><rect width='1' height='1' fill='url(#missing)'/></pattern></defs>\
         <rect display='none' x='20' width='5' height='5' fill='url(#p)'/>",
    ));
    // The same definitions reached from what is drawn are checked, through every step.
    one_warning(
        &svg(&format!(
            "<defs>{chip}<symbol id='used'><use href='#chip'/></symbol></defs><use href='#used'/>"
        )),
        BROKEN,
        ALL,
    );
    one_warning(
        &svg(
            "<defs><pattern id='p' width='2' height='2'><rect width='1' height='1' fill='url(#missing)'/></pattern></defs>\
             <rect x='20' width='5' height='5' fill='url(#p)'/>",
        ),
        BROKEN,
        ALL,
    );
}

#[test]
fn what_a_drawn_use_instantiates_is_checked_as_the_use_draws_it() {
    // A definition under a hidden ancestor, drawn by a visible `<use>`, which it inherits
    // from: drawn, so its unreadable paint is named.
    let badge = "<g id='badge'><rect x='20' width='5' height='5' fill='color(srgb 0 0 1)'/></g>";
    one_warning(
        &svg(&format!(
            "<defs visibility='hidden'>{badge}</defs><use href='#badge'/>"
        )),
        UNREADABLE,
        &["file", "data"],
    );
    one_warning(
        &svg(&format!(
            "<g visibility='hidden'>{badge}</g><use visibility='visible' href='#badge'/>"
        )),
        UNREADABLE,
        &["file", "data"],
    );
    // The same definition drawn by a hidden `<use>` is not drawn.
    no_warning(&svg(&format!(
        "<defs>{badge}</defs><use visibility='hidden' href='#badge'/>"
    )));
}

#[test]
fn an_explicit_inherit_is_judged_by_the_value_it_inherits() {
    one_warning(
        &svg("<g fill='color(srgb 0 0 1)'><rect x='20' width='5' height='5' fill='inherit'/></g>"),
        UNREADABLE,
        &["file", "data"],
    );
    one_warning(
        &svg(
            "<g stroke='url(#missing)'><g stroke='inherit'><rect x='20' width='5' height='5' style='stroke: inherit'/></g></g>",
        ),
        BROKEN,
        ALL,
    );
    // Inheriting a value that is read gives none.
    no_warning(&svg(
        "<g fill='#2E8B57'><rect x='20' width='5' height='5' fill='inherit'/></g>",
    ));
}

#[test]
fn the_branch_of_a_switch_the_svg_library_takes_is_checked() {
    // The first child whose tests pass is drawn: the SVG library's language list is `en`.
    let blue = "fill='color(srgb 0 0 1)'";
    for body in [
        format!(
            "<switch><g systemLanguage='en'><rect x='20' width='5' height='5' {blue}/></g>\
             <rect x='20' width='5' height='5' fill='#2E8B57'/></switch>"
        ),
        format!(
            "<switch><g systemLanguage='fr, en-GB'><rect x='20' width='5' height='5' {blue}/></g>\
             <rect x='20' width='5' height='5' fill='#2E8B57'/></switch>"
        ),
        // A required extension is never supported, so the next child is drawn.
        format!(
            "<switch><g requiredExtensions='urn:unavailable'><rect x='20' width='5' height='5' fill='#2E8B57'/></g>\
             <rect x='20' width='5' height='5' {blue}/></switch>"
        ),
        format!(
            "<switch><g systemLanguage='de'><rect x='20' width='5' height='5' fill='#2E8B57'/></g>\
             <g requiredFeatures='http://www.w3.org/TR/SVG11/feature#Shape'><rect x='20' width='5' height='5' {blue}/></g></switch>"
        ),
    ] {
        one_warning(&svg(&body), UNREADABLE, &["file", "data"]);
    }
    // What is in a child it does not take is not drawn.
    for body in [
        format!(
            "<switch><g systemLanguage='en'><rect x='20' width='5' height='5' fill='#2E8B57'/></g>\
             <rect x='20' width='5' height='5' {blue}/></switch>"
        ),
        format!(
            "<switch><g requiredExtensions='urn:unavailable'><rect x='20' width='5' height='5' {blue}/></g>\
             <rect x='20' width='5' height='5' fill='#2E8B57'/></switch>"
        ),
        format!(
            "<switch><g systemLanguage='fr'><rect x='20' width='5' height='5' {blue}/></g>\
             <rect x='20' width='5' height='5' fill='#2E8B57'/></switch>"
        ),
    ] {
        no_warning(&svg(&body));
    }
}

#[test]
fn geometry_restated_in_css_in_another_absolute_unit_gives_no_warning() {
    // 12pt is 16px, 1in is 96px, as the SVG library converts them. Inline, the host's own
    // CSS reads the `style` attribute, and warns of `x`, `y` and `r` as it did before.
    let restated = svg(
        "<rect x='20' y='0' width='12pt' height='15' style='x:20px; y:0px; width:16px; height:15px'/>\
         <rect x='0.25in' width='5' height='0.5in' style='x:24px; height:48px'/>\
         <circle cx='30' cy='5' r='2.54cm' style='r:96px'/>",
    );
    for (how, _, out) in three_ways(&restated) {
        if how != "inline" {
            assert!(out.warnings.is_empty(), "{how}: {:?}", out.warnings);
        }
    }
    // A different length is still named.
    one_warning(
        &svg("<rect x='20' width='12pt' height='5' style='width:17px'/>"),
        UNREADABLE,
        &["file", "data"],
    );
}

#[test]
fn hidden_unless_animated_reads_inherited_visibility_and_percentage_opacity() {
    let both = |body: &str, ways: &[&str]| {
        for (how, _, out) in three_ways(&svg(body)) {
            if !ways.contains(&how) {
                continue;
            }
            for class in [ANIMATION, HIDDEN] {
                assert_eq!(
                    out.warnings.iter().filter(|w| w.contains(class)).count(),
                    1,
                    "{how}: {class} in {:?}",
                    out.warnings
                );
            }
        }
    };
    // Hidden by a group it inherits from.
    both(
        "<g visibility='hidden'><rect x='20' width='5' height='5'>\
         <set attributeName='visibility' to='visible' begin='1s'/></rect></g>",
        ALL,
    );
    // An opacity of 0%, which the SVG library reads as 0.
    both(
        "<rect opacity='0%' x='20' width='5' height='5'>\
         <set attributeName='opacity' to='1' begin='1s'/></rect>",
        ALL,
    );
    // Visible: the first warning only.
    for (how, _, out) in three_ways(&svg(
        "<rect x='20' width='5' height='5'><set attributeName='visibility' to='visible' begin='1s'/></rect>",
    )) {
        assert!(out.warnings.iter().any(|w| w.contains(ANIMATION)), "{how}");
        assert!(
            !out.warnings.iter().any(|w| w.contains(HIDDEN)),
            "{how}: {:?}",
            out.warnings
        );
    }
}

#[test]
fn a_group_of_zero_percent_opacity_is_not_drawn() {
    no_warning(&svg(
        "<g opacity='0%'><rect x='20' width='5' height='5' fill='url(#missing)'/></g>",
    ));
}

/// The names of the fonts a PDF embeds, sorted.
fn font_names(pdf: &[u8]) -> Vec<String> {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    let mut names: Vec<String> = doc
        .objects
        .values()
        .filter_map(|object| object.as_dict().ok())
        .filter_map(|dict| dict.get(b"FontName").ok()?.as_name().ok())
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .collect();
    names.sort();
    names.dedup();
    names
}

#[test]
fn rebeccapurple_is_rewritten_only_where_it_is_a_colour() {
    // As a font family name, it is a family like any other the engine does not have.
    for (written, unknown) in [
        (
            "<style>.t { font-family: rebeccapurple, monospace }</style>\
             <text class='t' x='12' y='14' font-size='12'>SVG</text>",
            "<style>.t { font-family: nosuchfamily, monospace }</style>\
             <text class='t' x='12' y='14' font-size='12'>SVG</text>",
        ),
        (
            "<text style='font-family: rebeccapurple, monospace; fill: rebeccapurple' x='12' y='14' font-size='12'>SVG</text>",
            "<text style='font-family: nosuchfamily, monospace; fill: #663399' x='12' y='14' font-size='12'>SVG</text>",
        ),
    ] {
        let mut options = RenderOptions::default();
        options
            .assets
            .files
            .insert("a.svg".into(), svg(written).into_bytes());
        options
            .assets
            .files
            .insert("b.svg".into(), svg(unknown).into_bytes());
        let a = render("<img src='a.svg'>", &options).expect("renders");
        let b = render("<img src='b.svg'>", &options).expect("renders");
        assert!(a.warnings.is_empty(), "{:?}", a.warnings);
        assert_eq!(font_names(&a.pdf), font_names(&b.pdf), "{written}");
        assert_eq!(colors(&a.pdf), colors(&b.pdf), "{written}");
    }
}

const PIXEL: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNg+P8fAAMBAf+2EqLVAAAAAElFTkSuQmCC";

#[test]
fn embedded_images_whose_data_uri_cannot_be_decoded_are_named() {
    let bad = PIXEL.replace("Tk", "Tk%25!");
    let image = |payload: &str| {
        format!("<image x='20' width='5' height='5' href='data:image/png;base64,{payload}'/>")
    };
    let fe_image = |payload: &str| {
        format!(
            "<filter id='f' x='0' y='0' width='1' height='1' primitiveUnits='objectBoundingBox'>\
             <feImage x='0' y='0' width='1' height='1' href='data:image/png;base64,{payload}'/></filter>\
             <rect x='30' width='5' height='5' fill='#AA2222' filter='url(#f)'/>"
        )
    };
    const UNDECODED: &str = "could not decode an image in an SVG";
    for body in [format!("{}{}", image(&bad), image(&bad)), fe_image(&bad)] {
        for (how, _, out) in three_ways(&svg(&body)) {
            assert_eq!(
                out.warnings
                    .iter()
                    .filter(|w| w.contains(UNDECODED))
                    .count(),
                1,
                "{how}: {:?}",
                out.warnings
            );
            assert!(near(&colors(&out.pdf), SAFE_COLOR), "{how}");
            assert!(near(&colors(&out.pdf), MARK_COLOR), "{how}");
        }
    }
    // The same images decoded, and an undecodable one that is not drawn, give none.
    no_warning(&svg(&format!("{}{}", image(PIXEL), fe_image(PIXEL))));
    no_warning(&svg(&format!(
        "<g display='none'>{}</g><defs>{}</defs>",
        image(&bad),
        fe_image(&bad).replace("<rect", "<rect display='none'")
    )));
}

#[test]
fn one_svg_at_two_urls_is_named_by_the_url_that_is_painted() {
    const UNKNOWN: &str = "an SVG element this engine does not draw";
    // Drawn as shapes, and drawn to pixels (a filter makes it so).
    for lossy in [
        svg("<blob/>"),
        svg(
            "<blob/><filter id='f'><feGaussianBlur stdDeviation='1'/></filter>\
             <rect x='20' width='5' height='5' filter='url(#f)'/>",
        ),
    ] {
        let mut options = RenderOptions::default();
        for name in ["first.svg", "second.svg"] {
            options
                .assets
                .files
                .insert(name.into(), lossy.as_bytes().to_vec());
        }
        let named = |html: String| {
            let out = render(&html, &options).expect("renders");
            let found: Vec<String> = out
                .warnings
                .iter()
                .filter(|w| w.contains(UNKNOWN))
                .cloned()
                .collect();
            assert_eq!(found.len(), 1, "{html}: {:?}", out.warnings);
            found.concat()
        };
        // The first is hidden: the warning names the second, which is painted.
        let found = named(format!(
            "<img style='visibility:hidden' src='first.svg'><img src='second.svg'>{MARK}"
        ));
        assert!(found.contains("`second.svg`"), "{found}");
        // Both painted: the first painted is named, once.
        let found = named(format!("<img src='first.svg'><img src='second.svg'>{MARK}"));
        assert!(found.contains("`first.svg`"), "{found}");
    }
}

const STYLE_RULE: &str = "a style rule in an SVG was not applied";

#[test]
fn style_rules_in_at_rules_that_apply_in_print_are_named() {
    let status = "<rect class='s' x='20' width='5' height='5' fill='#AA2222'/>";
    // For file and data: SVGs, `usvg` skips every at-rule. Inline `<svg>` evaluates these
    // through the host CSS cascade, so carried properties apply without warning.
    for sheet in [
        "@media print { .s { fill: blue } } @media all { .s { stroke: blue } }",
        "@supports (fill: blue) { .s { fill: blue } }",
        "@media (min-width: 1px) { .s { fill: blue } }",
        "@layer base { .s { fill: blue } }",
    ] {
        one_warning(
            &svg(&format!("<style>{sheet}</style>{status}")),
            STYLE_RULE,
            &["file", "data"],
        );
    }
    // A condition the engine cannot evaluate may still hold, including inline.
    one_warning(
        &svg(&format!(
            "<style>@supports (unknown-test) {{ .s {{ fill: blue }} }}</style>{status}"
        )),
        STYLE_RULE,
        ALL,
    );
    // Never in a static print rendering, or with no effect on one.
    no_warning(&svg(&format!(
        "<style>\
         @media screen {{ .s {{ fill: blue }} }}\
         @media (prefers-color-scheme: dark) {{ .s {{ fill: blue }} }}\
         @media (hover: hover) {{ .s {{ fill: blue }} }}\
         @media not print {{ .s {{ fill: blue }} }}\
         @supports (fill: no-such-colour) {{ .s {{ fill: blue }} }}\
         @supports not (fill: blue) {{ .s {{ fill: blue }} }}\
         @supports selector(:no-such-class) {{ .s {{ fill: blue }} }}\
         @media print {{ .s:hover, .s:focus {{ fill: blue }} .s:visited {{ fill: blue }} }}\
         @media print {{ .s {{ cursor: pointer; pointer-events: none }} }}\
         </style>{status}"
    )));
}

#[test]
fn style_rules_whose_selector_the_svg_library_cannot_read_are_named() {
    let status = "<g><rect class='s' data-k='ab' x='20' width='5' height='5' fill='#AA2222'/></g>";
    for sheet in [
        "rect.s:not(.x) { fill: blue }",
        "[data-k^=\"a\"] { fill: blue }",
        "g ~ .s, rect ~ .s { stroke: blue }",
        ".s:nth-child(1) { fill: blue }",
        // A selector after one it cannot read is skipped with it.
        "#none, .s:is(rect), .s { fill: blue }",
        // A rule restating a value already in force was still not applied.
        ".s:not(.x) { fill: #AA2222 }",
    ] {
        // File and data: SVGs use `simplecss`, which skips these selectors; inline `<svg>`
        // evaluates them through the host CSS cascade.
        one_warning(
            &svg(&format!("<style>{sheet}</style>{status}")),
            STYLE_RULE,
            &["file", "data"],
        );
    }
    // Selectors it reads, a state no static rendering has, properties with no effect on a
    // drawing, and selectors no CSS reads give none.
    no_warning(&svg(&format!(
        "<style>\
         rect.s {{ stroke: none }} #nothing {{ fill: blue }} g > .s {{ stroke: none }}\
         g + .s {{ fill: blue }} [class~=\"s\"] {{ stroke: none }} [data-k=\"ab\"] {{ stroke: none }}\
         .s:first-child {{ stroke: none }} .s:hover {{ fill: blue }}\
         .s:focus-visible {{ fill: blue }} .s:target, .s:active:focus-within {{ fill: blue }}\
         .s:not(.x) {{ cursor: pointer; pointer-events: none }}\
         .s::-x-vendor {{ fill: blue }} rect:no-such-class {{ fill: blue }}\
         </style>{status}"
    )));
}

#[test]
fn style_rules_whose_selector_the_svg_library_reads_but_never_matches_are_named() {
    let status = "<g xml:lang='fr'><a href='#x'><rect class='s' x='20' width='5' height='5' \
                  fill='#AA2222'/></a></g>";
    for sheet in [
        ".s:lang(en) { fill: blue }",
        "g:lang(fr) .s { fill: blue }",
        "a:link .s { fill: blue }",
        // Lost in a list, whether before or after a selector that applies.
        ".s:lang(fr), rect.s { stroke: blue }",
        "rect.s, .s:lang(fr) { stroke: blue }",
    ] {
        // File and data: SVGs never match `:lang()` or `:link`; inline `<svg>` evaluates them
        // in the host CSS cascade.
        one_warning(
            &svg(&format!("<style>{sheet}</style>{status}")),
            STYLE_RULE,
            &["file", "data"],
        );
    }
    // With a state no static rendering has, or no effect on a drawing, they give none. A
    // selector the library reads but never matches leaves the rest of its list read, unlike
    // one it cannot read.
    no_warning(&svg(&format!(
        "<style>\
         .s:lang(fr):hover {{ fill: blue }} a:link:focus .s {{ fill: blue }}\
         .s:lang(fr) {{ cursor: pointer }}\
         .s:lang(fr):hover, rect.s {{ stroke: none }}\
         </style>{status}"
    )));
}

#[test]
fn style_rules_in_print_media_queries_on_a_size_are_named() {
    let status = "<rect class='s' x='20' width='5' height='5' fill='#AA2222'/>";
    // Whether a query on a size holds cannot be told here, at whatever size it is.
    for query in [
        "print and (min-width: 100px) and (max-width: 200px)",
        "(100px &lt;= width &lt;= 200px)",
        "(orientation: landscape)",
        "all and (max-aspect-ratio: 1/1) and (min-height: 300px)",
        "not all and (min-resolution: 2dppx)",
    ] {
        // For file and data: SVGs, size media queries are skipped; inline `<svg>` evaluates
        // them against the page viewport in the host CSS cascade.
        one_warning(
            &svg(&format!(
                "<style>@media {query} {{ .s {{ fill: blue }} }}</style>{status}"
            )),
            STYLE_RULE,
            &["file", "data"],
        );
    }
    // Queries a media type or a feature fixed for print output excludes give none.
    no_warning(&svg(&format!(
        "<style>\
         @media screen and (min-width: 100px) and (max-width: 200px) {{ .s {{ fill: blue }} }}\
         @media (hover: hover) and (min-width: 100px) {{ .s {{ fill: blue }} }}\
         @media (prefers-color-scheme: dark) and (max-width: 600px) {{ .s {{ fill: blue }} }}\
         @media print and (pointer: fine) and (orientation: portrait) {{ .s {{ fill: blue }} }}\
         </style>{status}"
    )));
}

#[test]
fn style_rules_nested_in_a_style_rule_are_named() {
    let status = "<g><rect class='s' x='20' width='5' height='5' fill='#AA2222'/></g>";
    for sheet in [
        "g { & > .s { fill: blue } }",
        "g { .s { fill: blue } }",
        "g { @media print { & > .s { fill: blue } } }",
        "g { @media print { fill: blue } }",
        "g { stroke: none; @supports (fill: blue) { & .s { fill: blue } } }",
    ] {
        // File and data: SVGs skip nested rules; inline `<svg>` evaluates them in the host
        // CSS cascade.
        one_warning(
            &svg(&format!("<style><![CDATA[{sheet}]]></style>{status}")),
            STYLE_RULE,
            &["file", "data"],
        );
    }
    // Nested rules that cannot apply to a static print rendering, or have no effect on one,
    // give none.
    no_warning(&svg(&format!(
        "<style><![CDATA[\
         g {{ @media screen {{ & > .s {{ fill: blue }} }} }}\
         g:hover {{ & > .s {{ fill: blue }} }}\
         g {{ & > .s:hover {{ fill: blue }} }}\
         g {{ & .s {{ cursor: pointer }} }}\
         g {{ @media (prefers-color-scheme: dark) {{ fill: blue }} }}\
         ]]></style>{status}"
    )));
}

#[test]
fn an_embedded_image_whose_data_uri_cannot_be_decoded_names_the_svg() {
    let bad = PIXEL.replace("Tk", "Tk%25!");
    let image = format!("<image x='20' width='5' height='5' href='data:image/png;base64,{bad}'/>");
    let fe_image = format!(
        "<filter id='f' x='0' y='0' width='1' height='1' primitiveUnits='objectBoundingBox'>\
         <feImage x='0' y='0' width='1' height='1' href='data:image/png;base64,{bad}'/></filter>\
         <rect x='30' width='5' height='5' fill='#AA2222' filter='url(#f)'/>"
    );
    const UNDECODED: &str =
        "could not decode an image in an SVG: its `data:` URI could not be decoded (in ";
    for body in [format!("{image}{image}"), fe_image] {
        one_warning(&svg(&body), UNDECODED, ALL);
    }
}

#[test]
fn a_style_sheet_whose_media_excludes_print_is_not_applied() {
    const GREEN: [u8; 3] = [0x2E, 0x8B, 0x57];
    const RED: [u8; 3] = [0xAA, 0x22, 0x22];
    let body = |media: &str| {
        svg(&format!(
            "<style{media}>.s {{ fill: #2E8B57 }}</style>\
             <rect class='s' x='20' width='5' height='5' fill='#AA2222'/>"
        ))
    };
    for (media, applied) in [
        (" media='screen'", false),
        (" media='not print'", false),
        (" media='(prefers-color-scheme: dark)'", false),
        (" media='print'", true),
        (" media='screen, print'", true),
        (" media=''", true),
        ("", true),
    ] {
        for (how, _, out) in three_ways(&body(media)) {
            assert!(out.warnings.is_empty(), "{media} {how}: {:?}", out.warnings);
            let colors = colors(&out.pdf);
            assert_eq!(near(&colors, GREEN), applied, "{media} {how}");
            assert_eq!(near(&colors, RED), !applied, "{media} {how}");
        }
    }
    // Whether a media attribute on a size holds cannot be told: the sheet is applied, as the
    // SVG library applies it, with a warning.
    let sized = body(" media='print and (min-width: 1px)'");
    one_warning(&sized, STYLE_RULE, &["file", "data"]);
    for (how, _, out) in three_ways(&sized) {
        if how != "inline" {
            assert!(near(&colors(&out.pdf), GREEN), "{how}");
        }
    }
}

#[test]
fn print_media_queries_on_a_value_the_engine_cannot_read_are_named() {
    const GREEN: [u8; 3] = [0x2E, 0x8B, 0x57];
    let status = "<rect class='s' x='20' width='5' height='5' fill='#AA2222'/>";
    // A size feature whose value the engine's media reader cannot read: whether the query
    // holds cannot be told, as for any query on a size.
    let query = "print and (min-width: calc(4rem + 8px))";
    one_warning(
        &svg(&format!(
            "<style>@media {query} {{ .s {{ fill: #2E8B57 }} }}</style>{status}"
        )),
        STYLE_RULE,
        ALL,
    );
    // As a `media` attribute, the sheet is applied, as the SVG library applies it, with a
    // warning.
    let sheet = svg(&format!(
        "<style media='{query}'>.s {{ fill: #2E8B57 }}</style>{status}"
    ));
    one_warning(&sheet, STYLE_RULE, &["file", "data"]);
    for (how, _, out) in three_ways(&sheet) {
        if how != "inline" {
            assert!(near(&colors(&out.pdf), GREEN), "{how}");
        }
    }
    // A media type print output excludes still decides the query, whatever else it holds.
    let screen = "screen and (min-width: calc(4rem + 8px))";
    no_warning(&svg(&format!(
        "<style>@media {screen} {{ .s {{ fill: #2E8B57 }} }}</style>{status}"
    )));
    no_warning(&svg(&format!(
        "<style media='{screen}'>.s {{ fill: #2E8B57 }}</style>{status}"
    )));
}

#[test]
fn print_media_queries_on_an_unevaluable_feature_are_named() {
    const BLUE: [u8; 3] = [0x00, 0x00, 0xFF];
    const RED: [u8; 3] = [0xAA, 0x22, 0x22];
    let status = "<rect class='s' x='20' width='5' height='5' fill='#AA2222'/>";
    // A parsed media feature the evaluator cannot decide: whether the query holds cannot be
    // told, as for any query on a size.
    let query = "print and (-webkit-min-device-pixel-ratio: 1)";
    one_warning(
        &svg(&format!(
            "<style>@media {query} {{ .s {{ fill: #0000FF }} }}</style>{status}"
        )),
        STYLE_RULE,
        ALL,
    );
    // As a `media` attribute, the sheet stays applied in file and `data:` routes, with a
    // warning.
    let sheet = svg(&format!(
        "<style media='{query}'>.s {{ fill: #0000FF }}</style>{status}"
    ));
    one_warning(&sheet, STYLE_RULE, ALL);
    for (how, _, out) in three_ways(&sheet) {
        if how != "inline" {
            assert!(near(&colors(&out.pdf), BLUE), "{how}");
        }
    }
    // A media type print output excludes still decides the query and stays silent.
    let screen = "screen and (-webkit-min-device-pixel-ratio: 1)";
    no_warning(&svg(&format!(
        "<style>@media {screen} {{ .s {{ fill: #0000FF }} }}</style>{status}"
    )));
    let screen_sheet = svg(&format!(
        "<style media='{screen}'>.s {{ fill: #0000FF }}</style>{status}"
    ));
    no_warning(&screen_sheet);
    for (how, _, out) in three_ways(&screen_sheet) {
        if how != "inline" {
            let drawn = colors(&out.pdf);
            assert!(!near(&drawn, BLUE), "{how}");
            assert!(near(&drawn, RED), "{how}");
        }
    }
}

#[test]
fn a_style_sheet_whose_media_excludes_print_gives_no_reference_warning() {
    const RED: [u8; 3] = [0xAA, 0x22, 0x22];
    let status = "<rect class='s' x='20' width='5' height='5' fill='#AA2222'/>";
    for sheet in [
        "@import 'theme.css'; .s { fill: #2E8B57 }",
        "@font-face { font-family: label; src: url(label.woff2) } .s { fill: #2E8B57 }",
        ".s { fill: #2E8B57; stroke: url(paint.svg#p) }",
    ] {
        let image = svg(&format!("<style media='screen'>{sheet}</style>{status}"));
        for (how, _, out) in three_ways(&image) {
            assert!(out.warnings.is_empty(), "{sheet} {how}: {:?}", out.warnings);
            if how != "inline" {
                assert!(near(&colors(&out.pdf), RED), "{sheet} {how}");
            }
        }
        // Applied, the same sheet still names its reference.
        let applied = svg(&format!("<style media='print'>{sheet}</style>{status}"));
        for (how, _, out) in three_ways(&applied) {
            if how != "inline" {
                assert!(
                    out.warnings.iter().any(|w| w.contains("theme.css")
                        || w.contains("label.woff2")
                        || w.contains("paint.svg")),
                    "{sheet} {how}: {:?}",
                    out.warnings
                );
            }
        }
    }
}
