//! CLI option tests for SVG limits (`--options`) and `--svg-vector-only`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const OK: i32 = 0;
const INVALID: i32 = 2;
const WARNINGS: i32 = 5;

struct ScopedTempDir(PathBuf);

impl ScopedTempDir {
    fn new(test: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("rustyprint-cli-svg-{}-{test}", std::process::id()));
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

#[test]
fn cli_options_file_enforces_svg_limit_and_rejects_invalid_option() {
    let dir = ScopedTempDir::new("limits");
    let d = dir.path();

    // Nested SVG limit in `--options` JSON is enforced and emits its warning on stderr.
    write(
        d,
        "box.svg",
        "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'><rect width='20' height='20' fill='#D02020'/></svg>",
    );
    let html = write(d, "bytes.html", "<img src='box.svg'><p>ok</p>");
    let opts = write(d, "bytes.json", r#"{"limits":{"max_svg_bytes":50}}"#);
    let out_pdf = d.join("bytes.pdf");
    let res = run(&[
        html.to_str().unwrap(),
        "-o",
        out_pdf.to_str().unwrap(),
        "--options",
        opts.to_str().unwrap(),
    ]);
    assert_eq!(res.status.code(), Some(OK), "{res:?}");
    let err = String::from_utf8_lossy(&res.stderr);
    assert!(
        err.contains("max_svg_bytes"),
        "expected `max_svg_bytes` in stderr, got: {err}"
    );
    assert!(
        fs::read(&out_pdf)
            .expect("PDF written")
            .starts_with(b"%PDF-")
    );

    // Invalid option value exits with code 2 and writes no PDF.
    let bad_html = write(d, "bad.html", "<p>x</p>");
    let bad_opts = write(d, "bad.json", r#"{"limits":{"max_svg_bytes":-5}}"#);
    let bad_pdf = d.join("bad.pdf");
    let res = run(&[
        bad_html.to_str().unwrap(),
        "-o",
        bad_pdf.to_str().unwrap(),
        "--options",
        bad_opts.to_str().unwrap(),
    ]);
    assert_eq!(res.status.code(), Some(INVALID));
    assert!(!bad_pdf.exists());
}

#[test]
fn cli_svg_vector_only_flag_overrides_options_and_triggers_fail_on_warnings() {
    let dir = ScopedTempDir::new("vector-only");
    let d = dir.path();
    let grad = "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='10'>\
                <defs><linearGradient id='g' spreadMethod='repeat'><stop offset='0' stop-color='#f00'/>\
                <stop offset='1' stop-color='#00f'/></linearGradient></defs>\
                <rect width='40' height='10' fill='url(#g)'/></svg>";
    write(d, "grad.svg", grad);
    let html = write(d, "in.html", "<img src='grad.svg'><p>marker</p>");
    let opts_false = write(d, "opts.json", r#"{"svg_vector_only": false}"#);

    // Without --svg-vector-only: renders gradient as image with no warnings.
    let pdf_default = d.join("default.pdf");
    let r1 = run(&[
        html.to_str().unwrap(),
        "-o",
        pdf_default.to_str().unwrap(),
        "--options",
        opts_false.to_str().unwrap(),
    ]);
    assert_eq!(r1.status.code(), Some(OK));
    assert!(
        r1.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&r1.stderr)
    );
    assert_eq!(image_count(&fs::read(&pdf_default).unwrap()), 1);

    // With --svg-vector-only overriding opts.json: 0 images, warning on stderr.
    let pdf_strict = d.join("strict.pdf");
    let r2 = run(&[
        html.to_str().unwrap(),
        "-o",
        pdf_strict.to_str().unwrap(),
        "--options",
        opts_false.to_str().unwrap(),
        "--svg-vector-only",
    ]);
    assert_eq!(r2.status.code(), Some(OK));
    let err = String::from_utf8_lossy(&r2.stderr);
    assert!(err.contains("svg_vector_only"), "{err}");
    assert_eq!(image_count(&fs::read(&pdf_strict).unwrap()), 0);

    // With --svg-vector-only --fail-on-warnings: exit code 5 and no PDF written.
    let pdf_fail = d.join("fail.pdf");
    let r3 = run(&[
        html.to_str().unwrap(),
        "-o",
        pdf_fail.to_str().unwrap(),
        "--svg-vector-only",
        "--fail-on-warnings",
    ]);
    assert_eq!(r3.status.code(), Some(WARNINGS));
    assert!(!pdf_fail.exists());
}
