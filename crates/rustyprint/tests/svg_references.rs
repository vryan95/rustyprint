//! Security and reference-hardening tests for SVG content:
//! - X1: no network access from any element, attribute, style or processing instruction;
//! - X2: no direct file access from SVG content, including through the document asset loader;
//! - X3: same-document `#fragment` references and allowed `data:` URIs only;
//! - X5 / L2 / L4: `<use>` expansion limit (`max_svg_use_elements`), `<use>` cycles and chains,
//!   self- and mutually-referencing patterns/masks/clipPaths/filters/gradients/markers, and
//!   path-segment multiplication through `<use>`, `<marker>` and `<pattern>`;
//! - X9 / X10: `<script>`, `on*` event handlers, and SVG `<a>` links produce no PDF actions and
//!   never copy script content into the PDF;
//! - `<foreignObject>`: not drawn, warns, cannot restyle SVG siblings, and in inline `<svg>` has
//!   no effect on host layout, title, bookmarks, links/anchors, forms, writing-mode, stylesheets,
//!   or `:has()` matching.

use std::io::Write;
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use rustyprint::{Remote, RenderOptions, render};

/// A box drawn after the test SVG, proving the rest of the page still renders.
const MARK: &str = "<div style='width:10px;height:10px;background:#123456'></div>";
const MARK_COLOR: [u8; 3] = [0x12, 0x34, 0x56];
/// Safe sibling rectangle inside test SVGs.
const SAFE_COLOR: [u8; 3] = [0x1F, 0x4E, 0x9C];
/// Forbidden color that must NOT appear when an unsafe element/rule is refused.
const UNSAFE_COLOR: [u8; 3] = [0xDD, 0x22, 0x11];

/// A valid 1×1 green PNG as raw bytes.
fn one_by_one_png() -> Vec<u8> {
    let mut img = image::RgbaImage::new(1, 1);
    img.put_pixel(0, 0, image::Rgba([0x00, 0xCC, 0x44, 0xFF]));
    let mut out = Vec::new();
    let encoder = image::codecs::png::PngEncoder::new(&mut out);
    image::ImageEncoder::write_image(encoder, &img, 1, 1, image::ExtendedColorType::Rgba8).unwrap();
    out
}

/// Base64 data URL of a valid 1×1 blue PNG.
const DATA_PNG: &str = "data:image/png;base64,\
iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYPgPAAEDAQAIicLsAAAAAElFTkSuQmCC";

/// A local TCP listener that counts every connection attempt and closes it cleanly.
struct ProbeServer {
    port: u16,
    hits: Arc<AtomicUsize>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl ProbeServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hits_bg = hits.clone();
        let stop_bg = stop.clone();
        let thread = std::thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        hits_bg.fetch_add(1, Ordering::SeqCst);
                        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            port,
            hits,
            stop,
            thread: Some(thread),
        }
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }

    fn allow_options(&self) -> RenderOptions {
        let mut options = RenderOptions::default();
        let mut remote = Remote::allowing(["127.0.0.1"]);
        remote.allow_http = true;
        options.assets.remote = Some(remote);
        options
    }
}

impl Drop for ProbeServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Temporary directory cleaned up on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rustyprint-svg-refs-{label}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Counts pixels across all 8-bit RGB PDF Image XObjects matching `target` within `tolerance`
/// per channel (handles rasterized SVG fallbacks such as `<pattern>`).
fn pdf_rgb_image_pixel_count(pdf: &[u8], target: [u8; 3], tolerance: u8) -> usize {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    let mut matches = 0usize;
    for obj in doc.objects.values() {
        let Ok(stream) = obj.as_stream() else {
            continue;
        };
        let is_image = stream
            .dict
            .get(b"Subtype")
            .and_then(|s| s.as_name())
            .is_ok_and(|name| name == b"Image");
        if !is_image {
            continue;
        }
        let width = stream
            .dict
            .get(b"Width")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let height = stream
            .dict
            .get(b"Height")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        if width <= 0 || height <= 0 {
            continue;
        }
        let mut s = stream.clone();
        let _ = s.decompress();
        let expected_rgb = (width as usize)
            .saturating_mul(height as usize)
            .saturating_mul(3);
        if s.content.len() != expected_rgb {
            continue;
        }
        for px in s.content.as_chunks::<3>().0 {
            if px[0].abs_diff(target[0]) <= tolerance
                && px[1].abs_diff(target[1]) <= tolerance
                && px[2].abs_diff(target[2]) <= tolerance
            {
                matches += 1;
            }
        }
    }
    matches
}

/// All fill RGB colors set in page content streams.
fn fill_colors(pdf: &[u8]) -> Vec<[u8; 3]> {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    let mut colors = Vec::new();
    for page in doc.get_pages().values() {
        let content = doc.get_page_content(*page);
        let content = lopdf::content::Content::decode(&content).expect("operations");
        for operation in content.operations {
            if operation.operator == "rg" && operation.operands.len() == 3 {
                let ch = |i: usize| {
                    let v = operation.operands[i].as_float().unwrap_or(-1.0);
                    (v * 255.0).round() as u8
                };
                colors.push([ch(0), ch(1), ch(2)]);
            }
        }
    }
    colors
}

/// Count of PDF Image XObjects.
fn image_count(pdf: &[u8]) -> usize {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    doc.objects
        .values()
        .filter_map(|obj| obj.as_stream().ok())
        .filter(|stream| {
            stream
                .dict
                .get(b"Subtype")
                .and_then(|s| s.as_name())
                .is_ok_and(|name| name == b"Image")
        })
        .count()
}

/// Structural check: walks every dictionary and stream in the PDF and returns any forbidden
/// action keys (`/A`, `/URI`, `/JS`, `/JavaScript`, `/Launch`, `/OpenAction`, `/AA`, `/Annots`).
fn find_pdf_actions(pdf: &[u8]) -> Vec<String> {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    let mut found = Vec::new();
    let forbidden: &[&[u8]] = &[
        b"A",
        b"URI",
        b"JS",
        b"JavaScript",
        b"Launch",
        b"OpenAction",
        b"AA",
        b"Annots",
    ];
    fn walk_dict(
        dict: &lopdf::Dictionary,
        forbidden: &[&[u8]],
        found: &mut Vec<String>,
        depth: usize,
    ) {
        if depth > 32 {
            return;
        }
        for (k, v) in dict.iter() {
            if forbidden.contains(&k.as_slice()) {
                found.push(String::from_utf8_lossy(k).into_owned());
            }
            walk_obj(v, forbidden, found, depth + 1);
        }
    }
    fn walk_obj(obj: &lopdf::Object, forbidden: &[&[u8]], found: &mut Vec<String>, depth: usize) {
        if depth > 32 {
            return;
        }
        match obj {
            lopdf::Object::Dictionary(d) => walk_dict(d, forbidden, found, depth),
            lopdf::Object::Stream(s) => walk_dict(&s.dict, forbidden, found, depth),
            lopdf::Object::Array(arr) => {
                for item in arr {
                    walk_obj(item, forbidden, found, depth + 1);
                }
            }
            _ => {}
        }
    }
    for obj in doc.objects.values() {
        walk_obj(obj, forbidden, &mut found, 0);
    }
    found
}

/// Checks whether any decompressed PDF stream or raw PDF object contains `needle` (ASCII
/// case-insensitive).
fn pdf_contains_text(pdf: &[u8], needle: &str) -> bool {
    let lower_needle = needle.to_ascii_lowercase();
    if String::from_utf8_lossy(pdf)
        .to_ascii_lowercase()
        .contains(&lower_needle)
    {
        return true;
    }
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    for obj in doc.objects.values() {
        if let Ok(stream) = obj.as_stream() {
            let bytes = stream
                .decompressed_content()
                .unwrap_or_else(|_| stream.content.clone());
            if String::from_utf8_lossy(&bytes)
                .to_ascii_lowercase()
                .contains(&lower_needle)
            {
                return true;
            }
        }
    }
    false
}

/// Extracts the PDF `/Info` `/Title` string, if any.
fn pdf_title(pdf: &[u8]) -> Option<String> {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    let info_id = doc.trailer.get(b"Info").ok()?.as_reference().ok()?;
    let info = doc.get_dictionary(info_id).ok()?;
    let title = info.get(b"Title").ok()?.as_str().ok()?;
    Some(String::from_utf8_lossy(title).into_owned())
}

/// Whether the PDF catalog contains an `/Outlines` entry (bookmarks).
fn pdf_has_outlines(pdf: &[u8]) -> bool {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    doc.catalog()
        .ok()
        .and_then(|cat| cat.get(b"Outlines").ok())
        .is_some()
}

/// Renders an SVG both as `<img src='test.svg'>` (asset) and inline `<svg>`.
fn render_both(svg_markup: &str, base_options: &RenderOptions) -> [rustyprint::Output; 2] {
    let mut img_opts = base_options.clone();
    img_opts
        .assets
        .files
        .insert("test.svg".into(), svg_markup.as_bytes().to_vec());
    let as_img =
        render(&format!("<img src='test.svg'>{MARK}"), &img_opts).expect("image SVG renders");
    let as_inline =
        render(&format!("{svg_markup}{MARK}"), base_options).expect("inline SVG renders");
    [as_img, as_inline]
}

// ---------------------------------------------------------------------------
// 1. External network references (X1, X3, §10.3)
// ---------------------------------------------------------------------------

#[test]
fn external_image_href_and_xlink_href_are_refused() {
    let server = ProbeServer::start();
    let opts = server.allow_options();
    let urls = [
        format!("http://127.0.0.1:{}/img.png", server.port),
        "https://example.invalid/img.png".to_owned(),
        format!("//127.0.0.1:{}/proto.png", server.port),
    ];
    for url in &urls {
        for attr in ["href", "xlink:href"] {
            let svg = format!(
                "<svg xmlns='http://www.w3.org/2000/svg' \
                      xmlns:xlink='http://www.w3.org/1999/xlink' width='40' height='20'>\
                   <image {attr}='{url}' width='20' height='20'/>\
                   <rect x='20' width='20' height='20' fill='#1F4E9C'/>\
                 </svg>"
            );
            for (mode, out) in ["image", "inline"]
                .into_iter()
                .zip(render_both(&svg, &opts))
            {
                assert!(
                    !out.warnings.is_empty(),
                    "{mode} {attr}={url}: expected warning, got none"
                );
                assert_eq!(
                    image_count(&out.pdf),
                    0,
                    "{mode} {attr}={url}: external image must not be drawn"
                );
                let colors = fill_colors(&out.pdf);
                assert!(
                    colors.contains(&MARK_COLOR),
                    "{mode} {attr}={url}: rest of page must render"
                );
                assert!(
                    colors.contains(&SAFE_COLOR),
                    "{mode} {attr}={url}: safe sibling must render"
                );
            }
        }
    }
    assert_eq!(server.hits(), 0, "no network connection may be attempted");
}

#[test]
fn external_use_href_is_refused() {
    let server = ProbeServer::start();
    let opts = server.allow_options();
    let urls = [
        format!("http://127.0.0.1:{}/defs.svg#shape", server.port),
        "https://example.invalid/defs.svg#shape".to_owned(),
        format!("//127.0.0.1:{}/defs.svg#shape", server.port),
    ];
    for url in &urls {
        for attr in ["href", "xlink:href"] {
            let svg = format!(
                "<svg xmlns='http://www.w3.org/2000/svg' \
                      xmlns:xlink='http://www.w3.org/1999/xlink' width='40' height='20'>\
                   <use {attr}='{url}'/>\
                   <rect x='20' width='20' height='20' fill='#1F4E9C'/>\
                 </svg>"
            );
            for (mode, out) in ["image", "inline"]
                .into_iter()
                .zip(render_both(&svg, &opts))
            {
                assert!(
                    !out.warnings.is_empty(),
                    "{mode} <use {attr}={url}>: expected warning"
                );
                let colors = fill_colors(&out.pdf);
                assert!(colors.contains(&MARK_COLOR));
                assert!(colors.contains(&SAFE_COLOR));
            }
        }
    }
    assert_eq!(server.hits(), 0, "no network connection may be attempted");
}

#[test]
fn external_feimage_href_is_refused() {
    let server = ProbeServer::start();
    let opts = server.allow_options();
    let urls = [
        format!("http://127.0.0.1:{}/fe.png", server.port),
        "https://example.invalid/fe.png".to_owned(),
        format!("//127.0.0.1:{}/fe.png", server.port),
    ];
    for url in &urls {
        let svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' \
                  xmlns:xlink='http://www.w3.org/1999/xlink' width='40' height='20'>\
               <defs><filter id='f'><feImage href='{url}'/></filter></defs>\
               <rect width='20' height='20' filter='url(#f)'/>\
               <rect x='20' width='20' height='20' fill='#1F4E9C'/>\
             </svg>"
        );
        for (mode, out) in ["image", "inline"]
            .into_iter()
            .zip(render_both(&svg, &opts))
        {
            assert!(
                !out.warnings.is_empty(),
                "{mode} <feImage href={url}>: expected warning"
            );
            assert!(fill_colors(&out.pdf).contains(&MARK_COLOR));
        }
    }
    assert_eq!(server.hits(), 0, "no network connection may be attempted");
}

#[test]
fn external_link_href_is_refused_and_not_drawn() {
    let server = ProbeServer::start();
    let opts = server.allow_options();
    let urls = [
        format!("http://127.0.0.1:{}/page", server.port),
        "https://example.invalid/page".to_owned(),
        format!("//127.0.0.1:{}/page", server.port),
    ];
    for url in &urls {
        let svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
               <a href='{url}'><rect width='20' height='20' fill='#DD2211'/></a>\
               <rect x='20' width='20' height='20' fill='#1F4E9C'/>\
             </svg>"
        );
        for (mode, out) in ["image", "inline"]
            .into_iter()
            .zip(render_both(&svg, &opts))
        {
            assert!(
                !out.warnings.is_empty(),
                "{mode} <a href={url}>: expected warning"
            );
            let colors = fill_colors(&out.pdf);
            assert!(
                !colors.contains(&UNSAFE_COLOR),
                "{mode} <a href={url}>: external link subtree must not be drawn"
            );
            assert!(colors.contains(&SAFE_COLOR));
            assert!(colors.contains(&MARK_COLOR));
            assert!(
                find_pdf_actions(&out.pdf).is_empty(),
                "{mode}: SVG <a> must emit no PDF actions"
            );
        }
    }
    assert_eq!(server.hits(), 0);
}

#[test]
fn external_style_url_is_refused() {
    let server = ProbeServer::start();
    let opts = server.allow_options();
    let urls = [
        format!("http://127.0.0.1:{}/paint.svg#p", server.port),
        "https://example.invalid/paint.svg#p".to_owned(),
        format!("//127.0.0.1:{}/paint.svg#p", server.port),
    ];
    for url in &urls {
        let cases = [
            // Inline style attribute
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
                   <rect width='20' height='20' style='filter: url(\"{url}\")'/>\
                   <rect x='20' width='20' height='20' fill='#1F4E9C'/>\
                 </svg>"
            ),
            // <style> element
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
                   <style>.x {{ fill: url('{url}'); }}</style>\
                   <rect class='x' width='20' height='20'/>\
                   <rect x='20' width='20' height='20' fill='#1F4E9C'/>\
                 </svg>"
            ),
            // <style> with CDATA
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
                   <style><![CDATA[.x {{ mask: url({url}); }}]]></style>\
                   <rect class='x' width='20' height='20'/>\
                   <rect x='20' width='20' height='20' fill='#1F4E9C'/>\
                 </svg>"
            ),
        ];
        for (i, svg) in cases.iter().enumerate() {
            // Note: CDATA in HTML5 inline <svg> is handled as text/bogus comment by HTML parser,
            // so test CDATA on SVG image and the first two on both image and inline.
            if i == 2 {
                let mut img_opts = opts.clone();
                img_opts
                    .assets
                    .files
                    .insert("cdata.svg".into(), svg.as_bytes().to_vec());
                let out = render(&format!("<img src='cdata.svg'>{MARK}"), &img_opts).unwrap();
                assert!(!out.warnings.is_empty(), "CDATA {url}: expected warning");
                assert!(fill_colors(&out.pdf).contains(&MARK_COLOR));
            } else {
                for (mode, out) in ["image", "inline"].into_iter().zip(render_both(svg, &opts)) {
                    assert!(
                        !out.warnings.is_empty(),
                        "{mode} case {i} {url}: expected warning"
                    );
                    assert!(fill_colors(&out.pdf).contains(&MARK_COLOR));
                }
            }
        }
    }
    assert_eq!(server.hits(), 0);
}

#[test]
fn external_presentation_url_is_refused() {
    let server = ProbeServer::start();
    let opts = server.allow_options();
    let url = format!("http://127.0.0.1:{}/res.svg#r", server.port);
    for attr in [
        "fill",
        "stroke",
        "clip-path",
        "mask",
        "filter",
        "marker-start",
    ] {
        let svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
               <rect width='20' height='20' {attr}='url({url})'/>\
               <rect x='20' width='20' height='20' fill='#1F4E9C'/>\
             </svg>"
        );
        for (mode, out) in ["image", "inline"]
            .into_iter()
            .zip(render_both(&svg, &opts))
        {
            assert!(
                !out.warnings.is_empty(),
                "{mode} {attr}=url({url}): expected warning"
            );
            assert!(fill_colors(&out.pdf).contains(&MARK_COLOR));
        }
    }
    assert_eq!(server.hits(), 0);
}

#[test]
fn external_style_import_is_refused() {
    let server = ProbeServer::start();
    let opts = server.allow_options();
    let imports = [
        format!("@import url('http://127.0.0.1:{}/a.css');", server.port),
        "@import url('https://example.invalid/b.css');".to_owned(),
        format!("@import '//127.0.0.1:{}/c.css';", server.port),
    ];
    for rule in &imports {
        let svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>\
               <style>{rule}</style>\
               <rect width='20' height='20' fill='#1F4E9C'/>\
             </svg>"
        );
        for (mode, out) in ["image", "inline"]
            .into_iter()
            .zip(render_both(&svg, &opts))
        {
            assert!(
                !out.warnings.is_empty(),
                "{mode} {rule}: expected warning for @import"
            );
            assert!(fill_colors(&out.pdf).contains(&MARK_COLOR));
        }
    }
    assert_eq!(server.hits(), 0);
}

#[test]
fn external_font_face_source_is_refused() {
    let server = ProbeServer::start();
    let opts = server.allow_options();
    let urls = [
        format!("http://127.0.0.1:{}/font.woff2", server.port),
        "https://example.invalid/font.woff2".to_owned(),
        format!("//127.0.0.1:{}/font.ttf", server.port),
    ];
    for url in &urls {
        let svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
               <style>@font-face {{ font-family: Ext; src: url('{url}'); }}</style>\
               <text x='2' y='14' font-family='Ext'>Hi</text>\
               <rect x='20' width='20' height='20' fill='#1F4E9C'/>\
             </svg>"
        );
        for (mode, out) in ["image", "inline"]
            .into_iter()
            .zip(render_both(&svg, &opts))
        {
            assert!(
                !out.warnings.is_empty(),
                "{mode} @font-face {url}: expected warning"
            );
            assert!(fill_colors(&out.pdf).contains(&MARK_COLOR));
        }
    }
    assert_eq!(server.hits(), 0);
}

#[test]
fn external_xml_stylesheet_pi_is_refused() {
    let server = ProbeServer::start();
    let opts = server.allow_options();
    let urls = [
        format!("http://127.0.0.1:{}/s.css", server.port),
        "https://example.invalid/s.css".to_owned(),
        format!("//127.0.0.1:{}/s.css", server.port),
    ];
    for url in &urls {
        let svg = format!(
            "<?xml version='1.0'?>\
             <?xml-stylesheet type='text/css' href='{url}'?>\
             <svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>\
               <rect width='20' height='20' fill='#1F4E9C'/>\
             </svg>"
        );
        let mut img_opts = opts.clone();
        img_opts
            .assets
            .files
            .insert("pi.svg".into(), svg.as_bytes().to_vec());
        let out = render(&format!("<img src='pi.svg'>{MARK}"), &img_opts).unwrap();
        assert!(
            !out.warnings.is_empty(),
            "xml-stylesheet {url}: expected warning"
        );
        let colors = fill_colors(&out.pdf);
        assert!(colors.contains(&MARK_COLOR));
        assert!(colors.contains(&SAFE_COLOR));
    }
    assert_eq!(server.hits(), 0);
}

// ---------------------------------------------------------------------------
// 2. File references (X2, X3, §10.3)
// ---------------------------------------------------------------------------

#[test]
fn file_references_to_sentinel_are_refused() {
    let root = TempDir::new("file-sentinel");
    let assets_dir = root.0.join("assets");
    std::fs::create_dir_all(&assets_dir).unwrap();
    let sentinel = root.0.join("sentinel.png");
    std::fs::write(&sentinel, one_by_one_png()).unwrap();
    // Also place a file INSIDE the asset dir to verify X2/X3 refuses it from inside SVG too.
    let inside = assets_dir.join("inside.png");
    std::fs::write(&inside, one_by_one_png()).unwrap();

    let abs = sentinel.to_string_lossy().replace('\\', "/");
    let file_url = format!("file://{abs}");
    let encoded_abs = abs.replace('/', "%2F");
    let encoded_parent = "..%2Fsentinel.png".to_owned();
    let encoded_file_url = format!("file://{}", abs.replace("sentinel", "%73entinel"));

    let refs = [
        ("absolute", abs),
        ("parent-traversal", "../sentinel.png".to_owned()),
        ("file-url", file_url),
        ("percent-encoded-abs", encoded_abs),
        ("percent-encoded-parent", encoded_parent),
        ("percent-encoded-file-url", encoded_file_url),
        ("relative-inside-assets", "inside.png".to_owned()),
    ];

    let mut base_opts = RenderOptions::default();
    base_opts.assets.directory = Some(assets_dir.clone());
    base_opts
        .assets
        .files
        .insert("mapped.png".into(), one_by_one_png());

    for (label, href) in refs
        .into_iter()
        .chain([("mapped-asset", "mapped.png".to_owned())])
    {
        let svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
               <image href='{href}' width='20' height='20'/>\
               <rect x='20' width='20' height='20' fill='#1F4E9C'/>\
             </svg>"
        );
        for (mode, out) in ["image", "inline"]
            .into_iter()
            .zip(render_both(&svg, &base_opts))
        {
            assert!(
                !out.warnings.is_empty(),
                "{mode} {label} ({href}): expected refusal warning"
            );
            assert_eq!(
                image_count(&out.pdf),
                0,
                "{mode} {label} ({href}): sentinel/local image must not be drawn"
            );
            let colors = fill_colors(&out.pdf);
            assert!(colors.contains(&MARK_COLOR));
            assert!(colors.contains(&SAFE_COLOR));
        }
    }
}

// ---------------------------------------------------------------------------
// 3. <use> cycles, chains, exponential expansion, and max_svg_use_elements (X5, L2, L4)
// ---------------------------------------------------------------------------

#[test]
fn use_self_and_mutual_cycles_terminate_with_warning() {
    let cases = [
        (
            "self-cycle",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
               <g id='a'><use href='#a'/></g>\
               <rect x='20' width='20' height='20' fill='#1F4E9C'/>\
             </svg>",
        ),
        (
            "two-node-cycle",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
               <defs>\
                 <g id='a'><use href='#b'/></g>\
                 <g id='b'><use href='#a'/></g>\
               </defs>\
               <use href='#a'/>\
               <rect x='20' width='20' height='20' fill='#1F4E9C'/>\
             </svg>",
        ),
        (
            "three-node-cycle",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
               <defs>\
                 <g id='a'><use href='#b'/></g>\
                 <g id='b'><use href='#c'/></g>\
                 <g id='c'><use href='#a'/></g>\
               </defs>\
               <use href='#a'/>\
               <rect x='20' width='20' height='20' fill='#1F4E9C'/>\
             </svg>",
        ),
    ];
    let opts = RenderOptions::default();
    for (label, svg) in cases {
        for (mode, out) in ["image", "inline"].into_iter().zip(render_both(svg, &opts)) {
            assert!(
                out.warnings.iter().any(|w| w.contains("cycle")),
                "{mode} {label}: expected cycle warning, got {:?}",
                out.warnings
            );
            let colors = fill_colors(&out.pdf);
            assert!(colors.contains(&MARK_COLOR), "{mode} {label}: page renders");
            assert!(
                colors.contains(&SAFE_COLOR),
                "{mode} {label}: safe sibling renders"
            );
        }
    }
}

#[test]
fn use_long_chain_exceeds_depth_limit_while_shallow_copies_succeed() {
    let opts = RenderOptions::default();
    // 300-deep chain: XML depth is 3, effective <use> depth > 256.
    let mut defs = String::from("<rect id='u0' width='10' height='10' fill='#1F4E9C'/>");
    for i in 1..=300 {
        defs.push_str(&format!("<use id='u{i}' href='#u{}'/>", i - 1));
    }
    let chain = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>\
           <defs>{defs}</defs><use href='#u300'/></svg>"
    );
    for (mode, out) in ["image", "inline"]
        .into_iter()
        .zip(render_both(&chain, &opts))
    {
        assert!(
            out.warnings.iter().any(|w| w.contains("max_svg_depth")),
            "{mode}: expected max_svg_depth warning, got {:?}",
            out.warnings
        );
        let colors = fill_colors(&out.pdf);
        assert!(
            !colors.contains(&SAFE_COLOR),
            "{mode}: over-depth SVG must be skipped"
        );
        assert!(colors.contains(&MARK_COLOR));
    }

    // 500 independent shallow copies of one element: depth is 3, well within 256.
    let shallow_uses: String = (0..500)
        .map(|i| format!("<use href='#s' x='{}'/>", i % 20))
        .collect();
    let shallow = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>\
           <defs><rect id='s' width='1' height='1' fill='#1F4E9C'/></defs>{shallow_uses}</svg>"
    );
    for (mode, out) in ["image", "inline"]
        .into_iter()
        .zip(render_both(&shallow, &opts))
    {
        assert!(
            out.warnings.is_empty(),
            "{mode}: independent shallow copies must not warn, got {:?}",
            out.warnings
        );
        let colors = fill_colors(&out.pdf);
        assert!(colors.contains(&SAFE_COLOR));
        assert!(colors.contains(&MARK_COLOR));
    }
}

#[test]
fn use_exponential_expansion_is_refused_before_conversion() {
    let mut defs = String::from("<g id='g0'><rect width='1' height='1' fill='#1F4E9C'/></g>");
    for level in 1..=6 {
        defs.push_str(&format!("<g id='g{level}'>"));
        for _ in 0..10 {
            defs.push_str(&format!("<use href='#g{}'/>", level - 1));
        }
        defs.push_str("</g>");
    }
    let svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>\
           <defs>{defs}</defs><use href='#g6'/></svg>"
    );
    let opts = RenderOptions::default();
    for (mode, out) in ["image", "inline"]
        .into_iter()
        .zip(render_both(&svg, &opts))
    {
        assert!(
            out.warnings
                .iter()
                .any(|w| w.contains("max_svg_use_elements")),
            "{mode}: expected max_svg_use_elements warning, got {:?}",
            out.warnings
        );
        let colors = fill_colors(&out.pdf);
        assert!(
            !colors.contains(&SAFE_COLOR),
            "{mode}: bomb must be skipped"
        );
        assert!(colors.contains(&MARK_COLOR));
    }
}

#[test]
fn use_expansion_just_under_and_just_over_limit() {
    // A <g id='b'> with 99 <g/> children = 100 elements.
    // 1,000 <use href='#b'/> instantiates exactly 100,000 elements (at limit).
    // Adding 1 more <use href='#r'/> of a 1-element <rect id='r'/> = 100,001 (1 over limit).
    let inner = "<g/>".repeat(99);
    let uses = "<use href='#b'/>".repeat(1_000);
    let at_limit = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>\
           <defs><g id='b'>{inner}</g><rect id='r' width='5' height='5' fill='#1F4E9C'/></defs>\
           {uses}<rect width='20' height='20' fill='#1F4E9C'/></svg>"
    );
    let over_limit = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>\
           <defs><g id='b'>{inner}</g><rect id='r' width='5' height='5' fill='#1F4E9C'/></defs>\
           {uses}<use href='#r'/><rect width='20' height='20' fill='#1F4E9C'/></svg>"
    );
    let opts = RenderOptions::default();

    let mut at_opts = opts.clone();
    at_opts
        .assets
        .files
        .insert("at.svg".into(), at_limit.into_bytes());
    let at_out = render(&format!("<img src='at.svg'>{MARK}"), &at_opts).unwrap();
    assert!(
        at_out.warnings.is_empty(),
        "at limit (100,000) must succeed without warnings: {:?}",
        at_out.warnings
    );
    assert!(fill_colors(&at_out.pdf).contains(&SAFE_COLOR));

    let mut over_opts = opts.clone();
    over_opts
        .assets
        .files
        .insert("over.svg".into(), over_limit.into_bytes());
    let over_out = render(&format!("<img src='over.svg'>{MARK}"), &over_opts).unwrap();
    assert!(
        over_out
            .warnings
            .iter()
            .any(|w| w.contains("max_svg_use_elements")),
        "over limit (100,001) must warn with max_svg_use_elements: {:?}",
        over_out.warnings
    );
    let colors = fill_colors(&over_out.pdf);
    assert!(!colors.contains(&SAFE_COLOR));
    assert!(colors.contains(&MARK_COLOR));
}

// ---------------------------------------------------------------------------
// 4. Self-referencing and mutually-referencing resources (X5, §10.3)
// ---------------------------------------------------------------------------

#[test]
fn self_and_mutual_pattern_references_terminate_with_warning() {
    let cases = [
        (
            "self-fill",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
               <defs><pattern id='p' width='10' height='10' patternUnits='userSpaceOnUse'>\
                 <rect width='10' height='10' fill='url(#p)'/>\
               </pattern></defs>\
               <rect width='20' height='20' fill='url(#p)'/>\
               <rect x='20' width='20' height='20' fill='#1F4E9C'/>\
             </svg>",
        ),
        (
            "self-href",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
               <defs><pattern id='p' href='#p' width='10' height='10'/></defs>\
               <rect width='20' height='20' fill='url(#p)'/>\
               <rect x='20' width='20' height='20' fill='#1F4E9C'/>\
             </svg>",
        ),
        (
            "mutual",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
               <defs>\
                 <pattern id='p1' width='10' height='10' patternUnits='userSpaceOnUse'>\
                   <rect width='10' height='10' fill='url(#p2)'/></pattern>\
                 <pattern id='p2' width='10' height='10' patternUnits='userSpaceOnUse'>\
                   <rect width='10' height='10' fill='url(#p1)'/></pattern>\
               </defs>\
               <rect width='20' height='20' fill='url(#p1)'/>\
               <rect x='20' width='20' height='20' fill='#1F4E9C'/>\
             </svg>",
        ),
    ];
    let opts = RenderOptions::default();
    for (label, svg) in cases {
        let mut o = opts.clone();
        o.assets
            .files
            .insert("p.svg".into(), svg.as_bytes().to_vec());
        let out = render(&format!("<img src='p.svg'>{MARK}"), &o).unwrap();
        assert!(
            out.warnings.iter().any(|w| w.contains("cycle")),
            "{label}: expected cycle warning, got {:?}",
            out.warnings
        );
        assert!(fill_colors(&out.pdf).contains(&MARK_COLOR));
    }
}

#[test]
fn self_and_mutual_mask_references_terminate_with_warning() {
    let cases = [
        (
            "self",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
               <defs><mask id='m' mask='url(#m)'><rect width='20' height='20' fill='white'/></mask></defs>\
               <rect width='20' height='20' fill='#1F4E9C' mask='url(#m)'/>\
             </svg>",
        ),
        (
            "mutual",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
               <defs>\
                 <mask id='m1'><rect width='20' height='20' fill='white' mask='url(#m2)'/></mask>\
                 <mask id='m2'><rect width='20' height='20' fill='white' mask='url(#m1)'/></mask>\
               </defs>\
               <rect width='20' height='20' fill='#1F4E9C' mask='url(#m1)'/>\
             </svg>",
        ),
    ];
    let opts = RenderOptions::default();
    for (label, svg) in cases {
        let mut o = opts.clone();
        o.assets
            .files
            .insert("m.svg".into(), svg.as_bytes().to_vec());
        let out = render(&format!("<img src='m.svg'>{MARK}"), &o).unwrap();
        assert!(
            out.warnings.iter().any(|w| w.contains("cycle")),
            "{label}: expected cycle warning, got {:?}",
            out.warnings
        );
        assert!(fill_colors(&out.pdf).contains(&MARK_COLOR));
    }
}

#[test]
fn self_and_mutual_clip_path_references_terminate_with_warning() {
    let cases = [
        (
            "self",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
               <defs><clipPath id='c' clip-path='url(#c)'><rect width='20' height='20'/></clipPath></defs>\
               <rect width='20' height='20' fill='#1F4E9C' clip-path='url(#c)'/>\
             </svg>",
        ),
        (
            "mutual",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
               <defs>\
                 <clipPath id='c1'><rect width='20' height='20' clip-path='url(#c2)'/></clipPath>\
                 <clipPath id='c2'><rect width='20' height='20' clip-path='url(#c1)'/></clipPath>\
               </defs>\
               <rect width='20' height='20' fill='#1F4E9C' clip-path='url(#c1)'/>\
             </svg>",
        ),
    ];
    let opts = RenderOptions::default();
    for (label, svg) in cases {
        let mut o = opts.clone();
        o.assets
            .files
            .insert("c.svg".into(), svg.as_bytes().to_vec());
        let out = render(&format!("<img src='c.svg'>{MARK}"), &o).unwrap();
        assert!(
            out.warnings.iter().any(|w| w.contains("cycle")),
            "{label}: expected cycle warning, got {:?}",
            out.warnings
        );
        assert!(fill_colors(&out.pdf).contains(&MARK_COLOR));
    }
}

#[test]
fn self_and_mutual_filter_references_terminate_with_warning() {
    let cases = [
        (
            "self-href",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
               <defs><filter id='f' href='#f'/></defs>\
               <rect width='20' height='20' fill='#1F4E9C' filter='url(#f)'/>\
             </svg>",
        ),
        (
            "feimage-cycle",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
               <defs><filter id='f'><feImage href='#target'/></filter></defs>\
               <g id='target' filter='url(#f)'><rect width='20' height='20' fill='#1F4E9C'/></g>\
             </svg>",
        ),
    ];
    let opts = RenderOptions::default();
    for (label, svg) in cases {
        let mut o = opts.clone();
        o.assets
            .files
            .insert("f.svg".into(), svg.as_bytes().to_vec());
        let out = render(&format!("<img src='f.svg'>{MARK}"), &o).unwrap();
        assert!(
            out.warnings.iter().any(|w| w.contains("cycle")),
            "{label}: expected cycle warning, got {:?}",
            out.warnings
        );
        assert!(fill_colors(&out.pdf).contains(&MARK_COLOR));
    }
}

#[test]
fn self_and_mutual_gradient_references_terminate_with_warning() {
    let cases = [
        (
            "linear-self",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
               <defs><linearGradient id='g' href='#g'/></defs>\
               <rect width='20' height='20' fill='url(#g)'/>\
               <rect x='20' width='20' height='20' fill='#1F4E9C'/>\
             </svg>",
        ),
        (
            "radial-mutual",
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
               <defs>\
                 <radialGradient id='g1' href='#g2'/>\
                 <radialGradient id='g2' href='#g1'/>\
               </defs>\
               <rect width='20' height='20' fill='url(#g1)'/>\
               <rect x='20' width='20' height='20' fill='#1F4E9C'/>\
             </svg>",
        ),
    ];
    let opts = RenderOptions::default();
    for (label, svg) in cases {
        let mut o = opts.clone();
        o.assets
            .files
            .insert("g.svg".into(), svg.as_bytes().to_vec());
        let out = render(&format!("<img src='g.svg'>{MARK}"), &o).unwrap();
        assert!(
            out.warnings.iter().any(|w| w.contains("cycle")),
            "{label}: expected cycle warning, got {:?}",
            out.warnings
        );
        assert!(fill_colors(&out.pdf).contains(&MARK_COLOR));
    }
}

#[test]
fn self_and_mutual_marker_references_terminate_with_warning() {
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
                 <defs><marker id='mk' markerWidth='4' markerHeight='4'>\
                   <path d='M0 0 L4 4' stroke='black' marker-start='url(#mk)'/>\
                 </marker></defs>\
                 <path d='M0 10 L20 10' stroke='black' marker-start='url(#mk)'/>\
                 <rect x='20' width='20' height='20' fill='#1F4E9C'/>\
               </svg>";
    let mut o = RenderOptions::default();
    o.assets
        .files
        .insert("mk.svg".into(), svg.as_bytes().to_vec());
    let out = render(&format!("<img src='mk.svg'>{MARK}"), &o).unwrap();
    assert!(
        out.warnings.iter().any(|w| w.contains("cycle")),
        "expected cycle warning for marker, got {:?}",
        out.warnings
    );
    assert!(fill_colors(&out.pdf).contains(&MARK_COLOR));
}

#[test]
fn deep_linked_effect_chain_is_refused_before_conversion() {
    let mut defs = String::from("<mask id='m0'><rect width='20' height='20' fill='white'/></mask>");
    for i in 1..=10 {
        defs.push_str(&format!(
            "<mask id='m{i}' mask='url(#m{})'><rect width='20' height='20' fill='white'/></mask>",
            i - 1
        ));
    }
    let svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>\
           <defs>{defs}</defs><rect width='20' height='20' fill='#1F4E9C' mask='url(#m10)'/></svg>"
    );
    let mut o = RenderOptions::default();
    o.assets.files.insert("chain.svg".into(), svg.into_bytes());
    let out = render(&format!("<img src='chain.svg'>{MARK}"), &o).unwrap();
    assert!(
        out.warnings.iter().any(|w| w.contains("chains linked")),
        "expected effect chain depth warning, got {:?}",
        out.warnings
    );
    let colors = fill_colors(&out.pdf);
    assert!(!colors.contains(&SAFE_COLOR));
    assert!(colors.contains(&MARK_COLOR));
}

// ---------------------------------------------------------------------------
// 5. Path-segment limit after <use>, <marker>, and <pattern> repetition
// ---------------------------------------------------------------------------

#[test]
fn path_segments_multiplied_by_use_are_refused_before_conversion() {
    // 2,000 segments in one path × 1,100 <use> = 2,202,000 > 2,000,000.
    // Note: use count is only 1,100 (well under max_svg_use_elements = 100,000).
    let path = "l1 1".repeat(2_000);
    let uses = "<use href='#p'/>".repeat(1_100);
    let svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>\
           <defs><path id='p' d='M0 0{path}' fill='none' stroke='#1F4E9C'/></defs>\
           {uses}<rect width='20' height='20' fill='#1F4E9C'/></svg>"
    );
    let mut opts = RenderOptions::default();
    opts.assets
        .files
        .insert("use-seg.svg".into(), svg.into_bytes());
    let out = render(&format!("<img src='use-seg.svg'>{MARK}"), &opts).unwrap();
    assert!(
        out.warnings
            .iter()
            .any(|w| w.contains("max_svg_path_segments")),
        "expected max_svg_path_segments warning, got {:?}",
        out.warnings
    );
    let colors = fill_colors(&out.pdf);
    assert!(!colors.contains(&SAFE_COLOR));
    assert!(colors.contains(&MARK_COLOR));
}

#[test]
fn path_segments_multiplied_by_marker_are_refused_before_conversion() {
    // Marker with 1,500 segments placed via marker-mid on a path with 1,500 vertices
    // = > 2,250,000 segments > 2,000,000.
    let marker_path = "l1 0".repeat(1_500);
    let host_path = "l1 1".repeat(1_500);
    let svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>\
           <defs><marker id='m' markerWidth='4' markerHeight='4'>\
             <path d='M0 0{marker_path}' stroke='black'/></marker></defs>\
           <path d='M0 0{host_path}' fill='none' stroke='black' marker-mid='url(#m)'/>\
           <rect width='20' height='20' fill='#1F4E9C'/></svg>"
    );
    let mut opts = RenderOptions::default();
    opts.assets
        .files
        .insert("mk-seg.svg".into(), svg.into_bytes());
    let out = render(&format!("<img src='mk-seg.svg'>{MARK}"), &opts).unwrap();
    assert!(
        out.warnings
            .iter()
            .any(|w| w.contains("max_svg_path_segments")),
        "expected max_svg_path_segments warning for marker repetition, got {:?}",
        out.warnings
    );
    let colors = fill_colors(&out.pdf);
    assert!(!colors.contains(&SAFE_COLOR));
    assert!(colors.contains(&MARK_COLOR));
}

#[test]
fn path_segments_multiplied_by_pattern_are_refused_before_conversion() {
    // Pattern with 2,000 segments referenced by 1,100 shapes = > 2,200,000 segments > 2,000,000.
    let pat_path = "l1 0".repeat(2_000);
    let rects = "<rect width='5' height='5' fill='url(#pat)'/>".repeat(1_100);
    let svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>\
           <defs><pattern id='pat' width='10' height='10' patternUnits='userSpaceOnUse'>\
             <path d='M0 0{pat_path}' stroke='black'/></pattern></defs>\
           {rects}<rect width='20' height='20' fill='#1F4E9C'/></svg>"
    );
    let mut opts = RenderOptions::default();
    opts.assets
        .files
        .insert("pat-seg.svg".into(), svg.into_bytes());
    let out = render(&format!("<img src='pat-seg.svg'>{MARK}"), &opts).unwrap();
    assert!(
        out.warnings
            .iter()
            .any(|w| w.contains("max_svg_path_segments")),
        "expected max_svg_path_segments warning for pattern repetition, got {:?}",
        out.warnings
    );
    let colors = fill_colors(&out.pdf);
    assert!(!colors.contains(&SAFE_COLOR));
    assert!(colors.contains(&MARK_COLOR));
}

// ---------------------------------------------------------------------------
// 6. <script>, on* handlers, and zero PDF actions (X9, X10, §10.3)
// ---------------------------------------------------------------------------

#[test]
fn script_element_is_inert_and_absent_from_pdf() {
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>\
                 <script>SENTINEL_SCRIPT_PAYLOAD_98765()</script>\
                 <rect width='20' height='20' fill='#1F4E9C'/>\
               </svg>";
    let opts = RenderOptions::default();
    for (mode, out) in ["image", "inline"].into_iter().zip(render_both(svg, &opts)) {
        assert!(
            out.warnings.iter().any(|w| w.contains("<script>")),
            "{mode}: expected <script> warning, got {:?}",
            out.warnings
        );
        assert!(
            find_pdf_actions(&out.pdf).is_empty(),
            "{mode}: PDF must contain no actions"
        );
        assert!(
            !pdf_contains_text(&out.pdf, "SENTINEL_SCRIPT_PAYLOAD_98765"),
            "{mode}: script payload must not appear in PDF"
        );
        assert!(
            !pdf_contains_text(&out.pdf, "<script"),
            "{mode}: <script tag must not appear in PDF"
        );
        let colors = fill_colors(&out.pdf);
        assert!(colors.contains(&SAFE_COLOR));
        assert!(colors.contains(&MARK_COLOR));
    }
}

#[test]
fn event_handler_attributes_are_inert_and_absent_from_pdf() {
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20' \
                    onload='SENTINEL_ONLOAD_111()'>\
                 <rect width='20' height='20' fill='#1F4E9C' \
                       onclick='SENTINEL_ONCLICK_222()' onmouseover='SENTINEL_ONOVER_333()'/>\
               </svg>";
    let opts = RenderOptions::default();
    for (mode, out) in ["image", "inline"].into_iter().zip(render_both(svg, &opts)) {
        assert!(
            out.warnings
                .iter()
                .any(|w| w.contains("onload") || w.contains("onclick")),
            "{mode}: expected event handler warning, got {:?}",
            out.warnings
        );
        assert!(find_pdf_actions(&out.pdf).is_empty());
        for marker in [
            "SENTINEL_ONLOAD_111",
            "SENTINEL_ONCLICK_222",
            "SENTINEL_ONOVER_333",
        ] {
            assert!(
                !pdf_contains_text(&out.pdf, marker),
                "{mode}: handler marker {marker} must not appear in PDF"
            );
        }
        let colors = fill_colors(&out.pdf);
        assert!(colors.contains(&SAFE_COLOR));
        assert!(colors.contains(&MARK_COLOR));
    }
}

#[test]
fn same_document_svg_link_emits_no_pdf_actions() {
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>\
                 <a href='#local'><rect id='local' width='20' height='20' fill='#1F4E9C'/></a>\
               </svg>";
    let opts = RenderOptions::default();
    for (mode, out) in ["image", "inline"].into_iter().zip(render_both(svg, &opts)) {
        assert!(
            find_pdf_actions(&out.pdf).is_empty(),
            "{mode}: SVG <a> must emit zero PDF actions"
        );
        let colors = fill_colors(&out.pdf);
        assert!(colors.contains(&SAFE_COLOR));
        assert!(colors.contains(&MARK_COLOR));
    }
}

// ---------------------------------------------------------------------------
// 7. <foreignObject> in SVG image and inline <svg> (item 6, §10.3)
// ---------------------------------------------------------------------------

#[test]
fn foreign_object_in_svg_image_is_not_drawn_and_cannot_restyle_siblings() {
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
                 <foreignObject width='20' height='20'>\
                   <div xmlns='http://www.w3.org/1999/xhtml'>\
                     <style>rect { fill: #DD2211 !important; }</style>\
                     <p style='background:#DD2211'>FOREIGN_HIDDEN_TEXT</p>\
                   </div>\
                 </foreignObject>\
                 <rect x='20' width='20' height='20' fill='#1F4E9C'/>\
               </svg>";
    let mut opts = RenderOptions::default();
    opts.assets
        .files
        .insert("fo.svg".into(), svg.as_bytes().to_vec());
    let out = render(&format!("<img src='fo.svg'>{MARK}"), &opts).unwrap();
    assert!(
        out.warnings.iter().any(|w| w.contains("<foreignObject>")),
        "expected <foreignObject> warning, got {:?}",
        out.warnings
    );
    let colors = fill_colors(&out.pdf);
    assert!(
        !colors.contains(&UNSAFE_COLOR),
        "style inside <foreignObject> must not restyle sibling <rect>"
    );
    assert!(
        !pdf_contains_text(&out.pdf, "FOREIGN_HIDDEN_TEXT"),
        "<foreignObject> HTML text must not appear in PDF"
    );
    assert!(colors.contains(&SAFE_COLOR));
    assert!(colors.contains(&MARK_COLOR));
}

#[test]
fn foreign_object_in_inline_svg_has_no_host_page_effects() {
    let server = ProbeServer::start();
    let opts = server.allow_options();
    let leak_css = format!("http://127.0.0.1:{}/leak.css", server.port);
    let leak_img = format!("http://127.0.0.1:{}/leak.png", server.port);
    let leak_has = format!("http://127.0.0.1:{}/has.png", server.port);

    // 1. Title, bookmarks, links/anchors, image maps, styles, writing-mode, and :has()
    let html = format!(
        "<!doctype html><html><head>\
           <style>\
             body:has(.foreign-marker) #has-probe {{ background: #DD2211; background-image: url('{leak_has}'); }}\
             #has-probe {{ width: 10px; height: 10px; }}\
           </style>\
         </head><body>\
           <svg width='40' height='20'>\
             <foreignObject width='20' height='20'>\
               <title>HIJACKED_TITLE</title>\
               <base href='http://127.0.0.1:{port}/'>\
               <link rel='stylesheet' href='{leak_css}'>\
               <style>body {{ background: #DD2211 !important; }}</style>\
               <h1 style='writing-mode: vertical-rl'>HIJACKED_BOOKMARK</h1>\
               <div class='foreign-marker' id='anchor-target'>FOREIGN_TEXT</div>\
               <a href='https://example.invalid/foreign-link'>LINK</a>\
               <img src='{leak_img}'>\
               <map name='m'><area shape='rect' coords='0,0,20,20' href='https://example.invalid/area'></map>\
             </foreignObject>\
             <rect x='20' width='20' height='20' fill='#1F4E9C'/>\
           </svg>\
           <div id='has-probe'></div>\
           <img src='{DATA_PNG}' width='20' height='20' usemap='#m'>\
           {MARK}\
         </body></html>",
        port = server.port,
    );
    let out = render(&html, &opts).unwrap();
    assert!(
        out.warnings.iter().any(|w| w.contains("<foreignObject>")),
        "expected <foreignObject> warning, got {:?}",
        out.warnings
    );
    assert_eq!(
        server.hits(),
        0,
        "nothing inside <foreignObject> or :has(.foreign-marker) may trigger network requests"
    );
    assert_eq!(
        pdf_title(&out.pdf),
        None,
        "<title> inside <foreignObject> must not set PDF /Title"
    );
    assert!(
        !pdf_has_outlines(&out.pdf),
        "<h1> inside <foreignObject> must not create PDF bookmarks"
    );
    assert!(
        find_pdf_actions(&out.pdf).is_empty(),
        "<a> and <map><area> inside <foreignObject> must not create PDF links"
    );
    let colors = fill_colors(&out.pdf);
    assert!(
        !colors.contains(&UNSAFE_COLOR),
        "<style> and :has(.foreign-marker) inside <foreignObject> must not paint host elements"
    );
    assert!(colors.contains(&SAFE_COLOR));
    assert!(colors.contains(&MARK_COLOR));
}

#[test]
fn foreign_object_in_inline_svg_cannot_affect_host_forms() {
    // Host radio 'r1' is checked; a second checked radio of the same name inside <foreignObject>
    // must NOT uncheck 'r1'. An invalid required input inside <foreignObject> inside a host
    // <form> must NOT make the host <form> match :invalid.
    let html = "<!doctype html><html><head><style>\
                  input#r1:checked { background: #1F4E9C; width: 10px; height: 10px; appearance: none; }\
                  input#r1:not(:checked) { background: #DD2211; width: 10px; height: 10px; appearance: none; }\
                  form#f:invalid { background: #DD2211; }\
                  form#f:valid { background: #1F4E9C; }\
                  button#b1:default { background: #1F4E9C; }\
                  button#b1:not(:default) { background: #DD2211; }\
                </style></head><body>\
                  <form id='f'>\
                    <input id='r1' type='radio' name='grp' checked>\
                    <svg width='20' height='20'>\
                      <foreignObject width='20' height='20'>\
                        <button type='submit' form='f'>HIJACK_DEFAULT</button>\
                        <input type='radio' name='grp' checked>\
                        <input required>\
                      </foreignObject>\
                    </svg>\
                    <button id='b1' type='submit'>OK</button>\
                  </form>\
                </body></html>";
    let out = render(&format!("{html}{MARK}"), &RenderOptions::default()).unwrap();
    assert!(
        out.warnings.iter().any(|w| w.contains("<foreignObject>")),
        "expected <foreignObject> warning, got {:?}",
        out.warnings
    );
    let colors = fill_colors(&out.pdf);
    assert!(
        !colors.contains(&UNSAFE_COLOR),
        "form controls inside <foreignObject> must not alter host radio/default/validity state"
    );
    assert!(colors.contains(&SAFE_COLOR));
    assert!(colors.contains(&MARK_COLOR));
}

// ---------------------------------------------------------------------------
// 8. Positive controls: ordinary SVG drawings still work
// ---------------------------------------------------------------------------

#[test]
fn ordinary_same_document_references_and_data_png_still_work() {
    let uses: String = (0..100)
        .map(|i| {
            format!(
                "<use href='#sym' x='{}' y='{}' width='4' height='4'/>",
                (i % 10) * 5,
                (i / 10) * 5
            )
        })
        .collect();
    let pat_color: [u8; 3] = [0x2A, 0x7B, 0x3F];
    let svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='60'>\
           <defs>\
             <symbol id='sym' viewBox='0 0 4 4'><rect width='4' height='4' fill='#1F4E9C'/></symbol>\
             <linearGradient id='grad'><stop offset='0' stop-color='#1F4E9C'/><stop offset='1' stop-color='#123456'/></linearGradient>\
             <pattern id='pat' width='5' height='5' patternUnits='userSpaceOnUse'>\
               <rect width='5' height='5' fill='#2A7B3F'/></pattern>\
           </defs>\
           {uses}\
           <rect x='60' y='0' width='20' height='20' fill='url(#grad)'/>\
           <rect x='85' y='0' width='20' height='20' fill='url(#pat)'/>\
           <image href='{DATA_PNG}' x='60' y='25' width='20' height='20'/>\
         </svg>"
    );
    let opts = RenderOptions::default();
    for (mode, out) in ["image", "inline"]
        .into_iter()
        .zip(render_both(&svg, &opts))
    {
        assert!(
            out.warnings.is_empty(),
            "{mode}: ordinary SVG must produce zero warnings, got {:?}",
            out.warnings
        );
        assert!(
            image_count(&out.pdf) >= 1,
            "{mode}: ordinary SVG embedded data-PNG / rasterized pattern must render"
        );
        // Verify the drawing's own marks (the 100 `#1F4E9C` `<use>` symbols and the `#2A7B3F`
        // `<pattern>` rect) actually appear — not merely the 1×1 data-PNG and host marker.
        let safe_px = pdf_rgb_image_pixel_count(&out.pdf, SAFE_COLOR, 2);
        let pat_px = pdf_rgb_image_pixel_count(&out.pdf, pat_color, 2);
        assert!(
            safe_px >= 100,
            "{mode}: expected >= 100 symbol pixels ({SAFE_COLOR:?}), got {safe_px}"
        );
        assert!(
            pat_px >= 20,
            "{mode}: expected >= 20 pattern pixels ({pat_color:?}), got {pat_px}"
        );
        assert!(fill_colors(&out.pdf).contains(&MARK_COLOR));
    }

    // Also verify a native-vector SVG (no `<pattern>`) emits the drawing's own vector marks in
    // the PDF content stream alongside the embedded `data:` PNG.
    let vector_svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='60'>\
           <defs>\
             <symbol id='sym' viewBox='0 0 4 4'><rect width='4' height='4' fill='#1F4E9C'/></symbol>\
           </defs>\
           {uses}\
           <image href='{DATA_PNG}' x='60' y='25' width='20' height='20'/>\
         </svg>"
    );
    for (mode, out) in ["image", "inline"]
        .into_iter()
        .zip(render_both(&vector_svg, &opts))
    {
        assert!(
            out.warnings.is_empty(),
            "{mode}: native-vector SVG must produce zero warnings, got {:?}",
            out.warnings
        );
        let fills = fill_colors(&out.pdf);
        assert!(
            fills.contains(&SAFE_COLOR),
            "{mode}: expected native-vector symbol fill ({SAFE_COLOR:?}) in PDF content stream"
        );
        assert!(image_count(&out.pdf) >= 1);
        assert!(fills.contains(&MARK_COLOR));
    }
}

// ---------------------------------------------------------------------------
// 9. Second-pass adversarial regressions (namespace shadowing, integration points, bad URLs)
// ---------------------------------------------------------------------------

#[test]
fn foreign_namespace_or_xlink_href_cannot_shadow_use_bomb() {
    // 2,000 segments × 1,100 uses = 2.2M > 2M, hidden behind a foreign-namespace or xlink:href
    // attribute that `usvg` ignores in favour of unprefixed `href`.
    let path = "l1 1".repeat(2_000);
    for (label, use_tag) in [
        (
            "foreign-first",
            "<use xmlns:f='urn:foreign' f:href='#safe' href='#bomb'/>",
        ),
        ("xlink-first", "<use xlink:href='#safe' href='#bomb'/>"),
    ] {
        let uses = use_tag.repeat(1_100);
        let svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' xmlns:xlink='http://www.w3.org/1999/xlink' \
                  width='20' height='20'>\
               <defs>\
                 <rect id='safe' width='1' height='1'/>\
                 <path id='bomb' d='M0 0{path}' fill='none' stroke='#1F4E9C'/>\
               </defs>\
               {uses}<rect width='20' height='20' fill='#1F4E9C'/></svg>"
        );
        let mut opts = RenderOptions::default();
        opts.assets
            .files
            .insert("shadow.svg".into(), svg.into_bytes());
        let out = render(&format!("<img src='shadow.svg'>{MARK}"), &opts).unwrap();
        assert!(
            out.warnings
                .iter()
                .any(|w| w.contains("max_svg_path_segments")),
            "{label}: expected max_svg_path_segments warning, got {:?}",
            out.warnings
        );
        let colors = fill_colors(&out.pdf);
        assert!(
            !colors.contains(&SAFE_COLOR),
            "{label}: bomb must be refused"
        );
        assert!(colors.contains(&MARK_COLOR));
    }
}

#[test]
fn foreign_namespace_presentation_attr_cannot_shadow_pattern_bomb() {
    let pat_path = "l1 0".repeat(2_000);
    let rects =
        "<rect width='5' height='5' fill='url(#pat)' xmlns:f='urn:foreign' f:fill='url(#safe)'/>"
            .repeat(1_100);
    let svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>\
           <defs>\
             <pattern id='safe' width='2' height='2'><rect width='2' height='2'/></pattern>\
             <pattern id='pat' width='10' height='10' patternUnits='userSpaceOnUse'>\
               <path d='M0 0{pat_path}' stroke='black'/></pattern>\
           </defs>\
           {rects}<rect width='20' height='20' fill='#1F4E9C'/></svg>"
    );
    let mut opts = RenderOptions::default();
    opts.assets
        .files
        .insert("pat-shadow.svg".into(), svg.into_bytes());
    let out = render(&format!("<img src='pat-shadow.svg'>{MARK}"), &opts).unwrap();
    assert!(
        out.warnings
            .iter()
            .any(|w| w.contains("max_svg_path_segments")),
        "expected max_svg_path_segments warning, got {:?}",
        out.warnings
    );
    let colors = fill_colors(&out.pdf);
    assert!(!colors.contains(&SAFE_COLOR));
    assert!(colors.contains(&MARK_COLOR));
}

#[test]
fn inline_svg_desc_and_title_markup_remains_in_host_dom() {
    // HTML markup inside SVG `<desc>` and `<title>` is ordinary page markup under HTML5 parsing
    // rules (as at v1.2.0) and must remain reachable by host selectors like `:has()`.
    // Each integration point uses a distinct host fill so both selectors are asserted independently.
    const DESC_COLOR: [u8; 3] = [0xDD, 0x22, 0x11];
    const TITLE_COLOR: [u8; 3] = [0x22, 0xAA, 0x33];
    let html = format!(
        "<!doctype html><html><head><style>\
           main:has(.legend) p {{ background: #DD2211; }}\
           section:has(.caption) p {{ background: #22AA33; }}\
           p {{ width: 40px; height: 20px; }}\
         </style></head><body>\
           <main>\
             <svg width='64' height='32'>\
               <desc><span class='legend'>Chart legend</span></desc>\
               <rect width='64' height='32' fill='#1F4E9C'/>\
             </svg>\
             <p>Legend and description</p>\
           </main>\
           <section>\
             <svg width='64' height='32'>\
               <title><span class='caption'>Chart title</span></title>\
               <rect width='64' height='32' fill='#1F4E9C'/>\
             </svg>\
             <p>Title caption</p>\
           </section>\
           {MARK}\
         </body></html>"
    );
    let out = render(&html, &RenderOptions::default()).unwrap();
    assert!(
        out.warnings.is_empty(),
        "ordinary inline SVG with <desc>/<title> markup must emit no warnings, got {:?}",
        out.warnings
    );
    let colors = fill_colors(&out.pdf);
    assert!(
        colors.contains(&DESC_COLOR),
        "host `main:has(.legend)` must match markup inside <desc>"
    );
    assert!(
        colors.contains(&TITLE_COLOR),
        "host `section:has(.caption)` must match markup inside <title>"
    );
    assert!(colors.contains(&SAFE_COLOR));
    assert!(colors.contains(&MARK_COLOR));
}

#[test]
fn malformed_unquoted_external_url_in_style_still_warns() {
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>\
                 <rect width='20' height='20' fill='url(http://example.invalid/a b.svg#p)'/>\
               </svg>";
    let mut opts = RenderOptions::default();
    opts.assets
        .files
        .insert("badurl.svg".into(), svg.as_bytes().to_vec());
    let out = render(&format!("<img src='badurl.svg'>{MARK}"), &opts).unwrap();
    assert!(
        !out.warnings.is_empty(),
        "expected external reference warning for unquoted URL with space"
    );
    assert!(fill_colors(&out.pdf).contains(&MARK_COLOR));
}

#[test]
fn marker_start_and_end_inherited_through_use_enforce_segment_limit() {
    // 1,900 `<use>` instances of a 2-segment line with a 1,101-segment marker inherited via
    // `marker-start` or `marker-end` expands to 2,095,700 segments (> 2,000,000 limit).
    let marker_path = "L1 1".repeat(1_100);
    for attr in ["marker-start", "marker-end"] {
        let uses: String = (0..1_900)
            .map(|i| {
                format!(
                    "<use href='#line' x='{}' y='{}' {attr}='url(#dot)'/>",
                    (i % 48) * 5,
                    (i / 48) * 5
                )
            })
            .collect();
        let svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='260' height='250'>\
               <defs>\
                 <marker id='dot' markerWidth='4' markerHeight='4' viewBox='0 0 100 80'>\
                   <path d='M0 0{marker_path}' fill='none' stroke='#DD2211'/>\
                 </marker>\
                 <path id='line' d='M0 0 L4 1' fill='none' stroke='#1F4E9C'/>\
               </defs>\
               {uses}\
               <rect width='20' height='20' fill='#1F4E9C'/>\
             </svg>"
        );
        let mut opts = RenderOptions::default();
        opts.assets
            .files
            .insert(format!("{attr}-use.svg"), svg.into_bytes());
        let out = render(&format!("<img src='{attr}-use.svg'>{MARK}"), &opts).unwrap();
        assert!(
            out.warnings
                .iter()
                .any(|w| w.contains("max_svg_path_segments")),
            "{attr} via <use>: expected max_svg_path_segments warning, got {:?}",
            out.warnings
        );
        let colors = fill_colors(&out.pdf);
        assert!(
            !colors.contains(&SAFE_COLOR),
            "{attr} via <use>: oversized SVG must be refused"
        );
        assert!(colors.contains(&MARK_COLOR));
    }
}

#[test]
fn stylesheet_pattern_charges_only_matching_shapes_and_still_blocks_bombs() {
    let cell_color: [u8; 3] = [0x15, 0x68, 0xA8];
    let hatch_color: [u8; 3] = [0xAA, 0x33, 0x44];
    let hatch_path = "L1 1".repeat(1_100);
    let cells: String = (0..1_950)
        .map(|i| {
            format!(
                "<rect x='{}' y='{}' width='3' height='3' fill='#1568a8'/>",
                (i % 48) * 5,
                (i / 48) * 5
            )
        })
        .collect();

    // 1. Ordinary drawing: 1,950 solid cells + 1 legend rect styled with a 1,101-segment pattern.
    // Must render with zero warnings and emit both the solid grid marks and the hatched pattern.
    let ordinary_svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='260' height='270' viewBox='0 0 260 270'>\
           <style>.legend {{ fill: url(#hatch) }}</style>\
           <defs>\
             <pattern id='hatch' width='100' height='80' patternUnits='userSpaceOnUse'>\
               <path d='M0 0{hatch_path}' fill='none' stroke='#aa3344'/>\
             </pattern>\
           </defs>\
           {cells}\
           <rect class='legend' x='10' y='218' width='150' height='50'/>\
         </svg>"
    );
    let mut opts = RenderOptions::default();
    opts.assets
        .files
        .insert("ordinary-grid.svg".into(), ordinary_svg.into_bytes());
    let out = render(&format!("<img src='ordinary-grid.svg'>{MARK}"), &opts).unwrap();
    assert!(
        out.warnings.is_empty(),
        "ordinary grid with patterned legend must produce zero warnings, got {:?}",
        out.warnings
    );
    let cell_px = pdf_rgb_image_pixel_count(&out.pdf, cell_color, 4);
    let hatch_px = pdf_rgb_image_pixel_count(&out.pdf, hatch_color, 24);
    assert!(
        cell_px >= 1_000,
        "expected >= 1,000 grid cell pixels ({cell_color:?}), got {cell_px}"
    );
    assert!(
        hatch_px >= 10,
        "expected >= 10 legend hatch pixels ({hatch_color:?}), got {hatch_px}"
    );
    assert!(fill_colors(&out.pdf).contains(&MARK_COLOR));

    // 2. Below-limit inherited-pattern control: cells without an explicit `fill` inside a matching
    // group genuinely inherit and render the group's stylesheet pattern.
    let inherited_control_svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='100' viewBox='0 0 200 100'>\
           <style>.all {{ fill: url(#hatch) }}</style>\
           <defs>\
             <pattern id='hatch' width='100' height='80' patternUnits='userSpaceOnUse'>\
               <path d='M0 0 L40 40{hatch_path}' fill='none' stroke='#aa3344' stroke-width='2'/>\
             </pattern>\
           </defs>\
           <g class='all'>\
             <rect x='0' y='0' width='200' height='100'/>\
           </g>\
         </svg>"
    );
    let mut ctrl_opts = RenderOptions::default();
    ctrl_opts.assets.files.insert(
        "inherited-control.svg".into(),
        inherited_control_svg.into_bytes(),
    );
    let ctrl_out = render(
        &format!("<img src='inherited-control.svg'>{MARK}"),
        &ctrl_opts,
    )
    .unwrap();
    assert!(
        ctrl_out.warnings.is_empty(),
        "below-limit inherited stylesheet pattern must emit zero warnings, got {:?}",
        ctrl_out.warnings
    );
    let ctrl_hatch_px = pdf_rgb_image_pixel_count(&ctrl_out.pdf, hatch_color, 24);
    assert!(
        ctrl_hatch_px >= 10,
        "expected >= 10 inherited hatch pixels ({hatch_color:?}), got {ctrl_hatch_px}"
    );
    assert!(fill_colors(&ctrl_out.pdf).contains(&MARK_COLOR));

    // 3. Stylesheet pattern bombs (direct selector, comment-split compound selector, and inherited
    // group selector where cells omit `fill` and inherit the group's pattern) must still be refused
    // before conversion when applied to all 1,950 cells (1,950 * 1,101 > 2,000,000).
    let classed_cells: String = (0..1_950)
        .map(|i| {
            format!(
                "<rect class='cell' x='{}' y='{}' width='3' height='3' fill='#1568a8'/>",
                (i % 48) * 5,
                (i / 48) * 5
            )
        })
        .collect();
    let unfilled_cells: String = (0..1_950)
        .map(|i| {
            format!(
                "<rect x='{}' y='{}' width='3' height='3'/>",
                (i % 48) * 5,
                (i / 48) * 5
            )
        })
        .collect();
    for (label, style, body) in [
        (
            "direct-rect-rule",
            "rect { fill: url(#hatch) }",
            cells.clone(),
        ),
        (
            "comment-split-compound-rule",
            "rect/*c*/.cell { fill: url(#hatch) }",
            classed_cells,
        ),
        (
            "inherited-group-rule",
            ".all { fill: url(#hatch) }",
            format!(
                "<g class='all'>{unfilled_cells}</g>\
                 <rect x='0' y='245' width='20' height='20' fill='#1568a8'/>"
            ),
        ),
    ] {
        let bomb_svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='260' height='270' viewBox='0 0 260 270'>\
               <style>{style}</style>\
               <defs>\
                 <pattern id='hatch' width='100' height='80' patternUnits='userSpaceOnUse'>\
                   <path d='M0 0{hatch_path}' fill='none' stroke='#aa3344'/>\
                 </pattern>\
               </defs>\
               {body}\
             </svg>"
        );
        let mut opts = RenderOptions::default();
        opts.assets
            .files
            .insert(format!("{label}.svg"), bomb_svg.into_bytes());
        let out = render(&format!("<img src='{label}.svg'>{MARK}"), &opts).unwrap();
        assert!(
            out.warnings
                .iter()
                .any(|w| w.contains("max_svg_path_segments")),
            "{label}: expected max_svg_path_segments warning, got {:?}",
            out.warnings
        );
        assert_eq!(
            pdf_rgb_image_pixel_count(&out.pdf, cell_color, 4),
            0,
            "{label}: stylesheet pattern bomb must be refused"
        );
        assert_eq!(
            pdf_rgb_image_pixel_count(&out.pdf, hatch_color, 24),
            0,
            "{label}: stylesheet pattern bomb must not render hatch pattern"
        );
        assert!(fill_colors(&out.pdf).contains(&MARK_COLOR));
    }
}

#[test]
fn heatmap_with_unsupported_prefix_selector_and_detailed_legend_renders() {
    let cell_color: [u8; 3] = [0x26, 0x80, 0xAD];
    let legend_color: [u8; 3] = [0x92, 0x39, 0x4E];
    // Detailed contour-style pattern tile (~1,101 segments) so multiplying across 1,950 cells
    // exceeds `max_svg_path_segments` (2,000,000), while charging only the legend stays tiny.
    let mut contour = String::from("M0 1");
    for row in 0..11 {
        let y = (row as f32) * 1.6 + 1.0;
        contour.push_str(&format!(" M0 {y:.2}"));
        for step in 1..=100 {
            let x = (step as f32) * 0.18;
            contour.push_str(&format!(" L{x:.2} {y:.2}"));
        }
    }
    let cells: String = (0..1_950)
        .map(|i| {
            format!(
                "<rect class='reading' data-series='observed' x='{}' y='{}' width='4' height='4'/>",
                (i % 65) * 5,
                (i / 65) * 5
            )
        })
        .collect();
    let svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='330' height='185'>\
           <style>\
             .reading {{fill:#2680ad}} \
             [data-series^=\"legend\"] {{fill:url(#hatch)}} \
             .legend {{fill:url(#hatch)}}\
           </style>\
           <defs>\
             <pattern id='hatch' width='18' height='18' patternUnits='userSpaceOnUse'>\
               <path d='{contour}' stroke='#92394e' stroke-width='0.8' fill='none'/>\
             </pattern>\
           </defs>\
           <g>{cells}<rect class='legend' data-series='legend-modelled' x='5' y='159' width='64' height='16'/></g>\
         </svg>"
    );

    let mut opts = RenderOptions::default();
    opts.assets
        .files
        .insert("heatmap-detailed-prefix.svg".into(), svg.into_bytes());
    let out = render(
        &format!("<img src='heatmap-detailed-prefix.svg'>{MARK}"),
        &opts,
    )
    .unwrap();
    // The SVG library cannot read the `^=` selector and skips its rule, which is named once,
    // though the rule restates the fill `.legend` gives; nothing else is warned of.
    assert_eq!(
        out.warnings,
        [
            "a style rule in an SVG was not applied, so what it styles was not drawn as written \
          (in the SVG image `heatmap-detailed-prefix.svg`)"
        ],
        "the heatmap renders with only the skipped style rule named"
    );
    let cell_px = pdf_rgb_image_pixel_count(&out.pdf, cell_color, 4);
    let legend_px = pdf_rgb_image_pixel_count(&out.pdf, legend_color, 36);
    assert!(
        cell_px >= 1_000,
        "expected >= 1,000 heatmap cell pixels ({cell_color:?}), got {cell_px}"
    );
    assert!(
        legend_px >= 10,
        "expected >= 10 legend hatch pixels ({legend_color:?}), got {legend_px}"
    );
    assert!(fill_colors(&out.pdf).contains(&MARK_COLOR));
}

/// A status chart drawing 1,950 two-color symbols through `<use>`, where the `<use>` elements
/// carry the legend's pattern class but both shapes inside the symbol set their own solid fill.
/// The pattern never reaches those shapes, so it must not be charged to them.
#[test]
fn status_chart_symbols_overriding_use_pattern_class_render() {
    let body_color: [u8; 3] = [0x27, 0x80, 0xAD];
    let mark_color: [u8; 3] = [0xF8, 0xE8, 0x98];
    let legend_color: [u8; 3] = [0x92, 0x39, 0x4E];
    // A detailed pattern tile of 1,200 segments: charging it to all 3,900 symbol shapes would
    // exceed `max_svg_path_segments` (2,000,000), while charging only the legend stays small.
    let mut tile = String::new();
    for row in 1..=10 {
        tile.push_str(&format!("M0 {row} "));
        for step in 1..=120 {
            let y = if step % 2 == 1 { 0.4 } else { 0.2 };
            tile.push_str(&format!(
                "L{:.3} {:.2} ",
                f64::from(step) / 6.0,
                f64::from(row) + y
            ));
        }
    }
    let svg_for = |use_class: &str| {
        let uses: String = (0..1_950)
            .map(|i| {
                format!(
                    "<use{use_class} href='#status' x='{}' y='{}' width='4' height='4'/>",
                    (i % 65) * 5,
                    (i / 65) * 5
                )
            })
            .collect();
        format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='360' height='250'>\
               <style>.badge{{fill:url(#hatch)}} .body{{fill:#2780ad}} .mark{{fill:#f8e898}}</style>\
               <defs>\
                 <pattern id='hatch' width='20' height='20' patternUnits='userSpaceOnUse'>\
                   <path d='{tile}' fill='none' stroke='#92394e' stroke-width='0.8'/>\
                 </pattern>\
                 <symbol id='status' viewBox='0 0 4 4'>\
                   <rect class='body' width='4' height='4'/><circle class='mark' cx='2' cy='2' r='1'/>\
                 </symbol>\
               </defs>\
               <g>{uses}</g>\
               <rect class='badge' x='10' y='167' width='33' height='15'/>\
             </svg>"
        )
    };

    let render_svg = |svg: String| {
        let mut opts = RenderOptions::default();
        opts.assets
            .files
            .insert("status-matrix.svg".into(), svg.into_bytes());
        render(&format!("<img src='status-matrix.svg'>{MARK}"), &opts).unwrap()
    };
    let chart = render_svg(svg_for(" class='badge'"));
    let control = render_svg(svg_for(""));

    for (label, out) in [("chart", &chart), ("control", &control)] {
        assert!(
            out.warnings.is_empty(),
            "{label}: status chart must render without warnings, got {:?}",
            out.warnings
        );
        assert!(
            image_count(&out.pdf) > 0,
            "{label}: expected the chart image"
        );
        let body_px = pdf_rgb_image_pixel_count(&out.pdf, body_color, 4);
        let mark_px = pdf_rgb_image_pixel_count(&out.pdf, mark_color, 4);
        let legend_px = pdf_rgb_image_pixel_count(&out.pdf, legend_color, 36);
        assert!(
            body_px >= 100_000,
            "{label}: expected symbol body pixels ({body_color:?}), got {body_px}"
        );
        assert!(
            mark_px >= 10_000,
            "{label}: expected symbol mark pixels ({mark_color:?}), got {mark_px}"
        );
        assert!(
            legend_px >= 10,
            "{label}: expected legend hatch pixels ({legend_color:?}), got {legend_px}"
        );
        assert!(fill_colors(&out.pdf).contains(&MARK_COLOR));
    }
    assert_eq!(
        chart.pdf, control.pdf,
        "the class on `<use>` never reaches the symbol shapes, so both must render the same"
    );
}

/// The definitions shared by the chart and icon sheets below: a hatch whose line takes the
/// stroke of its context, a dot pattern, a legend and an arrow marker.
const HATCH_CHART_DEFS: &str = r##"
    <pattern id="hatch" width="9" height="9" patternUnits="userSpaceOnUse">
      <path d="M0 9L9 0" fill="none" stroke="context-stroke" stroke-width="2"/>
    </pattern>
    <pattern id="dots" width="6" height="6" patternUnits="userSpaceOnUse">
      <rect width="6" height="6" fill="#bfdbfe"/>
      <circle cx="3" cy="3" r="1" fill="#1d4ed8"/>
    </pattern>
    <g id="legend">
      <rect width="24" height="15" fill="#f1f5f9" stroke="none"/>
      <rect width="24" height="15" fill="url(#hatch)" stroke="none"/>
    </g>
    <marker id="arrow" markerWidth="6" markerHeight="6" refX="5" refY="3" orient="auto">
      <path d="M0 0L6 3L0 6Z" fill="#1d4ed8"/>
    </marker>"##;

/// A chart whose legend hatch takes the stroke of the legend's `<use>` with `context-stroke`,
/// and icon sheets whose icons take the fill of their `<use>` with `context-fill`, some of them
/// a dot pattern. All render, with their own marks.
#[test]
fn chart_and_icon_sheets_with_context_paint_beside_patterns_render() {
    let dots: [u8; 3] = [0xBF, 0xDB, 0xFE];
    let hatch: [u8; 3] = [0x47, 0x55, 0x69];
    let teal: [u8; 3] = [0x0F, 0x76, 0x6E];
    let violet: [u8; 3] = [0x7C, 0x3A, 0xED];
    let chart = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="420" height="220" viewBox="0 0 420 220">
  <defs>{HATCH_CHART_DEFS}
  </defs>
  <rect width="420" height="220" fill="white"/>
  <path d="M40 25V180H395" fill="none" stroke="#475569"/>
  <path d="M50 155L117 118L184 128L251 77L311 88L376 46" fill="none"
        stroke="url(#dots)" stroke-width="5" marker-end="url(#arrow)"/>
  <use href="#legend" x="48" y="191" stroke="#475569"/>
  <text x="80" y="202" font-size="13">Forecast</text>
</svg>"##
    );
    let icons = |count: usize| {
        let colors = ["#0f766e", "#7c3aed", "#0369a1"];
        let uses: String = (0..count)
            .map(|i| {
                let fill = if i % 9 == 0 {
                    "url(#dots)"
                } else {
                    colors[(i - 1) % 3]
                };
                format!(
                    "<use href=\"#icon\" x=\"{}\" y=\"{}\" fill=\"{fill}\"/>\n",
                    5 + 8 * (i % 70),
                    5 + 10 * (i / 70)
                )
            })
            .collect::<String>();
        format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="600" height="480" viewBox="0 0 600 480"><defs>{HATCH_CHART_DEFS}
  <g id="icon"><rect width="8" height="8" rx="1" fill="context-fill"/><path d="M2 4h4" stroke="white"/></g></defs>
{uses}<use href="#legend" x="12" y="428" stroke="#475569"/><text x="44" y="440" font-size="13">Forecast</text></svg>"##
        )
    };
    for (label, svg, marks) in [
        ("chart", chart, vec![dots, hatch]),
        ("70 icons", icons(70), vec![dots, hatch, teal, violet]),
        ("2,800 icons", icons(2_800), vec![dots, hatch, teal, violet]),
    ] {
        let mut opts = RenderOptions::default();
        opts.assets
            .files
            .insert("drawing.svg".into(), svg.into_bytes());
        let out = render(&format!("<img src='drawing.svg'>{MARK}"), &opts).unwrap();
        assert!(
            out.warnings.is_empty(),
            "{label}: must render without warnings, got {:?}",
            out.warnings
        );
        assert!(image_count(&out.pdf) > 0, "{label}: expected the drawing");
        for color in marks {
            let px = pdf_rgb_image_pixel_count(&out.pdf, color, 8);
            assert!(px >= 10, "{label}: expected pixels of {color:?}, got {px}");
        }
        assert!(fill_colors(&out.pdf).contains(&MARK_COLOR));
    }
}

/// The 144-dot texture of the vector-field charts and icon sheet below.
fn dot_texture() -> String {
    let dots: String = (0..12)
        .flat_map(|y| (0..12).map(move |x| (x, y)))
        .map(|(x, y)| {
            format!(
                "<circle cx='{}' cy='{}' r='.55' fill='{}'/>",
                2 + x * 2,
                2 + y * 2,
                ["#5b7989", "#91a7b0"][(x + y) % 2]
            )
        })
        .collect();
    format!(
        "<pattern id='texture' width='26' height='26' patternUnits='userSpaceOnUse'>\
           <rect width='26' height='26' fill='#e9eff2'/>{dots}</pattern>"
    )
}

/// Vector-field charts of 1,716 and 2,736 solid-stroke arrows sharing one arrowhead that takes
/// the arrow's stroke with `context-stroke`, and an icon sheet of 2,496 icons taking the solid
/// fill of their `<use>` with `context-fill`; only the legend has a pattern. All render, with
/// their own marks.
#[test]
fn vector_field_charts_and_icon_sheet_beside_a_patterned_legend_render() {
    let colours = ["#4186b2", "#236192", "#327a6a", "#594f86"];
    let legend = "<rect x='703' y='53' width='32' height='21' fill='url(#texture)'/>\
                  <text x='743' y='68' font-family='sans-serif' font-size='13'>Reference area</text>";
    let chart = |cols: usize, rows: usize| {
        let mut arrows = String::new();
        for y in 0..rows {
            for x in 0..cols {
                arrows.push_str(&format!(
                    "<path d='M{} {}l{} {}' stroke='{}'/>\n",
                    35 + 11 * x,
                    47 + 8 * y,
                    3 + (x + y) % 4,
                    ((x / 4 + y / 6) % 7) as i64 - 3,
                    colours[(x / 10 + y / 8) % 4]
                ));
            }
        }
        format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='865' height='480'>\
               <rect width='865' height='480' fill='white'/><defs>{}\
               <marker id='tip' viewBox='0 0 6 6' markerWidth='4' markerHeight='4' refX='5' \
                 refY='3' orient='auto'><path d='M0 0L6 3L0 6Z' fill='context-stroke'/></marker>\
               </defs><path d='M27 41V440H680' fill='none' stroke='#8599a4'/>{legend}\
               <g fill='none' marker-end='url(#tip)'>{arrows}</g></svg>",
            dot_texture()
        )
    };
    let icons = {
        let uses: String = (0..39)
            .flat_map(|y| (0..64).map(move |x| (x, y)))
            .map(|(x, y)| {
                format!(
                    "<use href='#icon' x='{}' y='{}' fill='{}'/>\n",
                    24 + 12 * x,
                    35 + 11 * y,
                    ["#5d809e", "#236192", "#327a6a", "#594f86"][(x / 8 + y / 5) % 4]
                )
            })
            .collect();
        format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='900' height='480'>\
               <rect width='900' height='480' fill='white'/><defs>{}\
               <g id='icon'><rect width='9' height='9' rx='2' fill='context-fill'/>\
                 <path d='M2 5L4 7L7 3' stroke='white' fill='none'/></g></defs>{legend}{uses}</svg>",
            dot_texture()
        )
    };
    let texture: [u8; 3] = [0xE9, 0xEF, 0xF2];
    let marks = |list: [&str; 2]| {
        list.map(|hex| {
            let v = u32::from_str_radix(hex.trim_start_matches('#'), 16).unwrap();
            [(v >> 16) as u8, (v >> 8) as u8, v as u8]
        })
    };
    for (label, svg, own) in [
        ("1,716 arrows", chart(44, 39), marks(["#4186b2", "#236192"])),
        ("2,736 arrows", chart(57, 48), marks(["#327a6a", "#594f86"])),
        ("2,496 icons", icons, marks(["#236192", "#327a6a"])),
    ] {
        let mut opts = RenderOptions::default();
        opts.assets
            .files
            .insert("drawing.svg".into(), svg.into_bytes());
        let out = render(&format!("<img src='drawing.svg'>{MARK}"), &opts).unwrap();
        assert!(
            out.warnings.is_empty(),
            "{label}: must render without warnings, got {:?}",
            out.warnings
        );
        assert!(image_count(&out.pdf) > 0, "{label}: expected the drawing");
        for color in own.into_iter().chain([texture]) {
            let px = pdf_rgb_image_pixel_count(&out.pdf, color, 8);
            assert!(px >= 10, "{label}: expected pixels of {color:?}, got {px}");
        }
        assert!(fill_colors(&out.pdf).contains(&MARK_COLOR));
    }
}
