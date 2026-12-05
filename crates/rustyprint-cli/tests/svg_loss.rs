//! The CLI with `--fail-on-warnings` fails a document whose SVG leaves something out, with the
//! warnings exit code and no output PDF, and renders one that leaves nothing out.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const OK: i32 = 0;
const WARNINGS: i32 = 5;

struct ScopedTempDir(PathBuf);

impl ScopedTempDir {
    fn new(test: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "rustyprint-cli-svg-loss-{}-{test}",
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

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rustyprint"))
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap()
}

fn svg(body: &str) -> String {
    format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
         <rect width='10' height='10' fill='#1F4E9C'/>{body}</svg>"
    )
}

/// Renders `svg` as a file in an `<img>` and inline with `--fail-on-warnings`, and returns
/// each exit code, standard error, and whether the output PDF file was created.
fn strict(dir: &Path, name: &str, svg: &str) -> [(i32, String, bool); 2] {
    fs::write(dir.join(format!("{name}.svg")), svg).unwrap();
    let file = dir.join(format!("{name}-file.html"));
    fs::write(&file, format!("<img src='{name}.svg'><p>after</p>")).unwrap();
    let inline = dir.join(format!("{name}-inline.html"));
    fs::write(&inline, format!("{svg}<p>after</p>")).unwrap();
    [file, inline].map(|html| {
        let pdf = html.with_extension("pdf");
        let out = run(&[
            html.to_str().unwrap(),
            "-o",
            pdf.to_str().unwrap(),
            "--fail-on-warnings",
        ]);
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stderr).into_owned(),
            pdf.exists(),
        )
    })
}

#[test]
fn each_class_of_loss_fails_a_strict_render() {
    let dir = ScopedTempDir::new("classes");
    let d = dir.path();

    // One painted SVG with loss (`<foreignObject>`) and one ignored `@font-face` source verify
    // CLI exit code 5, single matching stderr warning naming the image, and no output PDF.
    let cases = [
        (
            "foreign-object",
            "<foreignObject width='5' height='5'><p xmlns='http://www.w3.org/1999/xhtml'>x</p></foreignObject>",
            "`<foreignObject>`",
            false,
        ),
        (
            "ignored-font-face",
            "<style>@font-face { font-family: Bad; src: local('Noto Sans'); }</style>\
             <text x='2' y='15' font-family='Bad' font-size='12'>A</text>",
            "`@font-face` rule in an SVG was ignored",
            true,
        ),
    ];
    for (name, body, class, names_image) in cases {
        let expected_names = [format!("`{name}.svg`"), "an `<svg>` element".to_owned()];
        for ((how, expected_name), (code, stderr, pdf_exists)) in ["file", "inline"]
            .into_iter()
            .zip(expected_names)
            .zip(strict(d, name, &svg(body)))
        {
            assert_eq!(code, WARNINGS, "{name} ({how}): {stderr}");
            assert!(
                !pdf_exists,
                "{name} ({how}): strict failure must not write PDF"
            );
            assert_eq!(stderr.matches(class).count(), 1, "{name} ({how}): {stderr}");
            if names_image {
                assert!(
                    stderr.contains(&expected_name),
                    "{name} ({how}): stderr does not name {expected_name}: {stderr}"
                );
            }
        }
    }
}

#[test]
fn what_is_not_meant_to_be_drawn_passes_a_strict_render() {
    let dir = ScopedTempDir::new("clean");
    let d = dir.path();
    let cases = [
        (
            "metadata",
            "<title>t</title><desc>d</desc><metadata><x xmlns='http://example.invalid/x'/></metadata>",
        ),
        (
            "hidden",
            "<g display='none'><blob/></g><rect visibility='hidden' width='5' height='5'/>",
        ),
    ];
    for (name, body) in cases {
        for (how, (code, stderr, pdf_exists)) in
            ["file", "inline"].iter().zip(strict(d, name, &svg(body)))
        {
            assert_eq!(code, OK, "{name} ({how}): {stderr}");
            assert!(stderr.is_empty(), "{name} ({how}): {stderr}");
            assert!(pdf_exists, "{name} ({how}): PDF should be written");
        }
    }
}
