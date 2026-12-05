//! HTTP server tests for SVG pixel fallback reporting headers
//! (`X-Rustyprint-Svg-Fallback-Count`, `X-Rustyprint-Svg-Fallback-Pixels`), A12/A13 fallback
//! coverage, and strict mode `svg_vector_only` (B5).

use std::collections::HashMap;

use axum::body::Body;
use axum::http::{Request, Response, StatusCode, header};
use http_body_util::BodyExt;
use rustyprint_server::{Config, app};
use tower::ServiceExt;

const TINY_PNG_DATA_URI: &str = "data:image/png;base64,\
iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAIAAAD91JpzAAAAEElEQVR4nGP4z8AARAwQCgAf7gP9i18U1AAAAABJRU5ErkJggg==";

fn default_config() -> Config {
    let vars: HashMap<String, String> = HashMap::new();
    Config::from_vars(|name| vars.get(name).cloned()).expect("valid config")
}

async fn send(cfg: Config, request: Request<Body>) -> (StatusCode, Response<Body>, Vec<u8>) {
    let response = app(cfg).oneshot(request).await.unwrap();
    let status = response.status();
    let (parts, body) = response.into_parts();
    let bytes = body.collect().await.unwrap().to_bytes().to_vec();
    (status, Response::from_parts(parts, Body::empty()), bytes)
}

fn json_req(body: serde_json::Value) -> Request<Body> {
    Request::post("/v1/pdf")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn header_u64(response: &Response<Body>, name: &str) -> u64 {
    response
        .headers()
        .get(name)
        .unwrap_or_else(|| panic!("missing header `{name}`"))
        .to_str()
        .expect("ASCII header value")
        .parse::<u64>()
        .expect("u64 header value")
}

fn warnings(response: &Response<Body>) -> Vec<String> {
    response
        .headers()
        .get("x-rustyprint-warnings")
        .and_then(|v| v.to_str().ok())
        .map(|s| serde_json::from_str(s).expect("warnings JSON"))
        .unwrap_or_default()
}

#[tokio::test]
async fn server_reports_svg_fallback_headers_for_no_svg_vector_a12_a13_dedup_and_strict() {
    let grad_svg = "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='10'>\
        <defs><linearGradient id='g' spreadMethod='repeat'><stop offset='0' stop-color='#d02020'/>\
        <stop offset='1' stop-color='#2040d0'/></linearGradient></defs>\
        <rect width='40' height='10' fill='url(#g)'/></svg>";
    let embedded_svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>\
         <image href='{TINY_PNG_DATA_URI}' width='20' height='20'/></svg>"
    );
    let vector_svg = "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='10'>\
        <rect width='40' height='10' fill='#20a030'/></svg>";

    let cases: &[(&str, String, (u64, u64))] = &[
        ("no-svg", "<p>Plain HTML</p>".to_owned(), (0, 0)),
        ("pure-vector", format!("{vector_svg}<p>ok</p>"), (0, 0)),
        (
            "a12-gradient",
            format!("{grad_svg}<p>ok</p>"),
            (1, 160 * 40),
        ),
        (
            "a12-placed-three-times",
            format!("{grad_svg}{grad_svg}{grad_svg}<p>ok</p>"),
            (1, 160 * 40),
        ),
        (
            "a13-embedded-raster",
            format!("{embedded_svg}<p>ok</p>"),
            (1, 4),
        ),
    ];

    for (name, html, (expected_count, expected_pixels)) in cases {
        let (status, resp, pdf) = send(
            default_config(),
            json_req(serde_json::json!({ "html": html })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{name}");
        assert!(pdf.starts_with(b"%PDF-"), "{name}");
        assert!(warnings(&resp).is_empty(), "{name}: {:?}", warnings(&resp));
        assert_eq!(
            header_u64(&resp, "x-rustyprint-svg-fallback-count"),
            *expected_count,
            "{name}"
        );
        assert_eq!(
            header_u64(&resp, "x-rustyprint-svg-fallback-pixels"),
            *expected_pixels,
            "{name}"
        );
    }

    // Strict mode (`svg_vector_only: true`): count=0, pixels=0, warning naming `svg_vector_only`.
    for (name, html) in [
        ("strict-a12", format!("{grad_svg}<p>ok</p>")),
        ("strict-a13", format!("{embedded_svg}<p>ok</p>")),
    ] {
        let (status, resp, pdf) = send(
            default_config(),
            json_req(serde_json::json!({
                "html": html,
                "options": { "svg_vector_only": true }
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{name}");
        assert!(pdf.starts_with(b"%PDF-"), "{name}");
        let w = warnings(&resp);
        assert_eq!(w.len(), 1, "{name}: {w:?}");
        assert!(w[0].contains("svg_vector_only"), "{name}: {w:?}");
        assert_eq!(
            header_u64(&resp, "x-rustyprint-svg-fallback-count"),
            0,
            "{name}"
        );
        assert_eq!(
            header_u64(&resp, "x-rustyprint-svg-fallback-pixels"),
            0,
            "{name}"
        );
    }
}
