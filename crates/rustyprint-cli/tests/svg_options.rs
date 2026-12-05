//! CLI option tests for SVG limits (`--options`) and `--svg-vector-only`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const OK: i32 = 0;
const INVALID: i32 = 2;
const WARNINGS: i32 = 5;

fn dir(test: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("rustyprint-cli-svg-{}-{test}", std::process::id()));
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

#[test]
fn cli_options_file_enforces_every_svg_limit() {
    let d = dir("limits");
    let cases: &[(&str, &str, &str, &str)] = &[
        (
            "bytes",
            r#"{"limits":{"max_svg_bytes":50}}"#,
            "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'><rect width='20' height='20' fill='#D02020'/></svg>",
            "max_svg_bytes",
        ),
        (
            "depth",
            r#"{"limits":{"max_svg_depth":2}}"#,
            "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'><g><rect width='20' height='20' fill='#D02020'/></g></svg>",
            "max_svg_depth",
        ),
        (
            "elements",
            r#"{"limits":{"max_svg_elements":2}}"#,
            "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'><g/><rect width='20' height='20' fill='#D02020'/></svg>",
            "max_svg_elements",
        ),
        (
            "use_elements",
            r#"{"limits":{"max_svg_use_elements":1}}"#,
            "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'><defs><rect id='r' width='10' height='10' fill='#D02020'/></defs><use href='#r'/><use href='#r'/></svg>",
            "max_svg_use_elements",
        ),
        (
            "path_segments",
            r#"{"limits":{"max_svg_path_segments":3}}"#,
            "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'><path d='M0 0 L10 0 L10 10 L0 10 Z' fill='#D02020'/></svg>",
            "max_svg_path_segments",
        ),
        (
            "glyphs",
            r#"{"limits":{"max_svg_glyphs":3}}"#,
            "<svg xmlns='http://www.w3.org/2000/svg' width='80' height='20'><text x='2' y='15' font-size='12'>Hello</text></svg>",
            "max_svg_glyphs",
        ),
        (
            "pixels",
            r#"{"limits":{"max_svg_pixels":100}}"#,
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='10'><defs><linearGradient id='g' spreadMethod='repeat'><stop offset='0' stop-color='#f00'/><stop offset='1' stop-color='#00f'/></linearGradient></defs><rect width='40' height='10' fill='url(#g)'/></svg>",
            "max_svg_pixels",
        ),
    ];

    for (name, options_json, svg_markup, expected_warning) in cases {
        let svg_file = format!("{name}.svg");
        write(&d, &svg_file, svg_markup);
        let html = write(
            &d,
            &format!("{name}.html"),
            format!("<img src='{svg_file}'><p>ok</p>"),
        );
        let opts = write(&d, &format!("{name}.json"), options_json);
        let out_pdf = d.join(format!("{name}.pdf"));
        let res = run(&[
            html.to_str().unwrap(),
            "-o",
            out_pdf.to_str().unwrap(),
            "--options",
            opts.to_str().unwrap(),
        ]);
        assert_eq!(res.status.code(), Some(OK), "{name}: {:?}", res);
        let err = String::from_utf8_lossy(&res.stderr);
        assert!(
            err.contains(expected_warning),
            "{name}: expected `{expected_warning}` in stderr, got: {err}"
        );
        assert!(out_pdf.exists(), "{name}: PDF written");
    }

    // Invalid option value exits with code 2.
    let html = write(&d, "bad.html", "<p>x</p>");
    let bad_opts = write(&d, "bad.json", r#"{"limits":{"max_svg_bytes":-5}}"#);
    let out_pdf = d.join("bad.pdf");
    let res = run(&[
        html.to_str().unwrap(),
        "-o",
        out_pdf.to_str().unwrap(),
        "--options",
        bad_opts.to_str().unwrap(),
    ]);
    assert_eq!(res.status.code(), Some(INVALID));
}

#[test]
fn cli_svg_vector_only_flag_overrides_options_and_triggers_fail_on_warnings() {
    let d = dir("vector-only");
    let grad = "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='10'>\
                <defs><linearGradient id='g' spreadMethod='repeat'><stop offset='0' stop-color='#f00'/>\
                <stop offset='1' stop-color='#00f'/></linearGradient></defs>\
                <rect width='40' height='10' fill='url(#g)'/></svg>";
    write(&d, "grad.svg", grad);
    let html = write(&d, "in.html", "<img src='grad.svg'><p>marker</p>");
    let opts_false = write(&d, "opts.json", r#"{"svg_vector_only": false}"#);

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

    // With --svg-vector-only --fail-on-warnings: exit code 5.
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
