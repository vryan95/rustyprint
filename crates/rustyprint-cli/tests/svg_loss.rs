//! The CLI with `--fail-on-warnings` fails a document whose SVG leaves something out, with the
//! warnings exit code, and renders one that leaves nothing out.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const OK: i32 = 0;
const WARNINGS: i32 = 5;

fn dir(test: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rustyprint-cli-svg-loss-{}-{test}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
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
/// each exit code and standard error.
fn strict(dir: &Path, name: &str, svg: &str) -> [(i32, String); 2] {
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
        )
    })
}

#[test]
fn each_class_of_loss_fails_a_strict_render() {
    let d = dir("classes");
    let cases = [
        (
            "animation",
            "<rect x='20' width='5' height='5'><animate attributeName='x' to='30' dur='1s'/></rect>",
            "animation in an SVG was ignored",
        ),
        (
            "hidden",
            "<g visibility='hidden'><set attributeName='visibility' to='visible' begin='1s'/><rect x='20' width='5' height='5'/></g>",
            "hidden unless animated",
        ),
        (
            "unknown",
            "<blob/>",
            "an SVG element this engine does not draw",
        ),
        (
            "fonts",
            "<defs><font><glyph unicode='a'/></font></defs>",
            "SVG font",
        ),
        (
            "reference",
            "<rect x='20' width='5' height='5' fill='url(#none-such)'/>",
            "a reference in an SVG leads nowhere",
        ),
        (
            "value",
            "<rect x='20' width='10vw' height='5'/>",
            "a value in an SVG could not be read",
        ),
        (
            "filter-input",
            "<filter id='f'><feOffset in='BackgroundImage'/></filter><rect x='20' width='5' height='5' filter='url(#f)'/>",
            "filter in an SVG takes an input that is not drawn",
        ),
        (
            "foreign-object",
            "<foreignObject width='5' height='5'><p xmlns='http://www.w3.org/1999/xhtml'>x</p></foreignObject>",
            "`<foreignObject>`",
        ),
        (
            "bmp",
            "<image width='5' height='5' href='data:image/bmp;base64,Qk06AAAAAAAAADYAAAAoAAAAAQAAAAEAAAABABgAAAAAAAQAAAATCwAAEwsAAAAAAAAAAAAALT7eAA=='/>",
            "an image in an SVG is in a format that is not drawn",
        ),
    ];
    for (name, body, class) in cases {
        for (how, (code, stderr)) in ["file", "inline"].iter().zip(strict(&d, name, &svg(body))) {
            assert_eq!(code, WARNINGS, "{name} ({how}): {stderr}");
            assert_eq!(stderr.matches(class).count(), 1, "{name} ({how}): {stderr}");
        }
    }
    // Only an SVG file has its own style sheet.
    for (name, body, class) in [
        (
            "font-face",
            "<style>@font-face { font-family: A; src: local(A) }</style>",
            "`@font-face` rule in an SVG was ignored",
        ),
        (
            "keyframes",
            "<style>@keyframes a { to { opacity: 0 } }</style>",
            "animation in an SVG was ignored",
        ),
    ] {
        let [(code, stderr), _] = strict(&d, name, &svg(body));
        assert_eq!(code, WARNINGS, "{name}: {stderr}");
        assert_eq!(stderr.matches(class).count(), 1, "{name}: {stderr}");
    }
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn what_is_not_meant_to_be_drawn_passes_a_strict_render() {
    let d = dir("clean");
    let cases = [
        (
            "metadata",
            "<title>t</title><desc>d</desc><metadata><x xmlns='http://example.invalid/x'/></metadata>",
        ),
        (
            "hidden",
            "<g display='none'><blob/></g><rect visibility='hidden' width='5' height='5'/>",
        ),
        (
            "attributes",
            "<rect role='img' aria-label='a' tabindex='0' class='c' id='i' data-x='1' x='20' width='5' height='5'/>",
        ),
        (
            "link",
            "<a href='#i'><rect id='i' x='20' width='5' height='5'/></a>",
        ),
        (
            "defs",
            "<defs><linearGradient id='unused'/><clipPath id='c'><rect width='1' height='1'/></clipPath></defs>",
        ),
        (
            "editor",
            "<x:layer xmlns:x='http://example.invalid/editor' x:name='a'><x:guide/></x:layer>",
        ),
        (
            "hidden-no-animation",
            "<g visibility='hidden'><rect x='20' width='5' height='5'/></g>",
        ),
    ];
    for (name, body) in cases {
        for (how, (code, stderr)) in ["file", "inline"].iter().zip(strict(&d, name, &svg(body))) {
            assert_eq!(code, OK, "{name} ({how}): {stderr}");
        }
    }
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn a_style_rule_for_print_that_is_not_applied_fails_a_strict_render() {
    let d = dir("style-rule");
    let svg = svg("<style>@media print { .s { fill: blue } }</style>\
         <rect class='s' x='20' width='5' height='5' fill='red'/>");
    let [(file_code, file_stderr), (inline_code, inline_stderr)] = strict(&d, "print", &svg);
    assert_eq!(file_code, WARNINGS, "{file_stderr}");
    assert!(
        file_stderr.contains("a style rule in an SVG was not applied"),
        "{file_stderr}"
    );
    // Inline `<svg>` evaluates `@media print` in the host CSS cascade, so it applies cleanly.
    assert_eq!(inline_code, OK, "{inline_stderr}");
}

#[test]
fn a_style_rule_whose_selector_is_not_read_fails_a_strict_render() {
    let d = dir("style-selector");
    let svg = svg("<style>rect.s:not(.x) { fill: blue }</style>\
         <rect class='s' x='20' width='5' height='5' fill='red'/>");
    let [(file_code, file_stderr), (inline_code, inline_stderr)] = strict(&d, "not", &svg);
    assert_eq!(file_code, WARNINGS, "{file_stderr}");
    assert!(
        file_stderr.contains("a style rule in an SVG was not applied"),
        "{file_stderr}"
    );
    // Inline `<svg>` evaluates `:not()` in the host CSS cascade, so it applies cleanly.
    assert_eq!(inline_code, OK, "{inline_stderr}");
}

#[test]
fn a_style_rule_in_an_unevaluable_print_media_query_fails_a_strict_render() {
    let d = dir("unevaluable-media");
    let rule = svg(
        "<style>@media print and (-webkit-min-device-pixel-ratio: 1) { .s { fill: blue } }</style>\
         <rect class='s' x='20' width='5' height='5' fill='red'/>",
    );
    let sheet = svg(
        "<style media='print and (-webkit-min-device-pixel-ratio: 1)'>.s { fill: blue }</style>\
         <rect class='s' x='20' width='5' height='5' fill='red'/>",
    );
    for (name, doc) in [("vendor-rule", &rule), ("vendor-sheet", &sheet)] {
        let names = [format!("`{name}.svg`"), "an `<svg>` element".to_owned()];
        for (expected_name, (code, stderr)) in names.iter().zip(strict(&d, name, doc)) {
            assert_eq!(code, WARNINGS, "{name}: {stderr}");
            assert_eq!(
                stderr
                    .matches("a style rule in an SVG was not applied")
                    .count(),
                1,
                "{name}: {stderr}"
            );
            assert!(
                stderr.contains(expected_name),
                "{name}: {stderr} does not name {expected_name}"
            );
        }
    }
    let screen_rule = svg(
        "<style>@media screen and (-webkit-min-device-pixel-ratio: 1) { .s { fill: blue } }</style>\
         <rect class='s' x='20' width='5' height='5' fill='red'/>",
    );
    let screen_sheet = svg(
        "<style media='screen and (-webkit-min-device-pixel-ratio: 1)'>.s { fill: blue }</style>\
         <rect class='s' x='20' width='5' height='5' fill='red'/>",
    );
    for (name, doc) in [
        ("screen-vendor-rule", &screen_rule),
        ("screen-vendor-sheet", &screen_sheet),
    ] {
        for (code, stderr) in strict(&d, name, doc) {
            assert_eq!(code, OK, "{name}: {stderr}");
            assert!(stderr.is_empty(), "{name}: {stderr}");
        }
    }
    let _ = fs::remove_dir_all(&d);
}
