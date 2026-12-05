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

/// All RGB fill colors set in page content streams, as 8-bit channels.
pub fn fill_colors(pdf: &[u8]) -> Vec<[u8; 3]> {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    let mut colors = Vec::new();
    for page in doc.get_pages().values() {
        let content = doc.get_page_content(*page);
        let content = lopdf::content::Content::decode(&content).expect("operations");
        for operation in content.operations {
            if operation.operator == "rg" && operation.operands.len() == 3 {
                let ch = |i: usize| {
                    let v = operation.operands[i].as_float().unwrap_or(-1.0);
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
            let content = doc.get_page_content(*page);
            lopdf::content::Content::decode(&content)
                .expect("operations")
                .operations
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

fn page_xobject_map(doc: &lopdf::Document, page_id: lopdf::ObjectId) -> Option<&lopdf::Dictionary> {
    let page = doc.get_dictionary(page_id).ok()?;
    let res = match page.get(b"Resources").ok()? {
        lopdf::Object::Reference(id) => doc.get_dictionary(*id).ok()?,
        lopdf::Object::Dictionary(d) => d,
        _ => return None,
    };
    match res.get(b"XObject").ok()? {
        lopdf::Object::Reference(id) => doc.get_dictionary(*id).ok(),
        lopdf::Object::Dictionary(d) => Some(d),
        _ => None,
    }
}

/// Every page `Do` placement of an Image XObject, returning `(xobject_id, ctm)`.
pub fn page_image_placements(pdf: &[u8]) -> Vec<(lopdf::ObjectId, [f32; 6])> {
    let doc = lopdf::Document::load_mem(pdf).expect("valid PDF");
    let mut out = Vec::new();
    for &page_id in doc.get_pages().values() {
        let Some(xobjs) = page_xobject_map(&doc, page_id) else {
            continue;
        };
        let content = doc.get_page_content(page_id);
        let Ok(content) = lopdf::content::Content::decode(&content) else {
            continue;
        };
        let mut stack: Vec<[f32; 6]> = Vec::new();
        let mut ctm = [1.0f32, 0.0, 0.0, 1.0, 0.0, 0.0];
        for op in &content.operations {
            match op.operator.as_str() {
                "q" => stack.push(ctm),
                "Q" => {
                    if let Some(prev) = stack.pop() {
                        ctm = prev;
                    }
                }
                "cm" if op.operands.len() == 6 => {
                    if let (Some(a), Some(b), Some(c), Some(d), Some(e), Some(f)) = (
                        operand_f32(&op.operands[0]),
                        operand_f32(&op.operands[1]),
                        operand_f32(&op.operands[2]),
                        operand_f32(&op.operands[3]),
                        operand_f32(&op.operands[4]),
                        operand_f32(&op.operands[5]),
                    ) {
                        ctm = mat_mul(ctm, [a, b, c, d, e, f]);
                    }
                }
                "Do" if op.operands.len() == 1 => {
                    if let Ok(name) = op.operands[0].as_name()
                        && let Ok(lopdf::Object::Reference(id)) = xobjs.get(name)
                        && let Ok(stream) = doc.get_object(*id).and_then(|o| o.as_stream())
                        && stream
                            .dict
                            .get(b"Subtype")
                            .and_then(|s| s.as_name())
                            .is_ok_and(|s| s == b"Image")
                    {
                        out.push((*id, ctm));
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
        let Ok(stream) = doc.get_object(id).and_then(|o| o.as_stream()) else {
            continue;
        };
        let is_rgb = stream
            .dict
            .get(b"ColorSpace")
            .and_then(|c| c.as_name())
            .is_ok_and(|n| n == b"DeviceRGB");
        if !is_rgb {
            continue;
        }
        let w = stream
            .dict
            .get(b"Width")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let h = stream
            .dict
            .get(b"Height")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        if w <= 0 || h <= 0 {
            continue;
        }
        let mut s = stream.clone();
        let _ = s.decompress();
        let expected = (w as usize).saturating_mul(h as usize).saturating_mul(3);
        if s.content.len() == expected {
            images.push((w as u32, h as u32, s.content));
        }
    }
    images
}
