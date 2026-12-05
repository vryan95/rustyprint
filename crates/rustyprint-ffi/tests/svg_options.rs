//! FFI JSON pass-through tests for all seven SVG limits and `svg_vector_only`.
//! Uses the existing C ABI unchanged (no new FFI function).

use std::ptr;

use rustyprint_ffi::{
    RenderResult as RpResult, Request, Status, rp_render, rp_request_free, rp_request_new,
    rp_result_free, rp_result_pdf, rp_result_status, rp_result_warnings_json,
};

fn render_with_json(options_json: &str, html: &str) -> (Status, Vec<u8>, Vec<String>) {
    // SAFETY: pointers and lengths refer to live UTF-8 slices.
    let req: *mut Request =
        unsafe { rp_request_new(options_json.as_ptr().cast(), options_json.len()) };
    assert!(!req.is_null());
    let mut res: *mut RpResult = ptr::null_mut();
    // SAFETY: `req` is live, `html` is live, `res` is writable.
    let status = unsafe { rp_render(req, html.as_ptr().cast(), html.len(), &mut res) };
    assert!(!res.is_null());
    // SAFETY: `res` is live until freed below.
    let result_status = unsafe { rp_result_status(res) };
    assert_eq!(status, result_status);
    let mut pdf_len = 0usize;
    // SAFETY: `res` is live and `pdf_len` is writable.
    let pdf_ptr = unsafe { rp_result_pdf(res, &mut pdf_len) };
    let pdf = if pdf_ptr.is_null() || pdf_len == 0 {
        Vec::new()
    } else {
        // SAFETY: `pdf_ptr` points to `pdf_len` readable bytes while `res` is alive.
        unsafe { std::slice::from_raw_parts(pdf_ptr, pdf_len) }.to_vec()
    };
    let mut warn_len = 0usize;
    // SAFETY: `res` is live and `warn_len` is writable.
    let warn_ptr = unsafe { rp_result_warnings_json(res, &mut warn_len) };
    let warnings: Vec<String> = if warn_ptr.is_null() || warn_len == 0 {
        Vec::new()
    } else {
        // SAFETY: `warn_ptr` points to `warn_len` UTF-8 bytes while `res` is alive.
        let bytes = unsafe { std::slice::from_raw_parts(warn_ptr.cast::<u8>(), warn_len) };
        serde_json::from_slice(bytes).expect("warnings JSON")
    };
    // SAFETY: `res` and `req` were allocated by the FFI functions and freed once.
    unsafe {
        rp_result_free(res);
        rp_request_free(req);
    }
    (status, pdf, warnings)
}

#[test]
fn ffi_json_entry_enforces_all_svg_limits_and_svg_vector_only() {
    let cases: &[(&str, &str, &str)] = &[
        (
            r#"{"limits":{"max_svg_bytes":40}}"#,
            "<svg width='20' height='20'><rect width='20' height='20' fill='#d02020'/></svg><p>ok</p>",
            "max_svg_bytes",
        ),
        (
            r#"{"limits":{"max_svg_depth":2}}"#,
            "<svg width='20' height='20'><g><rect width='20' height='20' fill='#d02020'/></g></svg><p>ok</p>",
            "max_svg_depth",
        ),
        (
            r#"{"limits":{"max_svg_elements":2}}"#,
            "<svg width='20' height='20'><g/><rect width='20' height='20' fill='#d02020'/></svg><p>ok</p>",
            "max_svg_elements",
        ),
        (
            r#"{"limits":{"max_svg_use_elements":1}}"#,
            "<svg width='20' height='20'><defs><rect id='r' width='10' height='10' fill='#d02020'/></defs><use href='#r'/><use href='#r'/></svg><p>ok</p>",
            "max_svg_use_elements",
        ),
        (
            r#"{"limits":{"max_svg_path_segments":3}}"#,
            "<svg width='20' height='20'><path d='M0 0 L10 0 L10 10 L0 10 Z' fill='#d02020'/></svg><p>ok</p>",
            "max_svg_path_segments",
        ),
        (
            r#"{"limits":{"max_svg_glyphs":3}}"#,
            "<svg width='80' height='20'><text x='2' y='15' font-size='12'>Hello</text></svg><p>ok</p>",
            "max_svg_glyphs",
        ),
        (
            r#"{"limits":{"max_svg_pixels":100}}"#,
            "<svg width='40' height='10'><defs><linearGradient id='g' spreadMethod='repeat'><stop offset='0' stop-color='#f00'/><stop offset='1' stop-color='#00f'/></linearGradient></defs><rect width='40' height='10' fill='url(#g)'/></svg><p>ok</p>",
            "max_svg_pixels",
        ),
        (
            r#"{"svg_vector_only":true}"#,
            "<svg width='40' height='10'><defs><linearGradient id='g' spreadMethod='repeat'><stop offset='0' stop-color='#f00'/><stop offset='1' stop-color='#00f'/></linearGradient></defs><rect width='40' height='10' fill='url(#g)'/></svg><p>ok</p>",
            "svg_vector_only",
        ),
    ];

    for (opts, html, expected) in cases {
        let (status, pdf, warnings) = render_with_json(opts, html);
        assert_eq!(status, Status::Ok, "{opts}");
        assert!(pdf.starts_with(b"%PDF-"), "{opts}");
        assert_eq!(warnings.len(), 1, "{opts}: {warnings:?}");
        assert!(
            warnings[0].contains(expected),
            "{opts}: expected {expected} in {warnings:?}"
        );
    }

    // Invalid option type fails with RP_STATUS_INVALID_OPTIONS.
    let (status, _, _) = render_with_json(r#"{"svg_vector_only":"yes"}"#, "<p>x</p>");
    assert_eq!(status, Status::InvalidOptions);
}
