//! Root `<svg>` sizing and `preserveAspectRatio` (SVG 2 § 5.1.2, CSS Images 3 § 5.3).
//!
//! This is the single place where the SVG library's root sizing is overridden:
//! - unsized SVGs without a `viewBox` have no intrinsic size or ratio (default object size
//!   300×150 CSS px for replaced elements, never `usvg`'s content bounding box);
//! - percentages on the root `<svg>` do not establish intrinsic dimensions;
//! - mismatched `width`/`height` vs `viewBox` keep `usvg`'s tree in `viewBox` space so
//!   `preserveAspectRatio` is applied once to the actual concrete viewport rather than twice;
//! - zero dimensions / zero `viewBox` produce an empty drawing with no warning.

use std::str::FromStr;

use resvg::usvg::roxmltree;
use svgtypes::{Length, LengthUnit, ViewBox};

use crate::display::MAX_COORDINATE;
use crate::images::Fit;

use super::aspect::{Alignment, MeetOrSlice, PreserveAspectRatio};
use super::error::SvgWarning;
use super::refs;

/// Default object size in CSS pixels for an unsized SVG without a `viewBox` (CSS 2.1 § 10.3.2).
pub(crate) const DEFAULT_SIZE: (f32, f32) = (300.0, 150.0);

/// CSS pixels per inch, matching CSS Values 4 and `usvg::Options::default().dpi`.
const CSS_DPI: f64 = 96.0;

/// Intrinsic sizing of an SVG document (CSS Images 3 § 5.3).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct IntrinsicSize {
    /// Intrinsic width in CSS pixels, when the root specifies a definite non-percentage width.
    pub width: Option<f32>,
    /// Intrinsic height in CSS pixels, when the root specifies a definite non-percentage height.
    pub height: Option<f32>,
    /// Intrinsic aspect ratio (`width / height`), from both definite axes or from `viewBox`.
    pub ratio: Option<f32>,
}

impl IntrinsicSize {
    /// Concrete natural `(width, height)` when both dimensions are determined (either both
    /// definite, or one definite combined with the intrinsic ratio).
    pub(crate) fn resolved(self) -> Option<(f32, f32)> {
        match (self.width, self.height, self.ratio) {
            (Some(w), Some(h), _) => Some((w, h)),
            (Some(w), None, Some(r)) if r > 0.0 && r.is_finite() => {
                let h = w / r;
                (h >= 0.0 && h.is_finite()).then_some((w, h))
            }
            (None, Some(h), Some(r)) if r > 0.0 && r.is_finite() => {
                let w = h * r;
                (w >= 0.0 && w.is_finite()).then_some((w, h))
            }
            (Some(_), None, Some(_) | None) | (None, Some(_), Some(_) | None) | (None, None, _) => {
                None
            }
        }
    }

    /// Whether the image has an intrinsic ratio and neither intrinsic dimension (`viewBox` alone).
    pub(crate) fn shape_only(self) -> bool {
        self.width.is_none() && self.height.is_none() && self.ratio.is_some()
    }

    /// Concrete size in CSS pixels within a default object area (CSS Images 3 § 5.3.1).
    pub(crate) fn size_in(self, area: (f32, f32)) -> Option<(f32, f32)> {
        if let Some(size) = self.resolved() {
            return Some(size);
        }
        if let Some(ratio) = self.ratio.filter(|r| *r > 0.0 && r.is_finite()) {
            return if area.0 / ratio <= area.1 {
                Some((area.0, area.0 / ratio))
            } else {
                Some((area.1 * ratio, area.1))
            };
        }
        match (self.width, self.height) {
            (Some(w), None) => Some((w, area.1)),
            (None, Some(h)) => Some((area.0, h)),
            (Some(w), Some(h)) => Some((w, h)),
            (None, None) => None,
        }
    }
}

/// Coordinate space of the converted `usvg::Tree`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum ContentSpace {
    /// Content occupies `(0..width, 0..height)` and maps to the target viewport.
    Scaled(f32, f32),
    /// Content is in 1:1 CSS pixels from `(0, 0)` (no `viewBox` and no fixed scaling box).
    Unscaled,
}

/// Result of reading a root `<svg>` `width` or `height` length attribute.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum LengthReading {
    /// Attribute was absent.
    Absent,
    /// Definite positive finite CSS pixel length within [`MAX_COORDINATE`].
    Definite(f32),
    /// Positive finite percentage (does not establish an intrinsic dimension on root `<svg>`).
    Percent(f32),
    /// Zero length (`0`, `0px`, `0%`, etc.): SVG rules disable rendering with no warning.
    Zero,
    /// Finite number that overflows `f32` or exceeds [`MAX_COORDINATE`].
    Huge,
    /// Negative, non-finite text (`NaN`/`Infinity`), or unparseable syntax.
    Invalid,
}

/// Converts a root `<svg>` `width` or `height` attribute value using `svgtypes::Length`.
pub(crate) fn read_root_length(value: Option<&str>, font_size: f32) -> LengthReading {
    let Some(raw) = value else {
        return LengthReading::Absent;
    };
    let trimmed = raw.trim();
    let Ok(length) = Length::from_str(trimmed) else {
        return if rustyprint_css::svg_urls::is_overflowing_positive_length(trimmed) {
            LengthReading::Huge
        } else {
            LengthReading::Invalid
        };
    };
    if length.number.is_nan() || length.number < 0.0 {
        return LengthReading::Invalid;
    }
    if !length.number.is_finite() {
        return LengthReading::Huge;
    }
    if length.number == 0.0 {
        return LengthReading::Zero;
    }
    let font = f64::from(font_size);
    let px = match length.unit {
        LengthUnit::None | LengthUnit::Px => length.number,
        LengthUnit::In => length.number * CSS_DPI,
        LengthUnit::Cm => length.number * CSS_DPI / 2.54,
        LengthUnit::Mm => length.number * CSS_DPI / 25.4,
        LengthUnit::Pt => length.number * CSS_DPI / 72.0,
        LengthUnit::Pc => length.number * CSS_DPI / 6.0,
        LengthUnit::Em => length.number * font,
        LengthUnit::Ex => length.number * font / 2.0,
        LengthUnit::Percent => {
            let pct = length.number as f32;
            return if pct.is_finite() && pct <= MAX_COORDINATE {
                LengthReading::Percent(pct)
            } else {
                LengthReading::Huge
            };
        }
    };
    let px_f32 = px as f32;
    if !px_f32.is_finite() || px_f32 > MAX_COORDINATE {
        return LengthReading::Huge;
    }
    if px_f32 == 0.0 {
        return LengthReading::Zero;
    }
    LengthReading::Definite(px_f32)
}

/// Result of reading a root `<svg>` `viewBox` attribute.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum ViewBoxReading {
    Absent,
    Valid { w: f32, h: f32 },
    Zero,
    Huge,
    Invalid,
}

/// Whether a root `<svg>` `viewBox` attribute establishes an effective (valid, zero, or huge)
/// `viewBox` rather than being absent or invalid (which SVG 2 ignores, falling back to the
/// element's viewport with 1:1 user units).
pub(crate) fn has_effective_view_box(value: Option<&str>) -> bool {
    match read_view_box(value) {
        ViewBoxReading::Valid { .. } | ViewBoxReading::Zero | ViewBoxReading::Huge => true,
        ViewBoxReading::Absent | ViewBoxReading::Invalid => false,
    }
}

fn read_view_box(value: Option<&str>) -> ViewBoxReading {
    let Some(raw) = value else {
        return ViewBoxReading::Absent;
    };
    let trimmed = raw.trim();
    let (x, y, w, h) = match ViewBox::from_str(trimmed) {
        Ok(vb) => (vb.x, vb.y, vb.w, vb.h),
        Err(_) => {
            // `svgtypes::ViewBox::from_str` rejects `w == 0` or `h == 0`, whereas SVG 2 treats a
            // zero viewBox axis as valid (disabling rendering with no warning). Read the four
            // numbers with `svgtypes::NumberListParser` to distinguish zero from negative/invalid.
            let mut nums = [0.0_f64; 4];
            let mut count = 0usize;
            for item in svgtypes::NumberListParser::from(trimmed) {
                let Ok(n) = item else {
                    return ViewBoxReading::Invalid;
                };
                if count >= 4 {
                    return ViewBoxReading::Invalid;
                }
                if let Some(slot) = nums.get_mut(count) {
                    *slot = n;
                }
                count += 1;
            }
            if count != 4 {
                return ViewBoxReading::Invalid;
            }
            (nums[0], nums[1], nums[2], nums[3])
        }
    };
    if x.is_nan() || y.is_nan() || w.is_nan() || h.is_nan() || w < 0.0 || h < 0.0 {
        return ViewBoxReading::Invalid;
    }
    if !x.is_finite() || !y.is_finite() || !w.is_finite() || !h.is_finite() {
        return ViewBoxReading::Huge;
    }
    let coords = [x as f32, y as f32, w as f32, h as f32];
    if coords
        .iter()
        .any(|c| !c.is_finite() || c.abs() > MAX_COORDINATE)
    {
        return ViewBoxReading::Huge;
    }
    if w == 0.0 || h == 0.0 || coords[2] == 0.0 || coords[3] == 0.0 {
        return ViewBoxReading::Zero;
    }
    ViewBoxReading::Valid {
        w: coords[2],
        h: coords[3],
    }
}

/// What the root `<svg>` sizing analysis produces.
#[derive(Debug, Clone)]
pub(crate) struct RootSizing {
    pub intrinsic: IntrinsicSize,
    pub fit: Option<Fit>,
    /// True when the SVG renders nothing by SVG rules (`width="0"`, `height="0"`, or zero
    /// `viewBox` axis) — valid, with no warning.
    pub empty: bool,
    /// True when `usvg` should convert the root without `width`/`height` attributes so the
    /// resulting tree stays in `viewBox` space without baked-in aspect-ratio distortion.
    pub strip_root_size: bool,
    /// True when there is no `viewBox` and no fixed scaling box, so the drawing paints at
    /// 1:1 CSS pixels rather than scaling from `tree.size()`.
    pub unscaled: bool,
    /// Warnings for degenerate root `width`, `height`, `viewBox` or `preserveAspectRatio`.
    pub warnings: Vec<SvgWarning>,
}

/// Analyses the root `<svg>` element's `width`, `height`, `viewBox` and `preserveAspectRatio`.
pub(crate) fn analyze_root(root: roxmltree::Node<'_, '_>, font_size: f32) -> RootSizing {
    let mut warnings = Vec::new();
    let push_warn = |warnings: &mut Vec<SvgWarning>, w: SvgWarning| {
        if !warnings.contains(&w) {
            warnings.push(w);
        }
    };

    let width_raw = refs::usvg_attr(root, "width").map(|a| a.value());
    let height_raw = refs::usvg_attr(root, "height").map(|a| a.value());
    let view_box_raw = refs::usvg_attr(root, "viewBox").map(|a| a.value());
    let par_raw = refs::usvg_attr(root, "preserveAspectRatio").map(|a| a.value());

    let w_read = read_root_length(width_raw, font_size);
    let h_read = read_root_length(height_raw, font_size);
    let vb_read = read_view_box(view_box_raw);

    for reading in [w_read, h_read] {
        match reading {
            LengthReading::Huge => push_warn(&mut warnings, SvgWarning::CoordinateLeftOut),
            LengthReading::Invalid => push_warn(&mut warnings, SvgWarning::UnreadableValue),
            LengthReading::Absent
            | LengthReading::Definite(_)
            | LengthReading::Percent(_)
            | LengthReading::Zero => {}
        }
    }
    match vb_read {
        ViewBoxReading::Huge => push_warn(&mut warnings, SvgWarning::CoordinateLeftOut),
        ViewBoxReading::Invalid => push_warn(&mut warnings, SvgWarning::UnreadableValue),
        ViewBoxReading::Absent | ViewBoxReading::Valid { .. } | ViewBoxReading::Zero => {}
    }

    // Zero dimensions or zero viewBox disable rendering per SVG 2, with no warning.
    let zero = matches!(w_read, LengthReading::Zero)
        || matches!(h_read, LengthReading::Zero)
        || matches!(vb_read, ViewBoxReading::Zero);
    // Extreme/invalid root dimensions or huge viewBox that would overflow layout or PDF
    // leave the SVG empty with the warning recorded above.
    let unusable_size = matches!(w_read, LengthReading::Huge | LengthReading::Invalid)
        || matches!(h_read, LengthReading::Huge | LengthReading::Invalid)
        || matches!(vb_read, ViewBoxReading::Huge);

    let width = match w_read {
        LengthReading::Definite(w) => Some(w),
        LengthReading::Zero => Some(0.0),
        LengthReading::Absent
        | LengthReading::Percent(_)
        | LengthReading::Huge
        | LengthReading::Invalid => None,
    };
    let height = match h_read {
        LengthReading::Definite(h) => Some(h),
        LengthReading::Zero => Some(0.0),
        LengthReading::Absent
        | LengthReading::Percent(_)
        | LengthReading::Huge
        | LengthReading::Invalid => None,
    };

    let (view_box, ratio, fit) = match vb_read {
        ViewBoxReading::Valid { w: vw, h: vh } => {
            let par = match par_raw {
                Some(raw) => match PreserveAspectRatio::parse(raw) {
                    Some(parsed) => parsed,
                    None => {
                        push_warn(&mut warnings, SvgWarning::UnreadableValue);
                        PreserveAspectRatio::Align {
                            x: Alignment::Mid,
                            y: Alignment::Mid,
                            scale: MeetOrSlice::Meet,
                        }
                    }
                },
                None => PreserveAspectRatio::Align {
                    x: Alignment::Mid,
                    y: Alignment::Mid,
                    scale: MeetOrSlice::Meet,
                },
            };
            let fit = match par {
                PreserveAspectRatio::Stretch => None,
                PreserveAspectRatio::Align { x, y, scale } => Some(Fit {
                    align: (x.fraction(), y.fraction()),
                    slice: match scale {
                        MeetOrSlice::Meet => false,
                        MeetOrSlice::Slice => true,
                    },
                }),
            };
            let ratio = match (width, height) {
                (Some(w), Some(h)) if w > 0.0 && h > 0.0 => Some(w / h),
                _ => Some(vw / vh),
            };
            (Some((vw, vh)), ratio, fit)
        }
        ViewBoxReading::Absent
        | ViewBoxReading::Zero
        | ViewBoxReading::Huge
        | ViewBoxReading::Invalid => {
            let ratio = match (width, height) {
                (Some(w), Some(h)) if w > 0.0 && h > 0.0 => Some(w / h),
                _ => None,
            };
            (None, ratio, None)
        }
    };

    let has_percent =
        matches!(w_read, LengthReading::Percent(_)) || matches!(h_read, LengthReading::Percent(_));
    let mismatched_ratio = match (width, height, view_box) {
        (Some(w), Some(h), Some((vw, vh))) if w > 0.0 && h > 0.0 => {
            let r_size = w / h;
            let r_vb = vw / vh;
            (r_size - r_vb).abs() > 1.0e-4 * r_size.max(r_vb)
        }
        _ => false,
    };
    let strip_root_size = view_box.is_some() && (mismatched_ratio || has_percent);
    let unscaled = view_box.is_none() && (width.is_none() || height.is_none());

    RootSizing {
        intrinsic: IntrinsicSize {
            width,
            height,
            ratio,
        },
        fit,
        empty: zero || unusable_size,
        strip_root_size,
        unscaled,
        warnings,
    }
}

/// Removes root `width` and `height` attributes (in the SVG or empty namespace) from the
/// root `<svg>` start tag of `xml_text` so `usvg` converts the tree in `viewBox` space.
pub(crate) fn strip_root_size_attrs(
    xml_text: &str,
    root: roxmltree::Node<'_, '_>,
) -> Option<String> {
    let mut ranges: Vec<std::ops::Range<usize>> = root
        .attributes()
        .filter(|attr| {
            matches!(attr.name(), "width" | "height")
                && matches!(attr.namespace(), None | Some("http://www.w3.org/2000/svg"))
        })
        .map(|attr| attr.range())
        .collect();
    if ranges.is_empty() {
        return None;
    }
    ranges.sort_by_key(|r| r.start);
    let mut out = String::with_capacity(xml_text.len());
    let mut cursor = 0usize;
    for range in ranges {
        let before = xml_text.get(cursor..range.start)?;
        out.push_str(before);
        out.push(' ');
        cursor = range.end;
    }
    let tail = xml_text.get(cursor..)?;
    out.push_str(tail);
    Some(out)
}

/// Inserts explicit root `width` and `height` attributes on the root `<svg>` start tag of
/// `xml_text` so `usvg` resolves percentage lengths on child shapes against `(width, height)`.
/// Assumes `root` has no `width` or `height` attributes already.
pub(crate) fn set_root_viewport(
    xml_text: &str,
    root: roxmltree::Node<'_, '_>,
    width: f32,
    height: f32,
) -> Option<String> {
    if !(width > 0.0 && height > 0.0 && width.is_finite() && height.is_finite()) {
        return None;
    }
    let start = root.range().start;
    let tail = xml_text.get(start..)?;
    let name_end = tail.find(|c: char| c.is_ascii_whitespace() || matches!(c, '>' | '/'))?;
    let insert_at = start.checked_add(name_end)?;
    let head = xml_text.get(..insert_at)?;
    let rest = xml_text.get(insert_at..)?;
    Some(format!(r#"{head} width="{width}" height="{height}"{rest}"#))
}
