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

/// A JSON value, as read by [`parse_json`].
#[derive(Debug, PartialEq)]
enum Json {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

/// Parses `text` as one complete JSON document (RFC 8259), panicking on any syntax error or
/// on anything but whitespace after the value.
fn parse_json(text: &str) -> Json {
    struct Reader<'a> {
        text: &'a str,
        bytes: &'a [u8],
        at: usize,
    }
    impl Reader<'_> {
        fn fail(&self, what: &str) -> ! {
            panic!("invalid JSON at byte {}: {what}: {:?}", self.at, self.text)
        }
        fn skip_ws(&mut self) {
            while matches!(self.bytes.get(self.at), Some(b' ' | b'\t' | b'\n' | b'\r')) {
                self.at += 1;
            }
        }
        fn expect(&mut self, byte: u8) {
            if self.bytes.get(self.at) != Some(&byte) {
                self.fail(&format!("expected `{}`", byte as char));
            }
            self.at += 1;
        }
        fn literal(&mut self, word: &str, value: Json) -> Json {
            if !self.text[self.at..].starts_with(word) {
                self.fail(&format!("expected `{word}`"));
            }
            self.at += word.len();
            value
        }
        fn value(&mut self) -> Json {
            self.skip_ws();
            let value = match self.bytes.get(self.at) {
                Some(b'{') => {
                    self.at += 1;
                    let mut members = Vec::new();
                    self.skip_ws();
                    if self.bytes.get(self.at) == Some(&b'}') {
                        self.at += 1;
                    } else {
                        loop {
                            self.skip_ws();
                            let key = self.string();
                            self.skip_ws();
                            self.expect(b':');
                            members.push((key, self.value()));
                            self.skip_ws();
                            match self.bytes.get(self.at) {
                                Some(b',') => self.at += 1,
                                Some(b'}') => {
                                    self.at += 1;
                                    break;
                                }
                                _ => self.fail("expected `,` or `}`"),
                            }
                        }
                    }
                    Json::Object(members)
                }
                Some(b'[') => {
                    self.at += 1;
                    let mut items = Vec::new();
                    self.skip_ws();
                    if self.bytes.get(self.at) == Some(&b']') {
                        self.at += 1;
                    } else {
                        loop {
                            items.push(self.value());
                            self.skip_ws();
                            match self.bytes.get(self.at) {
                                Some(b',') => self.at += 1,
                                Some(b']') => {
                                    self.at += 1;
                                    break;
                                }
                                _ => self.fail("expected `,` or `]`"),
                            }
                        }
                    }
                    Json::Array(items)
                }
                Some(b'"') => Json::String(self.string()),
                Some(b't') => self.literal("true", Json::Bool(true)),
                Some(b'f') => self.literal("false", Json::Bool(false)),
                Some(b'n') => self.literal("null", Json::Null),
                Some(b'-' | b'0'..=b'9') => {
                    let start = self.at;
                    if self.bytes[self.at] == b'-' {
                        self.at += 1;
                    }
                    let digits = |r: &mut Self| {
                        let from = r.at;
                        while r.bytes.get(r.at).is_some_and(u8::is_ascii_digit) {
                            r.at += 1;
                        }
                        if r.at == from {
                            r.fail("expected a digit");
                        }
                    };
                    if self.bytes.get(self.at) == Some(&b'0') {
                        self.at += 1;
                    } else {
                        digits(self);
                    }
                    if self.bytes.get(self.at) == Some(&b'.') {
                        self.at += 1;
                        digits(self);
                    }
                    if matches!(self.bytes.get(self.at), Some(b'e' | b'E')) {
                        self.at += 1;
                        if matches!(self.bytes.get(self.at), Some(b'+' | b'-')) {
                            self.at += 1;
                        }
                        digits(self);
                    }
                    Json::Number(self.text[start..self.at].to_owned())
                }
                _ => self.fail("expected a value"),
            };
            self.skip_ws();
            value
        }
        fn string(&mut self) -> String {
            self.expect(b'"');
            let mut out = String::new();
            loop {
                let Some(c) = self.text[self.at..].chars().next() else {
                    self.fail("unterminated string");
                };
                self.at += c.len_utf8();
                match c {
                    '"' => return out,
                    '\\' => {
                        let escape = self.bytes.get(self.at).copied();
                        self.at += 1;
                        match escape {
                            Some(b'"') => out.push('"'),
                            Some(b'\\') => out.push('\\'),
                            Some(b'/') => out.push('/'),
                            Some(b'b') => out.push('\u{8}'),
                            Some(b'f') => out.push('\u{c}'),
                            Some(b'n') => out.push('\n'),
                            Some(b'r') => out.push('\r'),
                            Some(b't') => out.push('\t'),
                            Some(b'u') => {
                                let hex = self.text.get(self.at..self.at + 4).unwrap_or("");
                                let unit = u32::from_str_radix(hex, 16)
                                    .unwrap_or_else(|_| self.fail("bad \\u escape"));
                                self.at += 4;
                                out.push(char::from_u32(unit).unwrap_or('\u{fffd}'));
                            }
                            _ => self.fail("bad escape"),
                        }
                    }
                    c if (c as u32) < 0x20 => self.fail("control character in string"),
                    c => out.push(c),
                }
            }
        }
    }
    let mut reader = Reader {
        text,
        bytes: text.as_bytes(),
        at: 0,
    };
    let value = reader.value();
    if reader.at != text.len() {
        reader.fail("trailing data after the value");
    }
    value
}

/// Parses a whole `--report` file and checks its structure: an object with exactly
/// `warnings` (an array of strings) and `svg_fallbacks` (an object with exactly the
/// non-negative integers `count` and `pixels`). Returns the warnings and the two counts.
fn parse_report(report: &str) -> (Vec<String>, u64, u64) {
    let Json::Object(top) = parse_json(report) else {
        panic!("report is not a JSON object: {report}");
    };
    let keys: Vec<&str> = top.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(keys, ["warnings", "svg_fallbacks"], "report keys: {report}");
    let Json::Array(items) = &top[0].1 else {
        panic!("`warnings` is not an array: {report}");
    };
    let warnings = items
        .iter()
        .map(|item| match item {
            Json::String(s) => s.clone(),
            other => panic!("warning is not a string ({other:?}): {report}"),
        })
        .collect();
    let Json::Object(fallbacks) = &top[1].1 else {
        panic!("`svg_fallbacks` is not an object: {report}");
    };
    let keys: Vec<&str> = fallbacks.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(keys, ["count", "pixels"], "svg_fallbacks keys: {report}");
    let int = |value: &Json| match value {
        Json::Number(n) => n
            .parse::<u64>()
            .unwrap_or_else(|e| panic!("`{n}` is not a non-negative integer ({e}): {report}")),
        other => panic!("expected an integer, got {other:?}: {report}"),
    };
    (warnings, int(&fallbacks[0].1), int(&fallbacks[1].1))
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
