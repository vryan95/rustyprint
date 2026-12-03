//! C1 compatibility gate: verifies that every test file, fixture file, sample/bench
//! corpus input, and inline `#[cfg(test)]` unit-test block that already existed at the
//! baseline git ref (`v1.2.0` by default, or `RUSTYPRINT_C1_BASE` when overridden) stays
//! byte-identical to that baseline, except for the two explicitly enumerated additive
//! schema-list hunks:
//!
//! 1. `crates/rustyprint/tests/options.rs`: inserting `"max_svg_pixels",` directly after
//!    `"max_pages",` in `schema_describes_every_option`.
//! 2. `bindings/dotnet/tests/Rustyprint.Tests/OptionsSchemaTests.cs`: inserting
//!    `MaxSvgPixels = 1_000_000,` directly after `MaxImagePixels = 1_000_000,` in
//!    `Covers_every_option_in_the_schema`.
//!
//! ## How inline `#[cfg(test)]` modules are compared
//!
//! For every `.rs` source file under `crates/*/src/` that exists at the baseline ref and
//! differs in the working tree, a Rust lexer scans both versions (skipping line comments,
//! nested block comments, normal/byte/c strings, raw strings `r#"..."#`, and single- or
//! multi-byte UTF-8 char literals) and extracts every `#[cfg(...test...)]`-annotated item
//! (from the attribute through its matching closing `}` or `;`) as well as any standalone
//! `#[test]` item outside a `#[cfg(test)]` block. Line endings are normalized (`\r\n` ->
//! `\n`) for cross-platform comparison. The extracted sequences must match exactly;
//! modifying, deleting, or adding tests inside a base-existing source file fails this gate
//! (new unit tests belong in new source files or new integration test files).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repository root")
}

fn git(root: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let output = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .ok()?;
    output.status.success().then_some(output.stdout)
}

fn normalize_newlines(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r' && i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
            out.push(b'\n');
            i += 2;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

fn is_test_or_fixture_path(path: &str) -> bool {
    path.starts_with("tests/")
        || path.starts_with("bench/")
        || path.starts_with("demos/samples/")
        || path.starts_with("demos/dotnet/RustyprintDemo.Tests/")
        || path.starts_with("demos/node/test/")
        || path.starts_with("demos/rails/test/")
        || path.starts_with("crates/") && (path.contains("/tests/") || path.contains("/benches/"))
        || path.starts_with("bindings/")
            && (path.contains("/tests/") || path.contains("/test/") || path.contains("/spec/"))
}

fn is_source_rs_path(path: &str) -> bool {
    path.starts_with("crates/") && path.contains("/src/") && path.ends_with(".rs")
}

/// Applies an exact single-occurrence anchored hunk to `base` and checks whether the
/// resulting text matches `current` verbatim (no edits, no deletions, no duplicates, no
/// out-of-place insertions).
fn allowed_schema_test_diff(path: &str, base: &str, current: &str) -> bool {
    let hunk: (&str, &str) = match path {
        "crates/rustyprint/tests/options.rs" => (
            "            \"max_pages\",\n            \"timeout_ms\"\n",
            "            \"max_pages\",\n            \"max_svg_pixels\",\n            \"timeout_ms\"\n",
        ),
        "bindings/dotnet/tests/Rustyprint.Tests/OptionsSchemaTests.cs" => (
            "                MaxImagePixels = 1_000_000,\n                Timeout = TimeSpan.FromSeconds(30),\n",
            "                MaxImagePixels = 1_000_000,\n                MaxSvgPixels = 1_000_000,\n                Timeout = TimeSpan.FromSeconds(30),\n",
        ),
        _ => return false,
    };

    let (before, after) = hunk;
    if base.matches(before).count() != 1 {
        return false;
    }
    base.replacen(before, after, 1) == current
}

/// Skips a Rust string, raw string, char literal (ASCII or multi-byte UTF-8), line comment,
/// or nested block comment starting at `i` in `source`, returning the byte index immediately
/// after the token.
fn skip_rust_non_code(source: &str, i: usize) -> Option<usize> {
    let bytes = source.as_bytes();
    let n = bytes.len();
    if i >= n {
        return None;
    }
    // Line comment
    if i + 1 < n && bytes[i] == b'/' && bytes[i + 1] == b'/' {
        let mut j = i + 2;
        while j < n && bytes[j] != b'\n' {
            j += 1;
        }
        return Some(j);
    }
    // Nested block comment
    if i + 1 < n && bytes[i] == b'/' && bytes[i + 1] == b'*' {
        let mut depth = 1usize;
        let mut j = i + 2;
        while j + 1 < n && depth > 0 {
            if bytes[j] == b'/' && bytes[j + 1] == b'*' {
                depth += 1;
                j += 2;
            } else if bytes[j] == b'*' && bytes[j + 1] == b'/' {
                depth -= 1;
                j += 2;
            } else {
                j += 1;
            }
        }
        return Some(j);
    }
    // Raw string: r#"..."#, br#"..."#, cr#"..."#
    let raw_start = if bytes[i] == b'r' {
        Some(i + 1)
    } else if (bytes[i] == b'b' || bytes[i] == b'c') && i + 1 < n && bytes[i + 1] == b'r' {
        Some(i + 2)
    } else {
        None
    };
    if let Some(mut j) = raw_start {
        let mut hashes = 0usize;
        while j < n && bytes[j] == b'#' {
            hashes += 1;
            j += 1;
        }
        if j < n && bytes[j] == b'"' {
            j += 1;
            while j < n {
                if bytes[j] == b'"' {
                    let mut k = j + 1;
                    let mut matched = 0usize;
                    while matched < hashes && k < n && bytes[k] == b'#' {
                        matched += 1;
                        k += 1;
                    }
                    if matched == hashes {
                        return Some(k);
                    }
                }
                j += 1;
            }
            return Some(n);
        }
    }
    // Normal / byte / c string: "...", b"...", c"..."
    let str_quote = if bytes[i] == b'"' {
        Some(i)
    } else if (bytes[i] == b'b' || bytes[i] == b'c') && i + 1 < n && bytes[i + 1] == b'"' {
        Some(i + 1)
    } else {
        None
    };
    if let Some(q) = str_quote {
        let mut j = q + 1;
        while j < n {
            if bytes[j] == b'\\' {
                j = (j + 2).min(n);
            } else if bytes[j] == b'"' {
                return Some(j + 1);
            } else {
                j += 1;
            }
        }
        return Some(n);
    }
    // Char literal: 'x', '×', '\n', '\x7f', '\u{...}', b'x' (distinguished from lifetimes)
    let char_quote = if bytes[i] == b'\'' {
        Some(i)
    } else if bytes[i] == b'b' && i + 1 < n && bytes[i + 1] == b'\'' {
        Some(i + 1)
    } else {
        None
    };
    if let Some(q) = char_quote {
        if q + 2 < n && bytes[q + 1] == b'\\' {
            let mut j = q + 2;
            while j < n && bytes[j] != b'\'' && bytes[j] != b'\n' {
                if bytes[j] == b'\\' {
                    j = (j + 2).min(n);
                } else {
                    j += 1;
                }
            }
            if j < n && bytes[j] == b'\'' {
                return Some(j + 1);
            }
        } else if let Some(rest) = source.get(q + 1..)
            && let Some(ch) = rest.chars().next()
        {
            let after = q + 1 + ch.len_utf8();
            if ch != '\'' && ch != '\n' && after < n && bytes[after] == b'\'' {
                return Some(after + 1);
            }
        }
    }
    None
}

fn is_test_attribute(attr: &str) -> bool {
    let compact: String = attr.chars().filter(|c| !c.is_whitespace()).collect();
    if compact == "#[test]" || compact == "#[cfg(test)]" {
        return true;
    }
    let Some(inner) = compact
        .strip_prefix("#[cfg(")
        .and_then(|s| s.strip_suffix(")]"))
    else {
        return false;
    };
    // Match standalone `test` token inside compound `#[cfg(...)]` expressions.
    inner
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .any(|tok| tok == "test")
}

/// Extracts all `#[cfg(...test...)]` items (and any standalone `#[test]` items outside
/// them) from Rust source text using lexical brace matching.
fn extract_inline_test_blocks(source: &str) -> Vec<String> {
    let bytes = source.as_bytes();
    let n = bytes.len();
    let mut blocks = Vec::new();
    let mut i = 0usize;

    while i < n {
        if let Some(next) = skip_rust_non_code(source, i) {
            i = next;
            continue;
        }
        if bytes[i] == b'#' && i + 1 < n && bytes[i + 1] == b'[' {
            // Find the end of the outer attribute `[ ... ]`
            let mut j = i + 2;
            let mut bracket_depth = 1usize;
            while j < n && bracket_depth > 0 {
                if let Some(next) = skip_rust_non_code(source, j) {
                    j = next;
                    continue;
                }
                match bytes[j] {
                    b'[' => bracket_depth += 1,
                    b']' => bracket_depth -= 1,
                    _ => {}
                }
                j += 1;
            }
            if is_test_attribute(&source[i..j]) {
                // Consume the attached item until its balanced `{ ... }` or terminating `;`.
                let mut k = j;
                let mut brace_depth = 0usize;
                let mut saw_brace = false;
                while k < n {
                    if let Some(next) = skip_rust_non_code(source, k) {
                        k = next;
                        continue;
                    }
                    match bytes[k] {
                        b'{' => {
                            saw_brace = true;
                            brace_depth += 1;
                            k += 1;
                        }
                        b'}' => {
                            brace_depth = brace_depth.saturating_sub(1);
                            k += 1;
                            if saw_brace && brace_depth == 0 {
                                break;
                            }
                        }
                        b';' if !saw_brace => {
                            k += 1;
                            break;
                        }
                        _ => k += 1,
                    }
                }
                blocks.push(source[i..k].to_owned());
                i = k;
                continue;
            }
            i = j;
            continue;
        }
        i += 1;
    }
    blocks
}

#[test]
fn c1_existing_tests_fixtures_and_inline_tests_are_unchanged() {
    let root = repo_root();
    let explicit_base = std::env::var("RUSTYPRINT_C1_BASE").ok();
    let base_ref = explicit_base.as_deref().unwrap_or("v1.2.0");

    let Some(_) = git(
        &root,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{base_ref}^{{commit}}"),
        ],
    ) else {
        if explicit_base.is_some() {
            panic!("RUSTYPRINT_C1_BASE={base_ref} does not resolve to a commit");
        }
        // Shallow CI checkouts may omit historical tags.
        return;
    };

    let tree_bytes =
        git(&root, &["ls-tree", "-r", "--name-only", base_ref]).expect("git ls-tree succeeds");
    let base_files: BTreeSet<String> = String::from_utf8(tree_bytes)
        .expect("UTF-8 paths")
        .lines()
        .map(str::to_owned)
        .collect();

    // Only inspect base-existing files that actually differ between `base_ref` and the
    // working tree (includes both committed and uncommitted changes).
    let diff_bytes =
        git(&root, &["diff", "--name-only", base_ref]).expect("git diff --name-only succeeds");
    let changed_base_files: Vec<String> = String::from_utf8(diff_bytes)
        .expect("UTF-8 paths")
        .lines()
        .filter(|path| base_files.contains(*path))
        .map(str::to_owned)
        .collect();

    let mut violations = Vec::new();

    for path in &changed_base_files {
        let fs_path = root.join(path);

        if is_test_or_fixture_path(path) {
            let base_bytes =
                git(&root, &["show", &format!("{base_ref}:{path}")]).expect("base file exists");
            let Ok(cur_bytes) = fs::read(&fs_path) else {
                violations.push(format!("{path}: base-existing test/fixture was deleted"));
                continue;
            };
            let base_norm = normalize_newlines(&base_bytes);
            let cur_norm = normalize_newlines(&cur_bytes);
            if base_norm != cur_norm {
                let allowed = match (
                    std::str::from_utf8(&base_norm),
                    std::str::from_utf8(&cur_norm),
                ) {
                    (Ok(b), Ok(c)) => allowed_schema_test_diff(path, b, c),
                    _ => false,
                };
                if !allowed {
                    violations.push(format!(
                        "{path}: differs from {base_ref} outside enumerated C1 hunks"
                    ));
                }
            }
        } else if is_source_rs_path(path) {
            let base_bytes =
                git(&root, &["show", &format!("{base_ref}:{path}")]).expect("base source exists");
            let Ok(cur_bytes) = fs::read(&fs_path) else {
                let base_text =
                    String::from_utf8_lossy(&normalize_newlines(&base_bytes)).into_owned();
                if !extract_inline_test_blocks(&base_text).is_empty() {
                    violations.push(format!(
                        "{path}: base-existing source file containing inline tests was removed"
                    ));
                }
                continue;
            };
            let base_norm = normalize_newlines(&base_bytes);
            let cur_norm = normalize_newlines(&cur_bytes);
            if base_norm == cur_norm {
                continue;
            }
            let base_text = String::from_utf8(base_norm).expect("UTF-8 Rust source");
            let cur_text = String::from_utf8(cur_norm).expect("UTF-8 Rust source");
            let base_tests = extract_inline_test_blocks(&base_text);
            let cur_tests = extract_inline_test_blocks(&cur_text);
            if base_tests != cur_tests {
                violations.push(format!(
                    "{path}: inline #[cfg(test)] / #[test] blocks differ from {base_ref} (base: {} blocks, current: {} blocks)",
                    base_tests.len(),
                    cur_tests.len()
                ));
            }
        }
    }

    assert!(
        violations.is_empty(),
        "C1 compatibility gate failed against {base_ref}:\n  - {}",
        violations.join("\n  - ")
    );
}

#[test]
fn inline_test_extractor_handles_strings_comments_unicode_chars_and_compound_cfg() {
    let src = r##"
fn prod() {
    let _ = "#[cfg(test)] mod fake { }";
    /* nested /* comment } */ #[cfg(test)] mod fake2 {} */
    let _c = '×';
    let _b = '}';
}

#[cfg(test)]
mod tests {
    #[test]
    fn t() {
        let _s = r#"}}"#;
        let _ch = '×';
    }
}

#[cfg(all(test, unix))]
fn helper_test_only() {}
"##;
    let blocks = extract_inline_test_blocks(src);
    assert_eq!(blocks.len(), 2, "{blocks:?}");
    assert!(blocks[0].starts_with("#[cfg(test)]\nmod tests {"));
    assert!(blocks[0].ends_with('}'));
    assert_eq!(
        blocks[1],
        "#[cfg(all(test, unix))]\nfn helper_test_only() {}"
    );
}

#[test]
fn allowed_schema_hunk_rejects_out_of_place_or_extra_edits() {
    let base = "fn f() {\n    let x = [\n            \"max_pages\",\n            \"timeout_ms\"\n    ];\n}\n";
    let valid = "fn f() {\n    let x = [\n            \"max_pages\",\n            \"max_svg_pixels\",\n            \"timeout_ms\"\n    ];\n}\n";
    let duplicate = "fn f() {\n    let x = [\n            \"max_pages\",\n            \"max_svg_pixels\",\n            \"max_svg_pixels\",\n            \"timeout_ms\"\n    ];\n}\n";
    let wrong_place = "            \"max_svg_pixels\",\nfn f() {\n    let x = [\n            \"max_pages\",\n            \"timeout_ms\"\n    ];\n}\n";

    assert!(allowed_schema_test_diff(
        "crates/rustyprint/tests/options.rs",
        base,
        valid
    ));
    assert!(!allowed_schema_test_diff(
        "crates/rustyprint/tests/options.rs",
        base,
        duplicate
    ));
    assert!(!allowed_schema_test_diff(
        "crates/rustyprint/tests/options.rs",
        base,
        wrong_place
    ));
}
