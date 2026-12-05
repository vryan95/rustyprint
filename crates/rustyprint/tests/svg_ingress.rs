//! What an SVG has to pass before it is drawn: its size in bytes, its encoding, its document
//! type declaration and entities, how deeply its elements nest, how many elements and path
//! segments it has, and the images it holds. Each test renders a whole document and checks
//! the warning, that the SVG is not drawn when it is refused, and that the rest of the page
//! is drawn.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::PathBuf;

use rustyprint::{Assets, Remote, RenderOptions, render};

/// The default limit on the size of one SVG, in bytes.
const MAX_SVG_BYTES: usize = 8 * 1024 * 1024;
/// The default limit on how deeply an SVG's elements nest.
const MAX_SVG_DEPTH: usize = 256;
/// The default limit on the elements of one SVG.
const MAX_SVG_ELEMENTS: usize = 100_000;
/// The default limit on the path segments of one SVG.
const MAX_SVG_PATH_SEGMENTS: usize = 2_000_000;

/// A box drawn after the image in every test, whose color shows the rest of the page drawn.
const MARK: &str = "<div style='width:10px;height:10px;background:#123456'></div>";
/// The color of the box.
const MARK_COLOR: [u8; 3] = [0x12, 0x34, 0x56];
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

/// The fill colors a PDF's pages set, as 8-bit channels.
fn fill_colors(pdf: &[u8]) -> Vec<[u8; 3]> {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    let mut colors = Vec::new();
    for page in doc.get_pages().values() {
        let content = doc.get_page_content(*page);
        let content = lopdf::content::Content::decode(&content).expect("operations");
        for operation in content.operations {
            if operation.operator == "rg" && operation.operands.len() == 3 {
                let channel = |i: usize| {
                    let value = operation.operands[i].as_float().unwrap_or(-1.0);
                    (value * 255.0).round() as u8
                };
                colors.push([channel(0), channel(1), channel(2)]);
            }
        }
    }
    colors
}

/// How many images a PDF holds.
fn image_count(pdf: &[u8]) -> usize {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    doc.objects
        .values()
        .filter_map(|object| object.as_stream().ok())
        .filter(|stream| {
            stream
                .dict
                .get(b"Subtype")
                .and_then(|s| s.as_name())
                .is_ok_and(|name| name == b"Image")
        })
        .count()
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
    assert_eq!(rendered.warnings, [warning]);
    assert!(!rendered.svg_drawn, "the refused SVG is not drawn");
    assert_eq!(rendered.images, 0, "nothing is drawn in its place");
    assert!(rendered.rest_drawn, "the rest of the page is drawn");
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

/// A directory of its own for one test, removed when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("svg-ingress-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("creates a directory");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(TABLE[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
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
    let image = image::RgbImage::from_pixel(width, height, image::Rgb([200, 30, 30]));
    let mut out = std::io::Cursor::new(Vec::new());
    image::DynamicImage::from(image)
        .write_to(&mut out, image::ImageFormat::Png)
        .expect("encodes a PNG");
    out.into_inner()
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
}

#[test]
fn a_remote_svg_under_the_byte_limit_is_drawn() {
    let addr = serve(svg("").into_bytes());
    let url = format!("http://{addr}/small.svg");
    assert_drawn(&render_with(
        &format!("<img src='{url}'>"),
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
}

#[test]
fn an_external_entity_without_references_is_refused() {
    let file = format!(
        "<!DOCTYPE svg [<!ENTITY ext PUBLIC \"-//X//Y\" \"file:///defs\">]>{}",
        svg("")
    );
    assert_refused(
        &render_asset("ext.svg", file.as_bytes()),
        "could not decode image `ext.svg`: the SVG declares the external entity `ext`, which \
         is not read",
    );
}

#[test]
fn a_parameter_entity_is_refused() {
    let file = format!(
        "<!DOCTYPE svg [<!ENTITY % p \"<!ENTITY q 'x'>\"> %p;]>{}",
        svg("")
    );
    assert_refused(
        &render_asset("param.svg", file.as_bytes()),
        "could not decode image `param.svg`: the SVG declares the parameter entity `p`, which \
         is not read",
    );
}

#[test]
fn an_entity_count_bomb_is_refused() {
    // Twenty thousand references to an entity of one character.
    let refs = "&a;".repeat(20_000);
    let file = format!(
        "<!DOCTYPE svg [<!ENTITY a \"x\">]>{}",
        svg(&format!("<desc>{refs}</desc>"))
    );
    assert_refused(
        &render_asset("count.svg", file.as_bytes()),
        "could not decode image `count.svg`: the SVG's entities expand to more references \
         than the limit of 10000",
    );
}

#[test]
fn a_nested_entity_bomb_is_refused() {
    let mut subset = String::from("<!ENTITY l0 \"lol\">");
    for level in 1..10 {
        let previous = format!("&l{};", level - 1);
        subset.push_str(&format!("<!ENTITY l{level} \"{}\">", previous.repeat(10)));
    }
    let file = format!("<!DOCTYPE svg [{subset}]>{}", svg("<desc>&l9;</desc>"));
    assert_refused(
        &render_asset("nested.svg", file.as_bytes()),
        "could not decode image `nested.svg`: the SVG's entities expand to more references \
         than the limit of 10000",
    );
}

#[test]
fn an_entity_size_bomb_is_refused() {
    // An entity of 200 KB, referenced twenty times: 4 MB of text from a file of 200 KB.
    let big = "x".repeat(200 * 1024);
    let refs = "&big;".repeat(20);
    let file = format!(
        "<!DOCTYPE svg [<!ENTITY big \"{big}\">]>{}",
        svg(&format!("<desc>{refs}</desc>"))
    );
    assert_refused(
        &render_asset("size.svg", file.as_bytes()),
        "could not decode image `size.svg`: the SVG's entities expand to more text than the \
         limit of 1048576 bytes",
    );
}

#[test]
fn a_quadratic_entity_bomb_in_attributes_is_refused() {
    // The same blow-up through attribute values, as in `<rect class="&big;&big;…">`.
    let big = "y".repeat(100 * 1024);
    let refs = "&big;".repeat(40);
    let file = format!(
        "<!DOCTYPE svg [<!ENTITY big \"{big}\">]>{}",
        svg(&format!("<g class=\"{refs}\"/>"))
    );
    assert_refused(
        &render_asset("attr.svg", file.as_bytes()),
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
    let file = format!(
        "<!DOCTYPE svg [<!ENTITY a \"&b;\"><!ENTITY b \"&a;\">]>{}",
        svg("<desc>&a;</desc>")
    );
    assert_refused(
        &render_asset("loop.svg", file.as_bytes()),
        "could not decode image `loop.svg`: the SVG's entity `a` refers to itself",
    );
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
    assert_refused(
        &render_asset("deep.svg", nested_groups(MAX_SVG_DEPTH + 1).as_bytes()),
        &format!(
            "could not decode image `deep.svg`: the SVG nests elements deeper than the limit \
             `max_svg_depth` of {MAX_SVG_DEPTH}"
        ),
    );
}

/// An SVG of `count` elements, the outermost `<svg>` and its fill included.
fn many_elements(count: usize) -> String {
    svg(&"<g/>".repeat(count - 2))
}

#[test]
fn an_svg_with_as_many_elements_as_the_limit_is_drawn() {
    assert_drawn(&render_asset(
        "many.svg",
        many_elements(MAX_SVG_ELEMENTS).as_bytes(),
    ));
}

#[test]
fn an_svg_with_more_elements_than_the_limit_is_refused() {
    assert_refused(
        &render_asset("many.svg", many_elements(MAX_SVG_ELEMENTS + 1).as_bytes()),
        &format!(
            "could not decode image `many.svg`: the SVG has more elements than the limit \
             `max_svg_elements` of {MAX_SVG_ELEMENTS}"
        ),
    );
}

/// The limit on XML nodes (elements, text and comments) the parser keeps for one SVG: four
/// for each element allowed, and 64 more.
const MAX_SVG_NODES: usize = MAX_SVG_ELEMENTS * 4 + 64;

#[test]
fn an_svg_whose_text_and_comments_fill_the_parser_is_refused() {
    // A text node and a comment for each element: within the limit on nodes.
    let filler = "<g/>x<!---->".repeat(MAX_SVG_ELEMENTS / 2);
    assert_drawn(&render_asset("nodes.svg", svg(&filler).as_bytes()));
    // Half as many elements as allowed, but eight other nodes for each.
    let filler = "x<!---->x<!---->x<!---->x<!----><g/>".repeat(MAX_SVG_ELEMENTS / 2);
    assert_refused(
        &render_asset("nodes.svg", svg(&filler).as_bytes()),
        &format!(
            "could not decode image `nodes.svg`: the SVG has more nodes (elements, text and \
             comments) than the limit of {MAX_SVG_NODES}, set by `max_svg_elements`"
        ),
    );
}

#[test]
fn an_svg_with_more_path_segments_than_the_limit_is_refused() {
    // Each `h1` is a segment, and so is the move: one more than the limit.
    let d = format!("M0 0{}", "h1".repeat(MAX_SVG_PATH_SEGMENTS));
    let file = svg(&format!("<path d='{d}' stroke='black'/>"));
    assert_refused(
        &render_asset("path.svg", file.as_bytes()),
        &format!(
            "could not decode image `path.svg`: the SVG has more path segments than the limit \
             `max_svg_path_segments` of {MAX_SVG_PATH_SEGMENTS}"
        ),
    );
}

#[test]
fn implicit_path_coordinates_count_as_segments() {
    // One `l` followed by pairs of numbers is a segment for each pair.
    let d = format!("M0 0l{}", " 1 1".repeat(MAX_SVG_PATH_SEGMENTS));
    let file = svg(&format!("<path d='{d}' stroke='black'/>"));
    assert_refused(
        &render_asset("implicit.svg", file.as_bytes()),
        &format!(
            "could not decode image `implicit.svg`: the SVG has more path segments than the \
             limit `max_svg_path_segments` of {MAX_SVG_PATH_SEGMENTS}"
        ),
    );
}

#[test]
fn polyline_points_count_as_segments() {
    let points = "1,1 ".repeat(MAX_SVG_PATH_SEGMENTS + 1);
    let file = svg(&format!("<polyline points='{points}' stroke='black'/>"));
    assert_refused(
        &render_asset("points.svg", file.as_bytes()),
        &format!(
            "could not decode image `points.svg`: the SVG has more path segments than the \
             limit `max_svg_path_segments` of {MAX_SVG_PATH_SEGMENTS}"
        ),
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
fn a_selector_list_counts_each_selector_against_every_element() {
    // One rule of 200 selectors for 100,000 elements: 200 entries tested and applied for
    // each element.
    let list = (0..200)
        .map(|i| format!(".c{i}"))
        .collect::<Vec<_>>()
        .join(",");
    let file = svg(&format!(
        "<style>{list}{{fill:red}}</style>{}",
        "<g/>".repeat(MAX_SVG_ELEMENTS - 4)
    ));
    assert_refused(
        &render_asset("list.svg", file.as_bytes()),
        "could not decode image `list.svg`: the SVG's style sheets would be checked against \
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

#[test]
fn a_selector_chaining_comments_is_refused_before_the_style_sheet_is_parsed() {
    // Close to a million comments one after another in a selector: the style sheet parser
    // would recurse once for each, which overflows the render's stack in a build that does
    // not turn the recursion into a loop. (More text than this has the SVG left blank as
    // too many glyphs before its style sheet is read.)
    let chain = "/**/".repeat(990_000);
    let file = svg(&format!("<style>g{chain}g{{fill:red}}</style>"));
    assert!(file.len() < MAX_SVG_BYTES);
    assert_refused(
        &render_asset("chain.svg", file.as_bytes()),
        "could not decode image `chain.svg`: a selector in the SVG's style sheets chains more \
         comments than the limit of 64",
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
fn an_element_with_as_many_attributes_as_the_limit_is_drawn() {
    let file = svg(&crowded_group(MAX_ELEMENT_ATTRIBUTES));
    assert_drawn(&render_asset("crowded.svg", file.as_bytes()));
}

#[test]
fn an_element_with_more_attributes_than_the_limit_is_refused_before_it_is_parsed() {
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

#[test]
fn an_element_with_too_many_attributes_in_an_entity_is_refused() {
    let file = format!(
        "<!DOCTYPE svg [<!ENTITY crowd \"{}\">]>{}",
        crowded_group(MAX_ELEMENT_ATTRIBUTES + 1),
        svg("&crowd;")
    );
    assert_refused(
        &render_asset("entity.svg", file.as_bytes()),
        &attributes_warning("entity.svg"),
    );
}

#[test]
fn attribute_like_text_in_comments_cdata_and_values_is_not_counted() {
    let many = " a=''".repeat(5_000);
    let file = svg(&format!(
        "<!--<g{many}>--><style><![CDATA[/*<g{many}>*/]]></style>\
         <desc>&lt;g{}</desc><g data-x=\"{}\"/><?pi <g{many}>?>",
        many.replace('\'', "\""),
        many.replace('\'', "")
    ));
    assert_drawn(&render_asset("text.svg", file.as_bytes()));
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
    let rendered = render_asset("bad.svg", svg("<g><rect></g>").as_bytes());
    assert_eq!(rendered.warnings.len(), 1, "{:?}", rendered.warnings);
    assert!(
        rendered.warnings[0].starts_with("could not decode image `bad.svg`: "),
        "{:?}",
        rendered.warnings
    );
    assert!(!rendered.svg_drawn);
    assert!(rendered.rest_drawn);
}

#[test]
fn a_truncated_svg_is_refused() {
    let full = svg("");
    for cut in [10, full.len() / 2, full.len() - 3] {
        let rendered = render_asset("cut.svg", &full.as_bytes()[..cut]);
        assert_eq!(rendered.warnings.len(), 1, "{cut}: {:?}", rendered.warnings);
        assert!(
            rendered.warnings[0].starts_with("could not decode image `cut.svg`: "),
            "{cut}: {:?}",
            rendered.warnings
        );
        assert!(!rendered.svg_drawn, "{cut}");
        assert!(rendered.rest_drawn, "{cut}");
    }
}

#[test]
fn binary_data_named_svg_is_refused_as_an_image() {
    let bytes: Vec<u8> = (0..4096u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    assert_refused(
        &render_asset("binary.svg", &bytes),
        "could not decode image `binary.svg`: The image format could not be determined",
    );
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

// S1 and S2: the routes an SVG image arrives by, and detection by content.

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
    let mut options = RenderOptions::default();
    options.limits.max_image_pixels = 10_000;
    options.assets.files.insert(
        "holds.svg".into(),
        svg_holding("image/png", &png_header(60_000), false).into_bytes(),
    );
    let rendered = render_with("<img src='holds.svg'>", &options);
    assert_eq!(
        rendered.warnings,
        [
            "an image in an SVG is 60000×60000 pixels, more than the limit `max_image_pixels` of \
          10000"
        ]
    );
    assert!(
        !rendered.svg_drawn,
        "an over-limit embedded raster refuses the entire SVG"
    );
    assert!(rendered.rest_drawn);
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
    // Met beside first, then inside: the second time it would be 258 deep.
    let (drawn, warnings) = held_twice(true);
    assert_eq!(
        warnings,
        [format!(
            "an SVG in an SVG was not drawn: the SVG nests elements deeper than the limit \
             `max_svg_depth` of {MAX_SVG_DEPTH}"
        )]
    );
    assert_eq!(drawn, 1, "drawn beside, not inside");
}

#[test]
fn a_held_svg_refused_deep_is_still_drawn_where_it_fits() {
    // Met inside first, where it is too deep, then beside, where it fits: the outcome is the
    // same as in the other order.
    assert_eq!(held_twice(false), held_twice(true));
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

#[test]
fn an_image_over_the_pixel_limit_in_fe_image_is_not_decoded() {
    let mut options = RenderOptions::default();
    options.limits.max_image_pixels = 10_000;
    options.assets.files.insert(
        "filter.svg".into(),
        svg_filtering("image/png", &png_header(60_000)).into_bytes(),
    );
    let rendered = render_with("<img src='filter.svg'>", &options);
    assert_eq!(
        rendered.warnings,
        [
            "an image in an SVG is 60000×60000 pixels, more than the limit `max_image_pixels` of \
          10000"
        ]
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

/// An SVG whose groups nest `levels` deep, with nothing else in them.
fn bare_nesting(levels: usize) -> String {
    format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>{}{}</svg>",
        "<g>".repeat(levels),
        "</g>".repeat(levels)
    )
}

#[test]
fn elements_nested_far_past_the_depth_limit_are_refused_without_overflowing() {
    // 300,000 levels: within the bytes and the parser's nodes, and walked without recursion
    // until the depth limit is passed.
    let file = bare_nesting(300_000);
    assert_refused(
        &render_asset("deep.svg", file.as_bytes()),
        &format!(
            "could not decode image `deep.svg`: the SVG nests elements deeper than the limit \
             `max_svg_depth` of {MAX_SVG_DEPTH}"
        ),
    );
    // A million levels: still within the bytes, but the parser stops at its limit on nodes.
    let file = bare_nesting(1_000_000);
    assert!(file.len() < MAX_SVG_BYTES);
    assert_refused(
        &render_asset("deep.svg", file.as_bytes()),
        &format!(
            "could not decode image `deep.svg`: the SVG has more nodes (elements, text and \
             comments) than the limit of {MAX_SVG_NODES}, set by `max_svg_elements`"
        ),
    );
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

#[test]
fn a_radius_in_another_namespace_does_not_hide_the_curves_read() {
    // Each circle is read with `r='1e12'`, some 150 curves, whatever the attribute in another
    // namespace before it says: 20,000 of them are past the limit.
    let circles = "<circle xmlns:f='urn:foreign' f:r='1' r='1e12' fill='none'/>".repeat(20_000);
    assert_refused(
        &render_asset("radii.svg", svg(&circles).as_bytes()),
        &format!(
            "could not decode image `radii.svg`: the SVG has more path segments than the \
             limit `max_svg_path_segments` of {MAX_SVG_PATH_SEGMENTS}"
        ),
    );
}

#[test]
fn one_path_arc_of_many_curves_is_refused_before_it_is_read() {
    // About 20,000 curves, a hundredth of the limit by number, but the parser moves its
    // buffered curves n²/2 times while reading them: charged for that, it is refused.
    let r = 20_000f64.powi(6) * 0.1 / 1.1163;
    let file = svg(&format!(
        "<path d='M0 0 A{r:e} {r:e} 0 1 1 {r:e} {r:e}' fill='none'/>"
    ));
    assert_refused(
        &render_asset("arc.svg", file.as_bytes()),
        &format!(
            "could not decode image `arc.svg`: the SVG has more path segments than the \
             limit `max_svg_path_segments` of {MAX_SVG_PATH_SEGMENTS}"
        ),
    );
}

// C3: what is not an SVG keeps its outcome.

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
