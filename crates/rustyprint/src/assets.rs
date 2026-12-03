//! The files a document can refer to: stylesheets and images.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use rustyprint_layout::images::{ImageFile, read_image, svg_over_limit};

use crate::remote::{self, Remote};

/// Files a document can refer to by relative or root-relative URL, such as
/// `<link href="style.css">`, `url(img/logo.png)` or `/assets/app.css`, and `data:` URLs.
///
/// Nothing else is read: paths cannot leave [`Assets::directory`], and the renderer only
/// fetches from the network what [`Assets::remote`] allows.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Assets {
    /// Files by the path the document uses, such as `img/logo.png`.
    pub files: BTreeMap<String, Vec<u8>>,
    /// A directory to read files that are not in [`Assets::files`] from.
    pub directory: Option<PathBuf>,
    /// Which absolute `http` and `https` URLs may be fetched; `None` fetches none.
    pub remote: Option<Remote>,
}

impl Assets {
    /// Assets read from a directory.
    pub fn directory(directory: impl Into<PathBuf>) -> Self {
        Self {
            files: BTreeMap::new(),
            directory: Some(directory.into()),
            remote: None,
        }
    }

    /// The contents of the file `url` refers to, or `None` if it is not an available asset.
    /// Remote URLs are not fetched here; see [`Loader`].
    pub fn get(&self, url: &str) -> Option<Vec<u8>> {
        let url = url.trim();
        if let Some(data) = url.strip_prefix("data:") {
            return data_url(data);
        }
        let path = asset_path(url)?;
        if let Some(bytes) = self.files.get(&path).or_else(|| self.files.get(url)) {
            return Some(bytes.clone());
        }
        let directory = self.directory.as_ref()?;
        std::fs::read(directory.join(&path)).ok()
    }
}

impl Assets {
    /// The image file `url` refers to, as [`Assets::get`] reads it, except that an SVG of
    /// more than `max_svg_bytes` bytes is not read, copied or decoded in full: its first
    /// bytes show what it is. Every other file comes back as [`Assets::get`] gives it.
    pub(crate) fn get_image(&self, url: &str, max_svg_bytes: usize) -> Option<ImageFile> {
        let url = url.trim();
        if let Some(data) = url.strip_prefix("data:") {
            return data_url_image(data, max_svg_bytes);
        }
        let path = asset_path(url)?;
        if let Some(bytes) = self.files.get(&path).or_else(|| self.files.get(url)) {
            if svg_over_limit(bytes, max_svg_bytes) {
                return Some(ImageFile::SvgOverLimit);
            }
            return Some(ImageFile::Bytes(bytes.clone()));
        }
        let directory = self.directory.as_ref()?;
        let file = std::fs::File::open(directory.join(&path)).ok()?;
        read_image(file, max_svg_bytes).ok()
    }
}

/// The image in a `data:` URL, given what follows `data:`. One whose media type is
/// `image/svg+xml` is decoded no further than `max_svg_bytes + 1` bytes if those show an SVG
/// over the limit; any other comes back as [`data_url`] decodes it, and is checked as an SVG
/// once decoded if its content is one.
fn data_url_image(data: &str, max_svg_bytes: usize) -> Option<ImageFile> {
    let (header, payload) = data.split_once(',')?;
    let media_type = header.split(';').next().unwrap_or_default().trim();
    if media_type.eq_ignore_ascii_case("image/svg+xml") && payload.len() > max_svg_bytes {
        let base64_encoded = header
            .rsplit(';')
            .next()
            .is_some_and(|last| last.trim().eq_ignore_ascii_case("base64"));
        let first = max_svg_bytes.saturating_add(1);
        let start = if base64_encoded {
            base64_prefix(payload.as_bytes(), first)
        } else {
            percent_decode_prefix(payload.as_bytes(), first)
        };
        if start.is_some_and(|start| svg_over_limit(&start, max_svg_bytes)) {
            return Some(ImageFile::SvgOverLimit);
        }
    }
    data_url(data).map(ImageFile::Bytes)
}

/// The first `count` bytes `percent_decode_bytes` decodes `bytes` to, or `None` where it
/// would fail within them.
fn percent_decode_prefix(bytes: &[u8], count: usize) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(count.min(bytes.len()));
    let mut i = 0;
    while i < bytes.len() && out.len() < count {
        let byte = *bytes.get(i)?;
        if byte == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(byte);
            i += 1;
        }
    }
    Some(out)
}

/// The first `count` bytes `base64(percent_decode_bytes(..))` decodes `bytes` to, or `None`
/// where it would fail within them: both steps in one pass, stopping once `count` are made.
fn base64_prefix(bytes: &[u8], count: usize) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(count.min(bytes.len()));
    let mut buffer = 0u32;
    let mut bits = 0;
    let mut i = 0;
    while i < bytes.len() && out.len() < count {
        let mut byte = *bytes.get(i)?;
        if byte == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            byte = u8::from_str_radix(hex, 16).ok()?;
            i += 3;
        } else {
            i += 1;
        }
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' | b' ' | b'\t' | b'\n' | b'\r' => continue,
            _ => return None,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    Some(out)
}

/// Loads the assets of one render. Remote files are fetched once each, as the remote policy
/// allows, and the reasons they could not be are kept as warnings.
pub(crate) struct Loader<'a> {
    assets: &'a Assets,
    fetched: RefCell<HashMap<String, Fetched>>,
    warnings: RefCell<Vec<String>>,
}

impl<'a> Loader<'a> {
    pub fn new(assets: &'a Assets) -> Self {
        Self {
            assets,
            fetched: RefCell::new(HashMap::new()),
            warnings: RefCell::new(Vec::new()),
        }
    }

    /// The contents of the file `url` refers to: an asset, or a remote file.
    pub fn get(&self, url: &str) -> Option<Vec<u8>> {
        if !remote::is_remote(url) {
            return self.assets.get(url);
        }
        match self.fetch(url, None)? {
            ImageFile::Bytes(bytes) => Some(bytes),
            ImageFile::SvgOverLimit => None,
        }
    }

    /// The image file `url` refers to, as [`Loader::get`] gives it, except that an SVG of
    /// more than `max_svg_bytes` bytes is not read in full ([`Assets::get_image`]).
    pub fn get_image(&self, url: &str, max_svg_bytes: usize) -> Option<ImageFile> {
        if !remote::is_remote(url) {
            return self.assets.get_image(url, max_svg_bytes);
        }
        self.fetch(url, Some(max_svg_bytes))
    }

    /// Fetches the remote file `url`, once, as the remote policy allows; with
    /// `max_svg_bytes`, as an image that is not read past the limit if it is an SVG.
    fn fetch(&self, url: &str, max_svg_bytes: Option<usize>) -> Option<ImageFile> {
        let policy = self.assets.remote.as_ref()?;
        let url = remote::absolute(url);
        let known = self.fetched.borrow().get(&url).cloned();
        match known {
            Some(Fetched::Done(bytes)) => return bytes.map(ImageFile::Bytes),
            // Read only as an image so far: an image asks for it the same way again.
            Some(Fetched::SvgOverLimit) if max_svg_bytes.is_some() => {
                return Some(ImageFile::SvgOverLimit);
            }
            Some(Fetched::SvgOverLimit) | None => {}
        }
        let file = if known.is_none() && self.fetched.borrow().len() >= policy.max_fetches {
            self.warn(
                &url,
                &format!("more than {} files to fetch", policy.max_fetches),
            );
            None
        } else {
            let fetched = match max_svg_bytes {
                Some(max) => policy.fetch_image(&url, max),
                None => policy.fetch(&url).map(ImageFile::Bytes),
            };
            fetched.map_err(|reason| self.warn(&url, &reason)).ok()
        };
        let entry = match &file {
            Some(ImageFile::SvgOverLimit) => Fetched::SvgOverLimit,
            Some(ImageFile::Bytes(bytes)) => Fetched::Done(Some(bytes.clone())),
            None => Fetched::Done(None),
        };
        self.fetched.borrow_mut().insert(url, entry);
        file
    }

    fn warn(&self, url: &str, reason: &str) {
        self.warnings
            .borrow_mut()
            .push(format!("could not fetch `{url}`: {reason}"));
    }

    /// Why remote files could not be fetched, in the order they were tried.
    pub fn warnings(&self) -> Vec<String> {
        self.warnings.borrow().clone()
    }
}

/// What fetching a remote URL came to.
#[derive(Clone)]
enum Fetched {
    /// The file, or `None` if it could not be fetched.
    Done(Option<Vec<u8>>),
    /// An SVG over the limit on bytes, of which only the start was read.
    SvgOverLimit,
}

/// The asset path of a relative URL: percent-decoded, without its query, fragment and `.`
/// segments. A root-relative URL, such as `/assets/app.css` from a web app's view, starts at
/// the asset root. URLs with a scheme, protocol-relative URLs and paths with `..` have none.
fn asset_path(url: &str) -> Option<String> {
    let url = url.split(['?', '#']).next()?;
    if url.contains(':') || url.starts_with("//") || url.starts_with('\\') {
        return None;
    }
    let url = url.strip_prefix('/').unwrap_or(url);
    let decoded = percent_decode(url)?;
    let mut segments = Vec::new();
    for segment in decoded.split(['/', '\\']) {
        match segment {
            "" | "." => {}
            ".." => return None,
            segment => segments.push(segment),
        }
    }
    if segments.is_empty() {
        return None;
    }
    Some(segments.join("/"))
}

fn percent_decode(text: &str) -> Option<String> {
    let bytes = percent_decode_bytes(text.as_bytes())?;
    String::from_utf8(bytes).ok()
}

fn percent_decode_bytes(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Some(out)
}

/// The contents of a `data:` URL (RFC 2397), given what follows `data:`.
fn data_url(data: &str) -> Option<Vec<u8>> {
    let (header, payload) = data.split_once(',')?;
    if header
        .rsplit(';')
        .next()
        .is_some_and(|last| last.trim().eq_ignore_ascii_case("base64"))
    {
        base64(&percent_decode_bytes(payload.as_bytes())?)
    } else {
        percent_decode_bytes(payload.as_bytes())
    }
}

/// Decodes standard or URL-safe base64, ignoring whitespace and padding.
fn base64(input: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buffer = 0u32;
    let mut bits = 0;
    for &byte in input {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' | b' ' | b'\t' | b'\n' | b'\r' => continue,
            _ => return None,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_paths_are_normalized() {
        assert_eq!(asset_path("img/a.png").as_deref(), Some("img/a.png"));
        assert_eq!(
            asset_path("./img//a.png?v=2#x").as_deref(),
            Some("img/a.png")
        );
        assert_eq!(asset_path("my%20logo.png").as_deref(), Some("my logo.png"));
    }

    #[test]
    fn root_relative_paths_start_at_the_asset_root() {
        assert_eq!(
            asset_path("/assets/app-3f9a.css").as_deref(),
            Some("assets/app-3f9a.css")
        );
        assert_eq!(asset_path("/etc/passwd").as_deref(), Some("etc/passwd"));
    }

    #[test]
    fn paths_cannot_escape() {
        for url in [
            "../secret",
            "img/../../secret",
            "/../secret",
            "/",
            "//example.com/a.png",
            "C:\\x",
            "http://example.com/a.png",
            "file:///etc/passwd",
            "",
        ] {
            assert_eq!(asset_path(url), None, "{url}");
        }
    }

    #[test]
    fn files_are_found_by_path() {
        let mut assets = Assets::default();
        assets.files.insert("img/a.png".into(), vec![1, 2, 3]);
        assert_eq!(assets.get("./img/a.png"), Some(vec![1, 2, 3]));
        assert_eq!(assets.get("img/b.png"), None);
        assert_eq!(assets.get("/img/a.png"), Some(vec![1, 2, 3]));
    }

    #[test]
    fn data_urls_decode() {
        let assets = Assets::default();
        assert_eq!(
            assets.get("data:text/plain;base64,aGVsbG8="),
            Some(b"hello".to_vec())
        );
        assert_eq!(assets.get("data:,a%20b"), Some(b"a b".to_vec()));
        assert_eq!(assets.get("data:image/png;base64,!!"), None);
    }
}
