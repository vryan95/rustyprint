//! HTTP server tests for per-request SVG limits, server-side ceilings (lowest wins),
//! and `RUSTYPRINT_SVG_VECTOR_ONLY`.

use std::collections::HashMap;

use axum::body::Body;
use axum::http::{Request, Response, StatusCode, header};
use http_body_util::BodyExt;
use rustyprint_server::{Config, app};
use tower::ServiceExt;

fn config(vars: &[(&str, &str)]) -> Config {
    let vars: HashMap<String, String> = vars
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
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

fn warnings(response: &Response<Body>) -> Vec<String> {
    response
        .headers()
        .get("x-rustyprint-warnings")
        .and_then(|v| v.to_str().ok())
        .map(|s| serde_json::from_str(s).expect("warnings JSON"))
        .unwrap_or_default()
}

#[tokio::test]
async fn per_request_svg_limits_and_server_ceilings_lowest_wins() {
    let cases: &[(&str, &str, serde_json::Value, serde_json::Value, &str)] = &[
        (
            "max_svg_bytes",
            "<svg width='20' height='20'><rect width='20' height='20' fill='#d02020'/></svg><p>ok</p>",
            serde_json::json!({ "max_svg_bytes": 40 }),
            serde_json::json!({ "max_svg_bytes": 10000 }),
            "max_svg_bytes",
        ),
        (
            "max_svg_depth",
            "<svg width='20' height='20'><g><g><rect width='20' height='20' fill='#d02020'/></g></g></svg><p>ok</p>",
            serde_json::json!({ "max_svg_depth": 3 }),
            serde_json::json!({ "max_svg_depth": 50 }),
            "max_svg_depth",
        ),
        (
            "max_svg_elements",
            "<svg width='20' height='20'><g/><g/><rect width='20' height='20' fill='#d02020'/></svg><p>ok</p>",
            serde_json::json!({ "max_svg_elements": 3 }),
            serde_json::json!({ "max_svg_elements": 100 }),
            "max_svg_elements",
        ),
        (
            "max_svg_use_elements",
            "<svg width='20' height='20'><defs><rect id='r' width='10' height='10' fill='#d02020'/></defs><use href='#r'/><use href='#r'/></svg><p>ok</p>",
            serde_json::json!({ "max_svg_use_elements": 1 }),
            serde_json::json!({ "max_svg_use_elements": 100 }),
            "max_svg_use_elements",
        ),
        (
            "max_svg_path_segments",
            "<svg width='20' height='20'><path d='M0 0 L10 0 L10 10 L0 10 Z' fill='#d02020'/></svg><p>ok</p>",
            serde_json::json!({ "max_svg_path_segments": 3 }),
            serde_json::json!({ "max_svg_path_segments": 1000 }),
            "max_svg_path_segments",
        ),
        (
            "max_svg_glyphs",
            "<svg width='80' height='20'><text x='2' y='15' font-size='12'>Hello</text></svg><p>ok</p>",
            serde_json::json!({ "max_svg_glyphs": 3 }),
            serde_json::json!({ "max_svg_glyphs": 1000 }),
            "max_svg_glyphs",
        ),
        (
            "max_svg_pixels",
            "<svg width='40' height='10'><defs><linearGradient id='g' spreadMethod='repeat'><stop offset='0' stop-color='#f00'/><stop offset='1' stop-color='#00f'/></linearGradient></defs><rect width='40' height='10' fill='url(#g)'/></svg><p>ok</p>",
            serde_json::json!({ "max_svg_pixels": 100 }),
            serde_json::json!({ "max_svg_pixels": 1_000_000 }),
            "max_svg_pixels",
        ),
    ];

    for (name, html, low_limit, high_limit, expected_warning) in cases {
        // 0. Allowed control: request limit above document usage succeeds with zero warnings.
        let (status, resp, pdf) = send(
            config(&[]),
            json_req(serde_json::json!({
                "html": html,
                "options": { "limits": high_limit }
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{name} allowed");
        assert!(pdf.starts_with(b"%PDF-"), "{name} allowed");
        assert!(
            warnings(&resp).is_empty(),
            "{name} allowed: {:?}",
            warnings(&resp)
        );

        // 1. Per-request limit lower than default server ceiling -> triggers refusal.
        let (status, resp, pdf) = send(
            config(&[]),
            json_req(serde_json::json!({
                "html": html,
                "options": { "limits": low_limit }
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{name}");
        assert!(pdf.starts_with(b"%PDF-"), "{name}");
        let w = warnings(&resp);
        assert_eq!(w.len(), 1, "{name} per-request: {w:?}");
        assert!(w[0].contains(expected_warning), "{name} per-request: {w:?}");

        // 2. Server ceiling lower than request -> lowest wins (request cannot raise above server).
        let server_cfg = config(&[("RUSTYPRINT_LIMITS", &low_limit.to_string())]);
        let (status, resp, _) = send(
            server_cfg,
            json_req(serde_json::json!({
                "html": html,
                "options": { "limits": high_limit }
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{name} ceiling");
        let w = warnings(&resp);
        assert_eq!(w.len(), 1, "{name} ceiling: {w:?}");
        assert!(w[0].contains(expected_warning), "{name} ceiling: {w:?}");
    }
}

#[tokio::test]
async fn server_svg_vector_only_per_request_and_env_ceiling() {
    let grad_html = "<svg width='40' height='10'><defs><linearGradient id='g' spreadMethod='repeat'>\
        <stop offset='0' stop-color='#f00'/><stop offset='1' stop-color='#00f'/>\
        </linearGradient></defs><rect width='40' height='10' fill='url(#g)'/></svg><p>ok</p>";

    // Default server + no option: 0 warnings.
    let (status, resp, _) = send(
        config(&[]),
        json_req(serde_json::json!({ "html": grad_html })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(warnings(&resp).is_empty(), "{:?}", warnings(&resp));

    // Default server + per-request svg_vector_only: true -> warning.
    let (status, resp, _) = send(
        config(&[]),
        json_req(serde_json::json!({
            "html": grad_html,
            "options": { "svg_vector_only": true }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let w = warnings(&resp);
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(w[0].contains("svg_vector_only"), "{w:?}");

    // Server RUSTYPRINT_SVG_VECTOR_ONLY=true cannot be turned off by request.
    let strict_cfg = config(&[("RUSTYPRINT_SVG_VECTOR_ONLY", "true")]);
    let (status, resp, _) = send(
        strict_cfg,
        json_req(serde_json::json!({
            "html": grad_html,
            "options": { "svg_vector_only": false }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let w = warnings(&resp);
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(w[0].contains("svg_vector_only"), "{w:?}");

    // Invalid env value is rejected at startup.
    let err = Config::from_vars(|name| {
        (name == "RUSTYPRINT_SVG_VECTOR_ONLY").then(|| "maybe".to_owned())
    })
    .unwrap_err();
    assert!(err.contains("RUSTYPRINT_SVG_VECTOR_ONLY"), "{err}");
}
