//! Content sniffing: whether image bytes are an SVG document, decided from the prolog and
//! root opening tag before the body is parsed.

use resvg::usvg;

use super::error::SvgError;

/// The SVG namespace URI (SVG 1.1 / SVG 2).
const SVG_NAMESPACE: &str = "http://www.w3.org/2000/svg";

/// Byte stride between deadline checks during linear prolog and start-tag scans.
pub(super) const SCAN_DEADLINE_STRIDE: usize = 1024 * 1024;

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
    InvalidSvg(SvgError),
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
        Err(error) => return Sniffed::InvalidSvg(error.into()),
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
    match scanner.inspect_root_opening_tag(prefix, has_doctype_subset) {
        OpeningTagNs::Candidate => true,
        OpeningTagNs::DefinitelyForeign => false,
    }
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

/// Parses `text` as XML, allowing a document type declaration.
pub(super) fn parse_xml(text: &str) -> Result<usvg::roxmltree::Document<'_>, SvgError> {
    let options = usvg::roxmltree::ParsingOptions {
        allow_dtd: true,
        ..Default::default()
    };
    Ok(usvg::roxmltree::Document::parse_with_options(
        text, options,
    )?)
}
