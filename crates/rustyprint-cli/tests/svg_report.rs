//! CLI `--report <FILE>` tests for SVG pixel fallback reporting (B4), A12/A13 fallback
//! coverage, strict mode `--svg-vector-only` (B5), and unchanged default output when `--report`
//! is omitted.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const OK: i32 = 0;
const WARNINGS: i32 = 5;

const TINY_PNG_DATA_URI: &str = "data:image/png;base64,\
iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAIAAAD91JpzAAAAEElEQVR4nGP4z8AARAwQCgAf7gP9i18U1AAAAABJRU5ErkJggg==";

fn dir(test: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rustyprint-cli-svg-report-{}-{test}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(dir: &Path, name: &str, contents: impl AsRef<[u8]>) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, contents).unwrap();
    path
}

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rustyprint"))
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap()
}

fn image_count(bytes: &[u8]) -> usize {
    lopdf::Document::load_mem(bytes)
        .expect("valid PDF")
        .objects
        .values()
        .filter(|object| {
            object.as_stream().is_ok_and(|stream| {
                stream
                    .dict
                    .get(b"Subtype")
                    .and_then(|s| s.as_name())
                    .is_ok_and(|name| name == b"Image")
            })
        })
        .count()
}

/// Extracts `"count":N` and `"pixels":P` from a `--report` JSON file.
fn parse_fallback_counts(report: &str) -> (u64, u64) {
    assert!(
        report.contains("\"warnings\"") && report.contains("\"svg_fallbacks\""),
        "unexpected report JSON: {report}"
    );
    let extract = |key: &str| -> u64 {
        let needle = format!("\"{key}\":");
        let after = report
            .split_once(&needle)
            .unwrap_or_else(|| panic!("missing `{needle}` in report: {report}"))
            .1
            .trim_start();
        let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
        digits
            .parse::<u64>()
            .unwrap_or_else(|e| panic!("invalid `{key}` value in report `{report}`: {e}"))
    };
    (extract("count"), extract("pixels"))
}

#[test]
fn cli_report_covers_no_svg_vector_a12_a13_dedup_and_strict_mode() {
    let d = dir("matrix");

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

    let cases: &[(&str, String, (u64, u64), usize)] = &[
        ("no-svg", "<p>Plain HTML</p>".to_owned(), (0, 0), 0),
        ("pure-vector", format!("{vector_svg}<p>ok</p>"), (0, 0), 0),
        (
            "a12-gradient-once",
            format!("{grad_svg}<p>ok</p>"),
            (1, 160 * 40),
            1,
        ),
        (
            "a12-gradient-placed-three-times",
            format!("{grad_svg}{grad_svg}{grad_svg}<p>ok</p>"),
            (1, 160 * 40),
            1,
        ),
        (
            "a13-embedded-raster",
            format!("{embedded_svg}<p>ok</p>"),
            (1, 4),
            1,
        ),
    ];

    for (name, html, expected_fallbacks, expected_images) in cases {
        let input = write(&d, &format!("{name}.html"), html);
        let pdf = d.join(format!("{name}.pdf"));
        let report = d.join(format!("{name}.report.json"));
        let out = run(&[
            input.to_str().unwrap(),
            "-o",
            pdf.to_str().unwrap(),
            "--report",
            report.to_str().unwrap(),
        ]);
        assert_eq!(
            out.status.code(),
            Some(OK),
            "{name}: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stdout.is_empty(), "{name}: stdout must be empty");
        assert!(
            out.stderr.is_empty(),
            "{name}: unexpected stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let json = fs::read_to_string(&report).expect("report written");
        assert_eq!(
            parse_fallback_counts(&json),
            *expected_fallbacks,
            "{name}: {json}"
        );
        assert!(json.contains("\"warnings\":[]"), "{name}: {json}");
        assert_eq!(
            image_count(&fs::read(&pdf).unwrap()),
            *expected_images,
            "{name}"
        );
    }

    // Strict mode (`--svg-vector-only`): refuses A12 and A13 with warning, 0 images, and
    // `(0, 0)` reported in `--report`, even when `--fail-on-warnings` exits 5.
    for (name, html) in [
        ("strict-a12", format!("{grad_svg}<p>ok</p>")),
        ("strict-a13", format!("{embedded_svg}<p>ok</p>")),
    ] {
        let input = write(&d, &format!("{name}.html"), html);
        let pdf = d.join(format!("{name}.pdf"));
        let report = d.join(format!("{name}.report.json"));
        let out = run(&[
            input.to_str().unwrap(),
            "-o",
            pdf.to_str().unwrap(),
            "--svg-vector-only",
            "--report",
            report.to_str().unwrap(),
        ]);
        assert_eq!(out.status.code(), Some(OK), "{name}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("svg_vector_only"), "{name}: {stderr}");
        let json = fs::read_to_string(&report).expect("strict report written");
        assert_eq!(parse_fallback_counts(&json), (0, 0), "{name}: {json}");
        assert!(json.contains("svg_vector_only"), "{name}: {json}");
        assert_eq!(image_count(&fs::read(&pdf).unwrap()), 0, "{name}");

        let report_fail = d.join(format!("{name}-fail.report.json"));
        let pdf_fail = d.join(format!("{name}-fail.pdf"));
        let fail = run(&[
            input.to_str().unwrap(),
            "-o",
            pdf_fail.to_str().unwrap(),
            "--svg-vector-only",
            "--fail-on-warnings",
            "--report",
            report_fail.to_str().unwrap(),
        ]);
        assert_eq!(fail.status.code(), Some(WARNINGS), "{name}");
        let json_fail = fs::read_to_string(&report_fail).expect("report written before exit 5");
        assert_eq!(parse_fallback_counts(&json_fail), (0, 0), "{name}");
    }

    let _ = fs::remove_dir_all(&d);
}

#[test]
fn cli_without_report_flag_leaves_stdout_stderr_and_exit_unchanged() {
    let d = dir("no-report");
    let html = "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='10'>\
        <defs><linearGradient id='g'><stop offset='0' stop-color='#d02020'/>\
        <stop offset='1' stop-color='#2040d0'/></linearGradient></defs>\
        <rect width='40' height='10' fill='url(#g)'/></svg><p>ok</p>";
    let input = write(&d, "doc.html", html);
    let pdf_a = d.join("a.pdf");
    let pdf_b = d.join("b.pdf");
    let report = d.join("report.json");

    let without = run(&[input.to_str().unwrap(), "-o", pdf_a.to_str().unwrap()]);
    let with = run(&[
        input.to_str().unwrap(),
        "-o",
        pdf_b.to_str().unwrap(),
        "--report",
        report.to_str().unwrap(),
    ]);

    assert_eq!(without.status.code(), Some(OK));
    assert_eq!(with.status.code(), Some(OK));
    assert!(without.stdout.is_empty());
    assert!(without.stderr.is_empty());
    assert_eq!(without.stdout, with.stdout);
    assert_eq!(without.stderr, with.stderr);
    assert_eq!(fs::read(&pdf_a).unwrap(), fs::read(&pdf_b).unwrap());

    let _ = fs::remove_dir_all(&d);
}
