//! Shared test support for SVG integration tests.

#![allow(dead_code)]

use std::collections::HashSet;
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

/// A box drawn after test SVGs, proving the rest of the page still renders.
pub const MARK: &str = "<div style='width:10px;height:10px;background:#123456'></div>";
pub const MARK_COLOR: [u8; 3] = [0x12, 0x34, 0x56];

/// Temporary directory with a unique per-test path, removed on drop.
pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(label: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rustyprint-svg-{label}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

pub fn data_uri_png(bytes: &[u8]) -> String {
    format!("data:image/png;base64,{}", base64_encode(bytes))
}

pub fn solid_png(width: u32, height: u32, rgb: [u8; 3]) -> Vec<u8> {
    let img = image::RgbImage::from_pixel(width, height, image::Rgb(rgb));
    let mut out = Vec::new();
    img.write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
        .expect("PNG encodes");
    out
}

/// The operations of a page, read strictly: every `/Contents` entry must resolve to a stream
/// whose filters decode, and the joined content must parse.
pub fn page_operations(
    doc: &lopdf::Document,
    page_id: lopdf::ObjectId,
) -> Vec<lopdf::content::Operation> {
    let page = doc.get_dictionary(page_id).expect("page dictionary");
    let resolve = |obj: &lopdf::Object| -> lopdf::Object {
        match obj {
            lopdf::Object::Reference(id) => doc
                .get_object(*id)
                .unwrap_or_else(|e| panic!("content reference {id:?} does not resolve: {e}"))
                .clone(),
            other => other.clone(),
        }
    };
    let entries = match resolve(page.get(b"Contents").expect("page has /Contents")) {
        lopdf::Object::Array(items) => items.iter().map(resolve).collect(),
        single => vec![single],
    };
    let mut bytes = Vec::new();
    for entry in entries {
        let stream = entry
            .as_stream()
            .unwrap_or_else(|_| panic!("page content entry is not a stream: {entry:?}"));
        if stream.dict.has(b"Filter") {
            let decoded = stream
                .decompressed_content()
                .unwrap_or_else(|e| panic!("page content stream does not decompress: {e}"));
            bytes.extend_from_slice(&decoded);
        } else {
            bytes.extend_from_slice(&stream.content);
        }
        bytes.push(b'\n');
    }
    lopdf::content::Content::decode(&bytes)
        .unwrap_or_else(|e| panic!("page content does not parse: {e}"))
        .operations
}

/// The `/Subtype` of the XObject `stream`, which must be present and a name.
fn xobject_subtype(stream: &lopdf::Stream, id: lopdf::ObjectId) -> &[u8] {
    stream
        .dict
        .get(b"Subtype")
        .and_then(|s| s.as_name())
        .unwrap_or_else(|_| panic!("XObject {id:?} has no name `/Subtype`"))
}

/// Whether the image `stream` is in `DeviceRGB`. Its `/ColorSpace` must be a name or an array
/// starting with a name, unless it is a stencil `/ImageMask`.
fn is_device_rgb(doc: &lopdf::Document, stream: &lopdf::Stream, id: lopdf::ObjectId) -> bool {
    if stream
        .dict
        .get(b"ImageMask")
        .and_then(|m| m.as_bool())
        .unwrap_or(false)
    {
        return false;
    }
    let space = stream.dict.get(b"ColorSpace").and_then(|cs| match cs {
        lopdf::Object::Reference(r) => doc.get_object(*r),
        direct => Ok(direct),
    });
    match space {
        Ok(lopdf::Object::Name(name)) => name == b"DeviceRGB",
        Ok(lopdf::Object::Array(items)) if items.first().is_some_and(|f| f.as_name().is_ok()) => {
            false
        }
        other => panic!("image {id:?} has a missing or malformed /ColorSpace: {other:?}"),
    }
}

/// All RGB fill colors set in page content streams, as 8-bit channels.
pub fn fill_colors(pdf: &[u8]) -> Vec<[u8; 3]> {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    let mut colors = Vec::new();
    for page in doc.get_pages().values() {
        for operation in page_operations(&doc, *page) {
            if operation.operator == "rg" {
                assert_eq!(operation.operands.len(), 3, "`rg` takes three operands");
                let ch = |i: usize| {
                    let v = operand_f32(&operation.operands[i])
                        .unwrap_or_else(|| panic!("non-numeric `rg` operand {operation:?}"));
                    assert!((0.0..=1.0).contains(&v), "`rg` operand out of range: {v}");
                    (v * 255.0).round() as u8
                };
                colors.push([ch(0), ch(1), ch(2)]);
            }
        }
    }
    colors
}

pub fn count_color(pdf: &[u8], color: [u8; 3]) -> usize {
    fill_colors(pdf).into_iter().filter(|&c| c == color).count()
}

/// Count of PDF `/Subtype /Image` XObject resources (including SMasks).
pub fn image_count(pdf: &[u8]) -> usize {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    doc.objects
        .values()
        .filter_map(|obj| obj.as_stream().ok())
        .filter(|stream| {
            stream
                .dict
                .get(b"Subtype")
                .and_then(|s| s.as_name())
                .is_ok_and(|name| name == b"Image")
        })
        .count()
}

/// Count of `Do` draw operators across all page content streams.
pub fn image_draws(pdf: &[u8]) -> usize {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    doc.get_pages()
        .values()
        .map(|page| {
            page_operations(&doc, *page)
                .iter()
                .filter(|op| op.operator == "Do")
                .count()
        })
        .sum()
}

fn mat_mul(a: [f32; 6], b: [f32; 6]) -> [f32; 6] {
    [
        a[0] * b[0] + a[2] * b[1],
        a[1] * b[0] + a[3] * b[1],
        a[0] * b[2] + a[2] * b[3],
        a[1] * b[2] + a[3] * b[3],
        a[0] * b[4] + a[2] * b[5] + a[4],
        a[1] * b[4] + a[3] * b[5] + a[5],
    ]
}

fn operand_f32(obj: &lopdf::Object) -> Option<f32> {
    match obj {
        lopdf::Object::Real(v) => Some(*v),
        lopdf::Object::Integer(v) => Some(*v as f32),
        _ => None,
    }
}

/// The `/XObject` resource dictionary of a page, if the page has one. The `/Resources` used are
/// the first found walking from the page up its `/Parent` chain. A `/Resources` or `/XObject`
/// entry that is present but is not a dictionary, a `/Parent` that is not a dictionary
/// reference, and a cyclic `/Parent` chain fail the test.
fn page_xobject_map(doc: &lopdf::Document, page_id: lopdf::ObjectId) -> Option<&lopdf::Dictionary> {
    let mut visited = HashSet::new();
    let mut node_id = page_id;
    let res = loop {
        assert!(
            visited.insert(node_id),
            "/Parent chain of page {page_id:?} has a cycle"
        );
        let node = doc
            .get_dictionary(node_id)
            .unwrap_or_else(|e| panic!("page tree node {node_id:?} is not a dictionary: {e}"));
        if let Ok(res) = node.get(b"Resources") {
            break resource_dict(doc, res);
        }
        node_id = node
            .get(b"Parent")
            .ok()?
            .as_reference()
            .unwrap_or_else(|_| panic!("/Parent of page tree node {node_id:?} is not a reference"));
    };
    res.get(b"XObject").ok().map(|x| resource_dict(doc, x))
}

fn resource_dict<'a>(doc: &'a lopdf::Document, obj: &'a lopdf::Object) -> &'a lopdf::Dictionary {
    match obj {
        lopdf::Object::Reference(id) => doc
            .get_dictionary(*id)
            .unwrap_or_else(|e| panic!("resource reference {id:?} does not resolve: {e}")),
        lopdf::Object::Dictionary(d) => d,
        other => panic!("resource entry is not a dictionary: {other:?}"),
    }
}

/// Every page `Do` placement of an Image XObject, returning `(xobject_id, ctm)`. Undecodable
/// content, a `Do` naming a missing or unresolvable resource, and non-numeric `cm` operands
/// fail the test.
pub fn page_image_placements(pdf: &[u8]) -> Vec<(lopdf::ObjectId, [f32; 6])> {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    let mut out = Vec::new();
    for (&page_number, &page_id) in &doc.get_pages() {
        let xobjs = page_xobject_map(&doc, page_id);
        let operations = page_operations(&doc, page_id);
        let mut stack: Vec<[f32; 6]> = Vec::new();
        let mut ctm = [1.0f32, 0.0, 0.0, 1.0, 0.0, 0.0];
        for op in &operations {
            match op.operator.as_str() {
                "q" => stack.push(ctm),
                "Q" => {
                    ctm = stack
                        .pop()
                        .unwrap_or_else(|| panic!("unbalanced `Q` on page {page_number}"));
                }
                "cm" => {
                    assert_eq!(op.operands.len(), 6, "`cm` takes six operands");
                    let m: Vec<f32> = op
                        .operands
                        .iter()
                        .map(|o| {
                            operand_f32(o).unwrap_or_else(|| panic!("non-numeric `cm` {op:?}"))
                        })
                        .collect();
                    ctm = mat_mul(ctm, [m[0], m[1], m[2], m[3], m[4], m[5]]);
                }
                "Do" => {
                    let name = op
                        .operands
                        .first()
                        .and_then(|o| o.as_name().ok())
                        .unwrap_or_else(|| panic!("`Do` without a name: {op:?}"));
                    let entry = xobjs.and_then(|x| x.get(name).ok()).unwrap_or_else(|| {
                        panic!(
                            "`Do` names {:?}, which page {page_number} does not hold",
                            String::from_utf8_lossy(name)
                        )
                    });
                    let id = entry
                        .as_reference()
                        .unwrap_or_else(|_| panic!("XObject entry is not a reference: {entry:?}"));
                    let stream = doc
                        .get_object(id)
                        .and_then(|o| o.as_stream())
                        .unwrap_or_else(|e| panic!("XObject {id:?} is not a stream: {e}"));
                    if xobject_subtype(stream, id) == b"Image" {
                        out.push((id, ctm));
                    }
                }
                _ => {}
            }
        }
    }
    out
}

/// Decoded 8-bit RGB images referenced by `Do` on pages (excluding SMasks).
pub fn page_referenced_rgb_images(pdf: &[u8]) -> Vec<(u32, u32, Vec<u8>)> {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    let mut smasks = HashSet::new();
    for obj in doc.objects.values() {
        if let Ok(stream) = obj.as_stream()
            && stream
                .dict
                .get(b"Subtype")
                .and_then(|s| s.as_name())
                .is_ok_and(|n| n == b"Image")
            && let Ok(lopdf::Object::Reference(smask_id)) = stream.dict.get(b"SMask")
        {
            smasks.insert(*smask_id);
        }
    }
    let mut seen = HashSet::new();
    let mut images = Vec::new();
    for (id, _) in page_image_placements(pdf) {
        if smasks.contains(&id) || !seen.insert(id) {
            continue;
        }
        let stream = doc
            .get_object(id)
            .and_then(|o| o.as_stream())
            .expect("placed image is a stream");
        if !is_device_rgb(&doc, stream, id) {
            continue;
        }
        let dim = |key: &[u8]| -> u32 {
            let v = stream
                .dict
                .get(key)
                .and_then(|v| v.as_i64())
                .unwrap_or_else(|_| panic!("RGB image {id:?} has no integer {key:?}"));
            u32::try_from(v)
                .ok()
                .filter(|&v| v > 0)
                .unwrap_or_else(|| panic!("RGB image {id:?} has dimension {v}"))
        };
        let (w, h) = (dim(b"Width"), dim(b"Height"));
        let bits = stream
            .dict
            .get(b"BitsPerComponent")
            .and_then(|v| v.as_i64());
        assert_eq!(
            bits.ok(),
            Some(8),
            "RGB image {id:?} is not 8 bits per component"
        );
        let mut s = stream.clone();
        if s.dict.has(b"Filter") {
            s.decompress()
                .unwrap_or_else(|e| panic!("RGB image {id:?} does not decompress: {e}"));
        }
        let expected = (w as usize) * (h as usize) * 3;
        assert_eq!(
            s.content.len(),
            expected,
            "RGB image {id:?} of {w}x{h} holds the wrong number of bytes"
        );
        images.push((w, h, s.content));
    }
    images
}
