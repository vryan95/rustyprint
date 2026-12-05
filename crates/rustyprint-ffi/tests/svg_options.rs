//! FFI JSON pass-through tests for SVG limits and `svg_vector_only`.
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
fn ffi_json_entry_enforces_svg_limit_and_svg_vector_only() {
    let rect_html =
        "<svg width='20' height='20'><rect width='20' height='20' fill='#d02020'/></svg><p>ok</p>";
    let grad_html = "<svg width='40' height='10'><defs><linearGradient id='g' spreadMethod='repeat'>\
        <stop offset='0' stop-color='#f00'/><stop offset='1' stop-color='#00f'/>\
        </linearGradient></defs><rect width='40' height='10' fill='url(#g)'/></svg><p>ok</p>";

    // Positive control: default options render cleanly with zero warnings.
    let (status, pdf, warnings) = render_with_json("{}", rect_html);
    assert_eq!(status, Status::Ok);
    assert!(pdf.starts_with(b"%PDF-"));
    assert!(warnings.is_empty(), "{warnings:?}");

    // Configured SVG limit and `svg_vector_only` both forward through the shared JSON parser.
    let cases: &[(&str, &str, &str)] = &[
        (
            r#"{"limits":{"max_svg_bytes":40}}"#,
            rect_html,
            "max_svg_bytes",
        ),
        (r#"{"svg_vector_only":true}"#, grad_html, "svg_vector_only"),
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
