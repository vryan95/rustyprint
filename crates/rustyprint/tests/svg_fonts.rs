//! SVG `@font-face` support:
//! - `data:` URI fonts in every format the engine accepts (TrueType, OpenType/CFF, WOFF, WOFF2,
//!   collection), matched by CSS family name even when it differs from the font's internal name,
//!   for real PDF text, outlined text, and pixel fallbacks, in file, `data:`, and inline forms;
//! - descriptors (`font-weight`, `font-style`, `font-stretch`, `unicode-range`, several `src` entries);
//! - ignored sources (file `url()`, remote `url()`, `local()`, unsupported format, corrupt data):
//!   fallback used, one warning naming the image, zero file or network access;
//! - isolation between documents and host `@font-face` inheritance for inline `<svg>`;
//! - system fonts are never loaded;
//! - bounds on oversized, expanding compressed, truncated, and malformed fonts.
//!
//! Run with `cargo test -p rustyprint --test svg_fonts`.

use std::io::Read;
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use rustyprint::{Output, Remote, RenderOptions, render};

const SIMPLE_TTF: &[u8] = include_bytes!("../../../tests/fixtures/css-at-rules/assets/simple.ttf");
const SIMPLE_WOFF: &[u8] =
    include_bytes!("../../../tests/fixtures/css-at-rules/assets/simple.woff");
const SIMPLE_WOFF2: &[u8] =
    include_bytes!("../../../tests/fixtures/css-at-rules/assets/simple.woff2");
const NARROW_TTF: &[u8] = include_bytes!("../../../tests/fixtures/css-at-rules/assets/narrow.ttf");
const VAR_TTF: &[u8] = include_bytes!("../../../tests/fixtures/css-at-rules/assets/var.ttf");
const NOTO_SANS_ARABIC_TTF: &[u8] = include_bytes!("../../../fonts/NotoSansArabic.ttf");
const NOTO_SANS_REGULAR_TTF: &[u8] = include_bytes!("../../../fonts/NotoSans-Regular.ttf");
const NOTO_SANS_BOLD_TTF: &[u8] = include_bytes!("../../../fonts/NotoSans-Bold.ttf");

/// A box drawn after the SVG, proving the rest of the page still renders.
const MARK: &str = "<div style='width:10px;height:10px;background:#123456'></div>";
const MARK_COLOR: [u8; 3] = [0x12, 0x34, 0x56];
/// A rectangle drawn inside the SVG, proving the rest of the SVG renders.
const SAFE: &str = "<rect width='10' height='10' fill='#1F4E9C'/>";
const SAFE_COLOR: [u8; 3] = [0x1F, 0x4E, 0x9C];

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

/// Every `/BaseFont` name embedded in `pdf` (from `/Type /Font` dictionaries).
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
        if !is_font {
            continue;
        }
        if let Ok(base) = dict.get(b"BaseFont").and_then(|v| v.as_name()) {
            let name = String::from_utf8_lossy(base).into_owned();
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    names
}

/// All PDF page + Form XObject path coordinate tuples (`m`, `l`, `c`), rounded to 0.01 pt,
/// for comparing vector outline geometry without depending on unrelated PDF serialization details.
fn outline_path_signature(pdf: &[u8]) -> Vec<(String, Vec<i32>)> {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    let mut sig = Vec::new();
    let collect = |bytes: &[u8], sig: &mut Vec<(String, Vec<i32>)>| {
        let Ok(content) = lopdf::content::Content::decode(bytes) else {
            return;
        };
        for op in content.operations {
            if matches!(op.operator.as_str(), "m" | "l" | "c") {
                let coords = op
                    .operands
                    .iter()
                    .filter_map(|o| {
                        o.as_float()
                            .ok()
                            .or_else(|| o.as_i64().ok().map(|i| i as f32))
                            .map(|v| (v * 100.0).round() as i32)
                    })
                    .collect();
                sig.push((op.operator, coords));
            }
        }
    };
    for page in doc.get_pages().values() {
        collect(&doc.get_page_content(*page), &mut sig);
    }
    for object in doc.objects.values() {
        let Ok(stream) = object.as_stream() else {
            continue;
        };
        if stream
            .dict
            .get(b"Subtype")
            .and_then(|s| s.as_name())
            .is_ok_and(|s| s == b"Form")
        {
            let bytes = stream
                .decompressed_content()
                .unwrap_or_else(|_| stream.content.clone());
            collect(&bytes, &mut sig);
        }
    }
    sig
}

/// All PDF page + Form XObject content bytes concatenated (for comparing vector outline geometry).
fn vector_streams(pdf: &[u8]) -> Vec<u8> {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    let mut out = Vec::new();
    for page in doc.get_pages().values() {
        out.extend_from_slice(&doc.get_page_content(*page));
    }
    for object in doc.objects.values() {
        let Ok(stream) = object.as_stream() else {
            continue;
        };
        if stream
            .dict
            .get(b"Subtype")
            .and_then(|s| s.as_name())
            .is_ok_and(|s| s == b"Form")
        {
            out.extend_from_slice(
                &stream
                    .decompressed_content()
                    .unwrap_or_else(|_| stream.content.clone()),
            );
        }
    }
    out
}

/// Count of `/Subtype /Image` XObjects in `pdf`, and their decompressed RGB pixel bytes.
fn image_streams(pdf: &[u8]) -> Vec<Vec<u8>> {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    let mut out = Vec::new();
    for object in doc.objects.values() {
        let Ok(stream) = object.as_stream() else {
            continue;
        };
        let is_image = stream
            .dict
            .get(b"Subtype")
            .and_then(|s| s.as_name())
            .is_ok_and(|s| s == b"Image");
        let is_rgb = stream
            .dict
            .get(b"ColorSpace")
            .and_then(|c| c.as_name())
            .is_ok_and(|c| c == b"DeviceRGB");
        if is_image && is_rgb {
            out.push(
                stream
                    .decompressed_content()
                    .unwrap_or_else(|_| stream.content.clone()),
            );
        }
    }
    out
}

/// RGB fill colors in page content, forms, and images.
fn colors(pdf: &[u8]) -> Vec<[u8; 3]> {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    let mut found = Vec::new();
    let read = |content: &[u8], found: &mut Vec<[u8; 3]>| {
        let Ok(content) = lopdf::content::Content::decode(content) else {
            return;
        };
        for op in content.operations {
            if op.operator == "rg" && op.operands.len() == 3 {
                let channel =
                    |i: usize| (op.operands[i].as_float().unwrap_or(-1.0) * 255.0).round() as u8;
                found.push([channel(0), channel(1), channel(2)]);
            }
        }
    };
    for page in doc.get_pages().values() {
        read(&doc.get_page_content(*page), &mut found);
    }
    for object in doc.objects.values() {
        let Ok(stream) = object.as_stream() else {
            continue;
        };
        let subtype = stream.dict.get(b"Subtype").and_then(|s| s.as_name()).ok();
        let content = stream
            .decompressed_content()
            .unwrap_or_else(|_| stream.content.clone());
        match subtype {
            Some(b"Form") => read(&content, &mut found),
            Some(b"Image") => {
                let rgb = stream
                    .dict
                    .get(b"ColorSpace")
                    .and_then(|c| c.as_name())
                    .is_ok_and(|c| c == b"DeviceRGB");
                if rgb {
                    found.extend(content.as_chunks::<3>().0.iter().copied());
                }
            }
            _ => {}
        }
    }
    found
}

fn near(found: &[[u8; 3]], target: [u8; 3]) -> bool {
    found
        .iter()
        .any(|c| c.iter().zip(target).all(|(a, b)| a.abs_diff(b) <= 3))
}

/// Renders `svg` as a file in `<img>`, as a `data:` URI in `<img>`, and inline `<svg>`.
fn three_ways_with(svg: &str, base_options: &RenderOptions) -> Vec<(&'static str, String, Output)> {
    let mut file_opts = base_options.clone();
    file_opts
        .assets
        .files
        .insert("font.svg".into(), svg.as_bytes().to_vec());
    let file = render(&format!("<img src='font.svg'>{MARK}"), &file_opts).expect("file renders");

    let data = format!("data:image/svg+xml;base64,{}", base64(svg.as_bytes()));
    let uri = render(&format!("<img src='{data}'>{MARK}"), base_options).expect("data renders");

    let inline = render(&format!("{svg}{MARK}"), base_options).expect("inline renders");

    vec![
        ("file", "`font.svg`".to_owned(), file),
        ("data", "`data:image/svg+xml;base64,…`".to_owned(), uri),
        ("inline", "an `<svg>` element".to_owned(), inline),
    ]
}

fn three_ways(svg: &str) -> Vec<(&'static str, String, Output)> {
    three_ways_with(svg, &RenderOptions::default())
}

/// Wraps a single TrueType SFNT (`ttf`) into a valid 1-face `ttcf` TrueType Collection.
fn ttc_from_ttf(ttf: &[u8]) -> Vec<u8> {
    assert!(ttf.len() >= 12);
    let num_tables = u16::from_be_bytes([ttf[4], ttf[5]]) as usize;
    let header_len = 16usize; // 12-byte TTC v1 header + 1 * 4-byte offset
    let mut out = Vec::with_capacity(header_len + ttf.len());
    out.extend_from_slice(b"ttcf");
    out.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    out.extend_from_slice(&1u32.to_be_bytes());
    out.extend_from_slice(&(header_len as u32).to_be_bytes());
    out.extend_from_slice(ttf);
    // Shift every SFNT table offset by `header_len`.
    for i in 0..num_tables {
        let entry = header_len + 12 + i * 16;
        let orig_offset = u32::from_be_bytes([
            out[entry + 8],
            out[entry + 9],
            out[entry + 10],
            out[entry + 11],
        ]);
        let shifted = orig_offset + header_len as u32;
        out[entry + 8..entry + 12].copy_from_slice(&shifted.to_be_bytes());
    }
    out
}

/// Builds a minimal valid OpenType CFF (`OTTO`) font with PostScript name `"TestOtf-Regular"`
/// whose `'A'` glyph is a 700×700 solid rectangle (distinct from Noto).
fn minimal_cff_otf() -> Vec<u8> {
    fn encode_cff_index(items: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&(items.len() as u16).to_be_bytes());
        if items.is_empty() {
            return out;
        }
        let total: usize = items.iter().map(|i| i.len()).sum();
        let off_size: u8 = if total < 255 { 1 } else { 2 };
        out.push(off_size);
        let mut off = 1usize;
        for item in items {
            if off_size == 1 {
                out.push(off as u8);
            } else {
                out.extend_from_slice(&(off as u16).to_be_bytes());
            }
            off += item.len();
        }
        if off_size == 1 {
            out.push(off as u8);
        } else {
            out.extend_from_slice(&(off as u16).to_be_bytes());
        }
        for item in items {
            out.extend_from_slice(item);
        }
        out
    }

    fn cff_int(v: i32) -> Vec<u8> {
        if (-107..=107).contains(&v) {
            vec![(v + 139) as u8]
        } else if (108..=1131).contains(&v) {
            let v = v - 108;
            vec![(247 + (v >> 8)) as u8, (v & 0xff) as u8]
        } else if (-1131..=-108).contains(&v) {
            let v = -v - 108;
            vec![(251 + (v >> 8)) as u8, (v & 0xff) as u8]
        } else {
            let mut b = vec![29u8];
            b.extend_from_slice(&v.to_be_bytes());
            b
        }
    }

    // Build a valid CFF 1.0 table with 2 glyphs: .notdef (gid 0) and A (gid 1).
    let name_index = encode_cff_index(&[b"TestOtf-Regular"]);
    let string_index = encode_cff_index(&[]);
    let global_subr_index = encode_cff_index(&[]);
    // Type 2 charstrings:
    // .notdef: endchar (14)
    let cs_notdef: Vec<u8> = vec![14];
    // 'A': solid 600x700 rectangle from (50,0) to (650,700):
    // 50 0 rmoveto (21), 600 hlineto (6), 700 vlineto (7), -600 hlineto (6), endchar (14)
    let mut cs_a = Vec::new();
    cs_a.extend(cff_int(50));
    cs_a.extend(cff_int(0));
    cs_a.push(21); // rmoveto
    cs_a.extend(cff_int(600));
    cs_a.push(6); // hlineto
    cs_a.extend(cff_int(700));
    cs_a.push(7); // vlineto
    cs_a.extend(cff_int(-600));
    cs_a.push(6); // hlineto
    cs_a.push(14); // endchar
    let charstrings_index = encode_cff_index(&[&cs_notdef, &cs_a]);
    // Charset format 0: SID 34 ('A') for gid 1.
    let charset: Vec<u8> = vec![0, 0, 34];
    // Minimal Private DICT: defaultWidthX = 700 (op 20), nominalWidthX = 700 (op 21).
    let mut private_dict = Vec::new();
    private_dict.extend(cff_int(700));
    private_dict.push(20);
    private_dict.extend(cff_int(700));
    private_dict.push(21);

    // Compute offsets iteratively using 5-byte CFF ints so Top DICT size is fixed.
    let cff_int5 = |v: i32| -> [u8; 5] {
        let b = v.to_be_bytes();
        [29, b[0], b[1], b[2], b[3]]
    };
    let build_top_dict = |charset_off: i32, charstrings_off: i32, priv_len: i32, priv_off: i32| {
        let mut d = Vec::new();
        d.extend_from_slice(&cff_int5(charset_off));
        d.push(15); // charset
        d.extend_from_slice(&cff_int5(charstrings_off));
        d.push(17); // CharStrings
        d.extend_from_slice(&cff_int5(priv_len));
        d.extend_from_slice(&cff_int5(priv_off));
        d.push(18); // Private
        d
    };
    let dummy_top = build_top_dict(0, 0, 0, 0);
    let top_index_len = encode_cff_index(&[&dummy_top]).len();
    let header_len = 4usize;
    let charset_off = header_len
        + name_index.len()
        + top_index_len
        + string_index.len()
        + global_subr_index.len();
    let charstrings_off = charset_off + charset.len();
    let priv_off = charstrings_off + charstrings_index.len();
    let top_dict = build_top_dict(
        charset_off as i32,
        charstrings_off as i32,
        private_dict.len() as i32,
        priv_off as i32,
    );
    let top_index = encode_cff_index(&[&top_dict]);
    assert_eq!(top_index.len(), top_index_len);

    let mut cff = Vec::new();
    cff.extend_from_slice(&[1, 0, 4, 1]); // CFF header: major=1, minor=0, hdrSize=4, offSize=1
    cff.extend_from_slice(&name_index);
    cff.extend_from_slice(&top_index);
    cff.extend_from_slice(&string_index);
    cff.extend_from_slice(&global_subr_index);
    cff.extend_from_slice(&charset);
    cff.extend_from_slice(&charstrings_index);
    cff.extend_from_slice(&private_dict);

    // Other required SFNT tables for an OTTO font:
    // head (54 bytes)
    let mut head = vec![0u8; 54];
    head[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    head[12..16].copy_from_slice(&0x5F0F_3CF5u32.to_be_bytes()); // magicNumber
    head[18..20].copy_from_slice(&1000u16.to_be_bytes()); // unitsPerEm
    head[36..38].copy_from_slice(&50i16.to_be_bytes()); // xMin
    head[38..40].copy_from_slice(&0i16.to_be_bytes()); // yMin
    head[40..42].copy_from_slice(&650i16.to_be_bytes()); // xMax
    head[42..44].copy_from_slice(&700i16.to_be_bytes()); // yMax

    // hhea (36 bytes)
    let mut hhea = vec![0u8; 36];
    hhea[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    hhea[4..6].copy_from_slice(&800i16.to_be_bytes()); // ascent
    hhea[6..8].copy_from_slice(&(-200i16).to_be_bytes()); // descent
    hhea[10..12].copy_from_slice(&700u16.to_be_bytes()); // advanceWidthMax
    hhea[34..36].copy_from_slice(&2u16.to_be_bytes()); // numberOfHMetrics

    // maxp v0.5 (6 bytes for CFF)
    let mut maxp = Vec::new();
    maxp.extend_from_slice(&0x0000_5000u32.to_be_bytes());
    maxp.extend_from_slice(&2u16.to_be_bytes()); // numGlyphs = 2

    // hmtx (2 * 4 = 8 bytes)
    let mut hmtx = Vec::new();
    hmtx.extend_from_slice(&500u16.to_be_bytes());
    hmtx.extend_from_slice(&0i16.to_be_bytes());
    hmtx.extend_from_slice(&700u16.to_be_bytes());
    hmtx.extend_from_slice(&50i16.to_be_bytes());

    // OS/2 v4 (96 bytes)
    let mut os2 = vec![0u8; 96];
    os2[0..2].copy_from_slice(&4u16.to_be_bytes()); // version
    os2[4..6].copy_from_slice(&400u16.to_be_bytes()); // usWeightClass
    os2[6..8].copy_from_slice(&5u16.to_be_bytes()); // usWidthClass
    os2[62..64].copy_from_slice(&0x00C0u16.to_be_bytes()); // fsSelection (REGULAR | USE_TYPO_METRICS)
    os2[64..66].copy_from_slice(&0x0041u16.to_be_bytes()); // usFirstCharIndex
    os2[66..68].copy_from_slice(&0x0041u16.to_be_bytes()); // usLastCharIndex
    os2[68..70].copy_from_slice(&800i16.to_be_bytes()); // sTypoAscender
    os2[70..72].copy_from_slice(&(-200i16).to_be_bytes()); // sTypoDescender
    os2[74..76].copy_from_slice(&800u16.to_be_bytes()); // usWinAscent
    os2[76..78].copy_from_slice(&200u16.to_be_bytes()); // usWinDescent
    os2[86..88].copy_from_slice(&500i16.to_be_bytes()); // sxHeight
    os2[88..90].copy_from_slice(&700i16.to_be_bytes()); // sCapHeight

    // post v3.0 (32 bytes)
    let mut post = vec![0u8; 32];
    post[0..4].copy_from_slice(&0x0003_0000u32.to_be_bytes());

    // cmap: format 4 mapping U+0041 ('A') -> gid 1
    let mut cmap = Vec::new();
    cmap.extend_from_slice(&0u16.to_be_bytes()); // version
    cmap.extend_from_slice(&1u16.to_be_bytes()); // numTables
    cmap.extend_from_slice(&3u16.to_be_bytes()); // platformID = Windows
    cmap.extend_from_slice(&1u16.to_be_bytes()); // encodingID = Unicode BMP
    cmap.extend_from_slice(&12u32.to_be_bytes()); // offset
    // Format 4 subtable (2 segments: 'A' and 0xFFFF): length = 14 + 2*2*4 + 2 = 32
    cmap.extend_from_slice(&4u16.to_be_bytes()); // format
    cmap.extend_from_slice(&32u16.to_be_bytes()); // length
    cmap.extend_from_slice(&0u16.to_be_bytes()); // language
    cmap.extend_from_slice(&4u16.to_be_bytes()); // segCountX2 = 4 (2 segs)
    cmap.extend_from_slice(&4u16.to_be_bytes()); // searchRange
    cmap.extend_from_slice(&1u16.to_be_bytes()); // entrySelector
    cmap.extend_from_slice(&0u16.to_be_bytes()); // rangeShift
    cmap.extend_from_slice(&0x0041u16.to_be_bytes()); // endCode[0]
    cmap.extend_from_slice(&0xFFFFu16.to_be_bytes()); // endCode[1]
    cmap.extend_from_slice(&0u16.to_be_bytes()); // reservedPad
    cmap.extend_from_slice(&0x0041u16.to_be_bytes()); // startCode[0]
    cmap.extend_from_slice(&0xFFFFu16.to_be_bytes()); // startCode[1]
    cmap.extend_from_slice(&((-0x40i16) as u16).to_be_bytes()); // idDelta[0]: 0x41 - 0x40 = 1
    cmap.extend_from_slice(&1u16.to_be_bytes()); // idDelta[1]: 0xFFFF + 1 = 0
    cmap.extend_from_slice(&0u16.to_be_bytes()); // idRangeOffset[0]
    cmap.extend_from_slice(&0u16.to_be_bytes()); // idRangeOffset[1]

    // name table: family (1) = "Test Otf", subfamily (2) = "Regular", full (4) = "Test Otf Regular", ps (6) = "TestOtf-Regular"
    let records: &[(u16, &str)] = &[
        (1, "Test Otf"),
        (2, "Regular"),
        (4, "Test Otf Regular"),
        (6, "TestOtf-Regular"),
    ];
    let mut name = Vec::new();
    let storage_offset = 6 + records.len() * 12;
    name.extend_from_slice(&0u16.to_be_bytes()); // format
    name.extend_from_slice(&(records.len() as u16).to_be_bytes()); // count
    name.extend_from_slice(&(storage_offset as u16).to_be_bytes());
    let mut strings = Vec::new();
    for &(id, text) in records {
        let utf16: Vec<u8> = text.encode_utf16().flat_map(u16::to_be_bytes).collect();
        name.extend_from_slice(&3u16.to_be_bytes()); // platform Windows
        name.extend_from_slice(&1u16.to_be_bytes()); // encoding Unicode BMP
        name.extend_from_slice(&0x0409u16.to_be_bytes()); // language en-US
        name.extend_from_slice(&id.to_be_bytes());
        name.extend_from_slice(&(utf16.len() as u16).to_be_bytes());
        name.extend_from_slice(&(strings.len() as u16).to_be_bytes());
        strings.extend_from_slice(&utf16);
    }
    name.extend_from_slice(&strings);

    // Assemble OTTO SFNT (tables sorted by tag).
    let mut tables: Vec<([u8; 4], Vec<u8>)> = vec![
        (*b"CFF ", cff),
        (*b"OS/2", os2),
        (*b"cmap", cmap),
        (*b"head", head),
        (*b"hhea", hhea),
        (*b"hmtx", hmtx),
        (*b"maxp", maxp),
        (*b"name", name),
        (*b"post", post),
    ];
    tables.sort_by_key(|(tag, _)| *tag);

    let num_tables = tables.len() as u16;
    let mut sfnt = Vec::new();
    sfnt.extend_from_slice(b"OTTO");
    sfnt.extend_from_slice(&num_tables.to_be_bytes());
    sfnt.extend_from_slice(&128u16.to_be_bytes()); // searchRange (8 * 16)
    sfnt.extend_from_slice(&3u16.to_be_bytes()); // entrySelector
    sfnt.extend_from_slice(&((num_tables * 16) - 128).to_be_bytes()); // rangeShift

    let mut offset = 12 + tables.len() * 16;
    for (tag, data) in &tables {
        let mut checksum = 0u32;
        for chunk in data.chunks(4) {
            let mut b = [0u8; 4];
            b[..chunk.len()].copy_from_slice(chunk);
            checksum = checksum.wrapping_add(u32::from_be_bytes(b));
        }
        sfnt.extend_from_slice(tag);
        sfnt.extend_from_slice(&checksum.to_be_bytes());
        sfnt.extend_from_slice(&(offset as u32).to_be_bytes());
        sfnt.extend_from_slice(&(data.len() as u32).to_be_bytes());
        offset += (data.len() + 3) & !3;
    }
    for (_, data) in &tables {
        sfnt.extend_from_slice(data);
        while !sfnt.len().is_multiple_of(4) {
            sfnt.push(0);
        }
    }
    sfnt
}

/// Crafts a small WOFF1 container whose single compressed table claims `orig_length` bytes
/// (e.g., 32 MiB) so an unbounded decoder would allocate `orig_length` up front.
fn woff1_claiming_orig_length(orig_length: u32) -> Vec<u8> {
    // 44-byte header + 20-byte table dir + 8 bytes dummy payload = 72 bytes.
    let total_len: u32 = 44 + 20 + 8;
    let mut out = Vec::with_capacity(total_len as usize);
    out.extend_from_slice(b"wOFF");
    out.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // flavor
    out.extend_from_slice(&total_len.to_be_bytes()); // length
    out.extend_from_slice(&1u16.to_be_bytes()); // numTables
    out.extend_from_slice(&0u16.to_be_bytes()); // reserved
    out.extend_from_slice(&orig_length.saturating_add(28).to_be_bytes()); // totalSfntSize
    out.extend_from_slice(&1u16.to_be_bytes()); // majorVersion
    out.extend_from_slice(&0u16.to_be_bytes()); // minorVersion
    out.extend_from_slice(&[0u8; 20]); // meta + priv fields
    assert_eq!(out.len(), 44);
    // Table directory entry (20 bytes):
    out.extend_from_slice(b"head");
    out.extend_from_slice(&64u32.to_be_bytes()); // offset
    out.extend_from_slice(&8u32.to_be_bytes()); // compLength (< origLength -> compressed)
    out.extend_from_slice(&orig_length.to_be_bytes()); // origLength
    out.extend_from_slice(&0u32.to_be_bytes()); // origChecksum
    // Dummy zlib bytes
    out.extend_from_slice(&[0x78, 0x9c, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01]);
    out
}

/// Crafts a small WOFF2 container whose directory claims `uncompressed_size` = 24 MiB
/// (well above the 16 MiB SVG decoded-font ceiling, while staying under `wuff`'s 128 MiB cap).
fn woff2_claiming_24_mib() -> Vec<u8> {
    fn push_uint_base128(out: &mut Vec<u8>, mut val: u32) {
        let mut bytes = Vec::new();
        bytes.push((val & 0x7f) as u8);
        val >>= 7;
        while val > 0 {
            bytes.push(((val & 0x7f) as u8) | 0x80);
            val >>= 7;
        }
        bytes.reverse();
        out.extend_from_slice(&bytes);
    }

    // One known table (flag = 4 -> `hmtx`, untransformed when flags bits 6..7 = 01 -> 0x44).
    let orig_len: u32 = 24 * 1024 * 1024;
    let mut table_dir = Vec::new();
    table_dir.push(0x44); // known tag index 4 (hmtx), transform version 1 (untransformed for hmtx? Wait: for `head` index 1, transform version 0 is untransformed!)
    table_dir.clear();
    table_dir.push(0x01); // known tag index 1 (`head`), transform version 0 (untransformed)
    push_uint_base128(&mut table_dir, orig_len);

    // Pad payload so total_len is 4-byte aligned, with enough bytes that ratio <= 100
    // (wait: 24 MiB / 100 = 240 KB — use 260 KB dummy compressed block so `wuff`'s own 100x
    // ratio check would NOT reject it, proving OUR decoded-size ceiling is what stops it!).
    let comp_len: u32 = 260 * 1024;
    let total_len = ((48 + table_dir.len() + comp_len as usize) + 3) & !3;
    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(b"wOF2");
    out.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // flavor
    out.extend_from_slice(&(total_len as u32).to_be_bytes()); // length
    out.extend_from_slice(&1u16.to_be_bytes()); // numTables
    out.extend_from_slice(&0u16.to_be_bytes()); // reserved
    out.extend_from_slice(&(orig_len + 28).to_be_bytes()); // totalSfntSize
    out.extend_from_slice(&comp_len.to_be_bytes()); // totalCompressedSize
    out.extend_from_slice(&1u16.to_be_bytes()); // majorVersion
    out.extend_from_slice(&0u16.to_be_bytes()); // minorVersion
    out.extend_from_slice(&[0u8; 20]); // meta + priv
    assert_eq!(out.len(), 48);
    out.extend_from_slice(&table_dir);
    out.resize(total_len, 0);
    out
}

/// Crafts a `ttcf` collection header claiming `num_fonts` faces all pointing to offset 16.
fn malicious_ttc(num_fonts: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + 4 * 64 + SIMPLE_TTF.len());
    out.extend_from_slice(b"ttcf");
    out.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    out.extend_from_slice(&num_fonts.to_be_bytes());
    let face_offset = 12u32 + num_fonts.saturating_mul(4);
    for _ in 0..num_fonts {
        out.extend_from_slice(&face_offset.to_be_bytes());
    }
    let start = out.len();
    out.extend_from_slice(SIMPLE_TTF);
    let num_tables = u16::from_be_bytes([SIMPLE_TTF[4], SIMPLE_TTF[5]]) as usize;
    for i in 0..num_tables {
        let entry = start + 12 + i * 16;
        let orig = u32::from_be_bytes([
            out[entry + 8],
            out[entry + 9],
            out[entry + 10],
            out[entry + 11],
        ]);
        out[entry + 8..entry + 12].copy_from_slice(&(orig + start as u32).to_be_bytes());
    }
    out
}

// ---------------------------------------------------------------------------
// 1. data: URI fonts in every format the engine accepts
// ---------------------------------------------------------------------------

#[test]
fn data_font_in_every_accepted_format_draws_real_text_outlines_and_pixel_fallback() {
    let ttc = ttc_from_ttf(SIMPLE_TTF);
    let otf = minimal_cff_otf();
    let formats: [(&str, &str, &str, &[u8], &str); 5] = [
        (
            "truetype",
            "font/ttf",
            "truetype",
            SIMPLE_TTF,
            "TestSimple-Regular",
        ),
        (
            "woff",
            "font/woff",
            "woff",
            SIMPLE_WOFF,
            "TestSimple-Regular",
        ),
        (
            "woff2",
            "font/woff2",
            "woff2",
            SIMPLE_WOFF2,
            "TestSimple-Regular",
        ),
        (
            "collection",
            "font/collection",
            "collection",
            &ttc,
            "TestSimple-Regular",
        ),
        ("opentype", "font/otf", "opentype", &otf, "TestOtf-Regular"),
    ];

    // Baseline fallback SVGs using an undeclared family name, to prove outlined and pixel
    // fallback shapes actually differ from fallback Noto.
    let baseline_outline = "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='60' viewBox='0 0 120 60'>\
        <text x='10' y='45' font-family='Alias Face' font-size='36' fill='#000000' stroke='#000000' stroke-width='0.5'>A</text>\
        </svg>";
    let baseline_pixel = "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='60' viewBox='0 0 120 60'>\
        <defs><linearGradient id='g'><stop offset='0' stop-color='#112233'/><stop offset='1' stop-color='#445566'/></linearGradient></defs>\
        <text x='10' y='45' font-family='Alias Face' font-size='36' fill='url(#g)'>A</text>\
        </svg>";
    let base_outline_sig = outline_path_signature(
        &render(baseline_outline, &RenderOptions::default())
            .expect("base")
            .pdf,
    );
    let base_pixel_imgs = image_streams(
        &render(baseline_pixel, &RenderOptions::default())
            .expect("base")
            .pdf,
    );

    for (label, mime, fmt, bytes, expected_ps) in formats {
        let uri = format!("data:{mime};base64,{}", base64(bytes));
        let style = format!(
            "<style>@font-face {{ font-family: 'Alias Face'; src: url('{uri}') format('{fmt}'); }}</style>"
        );
        let sample_text = if label == "woff2" { "AB" } else { "A" };

        // (a) Real PDF text across file, data:, and inline routes: embeds the declared font
        //     under CSS alias, extracts searchable text, and emits zero warnings.
        let real_svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='60' viewBox='0 0 120 60'>\
             {style}<text x='10' y='45' font-family='Alias Face' font-size='36'>{sample_text}</text></svg>"
        );
        for (how, _, out) in three_ways(&real_svg) {
            assert!(
                out.warnings.is_empty(),
                "{label} ({how}) real text warnings: {:?}",
                out.warnings
            );
            let fonts = embedded_fonts(&out.pdf);
            assert!(
                fonts.iter().any(|f| f.contains(expected_ps)),
                "{label} ({how}) real text did not embed {expected_ps}: {fonts:?}"
            );
            assert!(
                image_streams(&out.pdf).is_empty(),
                "{label} ({how}) real text must stay vector"
            );
            let doc = lopdf::Document::load_mem(&out.pdf).expect("valid PDF");
            let extracted = doc.extract_text(&[1]).expect("extract text");
            assert!(
                extracted.contains(sample_text),
                "{label} ({how}) extracted text missing {sample_text:?}: {extracted:?}"
            );
        }

        // (b) Outlined text (stroked): zero warnings, vector outline coordinates differ from Noto.
        let outline_svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='60' viewBox='0 0 120 60'>\
             {style}<text x='10' y='45' font-family='Alias Face' font-size='36' fill='#000000' stroke='#000000' stroke-width='0.5'>A</text></svg>"
        );
        let out_outline = render(&outline_svg, &RenderOptions::default()).expect("outline");
        assert!(
            out_outline.warnings.is_empty(),
            "{label} outline warnings: {:?}",
            out_outline.warnings
        );
        assert!(
            image_streams(&out_outline.pdf).is_empty(),
            "{label} outlined text must stay vector"
        );
        assert_ne!(
            outline_path_signature(&out_outline.pdf),
            base_outline_sig,
            "{label} outlined glyph shapes matched Noto fallback instead of {expected_ps}"
        );

        // (c) Pixel fallback (gradient fill): zero warnings, raster pixels differ from Noto.
        let pixel_svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='60' viewBox='0 0 120 60'>\
             {style}<defs><linearGradient id='g'><stop offset='0' stop-color='#112233'/><stop offset='1' stop-color='#445566'/></linearGradient></defs>\
             <text x='10' y='45' font-family='Alias Face' font-size='36' fill='url(#g)'>A</text></svg>"
        );
        let out_pixel = render(&pixel_svg, &RenderOptions::default()).expect("pixel");
        assert!(
            out_pixel.warnings.is_empty(),
            "{label} pixel fallback warnings: {:?}",
            out_pixel.warnings
        );
        let imgs = image_streams(&out_pixel.pdf);
        assert!(!imgs.is_empty(), "{label} expected pixel fallback");
        assert_ne!(
            imgs, base_pixel_imgs,
            "{label} pixel fallback matched Noto fallback instead of {expected_ps}"
        );
    }
}

// ---------------------------------------------------------------------------
// 2. Descriptors: font-weight, font-style, unicode-range, multiple src entries
// ---------------------------------------------------------------------------

#[test]
fn weight_and_style_descriptors_select_between_declared_faces() {
    let simple = format!("data:font/ttf;base64,{}", base64(SIMPLE_TTF));
    let narrow = format!("data:font/ttf;base64,{}", base64(NARROW_TTF));

    // Weight: 400 -> simple, 700 -> narrow.
    let bold_only = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='60' viewBox='0 0 120 60'>\
         <style>\
           @font-face {{ font-family: 'DualW'; src: url('{simple}'); font-weight: 400; }}\
           @font-face {{ font-family: 'DualW'; src: url('{narrow}'); font-weight: 700; }}\
         </style>\
         <text x='10' y='40' font-family='DualW' font-weight='700' font-size='28'>A</text>\
         </svg>"
    );
    for (how, _, out) in three_ways(&bold_only) {
        assert!(
            out.warnings.is_empty(),
            "weight 700 ({how}): {:?}",
            out.warnings
        );
        let fonts = embedded_fonts(&out.pdf);
        assert!(
            fonts.iter().any(|f| f.contains("TestNarrow-Regular")),
            "weight 700 ({how}) should pick narrow: {fonts:?}"
        );
        assert!(
            !fonts.iter().any(|f| f.contains("TestSimple-Regular")),
            "weight 700 ({how}) should not pick simple: {fonts:?}"
        );
    }

    let regular_only = bold_only.replace("font-weight='700'", "font-weight='400'");
    for (how, _, out) in three_ways(&regular_only) {
        assert!(
            out.warnings.is_empty(),
            "weight 400 ({how}): {:?}",
            out.warnings
        );
        let fonts = embedded_fonts(&out.pdf);
        assert!(
            fonts.iter().any(|f| f.contains("TestSimple-Regular")),
            "weight 400 ({how}) should pick simple: {fonts:?}"
        );
        assert!(
            !fonts.iter().any(|f| f.contains("TestNarrow-Regular")),
            "weight 400 ({how}) should not pick narrow: {fonts:?}"
        );
    }

    // Style: normal -> simple, italic -> narrow.
    let italic_only = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='60' viewBox='0 0 120 60'>\
         <style>\
           @font-face {{ font-family: 'DualS'; src: url('{simple}'); font-style: normal; }}\
           @font-face {{ font-family: 'DualS'; src: url('{narrow}'); font-style: italic; }}\
         </style>\
         <text x='10' y='40' font-family='DualS' font-style='italic' font-size='28'>A</text>\
         </svg>"
    );
    for (how, _, out) in three_ways(&italic_only) {
        assert!(
            out.warnings.is_empty(),
            "italic ({how}): {:?}",
            out.warnings
        );
        let fonts = embedded_fonts(&out.pdf);
        assert!(
            fonts.iter().any(|f| f.contains("TestNarrow-Regular")),
            "italic ({how}) should pick narrow: {fonts:?}"
        );
        assert!(
            !fonts.iter().any(|f| f.contains("TestSimple-Regular")),
            "italic ({how}) should not pick simple: {fonts:?}"
        );
    }

    // Two declared weights of the same family (regular 400 + bold 700) in one SVG both resolve
    // cleanly and extract both labels.
    let noto_reg = format!("data:font/ttf;base64,{}", base64(NOTO_SANS_REGULAR_TTF));
    let noto_bold = format!("data:font/ttf;base64,{}", base64(NOTO_SANS_BOLD_TTF));
    let two_weights = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='220' height='70' viewBox='0 0 220 70'>\
         <style>\
           @font-face {{ font-family: 'ReportFace'; font-weight: 400; src: url('{noto_reg}'); }}\
           @font-face {{ font-family: 'ReportFace'; font-weight: 700; src: url('{noto_bold}'); }}\
         </style>\
         <text x='10' y='28' font-family='ReportFace' font-weight='400' font-size='16'>Regular</text>\
         <text x='10' y='54' font-family='ReportFace' font-weight='700' font-size='16'>Bold</text>\
         </svg>"
    );
    let out = render(&two_weights, &RenderOptions::default()).expect("two weights");
    assert!(out.warnings.is_empty(), "two weights: {:?}", out.warnings);
    let fonts = embedded_fonts(&out.pdf);
    assert!(
        fonts.iter().any(|f| f.contains("NotoSans-Regular"))
            && fonts.iter().any(|f| f.contains("NotoSans-Bold")),
        "two weights should embed both NotoSans-Regular and NotoSans-Bold: {fonts:?}"
    );
    let doc = lopdf::Document::load_mem(&out.pdf).expect("valid PDF");
    let extracted = doc.extract_text(&[1]).expect("extract text");
    assert!(
        extracted.contains("Regular") && extracted.contains("Bold"),
        "two weights extracted text: {extracted:?}"
    );
}

#[test]
fn unicode_range_and_multiple_src_entries_behave_as_in_host() {
    let simple = format!("data:font/ttf;base64,{}", base64(SIMPLE_TTF));
    let narrow = format!("data:font/ttf;base64,{}", base64(NARROW_TTF));

    // unicode-range: U+41 ('A') -> simple, U+42 ('B') -> narrow.
    let split = |label: &str| {
        format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='60' viewBox='0 0 120 60'>\
             <style>\
               @font-face {{ font-family: 'Split'; src: url('{simple}'); unicode-range: U+41; }}\
               @font-face {{ font-family: 'Split'; src: url('{narrow}'); unicode-range: U+42; }}\
             </style>\
             <text x='10' y='40' font-family='Split' font-size='28'>{label}</text>\
             </svg>"
        )
    };
    for (how, _, out) in three_ways(&split("A")) {
        assert!(
            out.warnings.is_empty(),
            "range A ({how}): {:?}",
            out.warnings
        );
        let fonts = embedded_fonts(&out.pdf);
        assert!(
            fonts.iter().any(|f| f.contains("TestSimple-Regular")),
            "range A ({how}) should embed simple: {fonts:?}"
        );
        assert!(
            !fonts.iter().any(|f| f.contains("TestNarrow-Regular")),
            "range A ({how}) should not embed narrow: {fonts:?}"
        );
    }
    for (how, _, out) in three_ways(&split("B")) {
        assert!(
            out.warnings.is_empty(),
            "range B ({how}): {:?}",
            out.warnings
        );
        let fonts = embedded_fonts(&out.pdf);
        assert!(
            fonts.iter().any(|f| f.contains("TestNarrow-Regular")),
            "range B ({how}) should embed narrow: {fonts:?}"
        );
        assert!(
            !fonts.iter().any(|f| f.contains("TestSimple-Regular")),
            "range B ({how}) should not embed simple: {fonts:?}"
        );
    }
    for (how, _, out) in three_ways(&split("AB")) {
        assert!(
            out.warnings.is_empty(),
            "range AB ({how}): {:?}",
            out.warnings
        );
        let fonts = embedded_fonts(&out.pdf);
        assert!(
            fonts.iter().any(|f| f.contains("TestSimple-Regular"))
                && fonts.iter().any(|f| f.contains("TestNarrow-Regular")),
            "range AB ({how}) should embed both simple and narrow: {fonts:?}"
        );
        assert!(
            !fonts.iter().any(|f| f.contains("Noto")),
            "range AB ({how}) must not fall back to Noto: {fonts:?}"
        );
    }

    // Multiple `src` entries in order:
    let src_cases = [
        (
            "unsupported-format-then-valid",
            format!(
                "url('data:font/eot;base64,AAAA') format('embedded-opentype'), url('{narrow}') format('truetype')"
            ),
            "TestNarrow-Regular",
        ),
        (
            "corrupt-then-valid",
            format!("url('data:font/ttf;base64,AAAA'), url('{narrow}')"),
            "TestNarrow-Regular",
        ),
        (
            "local-then-valid",
            format!("local('Nonexistent'), url('{narrow}')"),
            "TestNarrow-Regular",
        ),
        (
            "first-valid-wins",
            format!("url('{narrow}'), url('{simple}')"),
            "TestNarrow-Regular",
        ),
    ];
    for (case, src, expected) in src_cases {
        let doc = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='60' viewBox='0 0 120 60'>\
             <style>@font-face {{ font-family: 'Multi'; src: {src}; }}</style>\
             <text x='10' y='40' font-family='Multi' font-size='28'>A</text>\
             </svg>"
        );
        for (how, _, out) in three_ways(&doc) {
            assert!(
                out.warnings.is_empty(),
                "{case} ({how}) warnings: {:?}",
                out.warnings
            );
            let fonts = embedded_fonts(&out.pdf);
            assert!(
                fonts.iter().any(|f| f.contains(expected)),
                "{case} ({how}) expected {expected}: {fonts:?}"
            );
            if case == "first-valid-wins" {
                assert!(
                    !fonts.iter().any(|f| f.contains("TestSimple-Regular")),
                    "{case} ({how}) second entry must not override first: {fonts:?}"
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 4. Ignored cases: file url(), remote url(), local(), unsupported format, corrupt data
// ---------------------------------------------------------------------------

#[test]
fn ignored_font_sources_fall_back_warn_once_and_never_fetch() {
    // Real loopback TCP listener to prove zero network access even when 127.0.0.1 + HTTP are allowed.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let hits = Arc::new(AtomicUsize::new(0));
    let stop_bg = stop.clone();
    let hits_bg = hits.clone();
    let server = thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    hits_bg.fetch_add(1, Ordering::SeqCst);
                    let mut buf = [0u8; 64];
                    let _ = stream.read(&mut buf);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let mut options = RenderOptions::default();
    options
        .assets
        .files
        .insert("narrow.ttf".into(), NARROW_TTF.to_vec());
    let mut remote = Remote::allowing(["127.0.0.1"]);
    remote.allow_http = true;
    options.assets.remote = Some(remote);

    let png_1x1 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYPgPAAEDAQAIicLsAAAAAElFTkSuQmCC";
    let remote_url = format!("http://127.0.0.1:{port}/leak.ttf");
    let cases = [
        ("file-url", "url('narrow.ttf')".to_owned()),
        ("remote-url", format!("url('{remote_url}')")),
        ("local", "local('Noto Sans Bold')".to_owned()),
        (
            "unsupported-format-hint",
            format!(
                "url('data:font/ttf;base64,{}') format('svg')",
                base64(SIMPLE_TTF)
            ),
        ),
        (
            "unsupported-data-format",
            format!("url('data:image/png;base64,{png_1x1}')"),
        ),
        (
            "corrupt-data",
            "url('data:font/ttf;base64,AAAA')".to_owned(),
        ),
    ];

    for (label, src) in cases {
        // Put the same ignored rule twice to prove deduplication to one warning per SVG.
        let doc = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='60' viewBox='0 0 120 60'>\
             {SAFE}\
             <style>\
               @font-face {{ font-family: 'IgnoredFace'; src: {src}; }}\
               @font-face {{ font-family: 'IgnoredFace2'; src: {src}; }}\
             </style>\
             <text x='15' y='40' font-family='IgnoredFace' font-size='20'>A</text>\
             </svg>"
        );
        for (how, name, out) in three_ways_with(&doc, &options) {
            let ff_warnings: Vec<&String> = out
                .warnings
                .iter()
                .filter(|w| w.contains("`@font-face` rule in an SVG was ignored"))
                .collect();
            assert_eq!(
                ff_warnings.len(),
                1,
                "{label} ({how}): expected 1 FontFaceIgnored warning in {:?}",
                out.warnings
            );
            assert!(
                ff_warnings[0].contains(&name),
                "{label} ({how}): warning {:?} does not name {name}",
                ff_warnings[0]
            );
            let fonts = embedded_fonts(&out.pdf);
            assert!(
                !fonts
                    .iter()
                    .any(|f| f.contains("TestNarrow") || f.contains("TestSimple")),
                "{label} ({how}): ignored font must not be embedded: {fonts:?}"
            );
            assert!(
                fonts.iter().any(|f| f.contains("Noto")),
                "{label} ({how}): expected fallback Noto font: {fonts:?}"
            );
            let drawn = colors(&out.pdf);
            assert!(
                near(&drawn, SAFE_COLOR),
                "{label} ({how}): safe rect not drawn"
            );
            assert!(
                near(&drawn, MARK_COLOR),
                "{label} ({how}): page marker not drawn"
            );
        }
    }

    stop.store(true, Ordering::Relaxed);
    let _ = server.join();
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "SVG @font-face attempted a network connection"
    );
}

// ---------------------------------------------------------------------------
// 4. Isolation and host @font-face inheritance for inline <svg>
// ---------------------------------------------------------------------------

#[test]
fn svg_file_fonts_are_isolated_and_host_fonts_apply_to_inline_svg() {
    let simple = format!("data:font/ttf;base64,{}", base64(SIMPLE_TTF));

    // (a) A font declared in SVG file 1 does not leak to host HTML or to SVG file 2.
    let svg1 = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='60' height='30' viewBox='0 0 60 30'>\
         <style>@font-face {{ font-family: 'PrivateFace'; src: url('{simple}'); }}</style>\
         <rect width='10' height='10' fill='#1F4E9C'/>\
         </svg>"
    );
    let svg2 = "<svg xmlns='http://www.w3.org/2000/svg' width='60' height='30' viewBox='0 0 60 30'>\
         <text x='5' y='20' font-family='PrivateFace' font-size='20'>A</text>\
         </svg>";
    let mut opts = RenderOptions::default();
    opts.assets
        .files
        .insert("one.svg".into(), svg1.into_bytes());
    opts.assets
        .files
        .insert("two.svg".into(), svg2.as_bytes().to_vec());
    let out = render(
        "<img src='one.svg'><img src='two.svg'><p style='font-family: PrivateFace'>A</p>",
        &opts,
    )
    .expect("renders");
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    let fonts = embedded_fonts(&out.pdf);
    assert!(
        !fonts.iter().any(|f| f.contains("TestSimple-Regular")),
        "SVG file 1 font leaked to host or SVG file 2: {fonts:?}"
    );

    // (b) Host @font-face (asset file and data: URI) reaches inline <svg>
    //     and does NOT leak into a standalone SVG file.
    let mut host_opts = RenderOptions::default();
    host_opts
        .assets
        .files
        .insert("host-narrow.ttf".into(), NARROW_TTF.to_vec());
    let file_svg = "<svg xmlns='http://www.w3.org/2000/svg' width='80' height='40' viewBox='0 0 80 40'>\
        <text x='5' y='30' font-family='HostAsset, HostData' font-size='24'>A</text></svg>";
    host_opts
        .assets
        .files
        .insert("standalone.svg".into(), file_svg.as_bytes().to_vec());

    let host_css = format!(
        "<style>\
           @font-face {{ font-family: 'HostAsset'; src: url('host-narrow.ttf'); }}\
           @font-face {{ font-family: 'HostData'; src: url('{simple}'); }}\
         </style>"
    );
    // Inline <svg> uses HostAsset and HostData cleanly.
    let inline_html = format!(
        "{host_css}\
         <svg width='120' height='50' viewBox='0 0 120 50'>\
           <text x='5' y='25' font-family='HostAsset' font-size='20'>A</text>\
           <text x='45' y='25' font-family='HostData' font-size='20'>A</text>\
         </svg>"
    );
    let inline_out = render(&inline_html, &host_opts).expect("inline host fonts render");
    assert!(inline_out.warnings.is_empty(), "{:?}", inline_out.warnings);
    let inline_fonts = embedded_fonts(&inline_out.pdf);
    assert!(
        inline_fonts
            .iter()
            .any(|f| f.contains("TestNarrow-Regular"))
            && inline_fonts
                .iter()
                .any(|f| f.contains("TestSimple-Regular")),
        "host @font-face did not reach inline <svg>: {inline_fonts:?}"
    );

    // Standalone SVG file must NOT receive host @font-face rules.
    let file_html = format!("{host_css}<img src='standalone.svg'>");
    let file_out = render(&file_html, &host_opts).expect("file isolation renders");
    assert!(file_out.warnings.is_empty(), "{:?}", file_out.warnings);
    let file_fonts = embedded_fonts(&file_out.pdf);
    assert!(
        !file_fonts
            .iter()
            .any(|f| f.contains("TestNarrow") || f.contains("TestSimple")),
        "host @font-face leaked into standalone SVG file: {file_fonts:?}"
    );

    // Inline <svg> pixel fallback also sees host @font-face.
    let inline_grad = format!(
        "{host_css}\
         <svg width='120' height='50' viewBox='0 0 120 50'>\
           <defs><linearGradient id='g'><stop offset='0' stop-color='#000'/><stop offset='1' stop-color='#333'/></linearGradient></defs>\
           <text x='5' y='35' font-family='HostData' font-size='32' fill='url(#g)'>A</text>\
         </svg>"
    );
    let inline_grad_base = "<svg width='120' height='50' viewBox='0 0 120 50'>\
           <defs><linearGradient id='g'><stop offset='0' stop-color='#000'/><stop offset='1' stop-color='#333'/></linearGradient></defs>\
           <text x='5' y='35' font-family='HostData' font-size='32' fill='url(#g)'>A</text>\
         </svg>";
    let out_with = render(&inline_grad, &host_opts).expect("inline grad");
    let out_without =
        render(inline_grad_base, &RenderOptions::default()).expect("inline grad base");
    assert!(out_with.warnings.is_empty(), "{:?}", out_with.warnings);
    assert_ne!(
        image_streams(&out_with.pdf),
        image_streams(&out_without.pdf),
        "host @font-face did not reach inline <svg> pixel fallback"
    );

    // Host @font-face on inline <svg> also works for outlined text.
    let inline_outline = format!(
        "{host_css}\
         <svg width='120' height='50' viewBox='0 0 120 50'>\
           <text x='5' y='35' font-family='HostData' font-size='32' stroke='#000'>A</text>\
         </svg>"
    );
    let inline_outline_base = "<svg width='120' height='50' viewBox='0 0 120 50'>\
           <text x='5' y='35' font-family='HostData' font-size='32' stroke='#000'>A</text>\
         </svg>";
    let out_with = render(&inline_outline, &host_opts).expect("inline outline");
    let out_without = render(inline_outline_base, &RenderOptions::default()).expect("base");
    assert!(out_with.warnings.is_empty(), "{:?}", out_with.warnings);
    assert_ne!(
        vector_streams(&out_with.pdf),
        vector_streams(&out_without.pdf),
        "host @font-face did not reach inline <svg> outlined text"
    );
}

// ---------------------------------------------------------------------------
// 5. System fonts are never loaded
// ---------------------------------------------------------------------------

#[test]
fn system_font_families_resolve_only_to_bundled_fonts() {
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='80' viewBox='0 0 200 80'>\
        <text x='5' y='25' font-family='Arial, Helvetica, Times New Roman, DejaVu Sans, Liberation Sans, SF Pro' font-size='18'>Hello</text>\
        <text x='5' y='55' font-family='Courier New, Menlo, Consolas' font-size='18' stroke='#000'>World</text>\
        </svg>";
    for (how, _, out) in three_ways(svg) {
        assert!(
            out.warnings.is_empty(),
            "system ({how}): {:?}",
            out.warnings
        );
        let fonts = embedded_fonts(&out.pdf);
        assert!(!fonts.is_empty(), "system ({how}): expected bundled font");
        assert!(
            fonts.iter().all(|f| f.contains("Noto")),
            "system ({how}): non-bundled font embedded: {fonts:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// 6. Bounds: oversized, expanding compressed, truncated, malformed TTC
// ---------------------------------------------------------------------------

#[test]
fn compressed_font_bombs_truncated_fonts_and_malformed_ttc_are_bounded() {
    // Positive control: a valid data: font renders cleanly with zero warnings.
    let valid_uri = format!("data:font/ttf;base64,{}", base64(SIMPLE_TTF));
    let valid_doc = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='80' height='40' viewBox='0 0 80 40'>\
         {SAFE}\
         <style>@font-face {{ font-family: 'ValidOk'; src: url('{valid_uri}'); }}</style>\
         <text x='15' y='25' font-family='ValidOk' font-size='18'>A</text>\
         </svg>"
    );
    let ok = render(&valid_doc, &RenderOptions::default()).expect("valid control renders");
    assert!(ok.warnings.is_empty(), "valid control: {:?}", ok.warnings);
    assert!(
        embedded_fonts(&ok.pdf)
            .iter()
            .any(|f| f.contains("TestSimple-Regular")),
        "valid control should embed TestSimple-Regular"
    );

    // Encoded data: font exceeding a tight `max_svg_bytes` cap warns and leaves host content intact.
    let padding = "A".repeat(512);
    let oversized_doc = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='80' height='40' viewBox='0 0 80 40'>\
         <style>@font-face {{ font-family: 'Huge'; src: url('data:font/ttf;base64,{padding}'); }}</style>\
         <text x='5' y='25' font-family='Huge'>A</text>\
         </svg>"
    );
    let mut tight = RenderOptions::default();
    tight.limits.max_svg_bytes = 256;
    for (how, _, out) in three_ways_with(&oversized_doc, &tight) {
        assert!(
            out.warnings.iter().any(|w| w.contains("max_svg_bytes")),
            "oversized ({how}): expected max_svg_bytes warning in {:?}",
            out.warnings
        );
        assert!(
            near(&colors(&out.pdf), MARK_COLOR),
            "oversized ({how}): rest of page must still render"
        );
    }

    // Representative hostile containers, truncated payloads, oversized table counts, and TTCs.
    let bombs: Vec<(&str, Vec<u8>)> = vec![
        (
            "woff1-32mib-orig",
            woff1_claiming_orig_length(32 * 1024 * 1024),
        ),
        ("woff2-24mib", woff2_claiming_24_mib()),
        ("truncated-ttf-header", SIMPLE_TTF[..20].to_vec()),
        (
            "truncated-woff2",
            SIMPLE_WOFF2[..SIMPLE_WOFF2.len() / 2].to_vec(),
        ),
        ("malicious-ttc-64-faces", malicious_ttc(64)),
        ("woff1-4096-tables", woff1_many_tables(4096)),
    ];

    let mut opts = RenderOptions::default();
    opts.limits.timeout = Some(Duration::from_secs(5));

    for (label, bytes) in bombs {
        let uri = format!("data:font/octet-stream;base64,{}", base64(&bytes));
        let doc = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='80' height='40' viewBox='0 0 80 40'>\
             {SAFE}\
             <style>@font-face {{ font-family: 'Hostile'; src: url('{uri}'); }}</style>\
             <text x='15' y='25' font-family='Hostile' font-size='18'>A</text>\
             </svg>"
        );
        for (how, name, out) in three_ways_with(&doc, &opts) {
            let ff: Vec<&String> = out
                .warnings
                .iter()
                .filter(|w| w.contains("`@font-face` rule in an SVG was ignored"))
                .collect();
            assert_eq!(
                ff.len(),
                1,
                "{label} ({how}): expected 1 FontFaceIgnored warning in {:?}",
                out.warnings
            );
            assert!(
                ff[0].contains(&name),
                "{label} ({how}): {:?} does not name {name}",
                ff[0]
            );
            let drawn = colors(&out.pdf);
            assert!(
                near(&drawn, SAFE_COLOR),
                "{label} ({how}): safe rect not drawn"
            );
            assert!(
                near(&drawn, MARK_COLOR),
                "{label} ({how}): page marker not drawn"
            );
            let fonts = embedded_fonts(&out.pdf);
            assert!(
                fonts.iter().any(|f| f.contains("Noto")),
                "{label} ({how}): expected fallback Noto font: {fonts:?}"
            );
        }
    }
}

/// `ttf` rebuilt with zero-filled four-byte tables `zz00`, `zz01`, … appended until its table
/// directory holds `total` records. The new tags sort after every real one, so the directory
/// stays in tag order.
fn ttf_with_table_count(ttf: &[u8], total: usize) -> Vec<u8> {
    let be16 = |at: usize| usize::from(u16::from_be_bytes([ttf[at], ttf[at + 1]]));
    let be32 = |at: usize| u32::from_be_bytes(ttf[at..at + 4].try_into().unwrap()) as usize;
    let real = be16(4);
    assert!(total >= real);
    let mut tables: Vec<([u8; 4], Vec<u8>)> = (0..real)
        .map(|i| {
            let entry = 12 + i * 16;
            let tag: [u8; 4] = ttf[entry..entry + 4].try_into().unwrap();
            let (offset, length) = (be32(entry + 8), be32(entry + 12));
            (tag, ttf[offset..offset + length].to_vec())
        })
        .collect();
    assert!(tables.iter().all(|(tag, _)| tag < b"zz00"));
    for i in 0..total - real {
        let tag = format!("zz{i:02x}");
        tables.push((tag.as_bytes().try_into().unwrap(), vec![0; 4]));
    }
    let num = u16::try_from(total).expect("table count fits u16");
    let selector = 15 - num.leading_zeros() as u16;
    let range = 16u16 << selector;
    let mut out = ttf[..4].to_vec();
    for field in [num, range, selector, num * 16 - range] {
        out.extend_from_slice(&field.to_be_bytes());
    }
    let mut offset = 12 + total * 16;
    let mut data = Vec::new();
    for (tag, bytes) in &tables {
        let checksum = bytes
            .chunks(4)
            .map(|c| {
                let mut word = [0u8; 4];
                word[..c.len()].copy_from_slice(c);
                u32::from_be_bytes(word)
            })
            .fold(0u32, u32::wrapping_add);
        out.extend_from_slice(tag);
        out.extend_from_slice(&checksum.to_be_bytes());
        out.extend_from_slice(&(offset as u32).to_be_bytes());
        out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
        let padded = bytes.len().next_multiple_of(4);
        data.extend_from_slice(bytes);
        data.resize(data.len() + padded - bytes.len(), 0);
        offset += padded;
    }
    out.extend_from_slice(&data);
    out
}

/// A `ttcf` collection of `faces` faces that all share the one table directory of `ttf`.
fn ttc_with_faces(ttf: &[u8], faces: u32) -> Vec<u8> {
    let header_len = 12 + 4 * faces as usize;
    let mut out = b"ttcf".to_vec();
    out.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    out.extend_from_slice(&faces.to_be_bytes());
    for _ in 0..faces {
        out.extend_from_slice(&(header_len as u32).to_be_bytes());
    }
    out.extend_from_slice(ttf);
    let num_tables = usize::from(u16::from_be_bytes([ttf[4], ttf[5]]));
    for i in 0..num_tables {
        let at = header_len + 12 + i * 16 + 8;
        let shifted = u32::from_be_bytes(out[at..at + 4].try_into().unwrap()) + header_len as u32;
        out[at..at + 4].copy_from_slice(&shifted.to_be_bytes());
    }
    out
}

#[test]
fn font_admission_bounds_accept_at_and_refuse_past_their_numbers() {
    let face = |src: &str| {
        format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='80' height='40' viewBox='0 0 80 40'>\
             {SAFE}<style>@font-face {{ font-family: 'Declared Face'; src: {src}; }}</style>\
             <text x='15' y='25' font-family='Declared Face' font-size='18'>A</text></svg>"
        )
    };
    let uri = |bytes: &[u8]| format!("url('data:font/ttf;base64,{}')", base64(bytes));
    // A `data:` source that is tried and cannot be read, counting towards the 64 sources.
    let unreadable = "url('data:font/ttf;base64,AAAA')";
    let sources = |unreadable_before: usize| {
        let mut list = vec![unreadable; unreadable_before];
        let good = uri(SIMPLE_TTF);
        list.push(&good);
        list.join(", ")
    };
    let real_tables = usize::from(u16::from_be_bytes([SIMPLE_TTF[4], SIMPLE_TTF[5]]));
    assert!(real_tables < 256);

    // `(label, svg, accepted)`
    let cases = [
        ("small-ttf", face(&uri(SIMPLE_TTF)), true),
        ("64th-source", face(&sources(63)), true),
        ("65th-source", face(&sources(64)), false),
        (
            "256-tables",
            face(&uri(&ttf_with_table_count(SIMPLE_TTF, 256))),
            true,
        ),
        (
            "257-tables",
            face(&uri(&ttf_with_table_count(SIMPLE_TTF, 257))),
            false,
        ),
        (
            "1-face-collection",
            face(&uri(&ttc_with_faces(SIMPLE_TTF, 1))),
            true,
        ),
        (
            "32-face-collection",
            face(&uri(&ttc_with_faces(SIMPLE_TTF, 32))),
            true,
        ),
        (
            "33-face-collection",
            face(&uri(&ttc_with_faces(SIMPLE_TTF, 33))),
            false,
        ),
    ];
    for (label, svg, accepted) in cases {
        let out = render(&format!("{svg}{MARK}"), &RenderOptions::default()).expect("renders");
        let fonts = embedded_fonts(&out.pdf);
        let drawn = colors(&out.pdf);
        assert!(near(&drawn, SAFE_COLOR), "{label}: safe rect not drawn");
        assert!(near(&drawn, MARK_COLOR), "{label}: page marker not drawn");
        if accepted {
            assert!(out.warnings.is_empty(), "{label}: {:?}", out.warnings);
            assert!(
                fonts.iter().any(|f| f.contains("TestSimple-Regular")),
                "{label}: expected the declared face, got {fonts:?}"
            );
        } else {
            assert_eq!(
                out.warnings
                    .iter()
                    .filter(|w| w.contains("`@font-face` rule in an SVG was ignored"))
                    .count(),
                1,
                "{label}: expected one ignored-rule warning in {:?}",
                out.warnings
            );
            assert!(
                !fonts.iter().any(|f| f.contains("TestSimple")),
                "{label}: the font past the bound must not be used: {fonts:?}"
            );
            assert!(
                fonts.iter().any(|f| f.contains("Noto")),
                "{label}: expected the bundled fallback, got {fonts:?}"
            );
        }
    }
}

/// Crafts a WOFF1 container declaring `num_tables` zero-length tables (e.g. 4096, which
/// overflows `u16` in `wuff::write_table_directory_header` if not capped up front).
fn woff1_many_tables(num_tables: u16) -> Vec<u8> {
    let dir_end = 44u32 + u32::from(num_tables) * 20;
    let total_sfnt = 12u32 + u32::from(num_tables) * 16;
    let mut out = Vec::with_capacity(dir_end as usize);
    out.extend_from_slice(b"wOFF");
    out.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    out.extend_from_slice(&dir_end.to_be_bytes());
    out.extend_from_slice(&num_tables.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&total_sfnt.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&[0u8; 20]);
    for i in 0..num_tables {
        out.extend_from_slice(&[b'x', b'0', ((i >> 8) as u8) | 0x40, (i as u8) | 0x40]);
        out.extend_from_slice(&dir_end.to_be_bytes());
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(&0u32.to_be_bytes());
    }
    out
}

#[test]
fn nested_image_svg_honours_own_data_font_and_blocks_outer_leak() {
    let simple = format!("data:font/ttf;base64,{}", base64(SIMPLE_TTF));
    let narrow = format!("data:font/ttf;base64,{}", base64(NARROW_TTF));

    // (a) Nested `<image href="data:image/svg+xml,...">` declares its own data: @font-face.
    let inner_own = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='80' height='40' viewBox='0 0 80 40'>\
         <style>@font-face {{ font-family: 'InnerFace'; src: url('{narrow}'); }}</style>\
         <text x='5' y='30' font-family='InnerFace' font-size='24'>A</text>\
         </svg>"
    );
    let inner_own_uri = format!("data:image/svg+xml;base64,{}", base64(inner_own.as_bytes()));
    let outer_hosting_inner = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='50' viewBox='0 0 100 50'>\
         <image href='{inner_own_uri}' width='80' height='40'/>\
         </svg>"
    );
    for (how, _, out) in three_ways(&outer_hosting_inner) {
        assert!(
            out.warnings.is_empty(),
            "nested own font ({how}) warnings: {:?}",
            out.warnings
        );
        let fonts = embedded_fonts(&out.pdf);
        assert!(
            fonts.iter().any(|f| f.contains("TestNarrow-Regular")),
            "nested <image> SVG own @font-face was not honoured ({how}): {fonts:?}"
        );
    }

    // (b) Outer SVG's @font-face and host @font-face MUST NOT leak into nested `<image>` SVG.
    let inner_no_font = "<svg xmlns='http://www.w3.org/2000/svg' width='80' height='40' viewBox='0 0 80 40'>\
        <text x='5' y='30' font-family='OuterOnly, HostOnly' font-size='24'>A</text>\
        </svg>";
    let inner_no_font_uri = format!(
        "data:image/svg+xml;base64,{}",
        base64(inner_no_font.as_bytes())
    );
    let outer_with_font = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='50' viewBox='0 0 100 50'>\
         <style>@font-face {{ font-family: 'OuterOnly'; src: url('{simple}'); }}</style>\
         <image href='{inner_no_font_uri}' width='80' height='40'/>\
         </svg>"
    );
    let html_with_host = format!(
        "<style>@font-face {{ font-family: 'HostOnly'; src: url('{narrow}'); }}</style>\
         {outer_with_font}"
    );
    let out = render(&html_with_host, &RenderOptions::default()).expect("renders");
    assert!(
        out.warnings.is_empty(),
        "nested isolation: {:?}",
        out.warnings
    );
    let fonts = embedded_fonts(&out.pdf);
    assert!(
        !fonts
            .iter()
            .any(|f| f.contains("TestSimple-Regular") || f.contains("TestNarrow-Regular")),
        "outer or host @font-face leaked into nested <image> SVG: {fonts:?}"
    );
}

#[test]
fn conditional_media_and_supports_font_face_warns_without_silent_loss() {
    let simple = format!("data:font/ttf;base64,{}", base64(SIMPLE_TTF));

    // Unevaluable @media (size feature) and @supports (unknown function) must NOT silently drop
    // @font-face: each warns FontFaceIgnored.
    let warn_cases = [
        (
            "media-min-width",
            format!(
                "@media (min-width: 1px) {{ @font-face {{ font-family: 'Cond'; src: url('{simple}'); }} }}"
            ),
        ),
        (
            "supports-unknown",
            format!(
                "@supports (unknown-fn(1)) {{ @font-face {{ font-family: 'Cond'; src: url('{simple}'); }} }}"
            ),
        ),
    ];
    for (label, css) in warn_cases {
        let doc = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='40' viewBox='0 0 100 40'>\
             <style>{css}</style>\
             <text x='5' y='28' font-family='Cond' font-size='20'>A</text>\
             </svg>"
        );
        for (how, _, out) in three_ways(&doc) {
            assert!(
                out.warnings
                    .iter()
                    .any(|w| w.contains("`@font-face` rule in an SVG was ignored")),
                "{label} ({how}): expected FontFaceIgnored warning, got {:?}",
                out.warnings
            );
            let fonts = embedded_fonts(&out.pdf);
            assert!(
                !fonts.iter().any(|f| f.contains("TestSimple-Regular")),
                "{label} ({how}) must not load conditional font: {fonts:?}"
            );
        }
    }

    // Print-excluded @media screen and false evaluable @supports stay silent and unloaded.
    let silent_cases = [
        (
            "media-screen",
            format!(
                "@media screen {{ @font-face {{ font-family: 'Excluded'; src: url('{simple}'); }} }}"
            ),
        ),
        (
            "supports-false",
            format!(
                "@supports (not-a-prop: bogus) {{ @font-face {{ font-family: 'Excluded'; src: url('{simple}'); }} }}"
            ),
        ),
    ];
    for (label, css) in silent_cases {
        let doc = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='40' viewBox='0 0 100 40'>\
             <style>{css}</style>\
             <text x='5' y='28' font-family='Excluded' font-size='20'>A</text>\
             </svg>"
        );
        for (how, _, out) in three_ways(&doc) {
            assert!(
                out.warnings.is_empty(),
                "{label} ({how}) should not warn: {:?}",
                out.warnings
            );
            let fonts = embedded_fonts(&out.pdf);
            assert!(
                !fonts.iter().any(|f| f.contains("TestSimple-Regular")),
                "{label} ({how}) must not load excluded font: {fonts:?}"
            );
        }
    }
}

#[test]
fn stretch_uri_spelling_unicode_space_and_viewboxless() {
    let simple_b64 = base64(SIMPLE_TTF);
    let narrow_b64 = base64(NARROW_TTF);

    // (a) font-stretch / font-width selection.
    let stretch_svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='50' viewBox='0 0 120 50'>\
         <style>\
           @font-face {{ font-family: 'WidthFam'; src: url('data:font/ttf;base64,{simple_b64}'); font-stretch: normal; }}\
           @font-face {{ font-family: 'WidthFam'; src: url('data:font/ttf;base64,{narrow_b64}'); font-stretch: condensed; }}\
         </style>\
         <text x='5' y='35' font-family='WidthFam' font-stretch='condensed' font-size='24'>A</text>\
         </svg>"
    );
    for (how, _, out) in three_ways(&stretch_svg) {
        assert!(
            out.warnings.is_empty(),
            "stretch ({how}): {:?}",
            out.warnings
        );
        let fonts = embedded_fonts(&out.pdf);
        assert!(
            fonts.iter().any(|f| f.contains("TestNarrow-Regular"))
                && !fonts.iter().any(|f| f.contains("TestSimple-Regular")),
            "stretch condensed ({how}) should pick narrow: {fonts:?}"
        );
    }

    // (b) Percent-encoded (non-base64) and uppercase DATA:font/ttf;BASE64,... URIs.
    let pct: String = SIMPLE_TTF.iter().map(|b| format!("%{b:02X}")).collect();
    for (label, uri) in [
        ("percent-encoded", format!("data:font/ttf,{pct}")),
        (
            "uppercase-data",
            format!("DATA:font/ttf;BASE64,{simple_b64}"),
        ),
    ] {
        let svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='40' viewBox='0 0 100 40'>\
             <style>@font-face {{ font-family: 'Enc'; src: url('{uri}'); }}</style>\
             <text x='5' y='30' font-family='Enc' font-size='24'>A</text>\
             </svg>"
        );
        let out = render(&svg, &RenderOptions::default()).expect("renders");
        assert!(out.warnings.is_empty(), "{label}: {:?}", out.warnings);
        let fonts = embedded_fonts(&out.pdf);
        assert!(
            fonts.iter().any(|f| f.contains("TestSimple-Regular")),
            "{label} did not embed TestSimple-Regular: {fonts:?}"
        );
    }

    // (c) Space inside a unicode-range split span ("A B") falls back to Noto for the space
    //     rather than emitting .notdef in a subsetted face that does not cover U+0020.
    let space_split = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='140' height='50' viewBox='0 0 140 50'>\
         <style>\
           @font-face {{ font-family: 'SplitSp'; src: url('data:font/ttf;base64,{simple_b64}'); unicode-range: U+41; }}\
           @font-face {{ font-family: 'SplitSp'; src: url('data:font/ttf;base64,{narrow_b64}'); unicode-range: U+42; }}\
         </style>\
         <text x='5' y='35' font-family='SplitSp' font-size='24'>A B</text>\
         </svg>"
    );
    let out = render(&space_split, &RenderOptions::default()).expect("renders");
    assert!(out.warnings.is_empty(), "space split: {:?}", out.warnings);
    let fonts = embedded_fonts(&out.pdf);
    assert!(
        fonts.iter().any(|f| f.contains("TestSimple-Regular"))
            && fonts.iter().any(|f| f.contains("TestNarrow-Regular"))
            && fonts.iter().any(|f| f.contains("Noto")),
        "space split should embed simple, narrow, and Noto for space: {fonts:?}"
    );

    // (d) ViewBox-less inline <svg> honours both host @font-face and its own data: @font-face.
    let viewboxless = format!(
        "<style>@font-face {{ font-family: 'HostVB'; src: url('data:font/ttf;base64,{simple_b64}'); }}</style>\
         <svg width='160' height='60'>\
           <style>@font-face {{ font-family: 'LocalVB'; src: url('data:font/ttf;base64,{narrow_b64}'); }}</style>\
           <text x='5' y='25' font-family='HostVB' font-size='20'>A</text>\
           <text x='5' y='50' font-family='LocalVB' font-size='20'>A</text>\
         </svg>"
    );
    let out = render(&viewboxless, &RenderOptions::default()).expect("viewboxless renders");
    assert!(out.warnings.is_empty(), "viewboxless: {:?}", out.warnings);
    let fonts = embedded_fonts(&out.pdf);
    assert!(
        fonts.iter().any(|f| f.contains("TestSimple-Regular"))
            && fonts.iter().any(|f| f.contains("TestNarrow-Regular")),
        "viewboxless inline <svg> missed host or local @font-face: {fonts:?}"
    );
}

/// Finds a table's `(directory_entry_offset, table_data_offset)` inside `ttf`.
fn find_sfnt_table(ttf: &[u8], tag: &[u8; 4]) -> (usize, usize) {
    let num_tables = u16::from_be_bytes([ttf[4], ttf[5]]) as usize;
    for i in 0..num_tables {
        let entry = 12 + i * 16;
        if &ttf[entry..entry + 4] == tag {
            let offset = u32::from_be_bytes([
                ttf[entry + 8],
                ttf[entry + 9],
                ttf[entry + 10],
                ttf[entry + 11],
            ]) as usize;
            return (entry, offset);
        }
    }
    panic!("table {:?} not found", std::str::from_utf8(tag));
}

fn ttf_bad_index_to_loc_format() -> Vec<u8> {
    let mut ttf = SIMPLE_TTF.to_vec();
    let (_, head_off) = find_sfnt_table(&ttf, b"head");
    ttf[head_off + 50..head_off + 52].copy_from_slice(&2u16.to_be_bytes());
    ttf
}

/// Builds a copy of `VAR_TTF` with glyph 0 (`.notdef`) `endPtsOfContours[0]` set to `5000`,
/// which passes plain TrueType subsetting and fails when the variation subsetter decodes outlines.
fn var_ttf_corrupt_notdef_contour() -> Vec<u8> {
    let mut ttf = VAR_TTF.to_vec();
    let (_, glyf_off) = find_sfnt_table(&ttf, b"glyf");
    ttf[glyf_off + 10..glyf_off + 12].copy_from_slice(&5000u16.to_be_bytes());
    ttf
}

/// Builds a copy of `VAR_TTF` with `fvar` axis 0 (`wght`) bounds set to `(min, default, max)`
/// as OpenType 16.16 fixed-point values.
fn var_ttf_with_axis0_bounds(min: i32, default: i32, max: i32) -> Vec<u8> {
    let mut ttf = VAR_TTF.to_vec();
    let (_, fvar_off) = find_sfnt_table(&ttf, b"fvar");
    let axes_off = u16::from_be_bytes([ttf[fvar_off + 4], ttf[fvar_off + 5]]) as usize;
    let rec = fvar_off + axes_off;
    ttf[rec + 4..rec + 8].copy_from_slice(&(min << 16).to_be_bytes());
    ttf[rec + 8..rec + 12].copy_from_slice(&(default << 16).to_be_bytes());
    ttf[rec + 12..rec + 16].copy_from_slice(&(max << 16).to_be_bytes());
    ttf
}

#[test]
fn subsetter_rejected_tables_are_ignored_with_warning_and_fallback() {
    let mut opts = RenderOptions::default();
    opts.limits.timeout = Some(Duration::from_secs(5));

    // Positive controls: unmodified static and variable fonts embed cleanly with zero warnings.
    for (label, bytes, weight, expected_ps) in [
        ("valid-static", SIMPLE_TTF, 400u16, "TestSimple-Regular"),
        ("valid-variable", VAR_TTF, 700u16, "TestVar-Regular"),
    ] {
        let uri = format!("data:font/ttf;base64,{}", base64(bytes));
        let doc = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='80' height='40' viewBox='0 0 80 40'>\
             {SAFE}\
             <style>@font-face {{ font-family: 'SoundFace'; src: url('{uri}'); }}</style>\
             <text x='15' y='25' font-family='SoundFace' font-weight='{weight}' font-size='18'>A</text>\
             </svg>"
        );
        let out = render(&doc, &opts).expect("sound font renders");
        assert!(out.warnings.is_empty(), "{label}: {:?}", out.warnings);
        let fonts = embedded_fonts(&out.pdf);
        assert!(
            fonts.iter().any(|f| f.contains(expected_ps)),
            "{label}: expected {expected_ps} in {fonts:?}"
        );
    }

    // Rejected static and variable trial-subsetting cases: each emits one FontFaceIgnored warning
    // naming the image, falls back to bundled Noto, and draws sibling + page content.
    let cases: [(&str, Vec<u8>, u16, &str); 3] = [
        (
            "bad-index-to-loc-format",
            ttf_bad_index_to_loc_format(),
            400,
            "TestSimple",
        ),
        (
            "corrupt-var-glyf-contour",
            var_ttf_corrupt_notdef_contour(),
            700,
            "TestVar",
        ),
        (
            "unordered-fvar-axes",
            var_ttf_with_axis0_bounds(900, 500, 100),
            500,
            "TestVar",
        ),
    ];

    for (label, bytes, weight, forbidden_ps) in cases {
        let uri = format!("data:font/ttf;base64,{}", base64(&bytes));
        let doc = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='80' height='40' viewBox='0 0 80 40'>\
             {SAFE}\
             <style>@font-face {{ font-family: 'Damaged'; src: url('{uri}'); }}</style>\
             <text x='15' y='25' font-family='Damaged' font-weight='{weight}' font-size='18'>A</text>\
             </svg>"
        );
        for (how, name, out) in three_ways_with(&doc, &opts) {
            let ff: Vec<&String> = out
                .warnings
                .iter()
                .filter(|w| w.contains("`@font-face` rule in an SVG was ignored"))
                .collect();
            assert_eq!(
                ff.len(),
                1,
                "{label} ({how}): expected 1 FontFaceIgnored warning in {:?}",
                out.warnings
            );
            assert!(
                ff[0].contains(&name),
                "{label} ({how}): {:?} does not name {name}",
                ff[0]
            );
            let drawn = colors(&out.pdf);
            assert!(
                near(&drawn, SAFE_COLOR),
                "{label} ({how}): safe rect not drawn"
            );
            assert!(
                near(&drawn, MARK_COLOR),
                "{label} ({how}): page marker not drawn"
            );
            let fonts = embedded_fonts(&out.pdf);
            assert!(
                fonts.iter().any(|f| f.contains("Noto")),
                "{label} ({how}): expected fallback Noto font: {fonts:?}"
            );
            assert!(
                !fonts.iter().any(|f| f.contains(forbidden_ps)),
                "{label} ({how}): damaged font must not be embedded: {fonts:?}"
            );
        }
    }
}

/// Extracts `(tag, checksum, bytes)` records from `SIMPLE_TTF` and inserts a valid
/// zero-filled `DSIG` table of `dsig_len` bytes, sorted by tag.
fn simple_ttf_tables_with_dsig(dsig_len: usize) -> Vec<([u8; 4], u32, Vec<u8>)> {
    let num_tables = u16::from_be_bytes([SIMPLE_TTF[4], SIMPLE_TTF[5]]) as usize;
    let mut tables = Vec::with_capacity(num_tables + 1);
    for i in 0..num_tables {
        let entry = 12 + i * 16;
        let tag: [u8; 4] = SIMPLE_TTF[entry..entry + 4].try_into().unwrap();
        let checksum = u32::from_be_bytes(SIMPLE_TTF[entry + 4..entry + 8].try_into().unwrap());
        let off =
            u32::from_be_bytes(SIMPLE_TTF[entry + 8..entry + 12].try_into().unwrap()) as usize;
        let len =
            u32::from_be_bytes(SIMPLE_TTF[entry + 12..entry + 16].try_into().unwrap()) as usize;
        tables.push((tag, checksum, SIMPLE_TTF[off..off + len].to_vec()));
    }
    tables.push((*b"DSIG", 0, vec![0u8; dsig_len]));
    tables.sort_by_key(|(tag, _, _)| *tag);
    tables
}

/// Valid RFC 1950/1951 zlib stream decompressing to `16_384` zero bytes (39 bytes compressed).
const ZLIB_16384_ZEROS: &[u8] = &[
    0x78, 0xda, 0xed, 0xc1, 0x31, 0x01, 0x00, 0x00, 0x00, 0xc2, 0xa0, 0xf5, 0x4f, 0x6d, 0x0c, 0x1f,
    0xa0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x80, 0xb7, 0x01, 0x40, 0x00, 0x00, 0x01,
];

/// Builds a valid WOFF1 font wrapping `SIMPLE_TTF` plus a 16 KiB compressed `DSIG` table
/// (~1 KiB compressed, ~17 KiB decoded SFNT).
fn valid_high_ratio_woff1() -> Vec<u8> {
    let tables = simple_ttf_tables_with_dsig(16_384);
    let num_tables = tables.len() as u16;
    let total_sfnt: u32 = 12
        + u32::from(num_tables) * 16
        + tables
            .iter()
            .map(|(_, _, b)| ((b.len() + 3) & !3) as u32)
            .sum::<u32>();

    let mut payloads: Vec<&[u8]> = Vec::with_capacity(tables.len());
    for (tag, _, bytes) in &tables {
        if tag == b"DSIG" {
            payloads.push(ZLIB_16384_ZEROS);
        } else {
            payloads.push(bytes.as_slice());
        }
    }

    let dir_end = 44 + tables.len() * 20;
    let mut offset = dir_end;
    let mut offsets = Vec::with_capacity(tables.len());
    for p in &payloads {
        offsets.push(offset as u32);
        offset += (p.len() + 3) & !3;
    }
    let total_len = offset as u32;

    let mut out = Vec::with_capacity(offset);
    out.extend_from_slice(b"wOFF");
    out.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    out.extend_from_slice(&total_len.to_be_bytes());
    out.extend_from_slice(&num_tables.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&total_sfnt.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&[0u8; 20]);
    for (((tag, checksum, orig), payload), off) in tables.iter().zip(&payloads).zip(&offsets) {
        out.extend_from_slice(tag);
        out.extend_from_slice(&off.to_be_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        out.extend_from_slice(&(orig.len() as u32).to_be_bytes());
        out.extend_from_slice(&checksum.to_be_bytes());
    }
    for payload in payloads {
        out.extend_from_slice(payload);
        while out.len() % 4 != 0 {
            out.push(0);
        }
    }
    out
}

/// Builds a valid WOFF2 font wrapping `SIMPLE_TTF` plus a 16 KiB `DSIG` table compressed
/// with RFC 7932 Brotli (~1 KiB compressed, ~17 KiB decoded SFNT).
fn valid_high_ratio_woff2() -> Vec<u8> {
    struct BitWriter {
        out: Vec<u8>,
        acc: u64,
        bits: u32,
    }
    impl BitWriter {
        fn new() -> Self {
            Self {
                out: Vec::new(),
                acc: 0,
                bits: 0,
            }
        }
        fn put(&mut self, val: u64, n: u32) {
            self.acc |= (val & ((1u64 << n) - 1)) << self.bits;
            self.bits += n;
            while self.bits >= 8 {
                self.out.push((self.acc & 0xff) as u8);
                self.acc >>= 8;
                self.bits -= 8;
            }
        }
        fn align_byte(&mut self) {
            let rem = self.bits % 8;
            if rem != 0 {
                self.put(0, 8 - rem);
            }
        }
        fn finish(mut self) -> Vec<u8> {
            self.align_byte();
            self.out
        }
    }

    fn push_u128(out: &mut Vec<u8>, mut val: u32) {
        let mut bytes = vec![(val & 0x7f) as u8];
        val >>= 7;
        while val > 0 {
            bytes.push(((val & 0x7f) as u8) | 0x80);
            val >>= 7;
        }
        bytes.reverse();
        out.extend_from_slice(&bytes);
    }

    // Put DSIG last in the WOFF2 directory (WOFF2 does not require sorted directory entries,
    // and the uncompressed stream order matches the directory order).
    let mut tables = simple_ttf_tables_with_dsig(16_384);
    let dsig_pos = tables.iter().position(|(t, _, _)| t == b"DSIG").unwrap();
    let dsig = tables.remove(dsig_pos);
    tables.push(dsig);

    let num_tables = tables.len() as u16;
    let total_sfnt: u32 = 12
        + u32::from(num_tables) * 16
        + tables
            .iter()
            .map(|(_, _, b)| ((b.len() + 3) & !3) as u32)
            .sum::<u32>();

    let mut dir = Vec::new();
    let mut non_dsig_raw = Vec::new();
    for (tag, _, bytes) in &tables {
        // Use explicit 4-byte tag (bits 0..5 = 63) with transform version 0 (untransformed;
        // note `glyf` and `loca` use known indices 10 and 11 with version 3 = untransformed).
        match tag {
            b"glyf" => dir.push((3 << 6) | 10),
            b"loca" => dir.push((3 << 6) | 11),
            _ => {
                dir.push(63);
                dir.extend_from_slice(tag);
            }
        }
        push_u128(&mut dir, bytes.len() as u32);
        if tag != b"DSIG" {
            non_dsig_raw.extend_from_slice(bytes);
        }
    }

    // Build RFC 7932 Brotli stream:
    // 1) Uncompressed meta-block holding all non-DSIG table bytes verbatim.
    // 2) Compressed meta-block emitting 16,384 zero bytes via 1 literal + 1 copy(len=16383, dist=1).
    let mut bw = BitWriter::new();
    bw.put(0, 1); // WBITS = 16
    // Meta-block 1 (uncompressed)
    bw.put(0, 1); // ISLAST = 0
    bw.put(0, 2); // MNIBBLES = 4 nibbles
    bw.put((non_dsig_raw.len() - 1) as u64, 16); // MLEN - 1
    bw.put(1, 1); // ISUNCOMPRESSED = 1
    bw.align_byte();
    bw.out.extend_from_slice(&non_dsig_raw);
    // Meta-block 2 (compressed: 16,384 zero bytes)
    bw.put(1, 1); // ISLAST = 1
    bw.put(0, 1); // ISLASTEMPTY = 0
    bw.put(0, 2); // MNIBBLES = 4 nibbles
    bw.put(16_384 - 1, 16); // MLEN - 1 = 16,383
    bw.put(0, 1); // NBLTYPESL = 1
    bw.put(0, 1); // NBLTYPESI = 1
    bw.put(0, 1); // NBLTYPESD = 1
    bw.put(0, 2); // NPOSTFIX = 0
    bw.put(0, 4); // NDIRECT = 0
    bw.put(0, 2); // literal context mode = LSB6
    bw.put(0, 1); // NTREESL = 1
    bw.put(0, 1); // NTREESD = 1
    // Literal prefix tree: simple 1-symbol (0x00)
    bw.put(1, 2); // HSkip = 1
    bw.put(0, 2); // NSYM - 1 = 0
    bw.put(0, 8); // symbol 0x00
    // Insert-and-copy prefix tree: simple 1-symbol 399 (insert=1, copy=23 [base 2118, 24 extra bits])
    bw.put(1, 2); // HSkip = 1
    bw.put(0, 2); // NSYM - 1 = 0
    bw.put(399, 10); // symbol 399 = 384 + 1*8 + (23 - 16)
    // Distance prefix tree: simple 1-symbol 16 (distance = 1 + 1 extra bit 0)
    bw.put(1, 2); // HSkip = 1
    bw.put(0, 2); // NSYM - 1 = 0
    bw.put(16, 6); // symbol 16 (alphabet size = 16 + 0 + (48 << 0) = 64 -> 6 bits)
    // Command payload: 0 bits sym + 0 bits insert extra + 24 bits copy extra (16383 - 2118 = 14265)
    // + 0 bits literal + 0 bits dist sym + 1 bit dist extra (0).
    bw.put(16_383 - 2_118, 24);
    bw.put(0, 1);
    let compressed = bw.finish();

    let unpadded = 48 + dir.len() + compressed.len();
    let total_len = (unpadded + 3) & !3;
    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(b"wOF2");
    out.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    out.extend_from_slice(&(total_len as u32).to_be_bytes());
    out.extend_from_slice(&num_tables.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&total_sfnt.to_be_bytes());
    out.extend_from_slice(&(compressed.len() as u32).to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&[0u8; 20]);
    out.extend_from_slice(&dir);
    out.extend_from_slice(&compressed);
    out.resize(total_len, 0);
    out
}

#[test]
fn valid_compressed_fonts_exceeding_decoded_size_ceiling_are_ignored() {
    let cases: [(&str, &str, Vec<u8>); 2] = [
        ("woff1", "font/woff", valid_high_ratio_woff1()),
        ("woff2", "font/woff2", valid_high_ratio_woff2()),
    ];

    for (label, mime, bytes) in cases {
        let uri = format!("data:{mime};base64,{}", base64(&bytes));
        let doc = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='80' height='40' viewBox='0 0 80 40'>\
             {SAFE}\
             <style>@font-face {{ font-family: 'ValidBig'; src: url('{uri}'); }}</style>\
             <text x='15' y='25' font-family='ValidBig' font-size='18'>A</text>\
             </svg>"
        );
        // Sanity check: at default `max_svg_bytes` the font is completely valid and embeds.
        let ok_out = render(&doc, &RenderOptions::default()).expect("default render succeeds");
        assert!(
            ok_out.warnings.is_empty(),
            "{label}: expected valid font to load cleanly at default ceiling, got {:?}",
            ok_out.warnings
        );
        let ok_fonts = embedded_fonts(&ok_out.pdf);
        assert!(
            ok_fonts.iter().any(|f| f.contains("TestSimple-Regular")),
            "{label}: valid font should embed at default ceiling: {ok_fonts:?}"
        );

        // Lower `max_svg_bytes` so the SVG itself fits, while the ~17 KiB decoded SFNT
        // exceeds `max_decoded_bytes(max_svg_bytes) = 2 * max_svg_bytes`.
        let mut tight = RenderOptions::default();
        tight.limits.max_svg_bytes = doc.len() + 256;
        assert!(
            tight.limits.max_svg_bytes * 2 < 16_384,
            "{label}: test setup requires decoded size > 2 * max_svg_bytes (svg len={})",
            doc.len()
        );
        for (how, name, out) in three_ways_with(&doc, &tight) {
            let ff: Vec<&String> = out
                .warnings
                .iter()
                .filter(|w| w.contains("`@font-face` rule in an SVG was ignored"))
                .collect();
            assert_eq!(
                ff.len(),
                1,
                "{label} ({how}): expected 1 FontFaceIgnored warning in {:?}",
                out.warnings
            );
            assert!(
                ff[0].contains(&name),
                "{label} ({how}): {:?} does not name {name}",
                ff[0]
            );
            let fonts = embedded_fonts(&out.pdf);
            assert!(
                !fonts.iter().any(|f| f.contains("TestSimple")),
                "{label} ({how}): font exceeding decoded ceiling must not be embedded: {fonts:?}"
            );
            assert!(
                fonts.iter().any(|f| f.contains("Noto")),
                "{label} ({how}): expected fallback Noto font: {fonts:?}"
            );
            let drawn = colors(&out.pdf);
            assert!(
                near(&drawn, SAFE_COLOR),
                "{label} ({how}): safe rect missing"
            );
            assert!(
                near(&drawn, MARK_COLOR),
                "{label} ({how}): page marker missing"
            );
        }
    }
}

/// Builds a copy of `NOTO_SANS_ARABIC_TTF` with:
/// 1. `.notdef` (glyph 0) `endPtsOfContours[0]` set to `5000`, which passes plain subsetting
///    (and variation subsetting at the default location) but fails whenever `subsetter` takes
///    its non-default variation outline path;
/// 2. every axis's `avar` segment map sending endpoints `-1.0` and `+1.0` to `0.0` while
///    keeping intermediate mappings non-zero, so any endpoint-only trial misses the defect.
fn noto_arabic_endpoint_zero_avar_corrupt_notdef() -> Vec<u8> {
    let mut ttf = NOTO_SANS_ARABIC_TTF.to_vec();
    let (_, glyf_off) = find_sfnt_table(&ttf, b"glyf");
    ttf[glyf_off + 10..glyf_off + 12].copy_from_slice(&5000u16.to_be_bytes());

    let (_, avar_off) = find_sfnt_table(&ttf, b"avar");
    let axis_count = u16::from_be_bytes([ttf[avar_off + 6], ttf[avar_off + 7]]) as usize;
    let mut pos = avar_off + 8;
    for _ in 0..axis_count {
        let count = u16::from_be_bytes([ttf[pos], ttf[pos + 1]]) as usize;
        pos += 2;
        for _ in 0..count {
            let from = i16::from_be_bytes([ttf[pos], ttf[pos + 1]]);
            if from == -16384 || from == 16384 {
                ttf[pos + 2..pos + 4].copy_from_slice(&0i16.to_be_bytes());
            }
            pos += 4;
        }
    }
    ttf
}

#[test]
fn variable_font_with_endpoint_zero_avar_draws_at_default_and_falls_back_at_intermediate_weight() {
    let bad_uri = format!(
        "data:font/ttf;base64,{}",
        base64(&noto_arabic_endpoint_zero_avar_corrupt_notdef())
    );

    // At the default weight (400), the plain/default subsetting path accepts the font:
    // it embeds NotoSansArabic-Regular with zero warnings.
    let default_doc = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='80' height='40' viewBox='0 0 80 40'>\
         {SAFE}\
         <style>@font-face {{ font-family: 'Adv'; src: url('{bad_uri}'); }}</style>\
         <text x='10' y='28' font-family='Adv' font-weight='400' font-size='18'>1</text>\
         </svg>{MARK}"
    );
    let out_default = render(&default_doc, &RenderOptions::default()).expect("default renders");
    assert!(
        out_default.warnings.is_empty(),
        "endpoint-zero avar default weight warnings: {:?}",
        out_default.warnings
    );
    let default_fonts = embedded_fonts(&out_default.pdf);
    assert!(
        default_fonts
            .iter()
            .any(|f| f.contains("NotoSansArabic-Regular")),
        "endpoint-zero avar default weight should embed NotoSansArabic-Regular: {default_fonts:?}"
    );
    let drawn = colors(&out_default.pdf);
    assert!(near(&drawn, SAFE_COLOR), "default: safe rect");
    assert!(near(&drawn, MARK_COLOR), "default: page marker");

    // At an intermediate weight (600), the instantiated font fails subsetting: text falls back
    // to bundled NotoSerif, one FontFaceIgnored warning names the image, and sibling content draws.
    let mid_doc = default_doc.replace("font-weight='400'", "font-weight='600'");
    let out_mid = render(&mid_doc, &RenderOptions::default()).expect("mid renders");
    let ff: Vec<&String> = out_mid
        .warnings
        .iter()
        .filter(|w| w.contains("`@font-face` rule in an SVG was ignored"))
        .collect();
    assert_eq!(
        ff.len(),
        1,
        "endpoint-zero avar w=600: expected 1 FontFaceIgnored warning in {:?}",
        out_mid.warnings
    );
    assert!(
        ff[0].contains("an `<svg>` element"),
        "endpoint-zero avar w=600: {:?} does not name inline svg",
        ff[0]
    );
    let mid_fonts = embedded_fonts(&out_mid.pdf);
    assert!(
        !mid_fonts.iter().any(|f| f.contains("NotoSansArabic")),
        "endpoint-zero avar w=600: failing instance must not be embedded: {mid_fonts:?}"
    );
    assert!(
        mid_fonts.iter().any(|f| f.contains("NotoSerif")),
        "endpoint-zero avar w=600: expected bundled NotoSerif fallback: {mid_fonts:?}"
    );
    let drawn = colors(&out_mid.pdf);
    assert!(near(&drawn, SAFE_COLOR), "w=600: safe rect");
    assert!(near(&drawn, MARK_COLOR), "w=600: page marker");
}

#[test]
fn variable_font_supports_multiple_instances_and_weights_across_embed_forms() {
    let valid_uri = format!("data:font/ttf;base64,{}", base64(VAR_TTF));

    // (a) Two weights of one valid variable font in one SVG emit two distinct embedded
    //     TestVar-Regular subset instances, whereas the same weight twice reuses one.
    let two_weights_svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='60' viewBox='0 0 120 60'>\
         <style>@font-face {{ font-family: 'VarDual'; src: url('{valid_uri}'); }}</style>\
         <text x='10' y='24' font-family='VarDual' font-weight='200' font-size='18'>A</text>\
         <text x='10' y='50' font-family='VarDual' font-weight='800' font-size='18'>A</text>\
         </svg>"
    );
    let same_weight_svg = two_weights_svg.replace("font-weight='800'", "font-weight='200'");
    for ((how, _, dual), (_, _, same)) in three_ways(&two_weights_svg)
        .into_iter()
        .zip(three_ways(&same_weight_svg))
    {
        assert!(
            dual.warnings.is_empty(),
            "dual ({how}): {:?}",
            dual.warnings
        );
        let dual_var_fonts: Vec<String> = embedded_fonts(&dual.pdf)
            .into_iter()
            .filter(|f| f.contains("TestVar-Regular"))
            .collect();
        let same_var_fonts: Vec<String> = embedded_fonts(&same.pdf)
            .into_iter()
            .filter(|f| f.contains("TestVar-Regular"))
            .collect();
        assert_eq!(
            dual_var_fonts.len(),
            2,
            "dual ({how}) should embed two distinct TestVar-Regular instances: {dual_var_fonts:?}"
        );
        assert_eq!(
            same_var_fonts.len(),
            1,
            "same weight ({how}) should reuse one TestVar-Regular instance: {same_var_fonts:?}"
        );
    }

    // (b) Weights 100, 500, and 900 embed TestVar-Regular across all three embed forms and
    //     produce distinct outlined glyph coordinates per weight.
    let mut outline_sigs = Vec::new();
    for weight in [100u16, 500, 900] {
        let svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='80' height='40' viewBox='0 0 80 40'>\
             <style>@font-face {{ font-family: 'VarTri'; src: url('{valid_uri}'); }}</style>\
             <text x='10' y='28' font-family='VarTri' font-weight='{weight}' font-size='18'>A</text>\
             </svg>"
        );
        for (how, _, out) in three_ways(&svg) {
            assert!(
                out.warnings.is_empty(),
                "weight {weight} ({how}): {:?}",
                out.warnings
            );
            let fonts = embedded_fonts(&out.pdf);
            assert!(
                fonts.iter().any(|f| f.contains("TestVar-Regular")),
                "weight {weight} ({how}) should embed TestVar-Regular: {fonts:?}"
            );
        }
        let outlined = svg.replace("font-size='18'", "font-size='28' stroke='#000'");
        let out = render(&outlined, &RenderOptions::default()).expect("outlined var renders");
        assert!(
            out.warnings.is_empty(),
            "outlined weight {weight}: {:?}",
            out.warnings
        );
        let sig = outline_path_signature(&out.pdf);
        assert!(
            !sig.is_empty(),
            "outlined weight {weight} drew no glyph paths"
        );
        outline_sigs.push(sig);
    }
    assert_ne!(
        outline_sigs[0], outline_sigs[1],
        "weight 100 and 500 outlines must differ"
    );
    assert_ne!(
        outline_sigs[1], outline_sigs[2],
        "weight 500 and 900 outlines must differ"
    );
    assert_ne!(
        outline_sigs[0], outline_sigs[2],
        "weight 100 and 900 outlines must differ"
    );
}
