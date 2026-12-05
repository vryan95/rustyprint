//! What an SVG has to pass before it is drawn: its size in bytes, its encoding, its document
//! type declaration and entities, how deeply its elements nest, how many elements and path
//! segments it has, and the images it holds. Each test renders a whole document and checks
//! the warning, that the SVG is not drawn when it is refused, and that the rest of the page
//! is drawn.

mod svg_support;

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;

use rustyprint::{Assets, Remote, RenderOptions, render};
use svg_support::{
    MARK, MARK_COLOR, TempDir, base64_encode as base64, fill_colors, image_count,
    page_referenced_rgb_images, solid_png,
};

/// The default limit on the size of one SVG, in bytes.
const MAX_SVG_BYTES: usize = 8 * 1024 * 1024;
/// The default limit on how deeply an SVG's elements nest.
const MAX_SVG_DEPTH: usize = 256;
/// The default limit on the elements of one SVG.
const MAX_SVG_ELEMENTS: usize = 100_000;
/// The default limit on the path segments of one SVG.
const MAX_SVG_PATH_SEGMENTS: usize = 2_000_000;

/// The color every test SVG fills with.
const SVG_COLOR: [u8; 3] = [0x1F, 0x4E, 0x9C];

/// An SVG of 20 by 20 that fills itself with [`SVG_COLOR`], with `inner` before the fill.
fn svg(inner: &str) -> String {
    format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>{inner}\
         <rect width='20' height='20' fill='#1F4E9C'/></svg>"
    )
}

/// An SVG of exactly `length` bytes, padded with a comment.
fn svg_of_length(length: usize) -> Vec<u8> {
    let head = "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>\
                <rect width='20' height='20' fill='#1F4E9C'/><!--";
    let tail = "--></svg>";
    let mut bytes = head.as_bytes().to_vec();
    bytes.resize(length - tail.len(), b'x');
    bytes.extend_from_slice(tail.as_bytes());
    assert_eq!(bytes.len(), length);
    bytes
}

/// What rendering `html` with `options` gave: its warnings, whether the test SVG was drawn,
/// whether the box after it was drawn, and how many images the PDF holds.
struct Rendered {
    warnings: Vec<String>,
    svg_drawn: bool,
    rest_drawn: bool,
    images: usize,
}

fn render_with(html: &str, options: &RenderOptions) -> Rendered {
    let output = render(&format!("{html}{MARK}"), options).expect("the document renders");
    let colors = fill_colors(&output.pdf);
    Rendered {
        warnings: output.warnings,
        svg_drawn: colors.contains(&SVG_COLOR),
        rest_drawn: colors.contains(&MARK_COLOR),
        images: image_count(&output.pdf),
    }
}

/// Renders `<img src='name'>` with `bytes` as the asset `name`.
fn render_asset(name: &str, bytes: &[u8]) -> Rendered {
    let mut options = RenderOptions::default();
    options.assets.files.insert(name.into(), bytes.to_vec());
    render_with(&format!("<img src='{name}'>"), &options)
}

/// Checks that an SVG was refused with exactly `warning`, and that the rest was drawn.
#[track_caller]
fn assert_refused(rendered: &Rendered, warning: &str) {
    assert_refused_case("", rendered, warning);
}

/// [`assert_refused`], naming the case `case` in every failure message.
#[track_caller]
fn assert_refused_case(case: &str, rendered: &Rendered, warning: &str) {
    assert_eq!(rendered.warnings, [warning], "{case}");
    assert!(!rendered.svg_drawn, "{case}: the refused SVG is not drawn");
    assert_eq!(rendered.images, 0, "{case}: nothing is drawn in its place");
    assert!(rendered.rest_drawn, "{case}: the rest of the page is drawn");
}

/// Checks that an SVG was drawn as shapes without a warning.
#[track_caller]
fn assert_drawn(rendered: &Rendered) {
    assert!(rendered.warnings.is_empty(), "{:?}", rendered.warnings);
    assert!(rendered.svg_drawn, "the SVG is drawn");
    assert!(rendered.rest_drawn, "the rest of the page is drawn");
}

fn bytes_warning(url: &str) -> String {
    format!(
        "could not decode image `{url}`: the SVG is larger than the limit `max_svg_bytes` of \
         {MAX_SVG_BYTES} bytes"
    )
}

/// Percent-encodes what a `data:` URL in an HTML attribute cannot hold as it is.
fn percent(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &byte in bytes {
        if byte.is_ascii_alphanumeric() || b" =/:.-_!".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn png(width: u32, height: u32) -> Vec<u8> {
    solid_png(width, height, [200, 30, 30])
}

// Input size, on every route an SVG can arrive by.

#[test]
fn an_svg_file_at_the_byte_limit_is_drawn() {
    let dir = TempDir::new("at-limit");
    std::fs::write(dir.0.join("at.svg"), svg_of_length(MAX_SVG_BYTES)).unwrap();
    let options = RenderOptions {
        assets: Assets::directory(&dir.0),
        ..RenderOptions::default()
    };
    assert_drawn(&render_with("<img src='at.svg'>", &options));
}

#[test]
fn an_svg_file_over_the_byte_limit_is_refused() {
    let dir = TempDir::new("over-limit");
    std::fs::write(dir.0.join("over.svg"), svg_of_length(MAX_SVG_BYTES + 1)).unwrap();
    let options = RenderOptions {
        assets: Assets::directory(&dir.0),
        ..RenderOptions::default()
    };
    assert_refused(
        &render_with("<img src='over.svg'>", &options),
        &bytes_warning("over.svg"),
    );
}

#[test]
fn a_mapped_svg_asset_over_the_byte_limit_is_refused() {
    assert_refused(
        &render_asset("over.svg", &svg_of_length(MAX_SVG_BYTES + 1)),
        &bytes_warning("over.svg"),
    );
}

#[test]
fn a_base64_svg_data_url_over_the_byte_limit_is_refused() {
    let url = format!(
        "data:image/svg+xml;base64,{}",
        base64(&svg_of_length(MAX_SVG_BYTES + 1))
    );
    let rendered = render_with(&format!("<img src='{url}'>"), &RenderOptions::default());
    assert_refused(&rendered, &bytes_warning(&url));
}

#[test]
fn a_percent_encoded_svg_data_url_over_the_byte_limit_is_refused() {
    let url = format!(
        "data:image/svg+xml,{}",
        percent(&svg_of_length(MAX_SVG_BYTES + 1))
    );
    let rendered = render_with(&format!("<img src='{url}'>"), &RenderOptions::default());
    assert_refused(&rendered, &bytes_warning(&url));
}

/// Serves `body` once to the first connection, and returns its address.
fn serve(body: Vec<u8>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
            line.clear();
        }
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        // The client may stop reading part way, which ends the write with an error.
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(&body);
    });
    addr
}

fn remote_options() -> RenderOptions {
    let mut options = RenderOptions::default();
    options.assets.remote = Some(Remote {
        allow_http: true,
        max_bytes: 64 * 1024 * 1024,
        ..Remote::allowing(["127.0.0.1"])
    });
    options
}

#[test]
fn a_remote_svg_over_the_byte_limit_is_refused() {
    let addr = serve(svg_of_length(MAX_SVG_BYTES + 1));
    let url = format!("http://{addr}/over.svg");
    let rendered = render_with(&format!("<img src='{url}'>"), &remote_options());
    assert_refused(&rendered, &bytes_warning(&url));

    // Positive control: a remote SVG under the byte limit is fetched and drawn.
    let small_addr = serve(svg("").into_bytes());
    let small_url = format!("http://{small_addr}/small.svg");
    assert_drawn(&render_with(
        &format!("<img src='{small_url}'>"),
        &remote_options(),
    ));
}

#[test]
fn a_large_remote_file_that_is_not_an_svg_keeps_its_warning() {
    let mut body = b"not an image ".to_vec();
    body.resize(MAX_SVG_BYTES + 1024, b'x');
    let addr = serve(body);
    let url = format!("http://{addr}/large.bin");
    let rendered = render_with(&format!("<img src='{url}'>"), &remote_options());
    assert_eq!(
        rendered.warnings,
        [format!(
            "could not decode image `{url}`: The image format could not be determined"
        )]
    );
    assert!(rendered.rest_drawn);
}

#[test]
fn a_remote_image_over_the_fetch_limit_fails_as_a_style_sheet_does() {
    // The same body, over the remote limit on bytes, fetched as an image (which reads it in
    // two steps) and as a style sheet (which reads it as before): the same reason.
    let mut body = b"not an image ".to_vec();
    body.resize(4096, b'x');
    let reason = |html: &dyn Fn(&str) -> String| {
        let addr = serve(body.clone());
        let url = format!("http://{addr}/big");
        let mut options = remote_options();
        if let Some(remote) = &mut options.assets.remote {
            remote.max_bytes = 1024;
        }
        let warnings = render(&html(&url), &options).expect("renders").warnings;
        let prefix = format!("could not fetch `{url}`: ");
        warnings
            .iter()
            .find_map(|warning| warning.strip_prefix(&prefix).map(str::to_owned))
            .unwrap_or_else(|| panic!("{warnings:?}"))
    };
    let as_image = reason(&|url| format!("<img src='{url}'>"));
    let as_style_sheet = reason(&|url| format!("<link rel='stylesheet' href='{url}'>"));
    assert_eq!(as_image, as_style_sheet);
}

#[test]
fn an_svg_element_over_the_byte_limit_is_refused() {
    let mut text = String::with_capacity(MAX_SVG_BYTES + 16);
    text.extend(std::iter::repeat_n('x', MAX_SVG_BYTES));
    let html = format!(
        "<svg width='20' height='20'><rect width='20' height='20' fill='#1F4E9C'/>\
         <desc>{text}</desc></svg>"
    );
    assert_refused(
        &render_with(&html, &RenderOptions::default()),
        &format!(
            "could not draw an `<svg>` element: the SVG is larger than the limit \
             `max_svg_bytes` of {MAX_SVG_BYTES} bytes"
        ),
    );
}

#[test]
fn a_large_local_file_that_is_not_an_svg_keeps_its_warning() {
    let dir = TempDir::new("large-other");
    let mut body = b"<!--".to_vec();
    body.resize(MAX_SVG_BYTES + 1024, b'x');
    std::fs::write(dir.0.join("large.img"), body).unwrap();
    let options = RenderOptions {
        assets: Assets::directory(&dir.0),
        ..RenderOptions::default()
    };
    let rendered = render_with("<img src='large.img'>", &options);
    assert_eq!(
        rendered.warnings,
        ["could not decode image `large.img`: The image format could not be determined"]
    );
    assert!(rendered.rest_drawn);
}

// Document type declarations and entities.

#[test]
fn an_svg_with_the_standard_document_type_is_drawn() {
    for doctype in [
        r#"<!DOCTYPE svg PUBLIC "-//W3C//DTD SVG 1.1//EN" "http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd">"#,
        r#"<!DOCTYPE svg PUBLIC "-//W3C//DTD SVG 1.0//EN" "http://www.w3.org/TR/2001/REC-SVG-20010904/DTD/svg10.dtd">"#,
        "<!DOCTYPE svg>",
    ] {
        let file = format!(
            "<?xml version='1.0' encoding='UTF-8'?>\n{doctype}\n{}",
            svg("")
        );
        assert_drawn(&render_asset("standard.svg", file.as_bytes()));
    }
}

/// A listener that no one should connect to, and the URL of a file on it.
fn untouched_server() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}/defs.dtd", listener.local_addr().unwrap());
    (listener, url)
}

#[track_caller]
fn assert_untouched(listener: &TcpListener) {
    match listener.accept() {
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
        Err(error) => panic!("unexpected error: {error}"),
        Ok(_) => panic!("something connected to the server"),
    }
}

#[test]
fn an_external_dtd_is_not_read() {
    let (listener, url) = untouched_server();
    let file = format!("<!DOCTYPE svg SYSTEM \"{url}\">{}", svg(""));
    // Fetching is allowed from the host, so only the SVG rule keeps it from being read.
    let mut options = remote_options();
    options
        .assets
        .files
        .insert("dtd.svg".into(), file.into_bytes());
    let rendered = render_with("<img src='dtd.svg'>", &options);
    assert_eq!(
        rendered.warnings,
        [format!(
            "an SVG names the external document type definition `{url}`, which was not read"
        )]
    );
    assert!(
        rendered.svg_drawn,
        "the SVG is drawn without its definitions"
    );
    assert!(rendered.rest_drawn);
    assert_untouched(&listener);
}

#[test]
fn an_external_entity_is_refused() {
    let (listener, url) = untouched_server();
    let file = format!(
        "<!DOCTYPE svg [<!ENTITY ext SYSTEM \"{url}\">]>{}",
        svg("<desc>&ext;</desc>")
    );
    let mut options = remote_options();
    options
        .assets
        .files
        .insert("ext.svg".into(), file.into_bytes());
    assert_refused(
        &render_with("<img src='ext.svg'>", &options),
        "could not decode image `ext.svg`: the SVG declares the external entity `ext`, which \
         is not read",
    );
    assert_untouched(&listener);

    // Unreferenced external entity declarations (PUBLIC and NDATA forms) are also refused.
    for (case, decl) in [
        ("public", r#"<!ENTITY ext PUBLIC "-//X//Y" "file:///defs">"#),
        ("ndata", r#"<!ENTITY ext SYSTEM "file:///defs" NDATA png>"#),
    ] {
        let doc = format!("<!DOCTYPE svg [{decl}]>{}", svg(""));
        assert_refused_case(
            case,
            &render_asset("ext.svg", doc.as_bytes()),
            "could not decode image `ext.svg`: the SVG declares the external entity `ext`, which \
             is not read",
        );
    }
}

#[test]
fn a_parameter_entity_is_refused() {
    for (case, decl) in [
        ("internal", r#"<!ENTITY % p "<!ENTITY q 'x'>"> %p;"#),
        ("external", r#"<!ENTITY % p SYSTEM "file:///defs">"#),
    ] {
        let file = format!("<!DOCTYPE svg [{decl}]>{}", svg(""));
        assert_refused_case(
            case,
            &render_asset("param.svg", file.as_bytes()),
            "could not decode image `param.svg`: the SVG declares the parameter entity `p`, which \
             is not read",
        );
    }
}

#[test]
fn an_entity_count_bomb_is_refused() {
    // Twenty thousand flat references to an entity of one character.
    let refs = "&a;".repeat(20_000);
    let flat = format!(
        "<!DOCTYPE svg [<!ENTITY a \"x\">]>{}",
        svg(&format!("<desc>{refs}</desc>"))
    );
    assert_refused(
        &render_asset("count.svg", flat.as_bytes()),
        "could not decode image `count.svg`: the SVG's entities expand to more references \
         than the limit of 10000",
    );
    // Exponentially nested entity expansion ("billion laughs") hits the same reference cap.
    let mut subset = String::from("<!ENTITY l0 \"lol\">");
    for level in 1..10 {
        let previous = format!("&l{};", level - 1);
        subset.push_str(&format!("<!ENTITY l{level} \"{}\">", previous.repeat(10)));
    }
    let nested = format!("<!DOCTYPE svg [{subset}]>{}", svg("<desc>&l9;</desc>"));
    assert_refused(
        &render_asset("nested.svg", nested.as_bytes()),
        "could not decode image `nested.svg`: the SVG's entities expand to more references \
         than the limit of 10000",
    );
}

#[test]
fn an_entity_size_bomb_is_refused() {
    // An entity of 200 KB, referenced twenty times in text: 4 MB from a 200 KB file.
    let big = "x".repeat(200 * 1024);
    let refs = "&big;".repeat(20);
    let in_text = format!(
        "<!DOCTYPE svg [<!ENTITY big \"{big}\">]>{}",
        svg(&format!("<desc>{refs}</desc>"))
    );
    assert_refused(
        &render_asset("size.svg", in_text.as_bytes()),
        "could not decode image `size.svg`: the SVG's entities expand to more text than the \
         limit of 1048576 bytes",
    );
    // Same blow-up through attribute values.
    let attr_big = "y".repeat(100 * 1024);
    let attr_refs = "&big;".repeat(40);
    let in_attr = format!(
        "<!DOCTYPE svg [<!ENTITY big \"{attr_big}\">]>{}",
        svg(&format!("<g class=\"{attr_refs}\"/>"))
    );
    assert_refused(
        &render_asset("attr.svg", in_attr.as_bytes()),
        "could not decode image `attr.svg`: the SVG's entities expand to more text than the \
         limit of 1048576 bytes",
    );
}

#[test]
fn many_entity_declarations_are_refused() {
    // Unused, but each one is a step in every lookup the parser makes.
    let declarations: String = (0..5_000).map(|i| format!("<!ENTITY e{i} 'x'>")).collect();
    let file = format!("<!DOCTYPE svg [{declarations}]>{}", svg(""));
    assert_refused(
        &render_asset("declared.svg", file.as_bytes()),
        "could not decode image `declared.svg`: the SVG's entity declarations take more than \
         the limit of 4096 bytes of names",
    );
}

#[test]
fn an_entity_that_refers_to_itself_is_refused() {
    for (case, subset) in [
        ("self", r#"<!ENTITY a "&a;">"#),
        ("mutual", r#"<!ENTITY a "&b;"><!ENTITY b "&a;">"#),
    ] {
        let file = format!("<!DOCTYPE svg [{subset}]>{}", svg("<desc>&a;</desc>"));
        assert_refused_case(
            case,
            &render_asset("loop.svg", file.as_bytes()),
            "could not decode image `loop.svg`: the SVG's entity `a` refers to itself",
        );
    }
    // Control: a declared entity loop that is never referenced does not block rendering.
    let unused = format!(
        "<!DOCTYPE svg [<!ENTITY a \"&b;\"><!ENTITY b \"&a;\">]>{}",
        svg("")
    );
    assert_drawn(&render_asset("unused-loop.svg", unused.as_bytes()));
}

#[test]
fn internal_entities_within_the_limits_are_expanded() {
    // As some drawing programs write them: names for namespaces and repeated values.
    let file = "<?xml version='1.0'?>\n\
        <!DOCTYPE svg PUBLIC \"-//W3C//DTD SVG 1.1//EN\" \
        \"http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd\" [\n\
        <!ENTITY ns_svg \"http://www.w3.org/2000/svg\">\n\
        <!ENTITY fill \"#1F4E9C\">\n\
        <!ENTITY shape \"<rect width='20' height='20' fill='&fill;'/>\">\n\
        ]>\n\
        <svg xmlns=\"&ns_svg;\" width=\"20\" height=\"20\">&shape;</svg>";
    assert_drawn(&render_asset("entities.svg", file.as_bytes()));
}

// Nesting depth, element count and path segments.

/// An SVG whose elements nest `depth` deep, the outermost `<svg>` included.
fn nested_groups(depth: usize) -> String {
    let groups = depth - 2;
    format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>{}\
         <rect width='20' height='20' fill='#1F4E9C'/>{}</svg>",
        "<g>".repeat(groups),
        "</g>".repeat(groups)
    )
}

#[test]
fn an_svg_nested_to_the_depth_limit_is_drawn() {
    assert_drawn(&render_asset(
        "deep.svg",
        nested_groups(MAX_SVG_DEPTH).as_bytes(),
    ));
}

#[test]
fn an_svg_nested_past_the_depth_limit_is_refused() {
    for depth in [MAX_SVG_DEPTH + 1, MAX_SVG_DEPTH + 200] {
        assert_refused(
            &render_asset("deep.svg", nested_groups(depth).as_bytes()),
            &format!(
                "could not decode image `deep.svg`: the SVG nests elements deeper than the limit \
                 `max_svg_depth` of {MAX_SVG_DEPTH}"
            ),
        );
    }
}

#[test]
fn an_svg_whose_text_and_comments_fill_the_parser_is_refused() {
    // With `max_svg_elements = 2`, the node cap is `2 * 4 + 64 = 72`.
    let mut options = RenderOptions::default();
    options.limits.max_svg_elements = 2;
    let under = svg(&"x<!---->".repeat(20));
    options
        .assets
        .files
        .insert("ok.svg".into(), under.into_bytes());
    assert_drawn(&render_with("<img src='ok.svg'>", &options));

    let over = svg(&"x<!---->".repeat(40));
    options
        .assets
        .files
        .insert("nodes.svg".into(), over.into_bytes());
    assert_refused(
        &render_with("<img src='nodes.svg'>", &options),
        "could not decode image `nodes.svg`: the SVG has more nodes (elements, text and \
         comments) than the limit of 72, set by `max_svg_elements`",
    );
}

#[test]
fn style_sheets_matched_against_too_many_elements_are_refused() {
    // 200 rules for 100,000 elements: 20 million rule checks.
    let rules: String = (0..200).map(|i| format!(".c{i}{{fill:red}}")).collect();
    let file = svg(&format!(
        "<style>{rules}</style>{}",
        "<g/>".repeat(MAX_SVG_ELEMENTS - 4)
    ));
    assert_refused(
        &render_asset("style.svg", file.as_bytes()),
        "could not decode image `style.svg`: the SVG's style sheets would be checked against \
         its elements more times than the limit of 10000000",
    );
}

#[test]
fn a_small_style_sheet_with_descendant_selectors_is_drawn() {
    let groups = "<g class='x'><g><path d='M0 0h1' class='y'/><rect width='1' height='1'/>\
                  </g></g>";
    let file = svg(&format!(
        "<style>.x .y{{stroke:red}} svg g g path{{stroke-width:2}} g > rect{{fill:none}}\
         </style>{}",
        groups.repeat(2_000)
    ));
    assert_drawn(&render_asset("styled.svg", file.as_bytes()));
}

#[test]
fn class_rules_looked_up_through_a_crowded_element_are_refused() {
    // Few tests by number, but each looks `class` up through 1,000 attributes with names
    // of 100 bytes, under the limit on attributes.
    let rules = ".x{fill:red}".repeat(5_000);
    let attributes: String = (0..1_000).map(|i| format!(" a{i:099}=''")).collect();
    let file = svg(&format!("<style>{rules}</style><g{attributes}/>"));
    assert_refused(
        &render_asset("crowded.svg", file.as_bytes()),
        "could not decode image `crowded.svg`: the SVG's style sheets would take more \
         operations to match against its elements than the limit of 1000000000",
    );
}

/// The default limit on the attributes of one element of an SVG.
const MAX_ELEMENT_ATTRIBUTES: usize = 1024;

/// A group with `count` attributes, each with a distinct name.
fn crowded_group(count: usize) -> String {
    let attributes: String = (0..count).map(|i| format!(" a{i:05}=''")).collect();
    format!("<g{attributes}/>")
}

fn attributes_warning(name: &str) -> String {
    format!(
        "could not decode image `{name}`: the SVG has an element with more attributes than \
         the limit of {MAX_ELEMENT_ATTRIBUTES}"
    )
}

#[test]
fn an_element_with_more_attributes_than_the_limit_is_refused_before_it_is_parsed() {
    // Accepted boundary: exactly `MAX_ELEMENT_ATTRIBUTES` draws cleanly.
    assert_drawn(&render_asset(
        "crowded.svg",
        svg(&crowded_group(MAX_ELEMENT_ATTRIBUTES)).as_bytes(),
    ));
    let file = svg(&crowded_group(MAX_ELEMENT_ATTRIBUTES + 1));
    assert_refused(
        &render_asset("crowded.svg", file.as_bytes()),
        &attributes_warning("crowded.svg"),
    );
    // With a duplicate attribute after them, the parser would refuse it for that: the
    // warning shows the count came first.
    let duplicated = svg(&crowded_group(MAX_ELEMENT_ATTRIBUTES + 1).replace("/>", " a00000=''/>"));
    assert_refused(
        &render_asset("crowded.svg", duplicated.as_bytes()),
        &attributes_warning("crowded.svg"),
    );
}

/// The default limit on the namespace prefixes one SVG declares.
const MAX_NAMESPACE_PREFIXES: usize = 32;

#[test]
fn many_namespace_prefixes_are_refused_before_they_are_parsed() {
    let declare =
        |count: usize| -> String { (0..count).map(|i| format!(" xmlns:p{i}='urn:p'")).collect() };
    // The default namespace and 31 prefixes: drawn.
    let at = svg(&format!("<g{}/>", declare(MAX_NAMESPACE_PREFIXES - 1)));
    assert_drawn(&render_asset("prefixes.svg", at.as_bytes()));
    let over = svg(&format!("<g{}/>", declare(MAX_NAMESPACE_PREFIXES)));
    assert_refused(
        &render_asset("prefixes.svg", over.as_bytes()),
        &format!(
            "could not decode image `prefixes.svg`: the SVG declares more namespace prefixes \
             than the limit of {MAX_NAMESPACE_PREFIXES}"
        ),
    );
    // The same prefixes declared again on many elements are no more.
    let again = svg(&"<g xmlns='http://www.w3.org/2000/svg' xmlns:p='urn:p'/>".repeat(10_000));
    assert_drawn(&render_asset("again.svg", again.as_bytes()));
}

// Malformed, truncated, binary and wrongly encoded input.

#[test]
fn a_malformed_svg_is_refused() {
    let full = svg("");
    for (name, bytes) in [
        ("bad.svg", svg("<g><rect></g>").into_bytes()),
        ("cut-at-byte-10.svg", full.as_bytes()[..10].to_vec()),
        (
            "cut-at-half.svg",
            full.as_bytes()[..full.len() / 2].to_vec(),
        ),
        ("cut.svg", full.as_bytes()[..full.len() - 3].to_vec()),
    ] {
        let rendered = render_asset(name, &bytes);
        assert_eq!(
            rendered.warnings.len(),
            1,
            "{name}: {:?}",
            rendered.warnings
        );
        assert!(
            rendered.warnings[0].starts_with(&format!("could not decode image `{name}`: ")),
            "{name}: {:?}",
            rendered.warnings
        );
        assert!(!rendered.svg_drawn, "{name}");
        assert!(rendered.rest_drawn, "{name}");
    }
}

#[test]
fn binary_data_after_an_svg_tag_is_refused() {
    let mut bytes = b"<svg xmlns='http://www.w3.org/2000/svg'>".to_vec();
    bytes.extend((0..4096u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 11) as u8));
    let rendered = render_asset("binary.svg", &bytes);
    assert_eq!(rendered.warnings.len(), 1, "{:?}", rendered.warnings);
    assert!(rendered.warnings[0].starts_with("could not decode image `binary.svg`: "));
    assert!(rendered.rest_drawn);
}

fn utf16(text: &str, big_endian: bool) -> Vec<u8> {
    let mut bytes = if big_endian {
        vec![0xFE, 0xFF]
    } else {
        vec![0xFF, 0xFE]
    };
    for unit in text.encode_utf16() {
        bytes.extend(if big_endian {
            unit.to_be_bytes()
        } else {
            unit.to_le_bytes()
        });
    }
    bytes
}

#[test]
fn a_utf16_svg_is_refused_with_its_encoding_named() {
    let text = format!("<?xml version='1.0' encoding='UTF-16'?>{}", svg(""));
    for big_endian in [false, true] {
        assert_refused(
            &render_asset("wide.svg", &utf16(&text, big_endian)),
            "could not decode image `wide.svg`: the SVG is in UTF-16; only UTF-8 SVG files are \
             read",
        );
    }
}

#[test]
fn a_declared_encoding_that_disagrees_with_the_text_is_refused() {
    let file = format!(
        "<?xml version='1.0' encoding='ISO-8859-1'?>{}",
        svg("<desc>caf\u{e9}</desc>")
    );
    assert_refused(
        &render_asset("latin.svg", file.as_bytes()),
        "could not decode image `latin.svg`: the SVG declares the encoding `ISO-8859-1` but is \
         not plain ASCII; only UTF-8 SVG files are read",
    );
}

#[test]
fn a_declared_encoding_that_reads_the_same_as_utf8_is_drawn() {
    for encoding in ["ISO-8859-1", "us-ascii", "utf-8", "UTF-8"] {
        let file = format!("<?xml version='1.0' encoding='{encoding}'?>{}", svg(""));
        assert_drawn(&render_asset("ascii.svg", file.as_bytes()));
    }
}

// The routes an SVG image arrives by, and detection by content.

#[test]
fn svg_data_urls_in_base64_and_percent_encoded_forms_are_drawn() {
    let file = svg("");
    for url in [
        format!("data:image/svg+xml;base64,{}", base64(file.as_bytes())),
        format!("data:image/svg+xml,{}", percent(file.as_bytes())),
        format!(
            "data:image/svg+xml;charset=utf-8,{}",
            percent(file.as_bytes())
        ),
    ] {
        assert_drawn(&render_with(
            &format!("<img src=\"{url}\">"),
            &RenderOptions::default(),
        ));
    }
}

#[test]
fn an_svg_file_from_a_directory_is_drawn() {
    let dir = TempDir::new("file");
    std::fs::write(dir.0.join("icon.svg"), svg("")).unwrap();
    let options = RenderOptions {
        assets: Assets::directory(&dir.0),
        ..RenderOptions::default()
    };
    assert_drawn(&render_with("<img src='icon.svg'>", &options));
}

#[test]
fn an_svg_named_as_a_raster_image_is_drawn_as_an_svg() {
    for name in ["icon.png", "icon.jpg", "icon.gif"] {
        let rendered = render_asset(name, svg("").as_bytes());
        assert_drawn(&rendered);
        assert_eq!(rendered.images, 0, "{name} is drawn as shapes");
    }
}

#[test]
fn a_raster_image_named_as_an_svg_is_drawn_as_a_raster_image() {
    let rendered = render_asset("photo.svg", &png(4, 3));
    assert!(rendered.warnings.is_empty(), "{:?}", rendered.warnings);
    assert_eq!(rendered.images, 1);
    assert!(rendered.rest_drawn);

    // Control: corrupt/random binary bytes named `.svg` are refused as an unknown image format.
    let binary: Vec<u8> = (0..512u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    assert_refused(
        &render_asset("binary.svg", &binary),
        "could not decode image `binary.svg`: The image format could not be determined",
    );
}

// Images held in an SVG.

/// A PNG that says it is `side` by `side` pixels, with almost no pixel data.
fn png_header(side: u32) -> Vec<u8> {
    let chunk = |kind: &[u8; 4], data: &[u8]| {
        let body = [&kind[..], data].concat();
        [
            &(data.len() as u32).to_be_bytes()[..],
            &body,
            &crc32(&body).to_be_bytes(),
        ]
        .concat()
    };
    let size = [side.to_be_bytes(), side.to_be_bytes()].concat();
    [
        b"\x89PNG\r\n\x1a\n".to_vec(),
        chunk(b"IHDR", &[&size[..], &[8, 2, 0, 0, 0]].concat()),
        chunk(b"IDAT", &[0x78, 0x9c]),
        chunk(b"IEND", &[]),
    ]
    .concat()
}

/// The CRC-32 a PNG chunk ends with.
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// A PNG of `side` by `side` whose header is sound and whose pixel data is not.
fn corrupt_png(side: u32) -> Vec<u8> {
    let good = png(side, side);
    // The first chunk after the header is IDAT here; keep its framing, spoil its content.
    let mut bad = good.clone();
    let idat = bad
        .windows(4)
        .position(|w| w == b"IDAT")
        .expect("an IDAT chunk");
    for byte in &mut bad[idat + 4..idat + 24] {
        *byte ^= 0x5A;
    }
    bad
}

/// A JPEG of `side` by `side` whose header is sound and whose scan is cut short.
fn corrupt_jpeg(side: u32) -> Vec<u8> {
    let image = image::RgbImage::from_pixel(side, side, image::Rgb([10, 200, 30]));
    let mut out = std::io::Cursor::new(Vec::new());
    image::DynamicImage::from(image)
        .write_to(&mut out, image::ImageFormat::Jpeg)
        .expect("encodes a JPEG");
    let good = out.into_inner();
    let scan = good
        .windows(2)
        .position(|w| w == [0xFF, 0xDA])
        .expect("a start of scan");
    // The header and the start of the scan, then garbage where the image data was.
    let mut bad = good[..scan + 12].to_vec();
    bad.extend(std::iter::repeat_n(0xFFu8, 64));
    bad
}

/// An SVG holding the image `bytes` of type `mime` in a `data:` URL; with `pixels`, it also
/// holds a gradient, which has it drawn to pixels.
fn svg_holding(mime: &str, bytes: &[u8], pixels: bool) -> String {
    let gradient = if pixels {
        "<linearGradient id='g'><stop offset='0' stop-color='#fff'/>\
         <stop offset='1' stop-color='#000'/></linearGradient>\
         <rect x='15' width='5' height='5' fill='url(#g)'/>"
    } else {
        ""
    };
    format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>\
         <rect width='20' height='20' fill='#1F4E9C'/>{gradient}\
         <image href='data:{mime};base64,{}' width='10' height='10'/></svg>",
        base64(bytes)
    )
}

#[test]
fn an_image_over_the_pixel_limit_in_an_svg_is_not_decoded() {
    let bomb = png_header(60_000);
    for (name, content) in [
        ("holds-vec.svg", svg_holding("image/png", &bomb, false)),
        ("holds-px.svg", svg_holding("image/png", &bomb, true)),
        ("filter.svg", svg_filtering("image/png", &bomb)),
    ] {
        let mut options = RenderOptions::default();
        options.limits.max_image_pixels = 10_000;
        options
            .assets
            .files
            .insert(name.into(), content.into_bytes());
        let rendered = render_with(&format!("<img src='{name}'>"), &options);
        assert_eq!(
            rendered.warnings,
            [
                "an image in an SVG is 60000×60000 pixels, more than the limit `max_image_pixels` of \
                 10000"
            ],
            "{name}"
        );
        assert!(
            !rendered.svg_drawn,
            "{name}: an over-limit embedded raster refuses the entire SVG"
        );
        assert!(rendered.rest_drawn, "{name}");
    }
}

#[test]
fn a_corrupt_png_in_an_svg_is_refused_on_both_routes() {
    for pixels in [false, true] {
        let rendered = render_asset(
            "corrupt.svg",
            svg_holding("image/png", &corrupt_png(8), pixels).as_bytes(),
        );
        assert_eq!(
            rendered.warnings.len(),
            1,
            "{pixels}: {:?}",
            rendered.warnings
        );
        assert!(
            rendered.warnings[0].starts_with("could not decode an image in an SVG: "),
            "{pixels}: {:?}",
            rendered.warnings
        );
        assert!(rendered.rest_drawn, "{pixels}");
    }
}

#[test]
fn a_corrupt_jpeg_with_a_sound_header_in_an_svg_is_refused() {
    let rendered = render_asset(
        "corrupt.svg",
        svg_holding("image/jpeg", &corrupt_jpeg(16), false).as_bytes(),
    );
    assert_eq!(rendered.warnings.len(), 1, "{:?}", rendered.warnings);
    assert!(
        rendered.warnings[0].starts_with("could not decode an image in an SVG: "),
        "{:?}",
        rendered.warnings
    );
    assert!(rendered.svg_drawn, "the rest of the SVG is drawn");
    assert_eq!(rendered.images, 0, "the corrupt JPEG is not embedded");
    assert!(rendered.rest_drawn);
}

#[test]
fn a_sound_png_in_an_svg_is_drawn() {
    let rendered = render_asset(
        "sound.svg",
        svg_holding("image/png", &png(4, 4), false).as_bytes(),
    );
    assert!(rendered.warnings.is_empty(), "{:?}", rendered.warnings);
    assert!(rendered.svg_drawn);
    assert_eq!(rendered.images, 1);
}

#[test]
fn a_sound_webp_in_an_svg_is_drawn() {
    let color = [32u8, 160, 48];
    let webp = {
        let pixels =
            image::RgbaImage::from_pixel(2, 2, image::Rgba([color[0], color[1], color[2], 255]));
        let mut out = Vec::new();
        image::codecs::webp::WebPEncoder::new_lossless(&mut out)
            .encode(&pixels, 2, 2, image::ExtendedColorType::Rgba8)
            .expect("WebP encodes");
        out
    };
    let mut options = RenderOptions::default();
    options.assets.files.insert(
        "webp.svg".into(),
        svg_holding("image/webp", &webp, false).into_bytes(),
    );
    let output = render(&format!("<img src='webp.svg'>{MARK}"), &options).expect("renders");
    assert!(output.warnings.is_empty(), "{:?}", output.warnings);
    let colors = fill_colors(&output.pdf);
    assert!(colors.contains(&SVG_COLOR), "the SVG is drawn as shapes");
    assert!(
        colors.contains(&MARK_COLOR),
        "the rest of the page is drawn"
    );
    let images = page_referenced_rgb_images(&output.pdf);
    assert_eq!(images.len(), 1, "the WebP is embedded as one image");
    let (width, height, rgb) = &images[0];
    assert_eq!((*width, *height), (2, 2));
    assert!(
        rgb.chunks(3).all(|px| px == color),
        "the embedded image holds the WebP's pixels: {rgb:?}"
    );
    assert_eq!(
        (output.svg_fallbacks.count, output.svg_fallbacks.pixels),
        (1, 4),
        "the embedded raster is reported once with its pixel area"
    );
}

/// `bytes` in a gzip member whose deflate data is one stored (uncompressed) block, as an
/// SVGZ file holds an SVG.
fn gzip_stored(bytes: &[u8]) -> Vec<u8> {
    let crc = bytes.iter().fold(0xFFFF_FFFFu32, |mut crc, &byte| {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
        crc
    });
    let len = u16::try_from(bytes.len()).expect("one stored block");
    let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 255, 1];
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&(!len).to_le_bytes());
    out.extend_from_slice(bytes);
    out.extend_from_slice(&(!crc).to_le_bytes());
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out
}

#[test]
fn a_compressed_svgz_is_refused() {
    let svgz = gzip_stored(svg("").as_bytes());
    for name in ["icon.svgz", "icon.svg"] {
        let rendered = render_asset(name, &svgz);
        assert_refused(
            &rendered,
            &format!("could not decode image `{name}`: The image format could not be determined"),
        );
    }
}

#[test]
fn an_svg_held_in_an_svg_passes_the_same_guard() {
    let inner = format!(
        "<!DOCTYPE svg [<!ENTITY ext SYSTEM \"defs.ent\">]>{}",
        svg("<desc>&ext;</desc>")
    );
    let outer = svg_holding("image/svg+xml", inner.as_bytes(), false);
    let rendered = render_asset("outer.svg", outer.as_bytes());
    assert_eq!(
        rendered.warnings,
        [
            "an SVG in an SVG was not drawn: the SVG declares the external entity `ext`, which \
             is not read"
        ]
    );
    assert!(rendered.svg_drawn, "the outer SVG is drawn");
    assert!(rendered.rest_drawn);
}

#[test]
fn an_svg_held_in_an_svg_adds_to_its_depth() {
    // Each is within the limit on depth alone; held one in the other, they are not.
    let inner = nested_groups(100);
    let groups = 198;
    let outer = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>\
         <rect width='20' height='20' fill='#1F4E9C'/>{}\
         <image href='data:image/svg+xml;base64,{}' width='10' height='10'/>{}</svg>",
        "<g>".repeat(groups),
        base64(inner.as_bytes()),
        "</g>".repeat(groups)
    );
    assert_drawn(&render_asset("inner.svg", inner.as_bytes()));
    let rendered = render_asset("outer.svg", outer.as_bytes());
    assert_eq!(
        rendered.warnings,
        [format!(
            "an SVG in an SVG was not drawn: the SVG nests elements deeper than the limit \
             `max_svg_depth` of {MAX_SVG_DEPTH}"
        )]
    );
    assert!(rendered.svg_drawn, "the outer SVG is drawn");
    assert!(rendered.rest_drawn);
}

/// The color the held SVG of the cache tests fills with.
const HELD_COLOR: [u8; 3] = [0x2A, 0x8C, 0x3B];

/// An SVG `depth` deep, the deepest element being `deepest` inside `depth - 2` groups.
fn deep_svg(depth: usize, deepest: &str) -> String {
    format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='10' height='10'>{}{deepest}{}</svg>",
        "<g>".repeat(depth - 2),
        "</g>".repeat(depth - 2)
    )
}

fn image_of_svg(svg: &str) -> String {
    format!(
        "<image href='data:image/svg+xml;base64,{}' width='10' height='10'/>",
        base64(svg.as_bytes())
    )
}

/// Renders an SVG holding the SVG `a`, 128 deep, and the SVG `b`, 128 deep, which holds `a`
/// in its deepest element: `a` fits beside `b` but not inside it. With `a_first`, `a` comes
/// first. Says how many times `a` was drawn, and the warnings.
fn held_twice(a_first: bool) -> (usize, Vec<String>) {
    let a = deep_svg(128, "<rect width='10' height='10' fill='#2A8C3B'/>");
    let b = deep_svg(128, &image_of_svg(&a));
    let (first, second) = if a_first { (&a, &b) } else { (&b, &a) };
    let outer = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>\
         <rect width='20' height='20' fill='#1F4E9C'/>{}{}</svg>",
        image_of_svg(first),
        image_of_svg(second)
    );
    let mut options = RenderOptions::default();
    options
        .assets
        .files
        .insert("outer.svg".into(), outer.into_bytes());
    let output = render(&format!("<img src='outer.svg'>{MARK}"), &options).expect("renders");
    let colors = fill_colors(&output.pdf);
    assert!(colors.contains(&SVG_COLOR) && colors.contains(&MARK_COLOR));
    let drawn = colors.iter().filter(|&&color| color == HELD_COLOR).count();
    (drawn, output.warnings)
}

#[test]
fn a_held_svg_met_again_deeper_is_not_drawn_past_the_depth_limit() {
    // Met beside first, then inside (258 deep); and reversed (refused deep first, still drawn
    // beside where it fits).
    let (drawn, warnings) = held_twice(true);
    assert_eq!(
        warnings,
        [format!(
            "an SVG in an SVG was not drawn: the SVG nests elements deeper than the limit \
             `max_svg_depth` of {MAX_SVG_DEPTH}"
        )]
    );
    assert_eq!(drawn, 1, "drawn beside, not inside");
    assert_eq!(held_twice(false), (drawn, warnings));
}

#[test]
fn an_svg_holding_one_cut_for_depth_is_read_again_where_it_fits() {
    // `x`, 100 deep, holds `a`, 128 deep. Beside `y`, `x` and `a` fit; inside `y`, also 100
    // deep, `x` fits but `a` in it does not. Either way round, `a` is drawn once.
    let a = deep_svg(128, "<rect width='10' height='10' fill='#2A8C3B'/>");
    let x = deep_svg(100, &image_of_svg(&a));
    let y = deep_svg(100, &image_of_svg(&x));
    let render_in = |first: &str, second: &str| {
        let outer = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>\
             <rect width='20' height='20' fill='#1F4E9C'/>{}{}</svg>",
            image_of_svg(first),
            image_of_svg(second)
        );
        let mut options = RenderOptions::default();
        options
            .assets
            .files
            .insert("outer.svg".into(), outer.into_bytes());
        let output = render(&format!("<img src='outer.svg'>{MARK}"), &options).expect("renders");
        let colors = fill_colors(&output.pdf);
        let drawn = colors.iter().filter(|&&color| color == HELD_COLOR).count();
        (drawn, output.warnings)
    };
    let (drawn, warnings) = render_in(&x, &y);
    assert_eq!(drawn, 1);
    assert_eq!(
        warnings,
        [format!(
            "an SVG in an SVG was not drawn: the SVG nests elements deeper than the limit \
             `max_svg_depth` of {MAX_SVG_DEPTH}"
        )]
    );
    assert_eq!(render_in(&y, &x), (drawn, warnings));
}

/// An SVG whose blue fill is drawn through a filter holding the image `bytes` of type
/// `mime` in `<feImage>`, beside a plain blue rectangle.
fn svg_filtering(mime: &str, bytes: &[u8]) -> String {
    format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>\
         <filter id='f'><feImage href='data:{mime};base64,{}'/></filter>\
         <rect width='20' height='20' fill='#1F4E9C'/>\
         <rect width='5' height='5' fill='#1F4E9C' filter='url(#f)'/></svg>",
        base64(bytes)
    )
}

#[test]
fn a_corrupt_png_in_fe_image_is_refused() {
    let rendered = render_asset(
        "filter.svg",
        svg_filtering("image/png", &corrupt_png(8)).as_bytes(),
    );
    assert_eq!(rendered.warnings.len(), 1, "{:?}", rendered.warnings);
    assert!(
        rendered.warnings[0].starts_with("could not decode an image in an SVG: "),
        "{:?}",
        rendered.warnings
    );
    assert!(rendered.rest_drawn);
}

/// A GIF whose first frame is `frame` pixels square, with a logical screen of one pixel.
fn gif_with_a_larger_frame(frame: u32) -> Vec<u8> {
    let image = image::RgbaImage::from_pixel(frame, frame, image::Rgba([200, 30, 30, 255]));
    let mut out = std::io::Cursor::new(Vec::new());
    image::DynamicImage::from(image)
        .write_to(&mut out, image::ImageFormat::Gif)
        .expect("encodes a GIF");
    let mut gif = out.into_inner();
    // The logical screen's width and height, after the six bytes of the signature.
    gif[6..10].copy_from_slice(&[1, 0, 1, 0]);
    gif
}

#[test]
fn a_gif_frame_larger_than_its_screen_is_held_to_the_pixel_limit() {
    // The screen is one pixel, but the frame decoded is 50 by 50.
    let gif = gif_with_a_larger_frame(50);
    for (name, file) in [
        ("image.svg", svg_holding("image/gif", &gif, false)),
        ("pixels.svg", svg_holding("image/gif", &gif, true)),
        ("filter.svg", svg_filtering("image/gif", &gif)),
    ] {
        let mut options = RenderOptions::default();
        options.limits.max_image_pixels = 100;
        options.assets.files.insert(name.into(), file.into_bytes());
        let rendered = render_with(&format!("<img src='{name}'>"), &options);
        assert_eq!(
            rendered.warnings,
            ["an image in an SVG is 50×50 pixels, more than the limit `max_image_pixels` of 100"],
            "{name}"
        );
        assert!(rendered.rest_drawn, "{name}");
    }
}

#[test]
fn an_svg_in_fe_image_passes_the_same_guard() {
    let inner = format!(
        "<!DOCTYPE svg [<!ENTITY ext SYSTEM \"defs.ent\">]>{}",
        svg("<desc>&ext;</desc>")
    );
    let rendered = render_asset(
        "filter.svg",
        svg_filtering("image/svg+xml", inner.as_bytes()).as_bytes(),
    );
    assert_eq!(
        rendered.warnings,
        [
            "an SVG in an SVG was not drawn: the SVG declares the external entity `ext`, which \
             is not read"
        ]
    );
    assert!(rendered.rest_drawn);
}

#[test]
fn an_external_dtd_in_a_held_svg_is_named() {
    let inner = format!("<!DOCTYPE svg SYSTEM \"local.dtd\">{}", svg(""));
    let outer = svg_holding("image/svg+xml", inner.as_bytes(), false);
    let rendered = render_asset("outer.svg", outer.as_bytes());
    assert_eq!(
        rendered.warnings,
        ["an SVG names the external document type definition `local.dtd`, which was not read"]
    );
    assert!(rendered.svg_drawn);
    assert!(rendered.rest_drawn);
}

#[test]
fn shapes_of_enormous_radius_count_the_curves_they_are_read_into() {
    // One circle of radius 10^38 is read into some three million curves: refused before it
    // is read. One of radius 10 is drawn.
    for shape in [
        "<circle r='1e38' fill='red'/>",
        "<ellipse rx='1' ry='3e38' fill='red'/>",
        "<rect width='3e38' height='3e38' rx='3e38' fill='red'/>",
        "<path d='M0 0 A1e38 1e38 0 1 1 1 0' fill='red'/>",
    ] {
        assert_refused(
            &render_asset("round.svg", svg(shape).as_bytes()),
            &format!(
                "could not decode image `round.svg`: the SVG has more path segments than the \
                 limit `max_svg_path_segments` of {MAX_SVG_PATH_SEGMENTS}"
            ),
        );
    }
    assert_drawn(&render_asset(
        "round.svg",
        svg("<circle r='10' fill='none'/>").as_bytes(),
    ));
}

// What is not an SVG keeps its outcome.

#[test]
fn data_urls_that_are_not_svgs_keep_their_outcomes() {
    let png = png(4, 3);
    let good = format!("data:image/png;base64,{}", base64(&png));
    let rendered = render_with(&format!("<img src='{good}'>"), &RenderOptions::default());
    assert!(rendered.warnings.is_empty(), "{:?}", rendered.warnings);
    assert_eq!(rendered.images, 1);
    for (url, warning) in [
        (
            "data:image/png;base64,!!".to_owned(),
            "could not load image `data:image/png;base64,!!`".to_owned(),
        ),
        (
            format!("DATA:image/png;base64,{}", base64(&png)),
            format!(
                "could not load image `DATA:image/png;base64,{}`",
                base64(&png)
            ),
        ),
        (
            "data:image/png,100%zz".to_owned(),
            "could not load image `data:image/png,100%zz`".to_owned(),
        ),
        (
            "data:text/plain,hello".to_owned(),
            "could not decode image `data:text/plain,hello`: The image format could not be \
             determined"
                .to_owned(),
        ),
    ] {
        let rendered = render_with(&format!("<img src='{url}'>"), &RenderOptions::default());
        assert_eq!(rendered.warnings, [warning], "{url}");
        assert_eq!(rendered.images, 0, "{url}");
        assert!(rendered.rest_drawn, "{url}");
    }
}

#[test]
fn an_svg_in_a_data_url_of_another_type_is_found_by_its_content() {
    let file = svg("");
    let url = format!("data:text/plain;base64,{}", base64(file.as_bytes()));
    assert_drawn(&render_with(
        &format!("<img src='{url}'>"),
        &RenderOptions::default(),
    ));
}
