//! CLI check that SVG text renders with the bundled fonts only: the PDF is the same whatever
//! fonts the user and fontconfig directories hold. Whether those directories are opened at
//! all is observed by the system-call trace scripts under `tests/ci-local/`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const OK: i32 = 0;

const SIMPLE_TTF: &[u8] = include_bytes!("../../../tests/fixtures/css-at-rules/assets/simple.ttf");

struct ScopedTempDir(PathBuf);

impl ScopedTempDir {
    fn new(test: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "rustyprint-cli-svg-fonts-{}-{test}",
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

fn embedded_fonts(pdf: &[u8]) -> Vec<String> {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    let mut names = Vec::new();
    for object in doc.objects.values() {
        let Ok(dict) = object.as_dict() else {
            continue;
        };
        let is_font = dict
            .get(b"Type")
            .and_then(|v| v.as_name())
            .is_ok_and(|t| t == b"Font");
        if is_font && let Ok(base) = dict.get(b"BaseFont").and_then(|v| v.as_name()) {
            let name = String::from_utf8_lossy(base).into_owned();
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    names
}

fn has_outlined_paths(pdf: &[u8]) -> bool {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    let check = |bytes: &[u8]| {
        lopdf::content::Content::decode(bytes)
            .ok()
            .is_some_and(|c| {
                c.operations
                    .iter()
                    .any(|op| matches!(op.operator.as_str(), "S" | "s" | "B" | "B*"))
            })
    };
    if doc
        .get_pages()
        .values()
        .any(|&p| check(&doc.get_page_content(p)))
    {
        return true;
    }
    doc.objects.values().any(|obj| {
        obj.as_stream().is_ok_and(|s| {
            s.dict
                .get(b"Subtype")
                .and_then(|v| v.as_name())
                .is_ok_and(|n| n == b"Form")
                && s.decompressed_content().ok().is_some_and(|b| check(&b))
        })
    })
}

#[test]
fn svg_text_output_is_unchanged_by_fonts_in_home_and_fontconfig_directories() {
    let dir = ScopedTempDir::new("no-sys-fonts");
    let d = dir.path();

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
         <text x='10' y='50' font-family='Arial, Helvetica, DejaVu Sans' font-size='20' stroke='#000'>CD</text>\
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

    let fonts = embedded_fonts(&bytes_a);
    assert!(!fonts.is_empty(), "expected bundled font embedded in PDF");
    assert!(
        fonts.iter().all(|f| f.contains("Noto")),
        "only bundled Noto fonts may be embedded, got {fonts:?}"
    );
    let doc = lopdf::Document::load_mem(&bytes_a).expect("valid PDF");
    let extracted = doc.extract_text(&[1]).expect("extract text");
    assert!(
        extracted.contains("AB"),
        "expected searchable real text 'AB', got {extracted:?}"
    );
    assert!(
        has_outlined_paths(&bytes_a),
        "expected stroked outlined text paths in PDF"
    );
}
