//! Security and reference-hardening tests for SVG content:
//! - no network access from any element, attribute, style or processing instruction;
//! - no direct file access from SVG content, including through the document asset loader;
//! - same-document `#fragment` references and allowed `data:` URIs only;
//! - `<use>` expansion limit (`max_svg_use_elements`), `<use>` cycles and chains,
//!   self- and mutually-referencing patterns/masks/clipPaths/filters/gradients/markers, and
//!   path-segment multiplication through `<use>`, `<marker>` and `<pattern>`;
//! - `<script>`, `on*` event handlers, and SVG `<a>` links produce no PDF actions and
//!   never copy script content into the PDF;
//! - `<foreignObject>`: not drawn, warns, cannot restyle SVG siblings, and in inline `<svg>` has
//!   no effect on host layout, title, bookmarks, links/anchors, forms, writing-mode, stylesheets,
//!   or `:has()` matching.

mod svg_support;

use std::io::Write;
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use rustyprint::{Remote, RenderOptions, render};
use svg_support::{
    MARK, MARK_COLOR, TempDir, fill_colors, image_count, page_referenced_rgb_images,
};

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

/// A local TCP listener that answers and counts every connection made to it.
struct CountingServer {
    port: u16,
    stop: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<std::io::Result<usize>>>,
}

impl CountingServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_bg = stop.clone();
        let thread = std::thread::spawn(move || -> std::io::Result<usize> {
            let mut count = 0usize;
            loop {
                // Read the flag before draining, so a connection queued before `stop` was set
                // is always accepted by the drain that follows.
                let stopping = stop_bg.load(Ordering::SeqCst);
                loop {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            count += 1;
                            let _ =
                                stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(e) => return Err(e),
                    }
                }
                if stopping {
                    return Ok(count);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        Self {
            port,
            stop,
            thread: Some(thread),
        }
    }

    /// Stops the server after accepting every connection already made to it, and returns how
    /// many connections it accepted in all.
    fn connections(mut self) -> usize {
        self.finish()
    }

    fn finish(&mut self) -> usize {
        self.stop.store(true, Ordering::SeqCst);
        match self.thread.take() {
            Some(thread) => thread
                .join()
                .expect("server thread does not panic")
                .expect("server accepts without error"),
            None => 0,
        }
    }

    fn allow_options(&self) -> RenderOptions {
        let mut options = RenderOptions::default();
        let mut remote = Remote::allowing(["127.0.0.1"]);
        remote.allow_http = true;
        options.assets.remote = Some(remote);
        options
    }
}

impl Drop for CountingServer {
    fn drop(&mut self) {
        if self.thread.is_some() && !std::thread::panicking() {
            self.finish();
        }
    }
}

/// Counts pixels across page-referenced 8-bit RGB PDF Image XObjects matching `target` within
/// `tolerance` per channel (excluding unreferenced objects and SMasks).
fn pdf_rgb_image_pixel_count(pdf: &[u8], target: [u8; 3], tolerance: u8) -> usize {
    let mut matches = 0usize;
    for (_, _, rgb) in page_referenced_rgb_images(pdf) {
        for px in rgb.as_chunks::<3>().0 {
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

/// Samples a single RGB pixel from a decoded image buffer.
fn rgb_pixel_at(w: u32, rgb: &[u8], x: u32, y: u32) -> [u8; 3] {
    let idx = (y as usize * w as usize + x as usize) * 3;
    [rgb[idx], rgb[idx + 1], rgb[idx + 2]]
}

/// Checks that the one page image of `pdf`, a picture of a drawing `css_width` CSS px wide,
/// shows `expected` within 8 per channel at each CSS point `(x, y, expected, what)`.
#[track_caller]
fn assert_image_samples(pdf: &[u8], css_width: f32, samples: &[(f32, f32, [u8; 3], &str)]) {
    let imgs = page_referenced_rgb_images(pdf);
    assert_eq!(imgs.len(), 1, "expected one page-referenced RGB image");
    let (w, _, ref rgb) = imgs[0];
    let scale = w as f32 / css_width;
    for &(x, y, expected, what) in samples {
        let got = rgb_pixel_at(w, rgb, (x * scale) as u32, (y * scale) as u32);
        assert!(
            got.iter().zip(expected).all(|(a, b)| a.abs_diff(b) <= 8),
            "{what} at CSS ({x}, {y}): expected {expected:?}, got {got:?}"
        );
    }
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

/// Extracts decoded page text via PDF font/CMap decoding.
fn pdf_extracted_text(pdf: &[u8]) -> String {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    let pages: Vec<u32> = doc.get_pages().keys().copied().collect();
    doc.extract_text(&pages).expect("PDF text extracts")
}

/// Checks whether decoded PDF page text, raw PDF bytes, or any decompressed PDF stream contains
/// `needle` (ASCII case-insensitive).
fn pdf_contains_text(pdf: &[u8], needle: &str) -> bool {
    let lower_needle = needle.to_ascii_lowercase();
    if pdf_extracted_text(pdf)
        .to_ascii_lowercase()
        .contains(&lower_needle)
    {
        return true;
    }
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

/// Renders an SVG as `<img src='test.svg'>` (asset), as a base64 `data:` URI in `<img>`, and
/// as inline `<svg>`.
fn render_three(
    svg_markup: &str,
    base_options: &RenderOptions,
) -> Vec<(&'static str, rustyprint::Output)> {
    let [as_img, as_inline] = render_both(svg_markup, base_options);
    let uri = format!(
        "data:image/svg+xml;base64,{}",
        svg_support::base64_encode(svg_markup.as_bytes())
    );
    let as_data =
        render(&format!("<img src='{uri}'>{MARK}"), base_options).expect("data SVG renders");
    vec![("image", as_img), ("data", as_data), ("inline", as_inline)]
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
// 1. External network references
// ---------------------------------------------------------------------------

#[test]
fn external_image_href_and_xlink_href_are_refused() {
    let server = CountingServer::start();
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
    assert_eq!(
        server.connections(),
        0,
        "no network connection may be attempted"
    );
}

#[test]
fn external_use_href_is_refused() {
    let server = CountingServer::start();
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
    assert_eq!(
        server.connections(),
        0,
        "no network connection may be attempted"
    );
}

#[test]
fn external_feimage_href_is_refused() {
    let server = CountingServer::start();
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
    assert_eq!(
        server.connections(),
        0,
        "no network connection may be attempted"
    );
}

#[test]
fn external_link_href_is_refused_and_not_drawn() {
    let server = CountingServer::start();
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
    assert_eq!(server.connections(), 0);
}

#[test]
fn external_style_url_is_refused() {
    let server = CountingServer::start();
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
    assert_eq!(server.connections(), 0);
}

#[test]
fn external_presentation_url_is_refused() {
    let server = CountingServer::start();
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
    assert_eq!(server.connections(), 0);
}

#[test]
fn external_style_import_is_refused() {
    let server = CountingServer::start();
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
    assert_eq!(server.connections(), 0);
}

#[test]
fn external_font_face_source_is_refused() {
    let server = CountingServer::start();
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
    assert_eq!(server.connections(), 0);
}

#[test]
fn external_xml_stylesheet_pi_is_refused() {
    let server = CountingServer::start();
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
    assert_eq!(server.connections(), 0);
}

// ---------------------------------------------------------------------------
// 2. File references
// ---------------------------------------------------------------------------

#[test]
fn file_references_to_sentinel_are_refused() {
    let root = TempDir::new("file-sentinel");
    let assets_dir = root.0.join("assets");
    std::fs::create_dir_all(&assets_dir).unwrap();
    let sentinel = root.0.join("sentinel.png");
    std::fs::write(&sentinel, one_by_one_png()).unwrap();
    // Also place a file inside the asset dir to verify SVG cannot read it either.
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
// 3. <use> cycles, chains, exponential expansion, and max_svg_use_elements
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

// ---------------------------------------------------------------------------
// 4. Self-referencing and mutually-referencing resources
// ---------------------------------------------------------------------------

#[test]
fn self_and_mutual_mask_references_terminate_with_warning() {
    // Table of self- and mutually-referencing resources across all six resource kinds:
    // pattern, mask, clipPath, filter, gradient, and marker.
    // `expect_safe_sibling` distinguishes cases where a legal sibling shape outside the cycle
    // still paints (gradient cycles drop only the cyclic gradient while leaving safe siblings).
    let cases = [
        (
            "pattern-self-fill",
            false,
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
               <defs><pattern id='p' width='10' height='10' patternUnits='userSpaceOnUse'>\
                 <rect width='10' height='10' fill='url(#p)'/>\
               </pattern></defs>\
               <rect width='20' height='20' fill='url(#p)'/>\
               <rect x='20' width='20' height='20' fill='#1F4E9C'/>\
             </svg>",
        ),
        (
            "pattern-self-href",
            false,
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
               <defs><pattern id='p' href='#p' width='10' height='10'/></defs>\
               <rect width='20' height='20' fill='url(#p)'/>\
               <rect x='20' width='20' height='20' fill='#1F4E9C'/>\
             </svg>",
        ),
        (
            "pattern-mutual",
            false,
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
        (
            "mask-self",
            false,
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
               <defs><mask id='m' mask='url(#m)'><rect width='20' height='20' fill='white'/></mask></defs>\
               <rect width='20' height='20' fill='#1F4E9C' mask='url(#m)'/>\
             </svg>",
        ),
        (
            "mask-mutual",
            false,
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
               <defs>\
                 <mask id='m1'><rect width='20' height='20' fill='white' mask='url(#m2)'/></mask>\
                 <mask id='m2'><rect width='20' height='20' fill='white' mask='url(#m1)'/></mask>\
               </defs>\
               <rect width='20' height='20' fill='#1F4E9C' mask='url(#m1)'/>\
             </svg>",
        ),
        (
            "clip-path-self",
            false,
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
               <defs><clipPath id='c' clip-path='url(#c)'><rect width='20' height='20'/></clipPath></defs>\
               <rect width='20' height='20' fill='#1F4E9C' clip-path='url(#c)'/>\
             </svg>",
        ),
        (
            "clip-path-mutual",
            false,
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
               <defs>\
                 <clipPath id='c1'><rect width='20' height='20' clip-path='url(#c2)'/></clipPath>\
                 <clipPath id='c2'><rect width='20' height='20' clip-path='url(#c1)'/></clipPath>\
               </defs>\
               <rect width='20' height='20' fill='#1F4E9C' clip-path='url(#c1)'/>\
             </svg>",
        ),
        (
            "filter-self-href",
            false,
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
               <defs><filter id='f' href='#f'/></defs>\
               <rect width='20' height='20' fill='#1F4E9C' filter='url(#f)'/>\
             </svg>",
        ),
        (
            "filter-feimage-cycle",
            false,
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
               <defs><filter id='f'><feImage href='#target'/></filter></defs>\
               <g id='target' filter='url(#f)'><rect width='20' height='20' fill='#1F4E9C'/></g>\
             </svg>",
        ),
        (
            "gradient-linear-self",
            true,
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
               <defs><linearGradient id='g' href='#g'/></defs>\
               <rect width='20' height='20' fill='url(#g)'/>\
               <rect x='20' width='20' height='20' fill='#1F4E9C'/>\
             </svg>",
        ),
        (
            "gradient-radial-mutual",
            true,
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
               <defs>\
                 <radialGradient id='g1' href='#g2'/>\
                 <radialGradient id='g2' href='#g1'/>\
               </defs>\
               <rect width='20' height='20' fill='url(#g1)'/>\
               <rect x='20' width='20' height='20' fill='#1F4E9C'/>\
             </svg>",
        ),
        (
            "marker-self",
            false,
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
               <defs><marker id='mk' markerWidth='4' markerHeight='4'>\
                 <path d='M0 0 L4 4' stroke='black' marker-start='url(#mk)'/>\
               </marker></defs>\
               <path d='M0 10 L20 10' stroke='black' marker-start='url(#mk)'/>\
               <rect x='20' width='20' height='20' fill='#1F4E9C'/>\
             </svg>",
        ),
    ];
    let opts = RenderOptions::default();
    for (label, expect_safe_sibling, svg) in cases {
        let mut o = opts.clone();
        o.assets
            .files
            .insert("cycle.svg".into(), svg.as_bytes().to_vec());
        let out = render(&format!("<img src='cycle.svg'>{MARK}"), &o).unwrap();
        assert!(
            out.warnings.iter().any(|w| w.contains("cycle")),
            "{label}: expected cycle warning, got {:?}",
            out.warnings
        );
        let colors = fill_colors(&out.pdf);
        assert!(
            colors.contains(&MARK_COLOR),
            "{label}: rest of page must render"
        );
        if expect_safe_sibling {
            assert!(
                colors.contains(&SAFE_COLOR),
                "{label}: legal residual sibling paint must still render"
            );
        }
    }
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
// 6. <script>, on* handlers, and zero PDF actions
// ---------------------------------------------------------------------------

#[test]
fn script_element_is_inert_and_absent_from_pdf() {
    // Include two `<script>` elements (must emit a single deduplicated `<script>` warning) and a
    // visible `<text>` control to verify structured PDF text extraction works on this document.
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='24'>\
                 <script>SENTINEL_SCRIPT_PAYLOAD_98765()</script>\
                 <script>SECOND_SCRIPT_PAYLOAD_444()</script>\
                 <rect width='20' height='20' fill='#1F4E9C'/>\
                 <text x='24' y='16' font-size='12'>VISIBLE_LABEL</text>\
               </svg>";
    let opts = RenderOptions::default();
    for (mode, out) in render_three(svg, &opts) {
        assert_eq!(
            out.warnings
                .iter()
                .filter(|w| w.contains("<script>"))
                .count(),
            1,
            "{mode}: expected one deduplicated <script> warning, got {:?}",
            out.warnings
        );
        assert!(
            find_pdf_actions(&out.pdf).is_empty(),
            "{mode}: PDF must contain no actions"
        );
        assert!(
            pdf_extracted_text(&out.pdf).contains("VISIBLE_LABEL"),
            "{mode}: positive text control must be decoded by PDF text extraction"
        );
        for forbidden in [
            "SENTINEL_SCRIPT_PAYLOAD_98765",
            "SECOND_SCRIPT_PAYLOAD_444",
            "<script",
        ] {
            assert!(
                !pdf_contains_text(&out.pdf, forbidden),
                "{mode}: {forbidden} must not appear in PDF"
            );
        }
        let colors = fill_colors(&out.pdf);
        assert!(colors.contains(&SAFE_COLOR));
        assert!(colors.contains(&MARK_COLOR));
    }
}

#[test]
fn event_handler_attributes_are_inert_and_absent_from_pdf() {
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='24' \
                    onload='SENTINEL_ONLOAD_111()'>\
                 <rect width='20' height='20' fill='#1F4E9C' \
                       onclick='SENTINEL_ONCLICK_222()' onmouseover='SENTINEL_ONOVER_333()'/>\
                 <text x='24' y='16' font-size='12'>HANDLER_CONTROL</text>\
               </svg>";
    let opts = RenderOptions::default();
    for (mode, out) in render_three(svg, &opts) {
        assert!(
            out.warnings
                .iter()
                .any(|w| w.contains("onload") || w.contains("onclick")),
            "{mode}: expected event handler warning, got {:?}",
            out.warnings
        );
        assert!(find_pdf_actions(&out.pdf).is_empty());
        assert!(
            pdf_extracted_text(&out.pdf).contains("HANDLER_CONTROL"),
            "{mode}: positive text control must be decoded by PDF text extraction"
        );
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
// 7. <foreignObject> in SVG image and inline <svg>
// ---------------------------------------------------------------------------

#[test]
fn foreign_object_in_svg_image_is_not_drawn_and_cannot_restyle_siblings() {
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='24'>\
                 <foreignObject width='20' height='20'>\
                   <div xmlns='http://www.w3.org/1999/xhtml'>\
                     <style>rect { fill: #DD2211 !important; }</style>\
                     <p style='background:#DD2211'>FOREIGN_HIDDEN_TEXT</p>\
                   </div>\
                 </foreignObject>\
                 <rect x='20' width='20' height='20' fill='#1F4E9C'/>\
                 <text x='44' y='16' font-size='12'>SVG_VISIBLE_TEXT</text>\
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
        pdf_extracted_text(&out.pdf).contains("SVG_VISIBLE_TEXT"),
        "positive sibling text control must be decoded by PDF text extraction"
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
    let server = CountingServer::start();
    let opts = server.allow_options();
    let leak_css = format!("http://127.0.0.1:{}/leak.css", server.port);
    let leak_img = format!("http://127.0.0.1:{}/leak.png", server.port);
    let leak_has = format!("http://127.0.0.1:{}/has.png", server.port);

    // 1. Title, bookmarks, links/anchors, image maps, styles, writing-mode, and :has()
    let html = format!(
        "<!doctype html><html><head>\
           <style>\
             body:has(.foreign-marker) #has-target {{ background: #DD2211; background-image: url('{leak_has}'); }}\
             #has-target {{ width: 10px; height: 10px; }}\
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
           <div id='has-target'></div>\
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
        server.connections(),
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
// 9. Namespace shadowing, HTML integration points, malformed URLs, and selector/context charging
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
    // Use a small configured `max_svg_path_segments` budget (400) with a 30-segment marker:
    // - 20 `<use>` instances of a 2-segment line: accepted without markers (~45 segments),
    //   refused when inheriting `marker-start` or `marker-end` (~645 segments > 400).
    // - Direct `marker-mid` on a 25-vertex path: accepted without marker (~30 segments),
    //   refused with `marker-mid` (23 * 30 + 30 = 720 > 400).
    let marker_path = "L1 1".repeat(29);
    let make_use_svg = |marker_attr: &str| {
        let uses: String = (0..20)
            .map(|i| {
                format!(
                    "<use href='#line' x='{}' y='{}'{marker_attr}/>",
                    (i % 5) * 8,
                    (i / 5) * 8
                )
            })
            .collect();
        format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='60' height='60'>\
               <defs>\
                 <marker id='dot' markerWidth='4' markerHeight='4' viewBox='0 0 10 10'>\
                   <path d='M0 0{marker_path}' fill='none' stroke='#DD2211'/>\
                 </marker>\
                 <path id='line' d='M0 0 L4 1' fill='none' stroke='#1F4E9C'/>\
               </defs>\
               {uses}\
               <rect x='40' y='40' width='16' height='16' fill='#1F4E9C'/>\
             </svg>"
        )
    };
    let host_path = "l1 1".repeat(24);
    let make_direct_svg = |marker_attr: &str| {
        format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='60' height='60'>\
               <defs>\
                 <marker id='dot' markerWidth='4' markerHeight='4' viewBox='0 0 10 10'>\
                   <path d='M0 0{marker_path}' fill='none' stroke='#DD2211'/>\
                 </marker>\
               </defs>\
               <path d='M0 0{host_path}' fill='none' stroke='black'{marker_attr}/>\
               <rect x='40' y='40' width='16' height='16' fill='#1F4E9C'/>\
             </svg>"
        )
    };

    for (label, svg, should_refuse) in [
        ("use-without-marker", make_use_svg(""), false),
        (
            "use-marker-start",
            make_use_svg(" marker-start='url(#dot)'"),
            true,
        ),
        (
            "use-marker-end",
            make_use_svg(" marker-end='url(#dot)'"),
            true,
        ),
        ("direct-without-marker", make_direct_svg(""), false),
        (
            "direct-marker-mid",
            make_direct_svg(" marker-mid='url(#dot)'"),
            true,
        ),
    ] {
        let mut opts = RenderOptions::default();
        opts.limits.max_svg_path_segments = 400;
        opts.assets
            .files
            .insert(format!("{label}.svg"), svg.into_bytes());
        let out = render(&format!("<img src='{label}.svg'>{MARK}"), &opts).unwrap();
        let colors = fill_colors(&out.pdf);
        if should_refuse {
            assert!(
                out.warnings
                    .iter()
                    .any(|w| w.contains("max_svg_path_segments")),
                "{label}: expected max_svg_path_segments warning, got {:?}",
                out.warnings
            );
            assert!(
                !colors.contains(&SAFE_COLOR),
                "{label}: over-limit SVG must be refused"
            );
        } else {
            assert!(
                out.warnings.is_empty(),
                "{label}: under-limit control must not warn, got {:?}",
                out.warnings
            );
            assert!(
                colors.contains(&SAFE_COLOR),
                "{label}: under-limit control must render"
            );
        }
        assert!(colors.contains(&MARK_COLOR));
    }
}

#[test]
fn stylesheet_pattern_charges_only_matching_shapes_and_still_blocks_bombs() {
    let cell_color: [u8; 3] = [0x15, 0x68, 0xA8];
    let hatch_color: [u8; 3] = [0xAA, 0x33, 0x44];
    let heatmap_cell: [u8; 3] = [0x26, 0x80, 0xAD];
    let heatmap_legend: [u8; 3] = [0x92, 0x39, 0x4E];

    // 25-segment pattern tile + 40 grid cells under a small `max_svg_path_segments = 500` cap:
    // charging the pattern to all 40 cells (40 * 25 = 1,000 > 500) refuses the SVG, while
    // charging only the legend rect stays well under 500.
    let hatch_path = "L10 10".repeat(24);
    let cells: String = (0..40)
        .map(|i| {
            format!(
                "<rect x='{}' y='{}' width='8' height='8' fill='#1568a8'/>",
                (i % 8) * 10,
                (i / 8) * 10
            )
        })
        .collect();

    // 1. Ordinary drawing: 40 solid cells + 1 legend rect styled with the 25-segment pattern.
    let ordinary_svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='90' height='80' viewBox='0 0 90 80'>\
           <style>.legend {{ fill: url(#hatch) }}</style>\
           <defs>\
             <pattern id='hatch' width='12' height='12' patternUnits='userSpaceOnUse'>\
               <rect width='12' height='6' fill='#aa3344'/>\
               <path d='M0 0{hatch_path}' fill='none' stroke='#aa3344' stroke-width='2'/>\
             </pattern>\
           </defs>\
           {cells}\
           <rect class='legend' x='5' y='55' width='60' height='20'/>\
         </svg>"
    );
    let mut opts = RenderOptions::default();
    opts.limits.max_svg_path_segments = 500;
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
    let hatch_px = pdf_rgb_image_pixel_count(&out.pdf, hatch_color, 4);
    assert!(
        cell_px >= 200,
        "expected >= 200 grid cell pixels ({cell_color:?}), got {cell_px}"
    );
    assert!(
        hatch_px >= 100,
        "expected >= 100 legend hatch pixels ({hatch_color:?}), got {hatch_px}"
    );
    assert!(fill_colors(&out.pdf).contains(&MARK_COLOR));

    // 2. Below-limit inherited-pattern control: a shape without an explicit `fill` inside a
    // matching group genuinely inherits and renders the group's stylesheet pattern.
    let inherited_control_svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='80' height='40' viewBox='0 0 80 40'>\
           <style>.all {{ fill: url(#hatch) }}</style>\
           <defs>\
             <pattern id='hatch' width='12' height='12' patternUnits='userSpaceOnUse'>\
               <rect width='12' height='6' fill='#aa3344'/>\
               <path d='M0 0{hatch_path}' fill='none' stroke='#aa3344' stroke-width='2'/>\
             </pattern>\
           </defs>\
           <g class='all'><rect x='0' y='0' width='80' height='40'/></g>\
         </svg>"
    );
    let mut ctrl_opts = RenderOptions::default();
    ctrl_opts.limits.max_svg_path_segments = 500;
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
    let ctrl_hatch_px = pdf_rgb_image_pixel_count(&ctrl_out.pdf, hatch_color, 4);
    assert!(
        ctrl_hatch_px >= 100,
        "expected >= 100 inherited hatch pixels ({hatch_color:?}), got {ctrl_hatch_px}"
    );
    assert!(fill_colors(&ctrl_out.pdf).contains(&MARK_COLOR));

    // 3. Unsupported attribute-prefix selector (`^=`) alongside a valid `.legend` rule:
    // the skipped selector warns once, cells stay solid `#2680ad`, and the legend draws `#92394e`.
    let reading_cells: String = (0..40)
        .map(|i| {
            format!(
                "<rect class='reading' data-series='observed' x='{}' y='{}' width='8' height='8'/>",
                (i % 8) * 10,
                (i / 8) * 10
            )
        })
        .collect();
    let heatmap_svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='90' height='80'>\
           <style>\
             .reading {{fill:#2680ad}} \
             [data-series^=\"legend\"] {{fill:url(#hatch)}} \
             .legend {{fill:url(#hatch)}}\
           </style>\
           <defs>\
             <pattern id='hatch' width='12' height='12' patternUnits='userSpaceOnUse'>\
               <rect width='12' height='6' fill='#92394e'/>\
               <path d='M0 0{hatch_path}' fill='none' stroke='#92394e' stroke-width='2'/>\
             </pattern>\
           </defs>\
           <g>{reading_cells}\
             <rect class='legend' data-series='legend-modelled' x='5' y='55' width='60' height='20'/>\
           </g>\
         </svg>"
    );
    let mut hm_opts = RenderOptions::default();
    hm_opts.limits.max_svg_path_segments = 500;
    hm_opts
        .assets
        .files
        .insert("heatmap-prefix.svg".into(), heatmap_svg.into_bytes());
    let hm_out = render(&format!("<img src='heatmap-prefix.svg'>{MARK}"), &hm_opts).unwrap();
    assert_eq!(
        hm_out.warnings,
        [
            "a style rule in an SVG was not applied, so what it styles was not drawn as written \
          (in the SVG image `heatmap-prefix.svg`)"
        ],
        "heatmap with unsupported `^=` selector must emit only the skipped-style-rule warning"
    );
    assert!(
        pdf_rgb_image_pixel_count(&hm_out.pdf, heatmap_cell, 4) >= 200,
        "expected heatmap cell pixels ({heatmap_cell:?})"
    );
    assert!(
        pdf_rgb_image_pixel_count(&hm_out.pdf, heatmap_legend, 4) >= 100,
        "expected heatmap legend pixels ({heatmap_legend:?})"
    );
    assert!(fill_colors(&hm_out.pdf).contains(&MARK_COLOR));

    // 4. Stylesheet pattern bombs (direct selector, comment-split compound selector, and inherited
    // group selector where cells omit `fill`) must be refused when applied to all 40 cells.
    let classed_cells: String = (0..40)
        .map(|i| {
            format!(
                "<rect class='cell' x='{}' y='{}' width='8' height='8' fill='#1568a8'/>",
                (i % 8) * 10,
                (i / 8) * 10
            )
        })
        .collect();
    let unfilled_cells: String = (0..40)
        .map(|i| {
            format!(
                "<rect x='{}' y='{}' width='8' height='8'/>",
                (i % 8) * 10,
                (i / 8) * 10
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
                 <rect x='5' y='55' width='20' height='20' fill='#1568a8'/>"
            ),
        ),
    ] {
        let bomb_svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='90' height='80' viewBox='0 0 90 80'>\
               <style>{style}</style>\
               <defs>\
                 <pattern id='hatch' width='12' height='12' patternUnits='userSpaceOnUse'>\
                   <rect width='12' height='6' fill='#aa3344'/>\
                   <path d='M0 0{hatch_path}' fill='none' stroke='#aa3344' stroke-width='2'/>\
                 </pattern>\
               </defs>\
               {body}\
             </svg>"
        );
        let mut bomb_opts = RenderOptions::default();
        bomb_opts.limits.max_svg_path_segments = 500;
        bomb_opts
            .assets
            .files
            .insert(format!("{label}.svg"), bomb_svg.into_bytes());
        let bomb_out = render(&format!("<img src='{label}.svg'>{MARK}"), &bomb_opts).unwrap();
        assert!(
            bomb_out
                .warnings
                .iter()
                .any(|w| w.contains("max_svg_path_segments")),
            "{label}: expected max_svg_path_segments warning, got {:?}",
            bomb_out.warnings
        );
        assert_eq!(
            pdf_rgb_image_pixel_count(&bomb_out.pdf, cell_color, 4),
            0,
            "{label}: stylesheet pattern bomb must be refused"
        );
        assert_eq!(
            pdf_rgb_image_pixel_count(&bomb_out.pdf, hatch_color, 4),
            0,
            "{label}: stylesheet pattern bomb must not render hatch pattern"
        );
        assert!(fill_colors(&bomb_out.pdf).contains(&MARK_COLOR));
    }
}

/// Symbols drawn through `<use>` carrying a pattern class whose inner shapes set their own solid
/// fills must not be charged for the unreachable pattern, and must render identically in decoded
/// dimensions and sampled pixels to a no-class control.
#[test]
fn status_chart_symbols_overriding_use_pattern_class_render() {
    let body_color: [u8; 3] = [0x27, 0x80, 0xAD];
    let mark_color: [u8; 3] = [0xF8, 0xE8, 0x98];
    let legend_color: [u8; 3] = [0x92, 0x39, 0x4E];
    // 35-segment pattern tile + 16 two-shape symbols (32 shapes): charging the tile to the symbol
    // shapes would exceed `max_svg_path_segments = 500` (32 * 35 = 1,120 > 500), while charging
    // only the legend stays well under 500.
    let tile_path = "L6 6".repeat(34);
    let svg_for = |use_class: &str| {
        let uses: String = (0..16)
            .map(|i| {
                format!(
                    "<use{use_class} href='#status' x='{}' y='{}' width='12' height='12'/>",
                    4 + (i % 4) * 16,
                    4 + (i / 4) * 16
                )
            })
            .collect();
        format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='80' height='96'>\
               <style>.badge{{fill:url(#hatch)}} .body{{fill:#2780ad}} .mark{{fill:#f8e898}}</style>\
               <defs>\
                 <pattern id='hatch' width='12' height='12' patternUnits='userSpaceOnUse'>\
                   <rect width='12' height='6' fill='#92394e'/>\
                   <path d='M0 0{tile_path}' fill='none' stroke='#92394e' stroke-width='2'/>\
                 </pattern>\
                 <symbol id='status' viewBox='0 0 12 12'>\
                   <rect class='body' width='12' height='12'/>\
                   <rect class='mark' x='3' y='3' width='6' height='6'/>\
                 </symbol>\
               </defs>\
               <g>{uses}</g>\
               <rect class='badge' x='4' y='72' width='60' height='20'/>\
             </svg>"
        )
    };

    let render_svg = |svg: String| {
        let mut opts = RenderOptions::default();
        opts.limits.max_svg_path_segments = 500;
        opts.assets
            .files
            .insert("status-matrix.svg".into(), svg.into_bytes());
        render(&format!("<img src='status-matrix.svg'>{MARK}"), &opts).unwrap()
    };
    let chart = render_svg(svg_for(" class='badge'"));
    let control = render_svg(svg_for(""));

    let mut summary = Vec::new();
    for (label, out) in [("chart", &chart), ("control", &control)] {
        assert!(
            out.warnings.is_empty(),
            "{label}: status chart must render without warnings, got {:?}",
            out.warnings
        );
        let imgs = page_referenced_rgb_images(&out.pdf);
        assert_eq!(
            imgs.len(),
            1,
            "{label}: expected one page-referenced RGB image"
        );
        let (w, h, ref rgb) = imgs[0];
        let body_px = pdf_rgb_image_pixel_count(&out.pdf, body_color, 4);
        let mark_px = pdf_rgb_image_pixel_count(&out.pdf, mark_color, 4);
        let legend_px = pdf_rgb_image_pixel_count(&out.pdf, legend_color, 4);
        assert!(
            body_px >= 500,
            "{label}: expected symbol body pixels ({body_color:?}), got {body_px}"
        );
        assert!(
            mark_px >= 200,
            "{label}: expected symbol mark pixels ({mark_color:?}), got {mark_px}"
        );
        assert!(
            legend_px >= 100,
            "{label}: expected legend hatch pixels ({legend_color:?}), got {legend_px}"
        );
        // Sample the center of the first symbol (x=10, y=10 in 80x96 -> mark_color).
        let center_mark = rgb_pixel_at(w, rgb, (w * 10) / 80, (h * 10) / 96);
        assert_eq!(
            center_mark, mark_color,
            "{label}: center of first symbol must show mark color"
        );
        assert!(fill_colors(&out.pdf).contains(&MARK_COLOR));
        summary.push((w, h, body_px, mark_px, legend_px));
    }
    assert_eq!(
        summary[0], summary[1],
        "class on `<use>` never reaches overridden symbol shapes, so decoded image dimensions and color counts must match"
    );
}

/// Compact shared definitions: a hatch taking `context-stroke`, a dot pattern, a legend, and an
/// arrow marker.
const COMPACT_CONTEXT_DEFS: &str = r##"
    <pattern id="hatch" width="8" height="8" patternUnits="userSpaceOnUse">
      <rect width="8" height="4" fill="context-stroke"/>
    </pattern>
    <pattern id="dots" width="8" height="8" patternUnits="userSpaceOnUse">
      <rect width="8" height="8" fill="#bfdbfe"/>
      <rect x="2" y="2" width="4" height="4" fill="#1d4ed8"/>
    </pattern>
    <g id="legend">
      <rect width="24" height="16" fill="#f1f5f9" stroke="none"/>
      <rect width="24" height="16" fill="url(#hatch)" stroke="none"/>
    </g>
    <marker id="arrow" markerWidth="6" markerHeight="6" refX="5" refY="3" orient="auto">
      <path d="M0 0L6 3L0 6Z" fill="#1d4ed8"/>
    </marker>"##;

/// A compact chart using `context-stroke` in a legend pattern and a compact icon sheet using
/// `context-fill` (with solid fills and a dot pattern) both render with their distinct colors.
#[test]
fn chart_and_icon_sheets_with_context_paint_beside_patterns_render() {
    let dots: [u8; 3] = [0xBF, 0xDB, 0xFE];
    let hatch: [u8; 3] = [0x47, 0x55, 0x69];
    let teal: [u8; 3] = [0x0F, 0x76, 0x6E];
    let violet: [u8; 3] = [0x7C, 0x3A, 0xED];
    let chart = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="120" height="80" viewBox="0 0 120 80">
  <defs>{COMPACT_CONTEXT_DEFS}
  </defs>
  <rect width="120" height="80" fill="white"/>
  <path d="M12 12V48H108" fill="none" stroke="#475569" stroke-width="2"/>
  <path d="M16 40L52 24L96 18" fill="none" stroke="url(#dots)" stroke-width="8" marker-end="url(#arrow)"/>
  <use href="#legend" x="12" y="56" stroke="#475569"/>
</svg>"##
    );
    let colors = ["#0f766e", "#7c3aed", "#0369a1"];
    let uses: String = (0..12)
        .map(|i| {
            let fill = if i % 4 == 0 {
                "url(#dots)"
            } else {
                colors[i % 3]
            };
            format!(
                "<use href=\"#icon\" x=\"{}\" y=\"{}\" fill=\"{fill}\"/>",
                6 + 16 * (i % 6),
                6 + 18 * (i / 6)
            )
        })
        .collect();
    let icons = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="120" height="72" viewBox="0 0 120 72">
  <defs>{COMPACT_CONTEXT_DEFS}
    <g id="icon"><rect width="12" height="12" fill="context-fill"/><path d="M2 6h8" stroke="white"/></g>
  </defs>
  <rect width="120" height="72" fill="white"/>
  {uses}
  <use href="#legend" x="6" y="48" stroke="#475569"/>
</svg>"##
    );
    // The legend's hatch stripes fill its top 4 px of every 8, over the legend's own
    // `#f1f5f9` background; the axis and plot never reach the legend.
    let legend_bg: [u8; 3] = [0xF1, 0xF5, 0xF9];
    for (label, svg, marks, legend_y) in [
        ("chart", chart, vec![dots, hatch], 56.0),
        ("12-icons", icons, vec![dots, hatch, teal, violet], 48.0),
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
        assert_eq!(
            page_referenced_rgb_images(&out.pdf).len(),
            1,
            "{label}: expected one page-referenced RGB image"
        );
        for color in marks {
            let px = pdf_rgb_image_pixel_count(&out.pdf, color, 8);
            assert!(px >= 20, "{label}: expected pixels of {color:?}, got {px}");
        }
        assert_image_samples(
            &out.pdf,
            120.0,
            &[
                (18.0, legend_y + 2.0, hatch, "legend hatch stripe"),
                (
                    18.0,
                    legend_y + 6.0,
                    legend_bg,
                    "gap between legend stripes",
                ),
                (18.0, legend_y + 10.0, hatch, "second legend hatch stripe"),
            ],
        );
        assert!(fill_colors(&out.pdf).contains(&MARK_COLOR));
    }
}

/// A compact 9-dot pattern tile used for the legend beside solid vector-field arrows.
fn compact_dot_texture() -> String {
    let dots: String = (0..3)
        .flat_map(|y| (0..3).map(move |x| (x, y)))
        .map(|(x, y)| {
            format!(
                "<circle cx='{}' cy='{}' r='1' fill='{}'/>",
                4 + x * 6,
                4 + y * 6,
                ["#5b7989", "#91a7b0"][(x + y) % 2]
            )
        })
        .collect();
    format!(
        "<pattern id='texture' width='20' height='20' patternUnits='userSpaceOnUse'>\
           <rect width='20' height='20' fill='#e9eff2'/>{dots}</pattern>"
    )
}

/// Solid-stroke vector-field arrows sharing a `context-stroke` arrowhead beside a patterned legend
/// must not be charged for the legend's texture pattern, even at a tight `max_svg_path_segments`.
#[test]
fn vector_field_charts_and_icon_sheet_beside_a_patterned_legend_render() {
    let colours = ["#4186b2", "#236192", "#327a6a", "#594f86"];
    let mut arrows = String::new();
    for y in 0..4 {
        for x in 0..6 {
            arrows.push_str(&format!(
                "<path d='M{} {}l8 0' stroke='{}' stroke-width='2'/>",
                10 + 16 * x,
                14 + 14 * y,
                colours[(x + y) % 4]
            ));
        }
    }
    let svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='96'>\
           <rect width='120' height='96' fill='white'/>\
           <defs>{}\
             <marker id='tip' viewBox='0 0 6 6' markerWidth='4' markerHeight='4' refX='5' \
               refY='3' orient='auto'><path d='M0 0L6 3L0 6Z' fill='context-stroke'/></marker>\
           </defs>\
           <rect x='10' y='70' width='40' height='20' fill='url(#texture)'/>\
           <g fill='none' marker-end='url(#tip)'>{arrows}</g>\
         </svg>",
        compact_dot_texture()
    );
    // Charging the 9-dot texture (~300 segments) to all 24 arrows (~7,200 segments) would exceed
    // `max_svg_path_segments = 1_000`, whereas charging it only to the legend stays well under.
    let mut opts = RenderOptions::default();
    opts.limits.max_svg_path_segments = 1_000;
    opts.assets
        .files
        .insert("vector-field.svg".into(), svg.into_bytes());
    let out = render(&format!("<img src='vector-field.svg'>{MARK}"), &opts).unwrap();
    assert!(
        out.warnings.is_empty(),
        "vector field beside patterned legend must render without warnings, got {:?}",
        out.warnings
    );
    assert_eq!(
        page_referenced_rgb_images(&out.pdf).len(),
        1,
        "expected one page-referenced RGB image"
    );
    let expected = [
        [0x41, 0x86, 0xB2],
        [0x23, 0x61, 0x92],
        [0x32, 0x7A, 0x6A],
        [0x59, 0x4F, 0x86],
        [0xE9, 0xEF, 0xF2],
    ];
    for color in expected {
        let px = pdf_rgb_image_pixel_count(&out.pdf, color, 8);
        assert!(px >= 20, "expected pixels of {color:?}, got {px}");
    }
    // Each arrowhead is 8 px tall around a 2 px shaft ending at `(18 + 16x, 14 + 14y)`, so
    // 5 px before the end and 2.5 px above the shaft only the arrowhead paints.
    let mut samples = Vec::new();
    for (x, y) in [(0usize, 0usize), (1, 0), (2, 1), (5, 3)] {
        let (end_x, end_y) = ((18 + 16 * x) as f32, (14 + 14 * y) as f32);
        samples.push((
            end_x - 5.0,
            end_y - 2.5,
            expected[(x + y) % 4],
            "arrowhead beside its shaft",
        ));
        samples.push((
            end_x - 5.0,
            end_y - 5.0,
            [255, 255, 255],
            "white above the arrowhead",
        ));
    }
    // The legend's texture: a dot at tile (4, 4) and background between dots.
    samples.push((24.0, 84.0, [0x5B, 0x79, 0x89], "legend texture dot"));
    samples.push((13.0, 71.0, [0xE9, 0xEF, 0xF2], "legend texture background"));
    assert_image_samples(&out.pdf, 120.0, &samples);
    assert!(fill_colors(&out.pdf).contains(&MARK_COLOR));
}
