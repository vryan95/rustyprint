//! SVG images. An `<svg>` element in a document is drawn as shapes and text, so it prints
//! sharply and takes no pixels; what shapes cannot express, such as a gradient or a filter,
//! is drawn to pixels at the size the element is shown at. An SVG file is drawn the same
//! way, except where its pixels themselves are asked for, as for a part of it: it is then
//! drawn to pixels once, with more of them than its size in CSS pixels. Text is in the
//! fonts the engine draws page text in.

pub(crate) mod draw;
pub(crate) mod element;

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use resvg::{tiny_skia, usvg};
use rustyprint_css::ComputedValues;
use rustyprint_css::properties::types::{FamilyName, FontStyle, GenericFamily};
use usvg::fontdb;

use crate::Font;
use crate::display::{DisplayItem, Rect};
use crate::images::{Fit, Image};
use crate::raster::Raster;

/// The image pixels drawn for each CSS pixel of the SVG's size: 384 per inch.
const SCALE: f32 = 4.0;
/// A small SVG file, such as an icon, is drawn with at least this many pixels along its
/// longer side, since it may be shown much larger than its own size.
const MIN_LONG_SIDE: f32 = 1024.0;
/// The most pixels along the longer side.
const MAX_LONG_SIDE: f32 = 4096.0;

/// The most path segments and glyphs the SVGs of one document are drawn with as shapes,
/// counting each use of what `<use>` repeats. A segment takes 28 bytes in the display list
/// and about as many in the PDF, so this is some 200 MB at the worst; a document of five
/// thousand charts has well under a tenth of it. Past it an SVG is left blank with a
/// warning, as one past `max_svg_pixels` is.
pub(crate) const MAX_SHAPES: u64 = 4_000_000;

/// What to warn of when an SVG was left blank for having too many shapes.
pub(crate) fn too_many_shapes() -> String {
    format!(
        "an SVG was left blank: the SVGs of the document draw more than {MAX_SHAPES} path \
         segments and glyphs, counting what each `<use>` repeats"
    )
}

/// The SVG namespace URI (SVG 1.1 / SVG 2).
const SVG_NAMESPACE: &str = "http://www.w3.org/2000/svg";

/// Byte stride between deadline checks during linear prolog and start-tag scans.
const SCAN_DEADLINE_STRIDE: usize = 1024 * 1024;

/// Single-pass classification of image bytes before routing to SVG or raster decoding.
pub(crate) enum Sniffed<'a> {
    /// Definitely not SVG: decode as a raster image without re-sniffing.
    NotSvg,
    /// Valid XML whose root element's expanded name is `{http://www.w3.org/2000/svg}svg`.
    /// Carries the already-parsed XML document so SVG conversion does not parse it twice.
    Svg {
        text: &'a str,
        xml: usvg::roxmltree::Document<'a>,
    },
    /// Candidate SVG markup that failed UTF-8 or XML parsing (such as a truncated `<svg>`),
    /// preserving SVG parse diagnostics.
    InvalidSvg(String),
}

/// Classifies `bytes` in a single linear pass: non-SVG markup (including HTML, non-SVG
/// roots following an SVG DOCTYPE, and foreign-namespace `<svg>` roots) returns
/// [`Sniffed::NotSvg`] before parsing the body so it falls through to the raster decoder
/// with unchanged `v1.2.0` diagnostics.
pub(crate) fn classify(bytes: &[u8]) -> Sniffed<'_> {
    if !is_svg_candidate(bytes) {
        return Sniffed::NotSvg;
    }
    classify_candidate(bytes)
}

/// Confirms the expanded root name of bytes already matched by [`is_svg_candidate`] using
/// the XML parser so character references and entity declarations in namespace bindings work.
pub(crate) fn classify_candidate(bytes: &[u8]) -> Sniffed<'_> {
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) => return Sniffed::InvalidSvg(error.to_string()),
    };
    let xml = match parse_xml(text) {
        Ok(xml) => xml,
        Err(error) => return Sniffed::InvalidSvg(error),
    };
    let root = xml.root_element();
    if root.tag_name().name() == "svg" && root.tag_name().namespace() == Some(SVG_NAMESPACE) {
        Sniffed::Svg { text, xml }
    } else {
        Sniffed::NotSvg
    }
}

/// Single-pass linear prolog and opening-tag check: whether `bytes` starts with an optional
/// UTF-8 BOM, XML 1.0 whitespace, comments, processing instructions, and DOCTYPE
/// declarations leading to a candidate `<svg>` / `<prefix:svg>` root tag or a truncated
/// `<!DOCTYPE svg>` prolog.
///
/// Uses one forward cursor ([`PrologScanner`]) with block-wise whitespace and delimiter
/// scans and a shared deadline-check cadence so every byte is scanned in a single forward
/// pass without overlapping block re-reads. Definite non-SVG roots (including complete
/// unnamespaced `<svg>` tags without a DTD internal subset and literal foreign namespace
/// bindings) are rejected before hashing, UTF-8 validating, or XML-parsing the body, while
/// unresolved bindings (character/entity references, DTD internal subsets) and genuinely
/// truncated SVG candidates defer to [`classify_candidate`].
pub(crate) fn is_svg_candidate(bytes: &[u8]) -> bool {
    let mut scanner = PrologScanner::new(bytes);
    let mut saw_svg_doctype = false;
    let mut has_doctype_subset = false;
    loop {
        scanner.skip_xml_whitespace();
        let rest = scanner.rest();
        if rest.starts_with(b"<!--") {
            scanner.advance(4);
            if !scanner.skip_until_comment_end() {
                return saw_svg_doctype;
            }
        } else if rest.starts_with(b"<?") {
            scanner.advance(2);
            if !scanner.skip_until_pi_end() {
                return saw_svg_doctype;
            }
        } else if let Some(after) = rest.strip_prefix(b"<!DOCTYPE")
            && after.first().is_some_and(|&b| is_xml_whitespace(b))
        {
            scanner.advance(9);
            scanner.skip_xml_whitespace();
            let doctype_name = scanner.scan_name(NameStop::Doctype);
            let doctype_svg = svg_tag_prefix(doctype_name).is_some();
            let Some(subset) = scanner.skip_doctype() else {
                return doctype_svg || saw_svg_doctype;
            };
            saw_svg_doctype |= doctype_svg;
            has_doctype_subset |= subset;
        } else {
            break;
        }
    }
    if scanner.rest().is_empty() {
        return saw_svg_doctype;
    }
    if !scanner.rest().starts_with(b"<") {
        return false;
    }
    scanner.advance(1);
    let root_name = scanner.scan_name(NameStop::Tag);
    let Some(prefix) = svg_tag_prefix(root_name) else {
        return false;
    };
    if prefix == Some(b"xml" as &[u8]) {
        return false;
    }
    matches!(
        scanner.inspect_root_opening_tag(prefix, has_doctype_subset),
        OpeningTagNs::Candidate
    )
}

enum OpeningTagNs {
    /// Opening tag unambiguously binds the root element away from the SVG namespace.
    DefinitelyForeign,
    /// Opening tag may resolve to the SVG namespace or is truncated/unresolved.
    Candidate,
}

#[derive(Clone, Copy)]
enum NameStop {
    Tag,
    Doctype,
    Attr,
}

impl NameStop {
    #[inline]
    fn is_stop(self, b: u8) -> bool {
        match self {
            Self::Tag => is_xml_whitespace(b) || b == b'>' || b == b'/',
            Self::Doctype => is_xml_whitespace(b) || b == b'[' || b == b'>',
            Self::Attr => {
                is_xml_whitespace(b) || matches!(b, b'=' | b'>' | b'/' | b'<' | b'"' | b'\'')
            }
        }
    }

    #[inline(always)]
    fn word_mask(self, w: u64) -> u64 {
        match self {
            Self::Tag => xml_ws_lanes(w) | eq_byte_lanes(w, b'>') | eq_byte_lanes(w, b'/'),
            Self::Doctype => xml_ws_lanes(w) | eq_byte_lanes(w, b'[') | eq_byte_lanes(w, b'>'),
            Self::Attr => {
                xml_ws_lanes(w)
                    | eq_byte_lanes(w, b'=')
                    | eq_byte_lanes(w, b'>')
                    | eq_byte_lanes(w, b'/')
                    | eq_byte_lanes(w, b'<')
                    | eq_byte_lanes(w, b'"')
                    | eq_byte_lanes(w, b'\'')
            }
        }
    }
}

/// Returns a 64-bit mask where bit `8*k + 7` is set iff byte `k` of `word` (little-endian
/// lane order) equals `byte`, with zero cross-lane carries or borrows.
#[inline(always)]
fn eq_byte_lanes(word: u64, byte: u8) -> u64 {
    let x = word ^ u64::from_le_bytes([byte; 8]);
    let nonzero = ((x & 0x7F7F_7F7F_7F7F_7F7F) + 0x7F7F_7F7F_7F7F_7F7F) | x;
    !nonzero & 0x8080_8080_8080_8080
}

/// Returns a 64-bit mask where bit `8*k + 7` is set iff byte `k` of `word` is XML 1.0
/// whitespace (`' '`, `'\t'`, `'\r'`, `'\n'`).
#[inline(always)]
fn xml_ws_lanes(word: u64) -> u64 {
    eq_byte_lanes(word, b' ')
        | eq_byte_lanes(word, b'\t')
        | eq_byte_lanes(word, b'\r')
        | eq_byte_lanes(word, b'\n')
}

/// XML 1.0 § 2.3 whitespace: space, tab, carriage return, and line feed only (not form feed).
#[inline]
fn is_xml_whitespace(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n')
}

/// Single-cursor forward scanner over an XML prolog and root opening tag, sharing one
/// monotonic cursor and one periodic deadline-check cadence across every loop.
struct PrologScanner<'a> {
    bytes: &'a [u8],
    pos: usize,
    next_check: usize,
}

impl<'a> PrologScanner<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        let pos = if bytes.starts_with(b"\xEF\xBB\xBF") {
            3
        } else {
            0
        };
        Self {
            bytes,
            pos,
            next_check: SCAN_DEADLINE_STRIDE,
        }
    }

    #[inline]
    fn rest(&self) -> &'a [u8] {
        &self.bytes[self.pos..]
    }

    #[inline]
    fn advance(&mut self, n: usize) {
        self.pos = self.pos.saturating_add(n).min(self.bytes.len());
    }

    #[inline]
    fn check_deadline_if_due(&mut self) {
        if self.pos >= self.next_check {
            rustyprint_dom::budget::check_deadline();
            self.next_check = self.pos.saturating_add(SCAN_DEADLINE_STRIDE);
        }
    }

    /// End offset of the current 32-byte-block chunk before the next deadline check, rounded
    /// up by at most 31 bytes so interior chunk boundaries stay 32-byte aligned.
    #[inline]
    fn chunk_end_aligned(&self) -> usize {
        let due = self.next_check.min(self.bytes.len());
        if due >= self.bytes.len() || due <= self.pos {
            return self.bytes.len().min(due.max(self.pos));
        }
        let len = due - self.pos;
        let aligned = len.saturating_add(31) & !31;
        self.pos.saturating_add(aligned).min(self.bytes.len())
    }

    /// Skips XML 1.0 whitespace from `self.pos`, returning whether at least one byte was
    /// skipped. Uses 32-byte SWAR blocks after a short scalar prefix.
    fn skip_xml_whitespace(&mut self) -> bool {
        const SPACES: u64 = u64::from_le_bytes([b' '; 8]);
        let start = self.pos;
        let prefix_end = self.pos.saturating_add(8).min(self.bytes.len());
        while self.pos < prefix_end && is_xml_whitespace(self.bytes[self.pos]) {
            self.pos += 1;
        }
        if self.pos < prefix_end || self.pos >= self.bytes.len() {
            self.check_deadline_if_due();
            return self.pos > start;
        }

        while self.pos < self.bytes.len() {
            self.check_deadline_if_due();
            let end = self.chunk_end_aligned();
            let (blocks, rem) = self.bytes[self.pos..end].as_chunks::<32>();
            for block in blocks {
                let (words, _) = block.as_chunks::<8>();
                let w0 = u64::from_le_bytes(words[0]);
                let w1 = u64::from_le_bytes(words[1]);
                let w2 = u64::from_le_bytes(words[2]);
                let w3 = u64::from_le_bytes(words[3]);
                if ((w0 ^ SPACES) | (w1 ^ SPACES) | (w2 ^ SPACES) | (w3 ^ SPACES)) == 0 {
                    self.pos += 32;
                    continue;
                }
                for (wi, &w) in [w0, w1, w2, w3].iter().enumerate() {
                    let non_ws = !xml_ws_lanes(w) & 0x8080_8080_8080_8080;
                    if non_ws != 0 {
                        self.pos += wi * 8 + (non_ws.trailing_zeros() / 8) as usize;
                        return self.pos > start;
                    }
                }
                self.pos += 32;
            }
            for &b in rem {
                if !is_xml_whitespace(b) {
                    return self.pos > start;
                }
                self.pos += 1;
            }
        }
        self.pos > start
    }

    /// Scans forward from `self.pos` (just after `<!--`) until `-->`, advancing `self.pos`
    /// past `-->` and returning `true`, or advancing to EOF and returning `false`.
    fn skip_until_comment_end(&mut self) -> bool {
        let prefix_end = self.pos.saturating_add(8).min(self.bytes.len());
        let mut dash_run = 0u8;
        while self.pos < prefix_end {
            let b = self.bytes[self.pos];
            self.pos += 1;
            if b == b'>' && dash_run >= 2 {
                self.check_deadline_if_due();
                return true;
            }
            dash_run = if b == b'-' {
                dash_run.saturating_add(1).min(2)
            } else {
                0
            };
        }
        if self.pos >= self.bytes.len() {
            self.check_deadline_if_due();
            return false;
        }
        let mut prev_dash = 0u64;
        if dash_run >= 1 {
            prev_dash |= 1u64 << 63;
        }
        if dash_run >= 2 {
            prev_dash |= 1u64 << 55;
        }

        while self.pos < self.bytes.len() {
            self.check_deadline_if_due();
            let end = self.chunk_end_aligned();
            let (blocks, rem) = self.bytes[self.pos..end].as_chunks::<32>();
            for block in blocks {
                let (words, _) = block.as_chunks::<8>();
                let w0 = u64::from_le_bytes(words[0]);
                let w1 = u64::from_le_bytes(words[1]);
                let w2 = u64::from_le_bytes(words[2]);
                let w3 = u64::from_le_bytes(words[3]);

                let m0 = eq_byte_lanes(w0, b'-');
                let h0 = eq_byte_lanes(w0, b'>')
                    & ((m0 << 8) | (prev_dash >> 56))
                    & ((m0 << 16) | (prev_dash >> 48));

                let m1 = eq_byte_lanes(w1, b'-');
                let h1 =
                    eq_byte_lanes(w1, b'>') & ((m1 << 8) | (m0 >> 56)) & ((m1 << 16) | (m0 >> 48));

                let m2 = eq_byte_lanes(w2, b'-');
                let h2 =
                    eq_byte_lanes(w2, b'>') & ((m2 << 8) | (m1 >> 56)) & ((m2 << 16) | (m1 >> 48));

                let m3 = eq_byte_lanes(w3, b'-');
                let h3 =
                    eq_byte_lanes(w3, b'>') & ((m3 << 8) | (m2 >> 56)) & ((m3 << 16) | (m2 >> 48));

                prev_dash = m3;
                if (h0 | h1 | h2 | h3) != 0 {
                    for (wi, h) in [h0, h1, h2, h3].into_iter().enumerate() {
                        if h != 0 {
                            self.pos += wi * 8 + (h.trailing_zeros() / 8) as usize + 1;
                            return true;
                        }
                    }
                }
                self.pos += 32;
            }
            let mut tail_dashes = if (prev_dash & (1u64 << 63)) != 0 {
                if (prev_dash & (1u64 << 55)) != 0 {
                    2u8
                } else {
                    1u8
                }
            } else {
                0u8
            };
            for &b in rem {
                self.pos += 1;
                if b == b'>' && tail_dashes >= 2 {
                    return true;
                }
                tail_dashes = if b == b'-' {
                    tail_dashes.saturating_add(1).min(2)
                } else {
                    0
                };
            }
            prev_dash = 0;
            if tail_dashes >= 1 {
                prev_dash |= 1u64 << 63;
            }
            if tail_dashes >= 2 {
                prev_dash |= 1u64 << 55;
            }
        }
        false
    }

    /// Scans forward from `self.pos` (just after `<?`) until `?>`, advancing `self.pos`
    /// past `?>` and returning `true`, or advancing to EOF and returning `false`.
    fn skip_until_pi_end(&mut self) -> bool {
        let prefix_end = self.pos.saturating_add(8).min(self.bytes.len());
        let mut prev_was_q = false;
        while self.pos < prefix_end {
            let b = self.bytes[self.pos];
            self.pos += 1;
            if b == b'>' && prev_was_q {
                self.check_deadline_if_due();
                return true;
            }
            prev_was_q = b == b'?';
        }
        if self.pos >= self.bytes.len() {
            self.check_deadline_if_due();
            return false;
        }
        let mut prev_q = if prev_was_q { 1u64 << 63 } else { 0u64 };

        while self.pos < self.bytes.len() {
            self.check_deadline_if_due();
            let end = self.chunk_end_aligned();
            let (blocks, rem) = self.bytes[self.pos..end].as_chunks::<32>();
            for block in blocks {
                let (words, _) = block.as_chunks::<8>();
                let w0 = u64::from_le_bytes(words[0]);
                let w1 = u64::from_le_bytes(words[1]);
                let w2 = u64::from_le_bytes(words[2]);
                let w3 = u64::from_le_bytes(words[3]);

                let m0 = eq_byte_lanes(w0, b'?');
                let h0 = eq_byte_lanes(w0, b'>') & ((m0 << 8) | (prev_q >> 56));

                let m1 = eq_byte_lanes(w1, b'?');
                let h1 = eq_byte_lanes(w1, b'>') & ((m1 << 8) | (m0 >> 56));

                let m2 = eq_byte_lanes(w2, b'?');
                let h2 = eq_byte_lanes(w2, b'>') & ((m2 << 8) | (m1 >> 56));

                let m3 = eq_byte_lanes(w3, b'?');
                let h3 = eq_byte_lanes(w3, b'>') & ((m3 << 8) | (m2 >> 56));

                prev_q = m3;
                if (h0 | h1 | h2 | h3) != 0 {
                    for (wi, h) in [h0, h1, h2, h3].into_iter().enumerate() {
                        if h != 0 {
                            self.pos += wi * 8 + (h.trailing_zeros() / 8) as usize + 1;
                            return true;
                        }
                    }
                }
                self.pos += 32;
            }
            let mut tail_q = (prev_q & (1u64 << 63)) != 0;
            for &b in rem {
                self.pos += 1;
                if b == b'>' && tail_q {
                    return true;
                }
                tail_q = b == b'?';
            }
            prev_q = if tail_q { 1u64 << 63 } else { 0u64 };
        }
        false
    }

    /// Scans forward from `self.pos` for `target`, advancing `self.pos` past `target` and
    /// returning `true`, or advancing to EOF and returning `false`.
    fn find_byte_advance(&mut self, target: u8) -> bool {
        let prefix_end = self.pos.saturating_add(8).min(self.bytes.len());
        while self.pos < prefix_end {
            let b = self.bytes[self.pos];
            self.pos += 1;
            if b == target {
                self.check_deadline_if_due();
                return true;
            }
        }
        while self.pos < self.bytes.len() {
            self.check_deadline_if_due();
            let end = self.chunk_end_aligned();
            let (blocks, rem) = self.bytes[self.pos..end].as_chunks::<32>();
            for block in blocks {
                let (words, _) = block.as_chunks::<8>();
                let m0 = eq_byte_lanes(u64::from_le_bytes(words[0]), target);
                let m1 = eq_byte_lanes(u64::from_le_bytes(words[1]), target);
                let m2 = eq_byte_lanes(u64::from_le_bytes(words[2]), target);
                let m3 = eq_byte_lanes(u64::from_le_bytes(words[3]), target);
                if (m0 | m1 | m2 | m3) != 0 {
                    for (wi, m) in [m0, m1, m2, m3].into_iter().enumerate() {
                        if m != 0 {
                            self.pos += wi * 8 + (m.trailing_zeros() / 8) as usize + 1;
                            return true;
                        }
                    }
                }
                self.pos += 32;
            }
            for &b in rem {
                self.pos += 1;
                if b == target {
                    return true;
                }
            }
        }
        false
    }

    /// Scans a target `xmlns`/`xmlns:<prefix>` attribute value in a single pass, finding the
    /// closing `quote` while tracking whether `&` or `<` appeared before it.
    fn scan_target_attr_value(&mut self, quote: u8) -> Option<(std::ops::Range<usize>, bool)> {
        let val_start = self.pos;
        let mut saw_unresolved = false;
        let prefix_end = self.pos.saturating_add(8).min(self.bytes.len());
        while self.pos < prefix_end {
            let b = self.bytes[self.pos];
            if b == quote {
                let val_end = self.pos;
                self.pos += 1;
                self.check_deadline_if_due();
                return Some((val_start..val_end, saw_unresolved));
            }
            if b == b'&' || b == b'<' {
                saw_unresolved = true;
            }
            self.pos += 1;
        }
        while self.pos < self.bytes.len() {
            self.check_deadline_if_due();
            let end = self.chunk_end_aligned();
            let (blocks, rem) = self.bytes[self.pos..end].as_chunks::<32>();
            for block in blocks {
                let (words, _) = block.as_chunks::<8>();
                let w0 = u64::from_le_bytes(words[0]);
                let w1 = u64::from_le_bytes(words[1]);
                let w2 = u64::from_le_bytes(words[2]);
                let w3 = u64::from_le_bytes(words[3]);

                let mq0 = eq_byte_lanes(w0, quote);
                let mq1 = eq_byte_lanes(w1, quote);
                let mq2 = eq_byte_lanes(w2, quote);
                let mq3 = eq_byte_lanes(w3, quote);

                let mu0 = eq_byte_lanes(w0, b'&') | eq_byte_lanes(w0, b'<');
                let mu1 = eq_byte_lanes(w1, b'&') | eq_byte_lanes(w1, b'<');
                let mu2 = eq_byte_lanes(w2, b'&') | eq_byte_lanes(w2, b'<');
                let mu3 = eq_byte_lanes(w3, b'&') | eq_byte_lanes(w3, b'<');

                if (mq0 | mq1 | mq2 | mq3) == 0 {
                    saw_unresolved |= (mu0 | mu1 | mu2 | mu3) != 0;
                    self.pos += 32;
                    continue;
                }
                for (wi, (mq, mu)) in [(mq0, mu0), (mq1, mu1), (mq2, mu2), (mq3, mu3)]
                    .into_iter()
                    .enumerate()
                {
                    if mq != 0 {
                        let k = (mq.trailing_zeros() / 8) as usize;
                        let before_mask = (1u64 << (k * 8)) - 1;
                        if (mu & before_mask) != 0 {
                            saw_unresolved = true;
                        }
                        let val_end = self.pos + wi * 8 + k;
                        self.pos = val_end + 1;
                        return Some((val_start..val_end, saw_unresolved));
                    }
                    saw_unresolved |= mu != 0;
                }
            }
            for &b in rem {
                if b == quote {
                    let val_end = self.pos;
                    self.pos += 1;
                    return Some((val_start..val_end, saw_unresolved));
                }
                if b == b'&' || b == b'<' {
                    saw_unresolved = true;
                }
                self.pos += 1;
            }
        }
        None
    }

    /// Scans a tag, DOCTYPE, or attribute name up to the first stop byte for `stop`, leaving
    /// `self.pos` on the stop byte (or at EOF).
    fn scan_name(&mut self, stop: NameStop) -> &'a [u8] {
        let start = self.pos;
        let prefix_end = self.pos.saturating_add(8).min(self.bytes.len());
        while self.pos < prefix_end && !stop.is_stop(self.bytes[self.pos]) {
            self.pos += 1;
        }
        if self.pos < prefix_end || self.pos >= self.bytes.len() {
            self.check_deadline_if_due();
            return &self.bytes[start..self.pos];
        }

        while self.pos < self.bytes.len() {
            self.check_deadline_if_due();
            let end = self.chunk_end_aligned();
            let (blocks, rem) = self.bytes[self.pos..end].as_chunks::<32>();
            for block in blocks {
                let (words, _) = block.as_chunks::<8>();
                let w0 = u64::from_le_bytes(words[0]);
                let w1 = u64::from_le_bytes(words[1]);
                let w2 = u64::from_le_bytes(words[2]);
                let w3 = u64::from_le_bytes(words[3]);
                // All stop bytes across every `NameStop` kind are strictly `< 0x40`, so any
                // block where every byte has bit 6 or bit 7 set cannot contain a stop byte.
                let all_ge_0x40 = ((w0 | (w0 << 1))
                    & (w1 | (w1 << 1))
                    & (w2 | (w2 << 1))
                    & (w3 | (w3 << 1))
                    & 0x8080_8080_8080_8080)
                    == 0x8080_8080_8080_8080;
                if all_ge_0x40 {
                    self.pos += 32;
                    continue;
                }
                for (wi, &w) in [w0, w1, w2, w3].iter().enumerate() {
                    let m = stop.word_mask(w);
                    if m != 0 {
                        self.pos += wi * 8 + (m.trailing_zeros() / 8) as usize;
                        return &self.bytes[start..self.pos];
                    }
                }
                self.pos += 32;
            }
            for &b in rem {
                if stop.is_stop(b) {
                    return &self.bytes[start..self.pos];
                }
                self.pos += 1;
            }
        }
        &self.bytes[start..self.pos]
    }

    /// Scans forward from `self.pos` until any of `a`, `b`, `c`, or `d`, leaving `self.pos`
    /// on the matched byte and returning `true`, or advancing to EOF and returning `false`.
    fn skip_until_any4(&mut self, a: u8, b: u8, c: u8, d: u8) -> bool {
        let prefix_end = self.pos.saturating_add(8).min(self.bytes.len());
        while self.pos < prefix_end {
            let byte = self.bytes[self.pos];
            if byte == a || byte == b || byte == c || byte == d {
                self.check_deadline_if_due();
                return true;
            }
            self.pos += 1;
        }
        while self.pos < self.bytes.len() {
            self.check_deadline_if_due();
            let end = self.chunk_end_aligned();
            let (blocks, rem) = self.bytes[self.pos..end].as_chunks::<32>();
            for block in blocks {
                let (words, _) = block.as_chunks::<8>();
                let w0 = u64::from_le_bytes(words[0]);
                let w1 = u64::from_le_bytes(words[1]);
                let w2 = u64::from_le_bytes(words[2]);
                let w3 = u64::from_le_bytes(words[3]);
                let m0 = eq_byte_lanes(w0, a)
                    | eq_byte_lanes(w0, b)
                    | eq_byte_lanes(w0, c)
                    | eq_byte_lanes(w0, d);
                let m1 = eq_byte_lanes(w1, a)
                    | eq_byte_lanes(w1, b)
                    | eq_byte_lanes(w1, c)
                    | eq_byte_lanes(w1, d);
                let m2 = eq_byte_lanes(w2, a)
                    | eq_byte_lanes(w2, b)
                    | eq_byte_lanes(w2, c)
                    | eq_byte_lanes(w2, d);
                let m3 = eq_byte_lanes(w3, a)
                    | eq_byte_lanes(w3, b)
                    | eq_byte_lanes(w3, c)
                    | eq_byte_lanes(w3, d);
                if (m0 | m1 | m2 | m3) != 0 {
                    for (wi, m) in [m0, m1, m2, m3].into_iter().enumerate() {
                        if m != 0 {
                            self.pos += wi * 8 + (m.trailing_zeros() / 8) as usize;
                            return true;
                        }
                    }
                }
                self.pos += 32;
            }
            for &byte in rem {
                if byte == a || byte == b || byte == c || byte == d {
                    return true;
                }
                self.pos += 1;
            }
        }
        false
    }

    /// Scans attributes of the root `<svg>` or `<prefix:svg>` start tag to reject definite
    /// non-SVG roots before hashing or parsing the body.
    fn inspect_root_opening_tag(
        &mut self,
        prefix: Option<&[u8]>,
        has_doctype_subset: bool,
    ) -> OpeningTagNs {
        let mut target_binding = false;
        let mut closed = false;
        let mut malformed = false;

        while self.pos < self.bytes.len() {
            self.check_deadline_if_due();
            let had_ws = self.skip_xml_whitespace();
            let Some(&b) = self.bytes.get(self.pos) else {
                break;
            };
            match b {
                b'>' => {
                    closed = true;
                    break;
                }
                b'/' => {
                    if self.bytes.get(self.pos + 1) == Some(&b'>') {
                        closed = true;
                    } else {
                        malformed = true;
                    }
                    break;
                }
                _ => {}
            }
            if !had_ws {
                malformed = true;
                break;
            }
            let attr_name = self.scan_name(NameStop::Attr);
            if attr_name.is_empty() {
                malformed = true;
                break;
            }
            self.skip_xml_whitespace();
            if self.bytes.get(self.pos) != Some(&b'=') {
                malformed = true;
                break;
            }
            self.advance(1);
            self.skip_xml_whitespace();
            let Some(&quote @ (b'"' | b'\'')) = self.bytes.get(self.pos) else {
                malformed = true;
                break;
            };
            self.advance(1);

            let is_target = match prefix {
                None => attr_name == b"xmlns",
                Some(p) => attr_name.strip_prefix(b"xmlns:") == Some(p),
            };
            if is_target {
                let Some((val_range, saw_unresolved)) = self.scan_target_attr_value(quote) else {
                    break;
                };
                let attr_val = &self.bytes[val_range];
                if saw_unresolved || attr_val == SVG_NAMESPACE.as_bytes() {
                    target_binding = true;
                } else if !target_binding {
                    return OpeningTagNs::DefinitelyForeign;
                }
            } else if !self.find_byte_advance(quote) {
                break;
            }
        }

        if !target_binding && closed && !malformed && !has_doctype_subset {
            return OpeningTagNs::DefinitelyForeign;
        }
        OpeningTagNs::Candidate
    }

    /// Skips the remainder of a `<!DOCTYPE ...>` declaration, including any `[...]` internal
    /// subset, returning whether an internal subset was present.
    fn skip_doctype(&mut self) -> Option<bool> {
        let mut in_subset = false;
        let mut saw_subset = false;
        while self.pos < self.bytes.len() {
            self.check_deadline_if_due();
            let found = if in_subset {
                self.skip_until_any4(b'\'', b'"', b'<', b']')
            } else {
                self.skip_until_any4(b'\'', b'"', b'[', b'>')
            };
            if !found {
                return None;
            }
            let b = self.bytes[self.pos];
            match b {
                b'\'' | b'"' => {
                    self.advance(1);
                    if !self.find_byte_advance(b) {
                        return None;
                    }
                }
                b'<' if in_subset && self.rest().starts_with(b"<!--") => {
                    self.advance(4);
                    if !self.skip_until_comment_end() {
                        return None;
                    }
                }
                b'<' if in_subset && self.rest().starts_with(b"<?") => {
                    self.advance(2);
                    if !self.skip_until_pi_end() {
                        return None;
                    }
                }
                b'[' => {
                    in_subset = true;
                    saw_subset = true;
                    self.advance(1);
                }
                b']' => {
                    in_subset = false;
                    self.advance(1);
                }
                b'>' if !in_subset => {
                    self.advance(1);
                    return Some(saw_subset);
                }
                _ => {
                    self.advance(1);
                }
            }
        }
        None
    }
}

/// XML 1.0 § 2.3 `NameStartChar` excluding `:` (for NCName namespace prefixes).
fn is_xml_name_start_char(c: char) -> bool {
    matches!(
        c,
        'A'..='Z'
            | '_'
            | 'a'..='z'
            | '\u{C0}'..='\u{D6}'
            | '\u{D8}'..='\u{F6}'
            | '\u{F8}'..='\u{2FF}'
            | '\u{370}'..='\u{37D}'
            | '\u{37F}'..='\u{1FFF}'
            | '\u{200C}'..='\u{200D}'
            | '\u{2070}'..='\u{218F}'
            | '\u{2C00}'..='\u{2FEF}'
            | '\u{3001}'..='\u{D7FF}'
            | '\u{F900}'..='\u{FDCF}'
            | '\u{FDF0}'..='\u{FFFD}'
            | '\u{10000}'..='\u{EFFFF}'
    )
}

/// XML 1.0 § 2.3 `NameChar` excluding `:` (for NCName namespace prefixes).
fn is_xml_name_char(c: char) -> bool {
    is_xml_name_start_char(c)
        || matches!(
            c,
            '-' | '.' | '0'..='9' | '\u{B7}' | '\u{0300}'..='\u{036F}' | '\u{203F}'..='\u{2040}'
        )
}

/// Returns `Some(None)` for `"svg"`, `Some(Some(prefix))` for a valid XML NCName `<prefix>:svg`,
/// or `None` for any other tag name.
fn svg_tag_prefix(name: &[u8]) -> Option<Option<&[u8]>> {
    if name == b"svg" {
        return Some(None);
    }
    let prefix_bytes = name.strip_suffix(b":svg")?;
    let prefix = std::str::from_utf8(prefix_bytes).ok()?;
    let mut chars = prefix.chars();
    let first = chars.next()?;
    (is_xml_name_start_char(first) && chars.all(is_xml_name_char)).then_some(Some(prefix_bytes))
}

fn parse_xml(text: &str) -> Result<usvg::roxmltree::Document<'_>, String> {
    let options = usvg::roxmltree::ParsingOptions {
        allow_dtd: true,
        ..Default::default()
    };
    usvg::roxmltree::Document::parse_with_options(text, options).map_err(|error| error.to_string())
}

/// What an SVG is drawn with besides its own markup.
#[derive(Default)]
pub(crate) struct Resources {
    /// The style whose fonts the text is drawn in: its `@font-face` rules and its
    /// fallbacks. Without one, as for an SVG file, text uses the bundled fonts.
    pub style: Option<Arc<ComputedValues>>,
    /// The files that `<image>` elements link to, already loaded, by the URL as written.
    pub files: HashMap<String, Arc<Vec<u8>>>,
    /// The fonts given to the document's SVGs so far.
    pub fonts: Fonts,
}

/// An SVG read into shapes.
pub(crate) struct Parsed {
    pub tree: usvg::Tree,
    /// Whether the SVG has a shape and no size of its own.
    pub shape_only: bool,
    pub fit: Option<Fit>,
    /// What was left out of it, such as an image over the limit.
    pub warnings: Vec<String>,
}

/// Reads an SVG file, whose images may have at most `max_pixels` pixels each.
///
/// As for an SVG image in a browser, nothing outside the file is loaded: an image the SVG
/// links to by URL is drawn only if `resources` holds it, which it does for an `<svg>`
/// element in a document.
pub(crate) fn parse(bytes: &[u8], max_pixels: u64, resources: Resources) -> Result<Parsed, String> {
    let text = std::str::from_utf8(bytes).map_err(|error| error.to_string())?;
    let xml = parse_xml(text)?;
    parse_document(text, xml, max_pixels, resources)
}

/// Converts an already-parsed SVG XML document into shapes.
pub(crate) fn parse_document<'a>(
    text: &'a str,
    xml: usvg::roxmltree::Document<'a>,
    max_pixels: u64,
    resources: Resources,
) -> Result<Parsed, String> {
    let Resources {
        style,
        files,
        fonts,
    } = resources;
    let warnings: Arc<Mutex<Vec<String>>> = Arc::default();
    let refused = warnings.clone();
    let data = usvg::ImageHrefResolver::default_data_resolver();
    let file = usvg::ImageHrefResolver::default_data_resolver();
    let options = usvg::Options {
        image_href_resolver: usvg::ImageHrefResolver {
            // An image held in the SVG, or in an SVG it holds, is under the limit on any
            // image. Its size is read from its header, before anything is decoded.
            resolve_data: Box::new(move |mime, bytes, options| {
                if let Some(message) =
                    crate::images::over_limit("an image in an SVG", &bytes, max_pixels)
                {
                    if let Ok(mut refused) = refused.lock() {
                        refused.push(message);
                    }
                    return None;
                }
                data(mime, bytes, options)
            }),
            // The kind of file is read from its bytes.
            resolve_string: Box::new(move |href, options| {
                file("text/plain", files.get(href)?.clone(), options)
            }),
        },
        fontdb: fonts.database(),
        font_resolver: font_resolver(
            style.unwrap_or_else(|| Arc::new(ComputedValues::initial())),
            fonts,
        ),
        // The font of text that names none, as for page text.
        font_family: "serif".into(),
        font_size: MEDIUM_FONT_SIZE,
        ..usvg::Options::default()
    };
    // One that would be read into more shapes than a document may draw is not read at
    // all, since reading is what takes the time and the memory: `<use>` can repeat a
    // large path ten thousand times. It keeps its size, and is blank.
    let too_many = expanded_shapes(&xml) > MAX_SHAPES;
    let (tree, shape_only, fit) = if too_many {
        let blank = root_alone(text, &xml);
        let blank_xml = parse_xml(&blank)?;
        let tree =
            usvg::Tree::from_xmltree(&blank_xml, &options).map_err(|error| error.to_string())?;
        (
            tree,
            shape_only(blank_xml.root_element()),
            fit(blank_xml.root_element()),
        )
    } else {
        let tree = usvg::Tree::from_xmltree(&xml, &options).map_err(|error| error.to_string())?;
        (
            tree,
            shape_only(xml.root_element()),
            fit(xml.root_element()),
        )
    };
    drop(options);
    let mut warnings = warnings
        .lock()
        .map(|mut warnings| std::mem::take(&mut *warnings))
        .unwrap_or_default();
    if too_many {
        warnings.push(too_many_shapes());
    }
    Ok(Parsed {
        tree,
        shape_only,
        fit,
        warnings,
    })
}

/// The outermost element of the SVG `text` without its content.
fn root_alone(text: &str, xml: &usvg::roxmltree::Document) -> String {
    let root = xml.root_element();
    let all = root.range();
    let content = root
        .first_child()
        .map_or(all.end, |child| child.range().start);
    let open = &text[all.start..content];
    // The name as it is written, with its prefix if it has one.
    let name = open[1..]
        .split(|c: char| c.is_whitespace() || matches!(c, '>' | '/'))
        .next()
        .unwrap_or("svg");
    match open.trim_end().strip_suffix("/>") {
        Some(_) => open.to_owned(),
        None => format!("{open}</{name}>"),
    }
}

/// How deep the elements that `<use>` elements refer to are followed.
const MAX_USE_DEPTH: usize = 1024;

/// About how many path segments and glyphs an SVG is read into, and no fewer than half of
/// them: every element where it is, and again wherever a `<use>` repeats it.
fn expanded_shapes(xml: &usvg::roxmltree::Document) -> u64 {
    use usvg::roxmltree::{Node, NodeId};
    struct Count<'a, 'input> {
        by_id: HashMap<&'a str, Node<'a, 'input>>,
        known: HashMap<NodeId, u64>,
        open: Vec<NodeId>,
    }
    impl<'a> Count<'a, '_> {
        fn of(&mut self, node: Node<'a, '_>) -> u64 {
            if let Some(known) = self.known.get(&node.id()) {
                return *known;
            }
            // An element that uses itself draws nothing.
            if self.open.contains(&node.id()) {
                return 0;
            }
            if self.open.len() > MAX_USE_DEPTH {
                return u64::MAX;
            }
            rustyprint_dom::budget::check_deadline();
            self.open.push(node.id());
            // The shortest way to write a segment is two characters, and most take
            // several times that, so a quarter of the length is not far under.
            let written = |name: &str| node.attribute(name).map_or(0, |d| d.len() as u64 / 4);
            let mut count = match node.tag_name().name() {
                "path" => written("d"),
                "polyline" | "polygon" => written("points"),
                "rect" | "circle" | "ellipse" | "line" => 8,
                _ if node.is_text() => node.text().map_or(0, |text| text.len() as u64),
                _ => 0,
            };
            if node.tag_name().name() == "use" {
                let link = node.attributes().find(|a| a.name() == "href");
                let target = link
                    .and_then(|link| link.value().trim().strip_prefix('#'))
                    .and_then(|id| self.by_id.get(id).copied());
                if let Some(target) = target {
                    count = count.saturating_add(self.of(target));
                }
            }
            for child in node.children() {
                count = count.saturating_add(self.of(child));
            }
            self.open.pop();
            self.known.insert(node.id(), count);
            count
        }
    }
    let by_id = xml
        .descendants()
        .filter_map(|node| Some((node.attribute("id")?, node)))
        .collect();
    let mut count = Count {
        by_id,
        known: HashMap::new(),
        open: Vec::new(),
    };
    count.of(xml.root_element())
}

/// Draws an already-parsed SVG document with at most `max_pixels` pixels, taken from
/// `budget`, and says what was left out of it. `None` if the budget has too few pixels left,
/// which it warns of. Text is drawn in the fonts the engine draws page text in.
pub(crate) fn rasterize_document<'a>(
    text: &'a str,
    xml: usvg::roxmltree::Document<'a>,
    max_pixels: u64,
    resources: Resources,
    budget: &PixelBudget,
) -> Result<Option<(Image, Vec<String>)>, String> {
    let parsed = parse_document(text, xml, max_pixels, resources)?;
    let (width, height) = (parsed.tree.size().width(), parsed.tree.size().height());
    let long = width.max(height);
    let scale = SCALE.max(MIN_LONG_SIDE / long).min(MAX_LONG_SIDE / long);
    let (pixel_width, pixel_height) = pixel_size(width, height, scale, max_pixels);
    // At least one pixel on each side may still be more than the limit.
    if u64::from(pixel_width) * u64::from(pixel_height) > max_pixels {
        return Err(format!(
            "an SVG image of {width}×{height} cannot be drawn within {max_pixels} pixels"
        ));
    }
    if !budget.take(u64::from(pixel_width) * u64::from(pixel_height)) {
        return Ok(None);
    }
    rustyprint_dom::budget::check_deadline();
    let transform =
        tiny_skia::Transform::from_scale(pixel_width as f32 / width, pixel_height as f32 / height);
    let mut image = draw(&parsed.tree, pixel_width, pixel_height, transform)
        .ok_or_else(|| format!("an SVG image of {width}×{height} cannot be drawn"))?;
    image.natural = Some((width, height));
    image.shape_only = parsed.shape_only;
    image.fit = parsed.fit;
    Ok(Some((image, parsed.warnings)))
}

/// The pixels a drawing `width` by `height` CSS pixels has at `scale` pixels for each, or
/// fewer so as to stay within `max_pixels`.
fn pixel_size(width: f32, height: f32, mut scale: f32, max_pixels: u64) -> (u32, u32) {
    let pixels = f64::from(width * scale) * f64::from(height * scale);
    if pixels > max_pixels as f64 {
        scale *= (max_pixels as f64 / pixels).sqrt() as f32;
    }
    // Rounded down, so that rounding never passes the limit.
    let size = |length: f32| ((length * scale).floor() as u32).max(1);
    (size(width), size(height))
}

/// Draws `tree`, placed by `transform`, to an image of `width` by `height` pixels.
fn draw(
    tree: &usvg::Tree,
    width: u32,
    height: u32,
    transform: tiny_skia::Transform,
) -> Option<Image> {
    let mut pixmap = tiny_skia::Pixmap::new(width, height)?;
    resvg::render(tree, transform, &mut pixmap.as_mut());
    let raster = Raster {
        pixmap,
        rect: Rect::new(0.0, 0.0, width as f32, height as f32),
        scale: 1.0,
    };
    Some(raster.into_image())
}

/// The pixels the SVGs of one document may be drawn to, all together, where they cannot be
/// drawn as shapes. The pictures of the document share it.
#[derive(Debug)]
pub(crate) struct PixelBudget {
    max: u64,
    used: AtomicU64,
    /// How many drawings were left blank for want of pixels.
    refused: AtomicU64,
}

impl PixelBudget {
    pub fn new(max: u64) -> Self {
        Self {
            max,
            used: AtomicU64::new(0),
            refused: AtomicU64::new(0),
        }
    }

    /// How many pixels have been drawn.
    pub fn used(&self) -> u64 {
        self.used.load(Ordering::Relaxed)
    }

    /// How many drawings were left blank so far.
    pub(crate) fn refused(&self) -> u64 {
        self.refused.load(Ordering::Relaxed)
    }

    /// What to warn of when a drawing was left blank.
    pub(crate) fn warning(&self) -> String {
        format!(
            "an SVG was left blank: it has to be drawn to pixels, and the \
             limit of {} pixels for such drawings is used up",
            self.max
        )
    }

    /// Takes `pixels` from what is left, or counts a drawing left blank.
    pub(crate) fn take(&self, pixels: u64) -> bool {
        let used = self.used();
        if pixels > self.max.saturating_sub(used) {
            self.refused.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        self.used.store(used + pixels, Ordering::Relaxed);
        true
    }
}

/// The picture of an `<svg>` element, or of an SVG file.
#[derive(Debug)]
pub struct SvgPicture {
    /// The size of the drawing in CSS pixels: of the `viewBox`, or else of the element.
    size: (f32, f32),
    shape_only: bool,
    fit: Option<Fit>,
    content: Content,
    /// Whether it is the picture of an element, whose descendants the document styles.
    element: bool,
}

#[derive(Debug)]
enum Content {
    /// Shapes and text, in the drawing's own CSS pixels.
    Items(Arc<[DisplayItem]>),
    /// A drawing that shapes cannot express, drawn to pixels for each size it is shown at.
    Pixels {
        tree: Box<usvg::Tree>,
        /// The most pixels of one drawing.
        max_pixels: u64,
        budget: Arc<PixelBudget>,
        drawn: Mutex<Vec<Drawn>>,
    },
}

/// A drawing in pixels, or none if there were too few left, by its size in pixels.
type Drawn = ((u32, u32), Option<Arc<Image>>);

impl SvgPicture {
    /// The picture of a parsed `<svg>` element whose style is `style`. Images it holds are
    /// decoded by `decode`; `max_pixels` and `budget` limit what is drawn to pixels,
    /// `shapes` is how many more path segments and glyphs the document may draw, and
    /// `warn` is told what was left out.
    pub(crate) fn new(
        parsed: Parsed,
        style: &ComputedValues,
        decode: &dyn Fn(&[u8]) -> Option<Arc<Image>>,
        max_pixels: u64,
        budget: &Arc<PixelBudget>,
        shapes: &Cell<u64>,
        warn: &dyn Fn(String),
    ) -> Self {
        use draw::Refused;
        let size = (parsed.tree.size().width(), parsed.tree.size().height());
        let context = draw::Context {
            style,
            decode,
            shapes,
        };
        let content = match draw::items(&parsed.tree, &context) {
            Ok(drawing) => {
                drawing.warnings.into_iter().for_each(warn);
                Content::Items(drawing.items.into())
            }
            Err(Refused::TooLarge) => {
                warn(too_many_shapes());
                Content::Items(Arc::from([]))
            }
            // Nothing of it shows, as in a hidden element that makes nothing visible, so
            // there is nothing to draw to pixels.
            Err(Refused::Unsupported) if !shows(parsed.tree.root()) => {
                Content::Items(Arc::from([]))
            }
            Err(Refused::Unsupported) => Content::Pixels {
                tree: Box::new(parsed.tree),
                max_pixels,
                budget: budget.clone(),
                drawn: Mutex::new(Vec::new()),
            },
        };
        Self {
            size,
            shape_only: parsed.shape_only,
            fit: parsed.fit,
            content,
            element: true,
        }
    }

    /// The picture as that of an SVG file, which the document's styles do not reach.
    pub(crate) fn of_file(self) -> Self {
        Self {
            element: false,
            ..self
        }
    }

    /// Whether it is the picture of an `<svg>` element, where a hidden element may hold
    /// what its own style makes visible.
    pub(crate) fn is_element(&self) -> bool {
        self.element
    }

    /// The size of the drawing in CSS pixels.
    pub fn size(&self) -> (f32, f32) {
        self.size
    }

    /// Whether the picture has a shape and no size of its own: a `viewBox` alone.
    pub fn shape_only(&self) -> bool {
        self.shape_only
    }

    /// Paints the picture in `rect`, the box of its element, which clips it.
    pub(crate) fn paint(&self, rect: Rect, smooth: bool, items: &mut Vec<DisplayItem>) {
        let (width, height) = self.size;
        if width <= 0.0 || height <= 0.0 {
            return;
        }
        // The drawing keeps its shape in a box of another shape.
        let placed = match self.fit {
            Some(fit) => fit.place(self.size, rect),
            None => rect,
        };
        match &self.content {
            Content::Items(drawing) => {
                let clip = DisplayItem::PushClip(rect);
                let transform = DisplayItem::PushTransform([
                    placed.width / width,
                    0.0,
                    0.0,
                    placed.height / height,
                    placed.x,
                    placed.y,
                ]);
                if !clip.is_drawable() || !transform.is_drawable() {
                    return;
                }
                items.push(clip);
                items.push(transform);
                items.extend(drawing.iter().cloned());
                items.push(DisplayItem::PopClip);
                items.push(DisplayItem::PopClip);
            }
            Content::Pixels { .. } => {
                if let Some(image) = self.pixels(rect, placed) {
                    let item = DisplayItem::Image {
                        image,
                        rect,
                        smooth,
                        orientation: 1,
                        alpha: 255,
                    };
                    if item.is_drawable() {
                        items.push(item);
                    }
                }
            }
        }
    }

    /// The drawing in pixels for the box `rect`, with the drawing itself at `placed`: four
    /// pixels for each CSS pixel of the box, or fewer within the limit on an image. `None`
    /// with a warning if the document has too few pixels left for it.
    fn pixels(&self, rect: Rect, placed: Rect) -> Option<Arc<Image>> {
        let Content::Pixels {
            tree,
            max_pixels,
            budget,
            drawn,
        } = &self.content
        else {
            return None;
        };
        let scale = SCALE.min(MAX_LONG_SIDE / rect.width.max(rect.height));
        let size = pixel_size(rect.width, rect.height, scale, *max_pixels);
        let mut drawn = drawn.lock().ok()?;
        if let Some((_, image)) = drawn.iter().find(|(known, _)| *known == size) {
            return image.clone();
        }
        let image = budget
            .take(u64::from(size.0) * u64::from(size.1))
            .then(|| {
                rustyprint_dom::budget::check_deadline();
                let (sx, sy) = (size.0 as f32 / rect.width, size.1 as f32 / rect.height);
                let transform = tiny_skia::Transform::from_row(
                    sx * placed.width / self.size.0,
                    0.0,
                    0.0,
                    sy * placed.height / self.size.1,
                    sx * (placed.x - rect.x),
                    sy * (placed.y - rect.y),
                );
                draw(tree, size.0, size.1, transform).map(Arc::new)
            })
            .flatten();
        drawn.push((size, image.clone()));
        image
    }
}

/// Whether anything in `group` is visible.
fn shows(group: &usvg::Group) -> bool {
    group.children().iter().any(|child| match child {
        usvg::Node::Group(group) => shows(group),
        usvg::Node::Path(path) => path.is_visible(),
        usvg::Node::Image(image) => image.is_visible(),
        usvg::Node::Text(text) => shows(text.flattened()),
    })
}

/// Whether the SVG has a shape and no size of its own: a `viewBox`, and neither a `width`
/// nor a `height` that is a length. A percentage, as in `width="100%"`, is not a size.
fn shape_only(root: usvg::roxmltree::Node) -> bool {
    let sized = |name: &str| {
        root.attribute(name)
            .is_some_and(|value| !value.trim().ends_with('%'))
    };
    root.has_attribute("viewBox") && !sized("width") && !sized("height")
}

/// How the SVG keeps its shape in a box of another shape. It does so when it has a
/// `viewBox`, as `preserveAspectRatio` says; `none`, or no `viewBox`, stretches it.
///
/// The picture placed is the SVG at its own size. For an SVG whose `width` and `height`
/// are not in the proportion of its `viewBox`, that is the `viewBox` already placed in
/// that size, where a browser places the `viewBox` in the box itself.
fn fit(root: usvg::roxmltree::Node) -> Option<Fit> {
    root.attribute("viewBox")?;
    let value = root.attribute("preserveAspectRatio").unwrap_or("xMidYMid");
    let mut words = value
        .split_ascii_whitespace()
        .filter(|word| *word != "defer");
    let align = words.next().unwrap_or("xMidYMid");
    let slice = words.next() == Some("slice");
    let (x, y) = align.strip_prefix('x')?.split_once('Y')?;
    let along = |word: &str| match word {
        "Min" => Some(0.0),
        "Mid" => Some(0.5),
        "Max" => Some(1.0),
        _ => None,
    };
    Some(Fit {
        align: (along(x)?, along(y)?),
        slice,
    })
}

/// The size of text that sets none, in CSS pixels: `medium`, as in a browser.
const MEDIUM_FONT_SIZE: f32 = 16.0;

/// The fonts given to the SVGs of one document. Each font is given once, without copying
/// its file, and one that cannot be read is not tried again.
#[derive(Clone, Default)]
pub(crate) struct Fonts(Arc<Mutex<FontSet>>);

#[derive(Default)]
struct FontSet {
    /// Every font given so far.
    database: Arc<fontdb::Database>,
    /// The fonts given, each with its place in the database, or none if it cannot be read.
    loaded: Vec<(Font, Option<fontdb::ID>)>,
}

/// A font's file, as the bytes a font database reads.
struct FontBytes(Font);

impl AsRef<[u8]> for FontBytes {
    fn as_ref(&self) -> &[u8] {
        self.0.data()
    }
}

impl Fonts {
    /// The database an SVG starts from: every font given so far.
    fn database(&self) -> Arc<fontdb::Database> {
        self.0
            .lock()
            .map(|set| set.database.clone())
            .unwrap_or_default()
    }

    /// How many fonts have been given.
    #[cfg(test)]
    pub fn given(&self) -> usize {
        self.database().len()
    }

    /// The place of `font` in `database`, which becomes the document's database with the
    /// font in it.
    fn load(&self, font: &Font, database: &mut Arc<fontdb::Database>) -> Option<fontdb::ID> {
        let mut set = self.0.lock().ok()?;
        // The document's database has every font given so far, which one handed down from
        // the start of an SVG may not.
        if !Arc::ptr_eq(database, &set.database) {
            *database = set.database.clone();
        }
        let known = |(known, _): &&(Font, Option<fontdb::ID>)| {
            known.same_file(font) && known.index() == font.index()
        };
        if let Some((_, id)) = set.loaded.iter().find(known) {
            return *id;
        }
        let source = fontdb::Source::Binary(Arc::new(FontBytes(font.clone())));
        let ids = Arc::make_mut(database).load_font_source(source);
        let id = ids.get(font.index() as usize).copied();
        set.loaded.push((font.clone(), id));
        set.database = database.clone();
        id
    }
}

/// The style of page text in the font an SVG asks for, where `style` is the style of the
/// SVG: the engine chooses the font from it as it does for page text.
pub(crate) fn font_style(style: &ComputedValues, font: &usvg::Font) -> ComputedValues {
    let mut wanted = style.clone();
    wanted.font_family = font.families().iter().map(family_name).collect();
    wanted.font_weight = f32::from(font.weight());
    wanted.font_style = match font.style() {
        usvg::FontStyle::Normal => FontStyle::Normal,
        usvg::FontStyle::Italic => FontStyle::Italic,
        usvg::FontStyle::Oblique => FontStyle::Oblique(14.0),
    };
    wanted
}

/// Chooses the fonts of SVG text as the engine chooses them for page text with `style`:
/// from its `@font-face` rules and the bundled families, with the same fallbacks.
fn font_resolver(style: Arc<ComputedValues>, fonts: Fonts) -> usvg::FontResolver<'static> {
    let (select_style, select_fonts) = (style.clone(), fonts.clone());
    usvg::FontResolver {
        select_font: Box::new(move |font, database| {
            let wanted = font_style(&select_style, font);
            select_fonts.load(&crate::fonts::select(&wanted).font, database)
        }),
        select_fallback: Box::new(move |c, used, database| {
            let choice = crate::fonts::select(&style);
            choice
                .fallbacks
                .into_iter()
                .chain(crate::fonts::script_fallback(&style, c))
                .filter(|font| font.covers(c))
                .filter_map(|font| fonts.load(&font, database))
                .find(|id| !used.contains(id))
        }),
    }
}

/// A family of SVG text as a family of page text. A generic family written as a name, as
/// the default family is, is the generic family.
fn family_name(family: &usvg::FontFamily) -> FamilyName {
    FamilyName::Generic(match family {
        usvg::FontFamily::Serif => GenericFamily::Serif,
        usvg::FontFamily::SansSerif => GenericFamily::SansSerif,
        usvg::FontFamily::Cursive => GenericFamily::Cursive,
        usvg::FontFamily::Fantasy => GenericFamily::Fantasy,
        usvg::FontFamily::Monospace => GenericFamily::Monospace,
        usvg::FontFamily::Named(name) => match name.to_ascii_lowercase().as_str() {
            "serif" => GenericFamily::Serif,
            "sans-serif" => GenericFamily::SansSerif,
            "monospace" => GenericFamily::Monospace,
            _ => return FamilyName::Named(name.clone()),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::images::{ImageData, Images, natural_size};

    const SHAPE: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<!-- A drawing program's export: a style sheet, and a view box without a size. -->
<svg version="1.1" xmlns="http://www.w3.org/2000/svg" viewBox="0 0 200 50" xml:space="preserve">
<style type="text/css">.a{fill:#FF0000;}</style>
<path class="a" d="M0,0h100v50H0V0z"/>
</svg>"#;

    fn png(color: image::DynamicImage) -> Vec<u8> {
        let mut out = std::io::Cursor::new(Vec::new());
        color
            .write_to(&mut out, image::ImageFormat::Png)
            .expect("encodes");
        out.into_inner()
    }

    fn rgba(image: &Image, x: u32, y: u32) -> [u8; 4] {
        let ImageData::Pixels {
            samples,
            gray: false,
            alpha,
        } = &image.data
        else {
            panic!("expected color pixels");
        };
        let at = (y * image.width + x) as usize;
        let alpha = alpha.as_ref().map_or(255, |alpha| alpha[at]);
        [
            samples[at * 3],
            samples[at * 3 + 1],
            samples[at * 3 + 2],
            alpha,
        ]
    }

    fn base64(bytes: &[u8]) -> String {
        const DIGITS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let n = chunk.iter().fold(0u32, |n, &byte| n << 8 | u32::from(byte))
                << (8 * (3 - chunk.len()));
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

    #[test]
    fn a_font_is_given_once_and_to_any_database() {
        let fonts = Fonts::default();
        let (sans, serif) = (
            crate::fonts::default_sans(),
            crate::fonts::select(&ComputedValues::initial()).font,
        );
        let mut first = fonts.database();
        let id = fonts.load(&sans, &mut first);
        assert!(id.is_some());
        // The next SVG starts with the font, and asking again gives the same one.
        let mut second = fonts.database();
        assert_eq!(second.len(), 1);
        assert_eq!(fonts.load(&sans, &mut second), id);
        assert_ne!(fonts.load(&serif, &mut second), id);
        assert_eq!(fonts.given(), 2);
        // A database from before the fonts were given is brought up to date.
        let mut stale = Arc::new(fontdb::Database::new());
        assert_eq!(fonts.load(&sans, &mut stale), id);
        assert_eq!(stale.len(), 2);
    }

    #[test]
    fn svg_is_drawn_with_more_pixels_than_its_size() {
        let image = Image::decode(SHAPE.as_bytes()).unwrap();
        assert_eq!(image.natural, Some((200.0, 50.0)));
        assert_eq!((image.width, image.height), (1024, 256));
        // The left half is the red path, and the right half is empty.
        assert_eq!(rgba(&image, 100, 128), [255, 0, 0, 255]);
        assert_eq!(rgba(&image, 900, 128)[3], 0);
        let style = ComputedValues::initial();
        assert_eq!(natural_size(&image, &style), (200.0, 50.0));
    }

    #[test]
    fn large_svg_is_drawn_at_four_pixels_per_css_pixel() {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="400" height="100"><rect width="400" height="100"/></svg>"#;
        let image = Image::decode(svg.as_bytes()).unwrap();
        assert_eq!((image.width, image.height), (1600, 400));
        assert_eq!(image.natural, Some((400.0, 100.0)));
        // Opaque everywhere: no alpha channel.
        assert!(matches!(image.data, ImageData::Pixels { alpha: None, .. }));
    }

    #[test]
    fn svg_with_a_view_box_and_no_size_has_a_shape_only() {
        let picture = |attributes: &str| {
            let svg = format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" {attributes}><rect width="9" height="9"/></svg>"#
            );
            crate::picture::Picture::raster(Arc::new(Image::decode(svg.as_bytes()).unwrap()))
        };
        let style = ComputedValues::initial();
        // The largest of its shape that fits in the area, whichever side is the tighter.
        for attributes in [
            r#"viewBox="0 0 200 50""#,
            r#"viewBox="0 0 200 50" width="100%" height="100%""#,
        ] {
            let shape = picture(attributes);
            assert_eq!(shape.shape(), Some(4.0), "{attributes}");
            assert_eq!(shape.size_in(&style, (300.0, 80.0)), Some((300.0, 75.0)));
            assert_eq!(shape.size_in(&style, (300.0, 60.0)), Some((240.0, 60.0)));
        }
        // A width or a height is a size, with the other side from the `viewBox`.
        for (attributes, size) in [
            (r#"width="200" height="50""#, (200.0, 50.0)),
            (r#"viewBox="0 0 200 50" width="100""#, (100.0, 25.0)),
            (r#"viewBox="0 0 200 50" height="25""#, (100.0, 25.0)),
        ] {
            let sized = picture(attributes);
            assert_eq!(sized.shape(), None, "{attributes}");
            assert_eq!(sized.size_in(&style, (300.0, 80.0)), Some(size));
        }
    }

    #[test]
    fn svg_is_drawn_within_the_pixel_limit() {
        let load = |_: &str| Some(SHAPE.as_bytes().to_vec());
        let images = Images::new(&load).with_max_pixels(10_000);
        let image = images.get("shape.svg").expect("drawn smaller");
        assert!(u64::from(image.width) * u64::from(image.height) <= 10_000);
        assert!(image.width >= 196, "{image:?}");
        assert_eq!(image.natural, Some((200.0, 50.0)));
        assert!(images.warnings().is_empty());
    }

    #[test]
    fn svg_that_cannot_be_drawn_within_the_pixel_limit_is_not_drawn() {
        // A whole pixel on each side is already more than the limit allows.
        let thin = r#"<svg xmlns="http://www.w3.org/2000/svg" width="1000000" height="1"/>"#;
        for (svg, limit) in [(SHAPE, 0), (thin, 100)] {
            let load = |_: &str| Some(svg.as_bytes().to_vec());
            let images = Images::new(&load).with_max_pixels(limit);
            assert!(images.get("big.svg").is_none(), "{limit}");
            assert_eq!(images.warnings().len(), 1, "{:?}", images.warnings());
        }
    }

    #[test]
    fn svg_keeps_its_shape_as_preserve_aspect_ratio_says() {
        let fit = |attributes: &str| {
            let svg = format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" {attributes}><rect width="9" height="9"/></svg>"#
            );
            Image::decode(svg.as_bytes()).unwrap().fit
        };
        let middle = Fit {
            align: (0.5, 0.5),
            slice: false,
        };
        assert_eq!(fit(r#"viewBox="0 0 200 50""#), Some(middle));
        assert_eq!(
            fit(r#"viewBox="0 0 200 50" preserveAspectRatio="xMinYMax slice""#),
            Some(Fit {
                align: (0.0, 1.0),
                slice: true,
            })
        );
        // Stretched to its box: `none`, or no view box to keep the shape of.
        assert_eq!(
            fit(r#"viewBox="0 0 200 50" preserveAspectRatio="none""#),
            None
        );
        assert_eq!(fit(r#"width="200" height="50""#), None);

        let rect = Rect::new(10.0, 20.0, 120.0, 120.0);
        assert_eq!(
            middle.place((200.0, 50.0), rect),
            Rect::new(10.0, 65.0, 120.0, 30.0)
        );
        let slice = Fit {
            align: (0.0, 0.5),
            slice: true,
        };
        assert_eq!(
            slice.place((200.0, 50.0), rect),
            Rect::new(10.0, 20.0, 480.0, 120.0)
        );
    }

    fn escape_xml_attr(value: &str) -> String {
        let mut out = String::with_capacity(value.len());
        for ch in value.chars() {
            match ch {
                '&' => out.push_str("&amp;"),
                '"' => out.push_str("&quot;"),
                '\'' => out.push_str("&apos;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                _ => out.push(ch),
            }
        }
        out
    }

    fn percent_encode_segment(segment: &str, out: &mut String) {
        use std::fmt::Write as _;
        for b in segment.bytes() {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
                out.push(b as char);
            } else {
                let _ = write!(out, "%{b:02X}");
            }
        }
    }

    fn path_to_file_uri(raw: &str) -> String {
        let mut out = String::from("file://");
        if let Some(rest) = raw.strip_prefix(r"\\") {
            let mut parts = rest.split('\\').filter(|s| !s.is_empty());
            if let Some(host) = parts.next() {
                percent_encode_segment(host, &mut out);
                for seg in parts {
                    out.push('/');
                    percent_encode_segment(seg, &mut out);
                }
            }
            return out;
        }
        let bytes = raw.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            out.push('/');
            out.push(bytes[0] as char);
            out.push(':');
            for seg in raw[2..].split(['\\', '/']).filter(|s| !s.is_empty()) {
                out.push('/');
                percent_encode_segment(seg, &mut out);
            }
            return out;
        }
        for seg in raw.split('/').filter(|s| !s.is_empty()) {
            out.push('/');
            percent_encode_segment(seg, &mut out);
        }
        out
    }

    #[test]
    fn file_uri_handles_unix_windows_and_special_characters() {
        assert_eq!(
            path_to_file_uri("/tmp/a&b/c d.png"),
            "file:///tmp/a%26b/c%20d.png"
        );
        assert_eq!(
            path_to_file_uri(r"C:\Temp\a&b\img #1.png"),
            "file:///C:/Temp/a%26b/img%20%231.png"
        );
        assert_eq!(
            path_to_file_uri(r"\\files\share\a&b\img.png"),
            "file://files/share/a%26b/img.png"
        );
        assert_eq!(
            escape_xml_attr(r#"a&b<"c">'d'"#),
            "a&amp;b&lt;&quot;c&quot;&gt;&apos;d&apos;"
        );
    }

    #[test]
    fn svg_draws_images_it_holds_but_loads_no_files() {
        let photo = png(image::RgbImage::from_pixel(2, 2, image::Rgb([0, 0, 255])).into());
        let holding = |href: &str| {
            let escaped = escape_xml_attr(href);
            let svg = format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="20"><image href="{escaped}" width="20" height="20"/></svg>"#
            );
            Image::decode(svg.as_bytes()).unwrap()
        };
        let inside = holding(&format!("data:image/png;base64,{}", base64(&photo)));
        assert_eq!(rgba(&inside, 500, 500), [0, 0, 255, 255]);

        let dir = std::env::temp_dir().join(format!("rustyprint-svg-a&b-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("img&1.png");
        std::fs::write(&path, &photo).unwrap();
        let path_str = path.to_str().unwrap();
        let outside = holding(path_str);
        let linked = holding(&path_to_file_uri(path_str));
        std::fs::remove_file(&path).ok();
        std::fs::remove_dir(&dir).ok();
        assert_eq!(rgba(&outside, 500, 500)[3], 0);
        assert_eq!(rgba(&linked, 500, 500)[3], 0);
    }

    #[test]
    fn svg_text_is_drawn() {
        let svg = |content: &str| {
            let svg = format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="20">{content}</svg>"#
            );
            Image::decode(svg.as_bytes()).unwrap()
        };
        // Black where the glyphs are, in pixels of the picture, four to a CSS pixel.
        let inked = |image: &Image| {
            (0..image.height)
                .flat_map(|y| (0..image.width).map(move |x| (x, y)))
                .filter(|&(x, y)| rgba(image, x, y) == [0, 0, 0, 255])
                .count()
        };
        assert_eq!(inked(&svg("")), 0);
        let regular = inked(&svg(
            r#"<text x="2" y="15" font-size="12">Total 12%</text>"#,
        ));
        assert!(regular > 500, "{regular} pixels of text");
        // A face of the bundled families is chosen as for page text.
        let bold = inked(&svg(
            r#"<text x="2" y="15" font-size="12" font-family="sans-serif" font-weight="bold">Total 12%</text>"#,
        ));
        assert!(bold > regular, "{bold} pixels of bold text");
        // Text that sets no size is 16 pixels, `medium`, as in a browser.
        let sized = |size: &str| inked(&svg(&format!(r#"<text x="2" y="15" {size}>Total</text>"#)));
        assert_eq!(sized(""), sized(r#"font-size="16""#));
        assert!(sized("") > sized(r#"font-size="12""#));
    }

    #[test]
    fn svg_files_of_a_document_share_the_fonts_given_to_them() {
        let load = |url: &str| {
            Some(
                format!(
                    r#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="20"><text y="15">{url}</text></svg>"#
                )
                .into_bytes(),
            )
        };
        let images = Images::new(&load);
        assert!(images.get("one.svg").is_some() && images.get("two.svg").is_some());
        assert!(images.warnings().is_empty());
        assert_eq!(images.svg_fonts.given(), 1);
    }

    #[test]
    fn markup_that_is_not_svg_warns() {
        let load = |_: &str| Some(b"<!DOCTYPE html><html><body>Not found</body></html>".to_vec());
        let images = Images::new(&load);
        assert!(images.get("logo.svg").is_none());
        let warnings = images.warnings();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("could not decode image `logo.svg`"));
    }

    #[test]
    fn classify_distinguishes_svg_from_other_markup_and_binary() {
        for yes in [
            b"<svg xmlns='http://www.w3.org/2000/svg'/>" as &[u8],
            b"<s:svg xmlns:s='http://www.w3.org/2000/svg'/>",
            b"\xEF\xBB\xBF<?xml version='1.0'?>  <!-- c --><svg xmlns='http://www.w3.org/2000/svg'/>",
            b"\xEF\xBB\xBF  <!-- c --><svg xmlns='http://www.w3.org/2000/svg'/>",
            b"<!DOCTYPE svg PUBLIC '-//W3C//DTD SVG 1.1//EN' 'x'><svg xmlns='http://www.w3.org/2000/svg'/>",
            b"<!DOCTYPE foo [ <?pi ]?> <!ENTITY a ']'> ]><svg xmlns='http://www.w3.org/2000/svg'/>",
            b"<svg xmlns='&#104;ttp://www.w3.org/2000/svg'/>",
            b"<!DOCTYPE svg [ <!ENTITY ns 'http://www.w3.org/2000/svg'> ]><svg xmlns='&ns;'/>",
            "<\u{03B1}:svg xmlns:\u{03B1}='http://www.w3.org/2000/svg'/>".as_bytes(),
        ] {
            assert!(
                matches!(classify(yes), Sniffed::Svg { .. }),
                "expected Svg for {:?}",
                String::from_utf8_lossy(yes)
            );
        }

        // Valid SVG preceded by a long comment (> 1 MiB) is still detected.
        let mut long_comment = Vec::from(&b"<!--"[..]);
        long_comment.extend(std::iter::repeat_n(b'x', 1_048_570));
        long_comment.extend_from_slice(b"--><svg xmlns='http://www.w3.org/2000/svg'/>");
        assert!(matches!(classify(&long_comment), Sniffed::Svg { .. }));

        // Truncated SVG candidates keep SVG parse diagnostics.
        for truncated in [
            b"<svg xmlns='http://www.w3.org/2000/svg'>" as &[u8],
            b"<svg xmlns='http://www.w3.org/2000/svg'\nwidth='10'>",
            b"<svg",
            b"<svg width='10'",
            b"<s:svg",
            b"<!DOCTYPE svg>",
            b"<!DOCTYPE svg><!--",
            b"<!DOCTYPE svg><?unfinished",
            b"<!DOCTYPE svg PUBLIC '-//W3C//DTD SVG 1.1//EN' 'x'",
            b"<!DOCTYPE svg [ <!ATTLIST svg xmlns CDATA #FIXED 'http://www.w3.org/2000/svg'> ]><svg><x></svg>",
        ] {
            assert!(
                matches!(classify(truncated), Sniffed::InvalidSvg(_)),
                "expected InvalidSvg for {:?}",
                String::from_utf8_lossy(truncated)
            );
        }

        for no in [
            b"" as &[u8],
            b"<",
            b"<svg/>",
            b"<svg/>\xFF",
            b"<svg>",
            b"<svg\nwidth='10'>",
            b"<svg><x></svg>",
            b"<svg width='10'><x></svg>",
            b"<svg><!--unterminated",
            b"<svg xmlns='urn:example:other'/>",
            b"<svg xmlns='urn:example:other'><x></svg>",
            b"<svg xmlns='urn:example:other'/>\xFF",
            b"<svg title='a > b' xmlns='urn:example:other'><x></svg>",
            b"<p:svg xmlns:p='urn:example:other'/>",
            b"<p:svg xmlns:p='urn:example:other'><x></p:svg>",
            b"<p:svg xmlns='http://www.w3.org/2000/svg' xmlns:p='urn:example:other'><x></p:svg>",
            b"<xml:svg><x></xml:svg>",
            b"<!DOCTYPE svg><html>oops</html>",
            b"<!DOCTYPE svg><!-- c --><html>oops</html>",
            b"<!DOCTYPE svg><svg xmlns='urn:example:other'><x></svg>",
            b"\x0C<svg xmlns='http://www.w3.org/2000/svg'/>",
            b"<\xFF:svg xmlns='http://www.w3.org/2000/svg'/>",
            "<\u{00A0}:svg xmlns:\u{00A0}='http://www.w3.org/2000/svg'/>".as_bytes(),
            b"<SVG xmlns='http://www.w3.org/2000/svg'/>",
            b"<svgx/>",
            b"<:svg/>",
            b"<1:svg/>",
            b"<a:b:svg/>",
            b"<html><body>Not found</body></html>",
            b"<!DOCTYPE html><p>404</p>",
            b"<!doctype html><svg xmlns='http://www.w3.org/2000/svg'/>",
            b"<?xml version='1.0'?><html></html>",
            b"<!-- unterminated <svg>",
            b"<?unterminated <svg>",
            b"<!DOCTYPE html [ unterminated <svg>",
            b"\x89PNG\r\n\x1a\n",
        ] {
            assert!(
                matches!(classify(no), Sniffed::NotSvg),
                "expected NotSvg for {:?}",
                String::from_utf8_lossy(no)
            );
        }
    }

    #[test]
    fn scanner_handles_block_boundaries_and_checks_deadline_across_all_loops() {
        // Comment and PI delimiters straddling every byte offset across scalar, word, and
        // 32-byte block boundaries, including dense `>` payloads.
        for pad in 0..72 {
            let mut comment_svg = Vec::from(&b"<!--"[..]);
            comment_svg.extend(std::iter::repeat_n(b'>', pad));
            comment_svg.extend_from_slice(b"--><svg xmlns='http://www.w3.org/2000/svg'/>");
            assert!(
                matches!(classify(&comment_svg), Sniffed::Svg { .. }),
                "comment pad {pad}"
            );

            let mut pi_svg = Vec::from(&b"<?pi "[..]);
            pi_svg.extend(std::iter::repeat_n(b'>', pad));
            pi_svg.extend_from_slice(b"?><svg xmlns='http://www.w3.org/2000/svg'/>");
            assert!(
                matches!(classify(&pi_svg), Sniffed::Svg { .. }),
                "pi pad {pad}"
            );

            let mut ws_svg = Vec::new();
            for i in 0..pad {
                ws_svg.push(b" \t\r\n"[i % 4]);
            }
            ws_svg.extend_from_slice(b"<svg xmlns='http://www.w3.org/2000/svg'/>");
            assert!(
                matches!(classify(&ws_svg), Sniffed::Svg { .. }),
                "ws pad {pad}"
            );

            let mut start_ws_foreign = Vec::from(&b"<svg "[..]);
            start_ws_foreign.extend(std::iter::repeat_n(b' ', pad));
            start_ws_foreign.extend_from_slice(b"xmlns='urn:example:other'>");
            assert!(
                matches!(classify(&start_ws_foreign), Sniffed::NotSvg),
                "start-tag ws pad {pad}"
            );

            // Unresolved `&` in `xmlns` at every offset across word/block boundaries.
            let mut entity_ns = Vec::from(&b"<svg xmlns='"[..]);
            entity_ns.extend(std::iter::repeat_n(b'a', pad));
            entity_ns.extend_from_slice(b"&amp;'></svg>");
            assert!(
                is_svg_candidate(&entity_ns),
                "unresolved xmlns pad {pad} must defer to XML parser"
            );
        }

        // Deterministic deadline-cadence test: an already-expired deadline must trigger inside
        // every long scanner loop (dense `>` comment, dense `>` PI, prolog whitespace, start-tag
        // whitespace, attribute name, attribute value, and DOCTYPE body) without wall-clock races.
        let past = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(1))
            .unwrap_or_else(std::time::Instant::now);
        let expired = rustyprint_dom::budget::Budget {
            deadline: Some(past),
            max_nodes: usize::MAX,
            max_depth: usize::MAX,
            max_pages: usize::MAX,
        };
        let len = SCAN_DEADLINE_STRIDE + 1024;
        let witnesses: [(&str, Vec<u8>); 7] = [
            ("dense-gt-comment", {
                let mut v = Vec::from(&b"<!--"[..]);
                v.resize(4 + len, b'>');
                v
            }),
            ("dense-gt-pi", {
                let mut v = Vec::from(&b"<?"[..]);
                v.resize(2 + len, b'>');
                v
            }),
            ("prolog-ws", {
                let mut v = vec![b' '; len];
                v.extend_from_slice(b"<html>");
                v
            }),
            ("start-tag-ws", {
                let mut v = Vec::from(&b"<svg "[..]);
                v.resize(5 + len, b' ');
                v.push(b'>');
                v
            }),
            ("attr-name", {
                let mut v = Vec::from(&b"<svg "[..]);
                v.resize(5 + len, b'a');
                v.extend_from_slice(b"='x'>");
                v
            }),
            ("attr-value", {
                let mut v = Vec::from(&b"<svg a='"[..]);
                v.resize(8 + len, b'x');
                v.extend_from_slice(b"'>");
                v
            }),
            ("doctype-body", {
                let mut v = Vec::from(&b"<!DOCTYPE svg "[..]);
                v.resize(14 + len, b'a');
                v.push(b'>');
                v
            }),
        ];
        for (label, bytes) in witnesses {
            let outcome = rustyprint_dom::budget::run(expired, || is_svg_candidate(&bytes));
            assert_eq!(
                outcome,
                Err(rustyprint_dom::budget::Exceeded::Deadline),
                "{label} must check the shared deadline across a stride"
            );
        }
    }
}
