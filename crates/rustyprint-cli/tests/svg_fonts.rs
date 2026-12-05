//! CLI checks for SVG `@font-face` rules (strict `--fail-on-warnings` behaviour and F4 proof
//! that system font directories are never consulted).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const OK: i32 = 0;
const WARNINGS: i32 = 5;

const SIMPLE_TTF: &[u8] = include_bytes!("../../../tests/fixtures/css-at-rules/assets/simple.ttf");
const SIMPLE_WOFF2: &[u8] =
    include_bytes!("../../../tests/fixtures/css-at-rules/assets/simple.woff2");

fn base64(bytes: &[u8]) -> String {
    const DIGITS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n =
            chunk.iter().fold(0u32, |n, &byte| n << 8 | u32::from(byte)) << (8 * (3 - chunk.len()));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(DIGITS[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn temp_dir(test: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rustyprint-cli-svg-fonts-{}-{test}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn run(args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rustyprint"));
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for &(k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().unwrap()
}

fn strict_three_ways(dir: &Path, name: &str, svg: &str) -> [(&'static str, i32, String); 3] {
    fs::write(dir.join(format!("{name}.svg")), svg).unwrap();
    let file = dir.join(format!("{name}-file.html"));
    fs::write(&file, format!("<img src='{name}.svg'><p>after</p>")).unwrap();
    let data = format!("data:image/svg+xml;base64,{}", base64(svg.as_bytes()));
    let uri = dir.join(format!("{name}-data.html"));
    fs::write(&uri, format!("<img src='{data}'><p>after</p>")).unwrap();
    let inline = dir.join(format!("{name}-inline.html"));
    fs::write(&inline, format!("{svg}<p>after</p>")).unwrap();

    [("file", file), ("data", uri), ("inline", inline)].map(|(how, html)| {
        let pdf = html.with_extension("pdf");
        let out = run(
            &[
                html.to_str().unwrap(),
                "-o",
                pdf.to_str().unwrap(),
                "--fail-on-warnings",
            ],
            &[],
        );
        (
            how,
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    })
}

#[test]
fn honoured_data_font_passes_strict_render_in_all_three_forms() {
    let d = temp_dir("honoured");
    let uri = format!("data:font/woff2;base64,{}", base64(SIMPLE_WOFF2));
    let svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='50' viewBox='0 0 120 50'>\
         <style>@font-face {{ font-family: 'StrictLabel'; src: url('{uri}') format('woff2'); }}</style>\
         <text x='10' y='35' font-family='StrictLabel' font-size='28'>AB</text>\
         </svg>"
    );
    for (how, code, stderr) in strict_three_ways(&d, "a14", &svg) {
        assert_eq!(code, OK, "a14 ({how}): {stderr}");
        assert!(stderr.is_empty(), "a14 ({how}): {stderr}");
    }
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn ignored_font_sources_fail_strict_render_with_warnings_code() {
    let d = temp_dir("ignored");
    fs::write(d.join("local-file.ttf"), SIMPLE_TTF).unwrap();
    let cases = [
        ("file-url", "url('local-file.ttf')".to_owned()),
        (
            "remote-url",
            "url('https://example.invalid/font.woff2')".to_owned(),
        ),
        ("local", "local('Noto Sans')".to_owned()),
        (
            "unsupported-format",
            format!(
                "url('data:font/ttf;base64,{}') format('svg')",
                base64(SIMPLE_TTF)
            ),
        ),
        (
            "corrupt-data",
            "url('data:font/ttf;base64,AAAA')".to_owned(),
        ),
    ];
    for (name, src) in cases {
        let svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='50' viewBox='0 0 120 50'>\
             <style>@font-face {{ font-family: 'Bad'; src: {src}; }}</style>\
             <text x='10' y='35' font-family='Bad' font-size='24'>A</text>\
             </svg>"
        );
        for (how, code, stderr) in strict_three_ways(&d, name, &svg) {
            assert_eq!(code, WARNINGS, "{name} ({how}): {stderr}");
            assert_eq!(
                stderr
                    .matches("`@font-face` rule in an SVG was ignored")
                    .count(),
                1,
                "{name} ({how}): {stderr}"
            );
        }
    }
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn system_font_directories_are_never_consulted() {
    let d = temp_dir("no-sys-fonts");

    // Environment A: populated font directories & fontconfig pointing to `Test Simple` (`simple.ttf`).
    let populated_home = d.join("home-with-fonts");
    let populated_xdg = d.join("xdg-with-fonts");
    let fc_dir = d.join("fc-fonts");
    fs::create_dir_all(populated_home.join(".fonts")).unwrap();
    fs::create_dir_all(populated_home.join("Library/Fonts")).unwrap();
    fs::create_dir_all(populated_xdg.join("fonts")).unwrap();
    fs::create_dir_all(&fc_dir).unwrap();
    fs::write(populated_home.join(".fonts/TestSimple.ttf"), SIMPLE_TTF).unwrap();
    fs::write(
        populated_home.join("Library/Fonts/TestSimple.ttf"),
        SIMPLE_TTF,
    )
    .unwrap();
    fs::write(populated_xdg.join("fonts/TestSimple.ttf"), SIMPLE_TTF).unwrap();
    fs::write(fc_dir.join("TestSimple.ttf"), SIMPLE_TTF).unwrap();
    let fc_conf = d.join("fonts.conf");
    fs::write(
        &fc_conf,
        format!(
            "<?xml version='1.0'?><fontconfig><dir>{}</dir></fontconfig>",
            fc_dir.display()
        ),
    )
    .unwrap();

    // Environment B: empty directories and nonexistent fontconfig.
    let empty_home = d.join("home-empty");
    let empty_xdg = d.join("xdg-empty");
    fs::create_dir_all(&empty_home).unwrap();
    fs::create_dir_all(&empty_xdg).unwrap();
    let missing_fc = d.join("nonexistent-fonts.conf");

    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='160' height='60' viewBox='0 0 160 60'>\
         <text x='10' y='25' font-family='Test Simple' font-size='20'>AB</text>\
         <text x='10' y='50' font-family='Arial, Helvetica, DejaVu Sans' font-size='20' stroke='#000'>AB</text>\
         </svg>";
    fs::write(d.join("sys.svg"), svg).unwrap();
    let html = d.join("doc.html");
    fs::write(&html, format!("<img src='sys.svg'>{svg}")).unwrap();

    let pdf_a = d.join("with-fonts.pdf");
    let out_a = run(
        &[
            html.to_str().unwrap(),
            "-o",
            pdf_a.to_str().unwrap(),
            "--fail-on-warnings",
        ],
        &[
            ("HOME", populated_home.to_str().unwrap()),
            ("XDG_DATA_HOME", populated_xdg.to_str().unwrap()),
            ("FONTCONFIG_FILE", fc_conf.to_str().unwrap()),
            ("FONTCONFIG_PATH", d.to_str().unwrap()),
        ],
    );
    assert_eq!(
        out_a.status.code(),
        Some(OK),
        "with-fonts: {}",
        String::from_utf8_lossy(&out_a.stderr)
    );

    let pdf_b = d.join("empty-fonts.pdf");
    let out_b = run(
        &[
            html.to_str().unwrap(),
            "-o",
            pdf_b.to_str().unwrap(),
            "--fail-on-warnings",
        ],
        &[
            ("HOME", empty_home.to_str().unwrap()),
            ("XDG_DATA_HOME", empty_xdg.to_str().unwrap()),
            ("FONTCONFIG_FILE", missing_fc.to_str().unwrap()),
            ("FONTCONFIG_PATH", empty_home.to_str().unwrap()),
        ],
    );
    assert_eq!(
        out_b.status.code(),
        Some(OK),
        "empty-fonts: {}",
        String::from_utf8_lossy(&out_b.stderr)
    );

    let bytes_a = fs::read(&pdf_a).unwrap();
    let bytes_b = fs::read(&pdf_b).unwrap();
    assert_eq!(
        bytes_a, bytes_b,
        "PDF output differed when system font directories were populated vs empty"
    );
    assert!(
        !bytes_a
            .windows(b"TestSimple".len())
            .any(|w| w == b"TestSimple"),
        "system font TestSimple must never be loaded from font directories"
    );

    let _ = fs::remove_dir_all(&d);
}
