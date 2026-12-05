//! CLI `--report <FILE>` tests for SVG pixel fallback reporting, strict mode
//! `--svg-vector-only`, and unchanged default output when `--report` is omitted.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const OK: i32 = 0;
const WARNINGS: i32 = 5;

struct ScopedTempDir(PathBuf);

impl ScopedTempDir {
    fn new(test: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "rustyprint-cli-svg-report-{}-{test}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScopedTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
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

/// Parses a whole `--report` file and checks its structure: an object with exactly the keys
/// `warnings` (an array of strings) and `svg_fallbacks` (an object with exactly the keys
/// `count` and `pixels`, each a non-negative integer). Returns the warnings and the two counts.
fn parse_report(report: &str) -> (Vec<String>, u64, u64) {
    let value: serde_json::Value =
        serde_json::from_str(report).unwrap_or_else(|e| panic!("invalid JSON ({e}): {report}"));
    let top = value
        .as_object()
        .unwrap_or_else(|| panic!("report is not a JSON object: {report}"));
    let mut keys: Vec<&str> = top.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["svg_fallbacks", "warnings"], "report keys: {report}");
    let warnings = top["warnings"]
        .as_array()
        .unwrap_or_else(|| panic!("`warnings` is not an array: {report}"))
        .iter()
        .map(|w| {
            w.as_str()
                .unwrap_or_else(|| panic!("warning is not a string ({w}): {report}"))
                .to_owned()
        })
        .collect();
    let fallbacks = top["svg_fallbacks"]
        .as_object()
        .unwrap_or_else(|| panic!("`svg_fallbacks` is not an object: {report}"));
    let mut keys: Vec<&str> = fallbacks.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["count", "pixels"], "svg_fallbacks keys: {report}");
    let int = |key: &str| {
        fallbacks[key]
            .as_u64()
            .unwrap_or_else(|| panic!("`{key}` is not a non-negative integer: {report}"))
    };
    (warnings, int("count"), int("pixels"))
}

/// The `count` and `pixels` of a `--report` file, after checking the whole file.
fn parse_fallback_counts(report: &str) -> (u64, u64) {
    let (_, count, pixels) = parse_report(report);
    (count, pixels)
}

#[test]
fn cli_report_covers_no_svg_vector_dedup_fallback_and_strict_mode() {
    let dir = ScopedTempDir::new("matrix");
    let d = dir.path();

    let grad_svg = "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='10'>\
        <defs><linearGradient id='g' spreadMethod='repeat'><stop offset='0' stop-color='#d02020'/>\
        <stop offset='1' stop-color='#2040d0'/></linearGradient></defs>\
        <rect width='40' height='10' fill='url(#g)'/></svg>";
    let vector_svg = "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='10'>\
        <rect width='40' height='10' fill='#20a030'/></svg>";

    let cases: &[(&str, String, (u64, u64), usize)] = &[
        ("no-svg", "<p>Plain HTML</p>".to_owned(), (0, 0), 0),
        ("pure-vector", format!("{vector_svg}<p>ok</p>"), (0, 0), 0),
        (
            "reused-fallback-three-times",
            format!("{grad_svg}{grad_svg}{grad_svg}<p>ok</p>"),
            (1, 160 * 40),
            1,
        ),
    ];

    for (name, html, expected_fallbacks, expected_images) in cases {
        let input = write(d, &format!("{name}.html"), html);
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
        assert!(json.ends_with('\n'), "{name}: report must end with newline");
        assert_eq!(
            parse_fallback_counts(&json),
            *expected_fallbacks,
            "{name}: {json}"
        );
        assert!(parse_report(&json).0.is_empty(), "{name}: {json}");
        assert_eq!(
            image_count(&fs::read(&pdf).unwrap()),
            *expected_images,
            "{name}"
        );
    }

    // Strict mode (`--svg-vector-only`): refuses fallback with warning, 0 images, and
    // `(0, 0)` reported in `--report`, even when `--fail-on-warnings` exits 5.
    let strict_in = write(d, "strict.html", format!("{grad_svg}<p>ok</p>"));
    let strict_pdf = d.join("strict.pdf");
    let strict_report = d.join("strict.report.json");
    let out = run(&[
        strict_in.to_str().unwrap(),
        "-o",
        strict_pdf.to_str().unwrap(),
        "--svg-vector-only",
        "--report",
        strict_report.to_str().unwrap(),
    ]);
    assert_eq!(out.status.code(), Some(OK));
    assert!(out.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("svg_vector_only"), "{stderr}");
    let json = fs::read_to_string(&strict_report).expect("strict report written");
    let (warnings, count, pixels) = parse_report(&json);
    assert_eq!((count, pixels), (0, 0), "{json}");
    assert_eq!(warnings.len(), 1, "{json}");
    assert!(warnings[0].contains("svg_vector_only"), "{json}");
    assert_eq!(image_count(&fs::read(&strict_pdf).unwrap()), 0);

    let fail_report = d.join("strict-fail.report.json");
    let fail_pdf = d.join("strict-fail.pdf");
    let fail = run(&[
        strict_in.to_str().unwrap(),
        "-o",
        fail_pdf.to_str().unwrap(),
        "--svg-vector-only",
        "--fail-on-warnings",
        "--report",
        fail_report.to_str().unwrap(),
    ]);
    assert_eq!(fail.status.code(), Some(WARNINGS));
    assert!(!fail_pdf.exists());
    let json_fail = fs::read_to_string(&fail_report).expect("report written before exit 5");
    assert!(json_fail.ends_with('\n'), "{json_fail}");
    let (warnings, count, pixels) = parse_report(&json_fail);
    assert_eq!((count, pixels), (0, 0), "{json_fail}");
    assert!(
        warnings.len() == 1 && warnings[0].contains("svg_vector_only"),
        "{json_fail}"
    );
}

#[test]
fn cli_without_report_flag_leaves_stdout_stderr_and_exit_unchanged() {
    let dir = ScopedTempDir::new("no-report");
    let d = dir.path();
    let html = "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='10'>\
        <defs><linearGradient id='g'><stop offset='0' stop-color='#d02020'/>\
        <stop offset='1' stop-color='#2040d0'/></linearGradient></defs>\
        <rect width='40' height='10' fill='url(#g)'/></svg><p>ok</p>";
    let input = write(d, "doc.html", html);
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
}
