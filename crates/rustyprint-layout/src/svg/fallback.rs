//! Unified SVG-to-pixel fallback route.
//!
//! Every place the engine turns an SVG into pixels — `<img>`, inline `<svg>`, CSS images
//! (`background-image`, `list-style-image`, `border-image-source`, `content`), cropped CSS
//! media fragments (`#xywh=`), CSS image functions (`image(rtl)`), deferred viewport SVGs, and
//! direct `Image::decode` — passes through this module and shares one resolution rule, one
//! pixel- and glyph-charging discipline, one set of intermediate-memory and filter ceilings,
//! and one renderer-failure pre-check.
//!
//! # Resolution rule
//!
//! Given a displayed CSS box `(width, height)` (independent of page position `(x, y)`):
//! 1. If `max_image_pixels == 0`, refuse immediately.
//! 2. Start with `scale = SCALE` (`4.0` device pixels per CSS pixel, 384 DPI at 96 CSS px/in),
//!    capped so the longer side is at most `MAX_LONG_SIDE` (`4096.0` pixels):
//!    `scale = 4.0_f64.min(4096.0 / width.max(height))`.
//! 3. If the unrounded area `(width * scale) * (height * scale)` exceeds `max_image_pixels`,
//!    scale both axes proportionally by `sqrt(max_image_pixels / area)`.
//! 4. Round **down** (`floor`) on each axis and clamp to `[1, 4096]`.
//! 5. Check `u64::from(pixel_width).checked_mul(u64::from(pixel_height)) <= max_image_pixels`
//!    after rounding; refuse if it overflows or exceeds `max_image_pixels`.

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use resvg::{tiny_skia, usvg};

use crate::display::Rect;
use crate::images::{Fit, Image, Images};
use crate::raster::Raster;

use super::error::{Source, SvgError, SvgWarning};
use super::limits::{FallbackCharge, PixelBudget, SvgBudget, SvgLimit};

/// Summary of SVG-derived raster images committed to the rendered document.
///
/// The reporting unit is the rendered fallback image (and each distinct embedded raster `<image>`
/// inside a vector SVG): an image that is rendered once is counted once and its pixels once,
/// however many times and with whatever placement settings (such as interpolation or
/// `image-rendering`) it appears in the PDF.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SvgFallbacks {
    /// Number of distinct rendered SVG-derived raster images (counted once per rendered image,
    /// regardless of repeat placements or PDF placement settings).
    pub count: u64,
    /// Total pixel area (`width * height`) across those distinct rendered images (counted once
    /// per rendered image).
    pub pixels: u64,
}

/// Deduplicating document-level tracker for [`SvgFallbacks`].
#[derive(Debug, Default)]
pub(crate) struct FallbackTracker {
    seen: Mutex<HashSet<usize>>,
    count: AtomicU64,
    pixels: AtomicU64,
}

impl FallbackTracker {
    /// Records one committed SVG-derived raster image, counting each distinct `Arc<Image>` once.
    pub(crate) fn record(&self, image: &Arc<Image>) {
        let ptr = Arc::as_ptr(image) as usize;
        let Ok(mut seen) = self.seen.lock() else {
            return;
        };
        if seen.insert(ptr) {
            let px = u64::from(image.width).saturating_mul(u64::from(image.height));
            self.count.fetch_add(1, Ordering::Relaxed);
            self.pixels.fetch_add(px, Ordering::Relaxed);
        }
    }

    /// Totals recorded so far.
    pub(crate) fn totals(&self) -> SvgFallbacks {
        SvgFallbacks {
            count: self.count.load(Ordering::Relaxed),
            pixels: self.pixels.load(Ordering::Relaxed),
        }
    }
}

/// Device pixels drawn per CSS pixel of the displayed SVG box (384 DPI at 96 CSS px/in).
pub(crate) const SCALE: f32 = 4.0;
/// Upper bound in pixels along the longer side of any fallback pixmap.
pub(crate) const MAX_LONG_SIDE: f32 = 4096.0;

/// Maximum number of `<filter>` applications chained on a single group.
pub(crate) const MAX_FILTERS_PER_GROUP: usize = 8;
/// Maximum number of primitives inside a single `<filter>`.
pub(crate) const MAX_FILTER_PRIMITIVES: usize = 16;
/// Maximum total filter primitives inspected across a single SVG render.
pub(crate) const MAX_SVG_FILTER_PRIMITIVES: usize = 64;
/// Maximum scaled Gaussian blur / drop-shadow `stdDeviation` in device pixels.
pub(crate) const MAX_BLUR_STD_DEV: f32 = 256.0;
/// Maximum scaled `feMorphology` radius in device pixels.
pub(crate) const MAX_MORPHOLOGY_RADIUS: f32 = 32.0;
/// Maximum rows or columns of an `feConvolveMatrix` kernel.
pub(crate) const MAX_CONVOLVE_ORDER: u32 = 15;
/// Maximum total entries (`rows * cols`) of an `feConvolveMatrix` kernel.
pub(crate) const MAX_CONVOLVE_ENTRIES: u32 = 81;
/// Maximum `numOctaves` of an `feTurbulence` primitive.
pub(crate) const MAX_TURBULENCE_OCTAVES: u32 = 10;
/// Maximum pixel area of a single `<pattern>` tile pixmap (4096 × 4096 = 64 MiB RGBA).
pub(crate) const MAX_PATTERN_TILE_PIXELS: u64 = 16_777_216;
/// Maximum pixel area of a single `<filter>` region pixmap (30 MP; smallest clean round ceiling
/// with clear margin over the full representative set, whose peak is 24.17 MP for the default
/// 120% filter region on a full-bleed 4096 × 4096 fallback).
pub(crate) const MAX_FILTER_REGION_PIXELS: u64 = 30_000_000;
/// Maximum ratio of a filter region's scaled area to the output fallback's pixel area.
pub(crate) const MAX_FILTER_REGION_MULTIPLIER: u64 = 16;
/// Floor for the relative filter region allowance so small icons with drop shadows still fit.
pub(crate) const MIN_FILTER_REGION_ALLOWANCE: u64 = 262_144;
/// Multiplier applied to `min(max_image_pixels, max_svg_pixels)` so lowering either configured
/// pixel limit scales the intermediate buffer ceiling down proportionally for smaller machines.
pub(crate) const INTERMEDIATE_LIMIT_MULTIPLIER: u64 = 4;
/// Floor for the scaled intermediate buffer ceiling (4 MP ≈ 16 MiB RGBA) so small filtered or
/// masked SVGs remain drawable under tight per-document pixel budgets.
pub(crate) const MIN_INTERMEDIATE_ALLOWANCE: u64 = 4_000_000;
/// Hard upper bound on estimated peak live intermediate RGBA pixels during a single
/// `resvg::render` call (256 MP ≈ 1 GiB RGBA; equals `4 × 64_000_000` default `max_svg_pixels`
/// and is the smallest round ceiling with clear margin over the full representative set, whose
/// peak is 234.3 MP for a 5-primitive composite at 4096 × 4096).
pub(crate) const MAX_INTERMEDIATE_PIXELS: u64 = 256_000_000;
/// Maximum cumulative estimated filter, pattern, layer, and path-geometry operations during a
/// single `resvg::render` call (1.8 B ops; smallest clean ceiling with a clear 1.14× margin over
/// the heaviest representative drawing `max-1024x1024/morphology-r2` at 1,581.6 M ops, and >2.5×
/// over every other representative drawing).
pub(crate) const MAX_WORK_OPS: u64 = 1_800_000_000;
/// Work-budget weight per pixel of each rendered `<pattern>` tile (`resvg-0.50.0/src/path.rs:179-207`
/// re-renders tiles from scratch on every use; at weight 12, cumulative pattern tiles are capped
/// at 150 MP when no filters are present).
pub(crate) const PATTERN_WORK_WEIGHT: u64 = 12;
/// Minimum per-tile work charge so deeply nested tiny-tile pattern fan-outs still hit the budget
/// quickly.
pub(crate) const PATTERN_BASE_OPS: u64 = 4_096;
/// Work-budget weight per pixel of each allocated intermediate layer, clip, mask, or nested SVG
/// pixmap so repeated layers inside patterns cannot bypass the work ceiling.
pub(crate) const LAYER_WORK_WEIGHT: u64 = 4;
/// Estimated peak memory per dash entry produced by `tiny-skia` dash and stroke expansion,
/// expressed in 4-byte RGBA-equivalent pixels (`256 px = 1,024 B/dash`, covering the measured
/// ~877 B/dash peak with round caps while keeping ordinary dashed drawings below 0.2% of the
/// default ceiling).
pub(crate) const DASH_MEMORY_PIXELS: u64 = 256;
/// Work-budget weight per dash entry for butt caps (measured ~0.31–0.64 µs/dash).
pub(crate) const DASH_WORK_WEIGHT_BUTT: u64 = 400;
/// Work-budget weight per dash entry for square caps (measured ~1.70–5.93 µs/dash).
pub(crate) const DASH_WORK_WEIGHT_SQUARE: u64 = 3_000;
/// Work-budget weight per dash entry for round caps (measured ~4.53–23.50 µs/dash).
pub(crate) const DASH_WORK_WEIGHT_ROUND: u64 = 6_000;
/// Work-budget weight per straight line/close segment for filled or clipped paths (measured
/// ~0.22–0.78 µs/segment).
pub(crate) const FILL_LINE_SEGMENT_OPS: u64 = 250;
/// Work-budget weight per quadratic/cubic curve segment for filled or clipped paths (measured
/// ~0.84–0.92 µs/segment).
pub(crate) const FILL_CURVE_SEGMENT_OPS: u64 = 1_200;
/// Work-budget weight per straight line/close segment for stroked paths (measured ~1.18–1.50
/// µs/segment with butt/miter caps and joins).
pub(crate) const STROKE_LINE_SEGMENT_OPS: u64 = 500;
/// Work-budget weight per quadratic/cubic curve segment for stroked paths (measured ~4.75–8.95
/// µs/segment with butt/miter caps and joins).
pub(crate) const STROKE_CURVE_SEGMENT_OPS: u64 = 2_400;
/// Additional work-budget weight per segment on stroked paths using round caps or round joins,
/// which expand into semicircular arc segments during stroke-to-fill conversion.
pub(crate) const STROKE_ROUND_SEGMENT_EXTRA_OPS: u64 = 600;
/// Largest device size, in pixels, of a stroked curve the pixel route accepts: the larger side
/// of its control points' bounding box plus the stroke width, scaled by the stroke resolution
/// scale. Larger stroked curves can expand into very large outlines inside `tiny-skia`'s
/// stroker and are refused before rendering with the work-limit warning.
pub(crate) const MAX_STROKED_CURVE_DEVICE_PX: f64 = 65_536.0;

/// Computes the effective intermediate-buffer pixel ceiling from the configured `max_image_pixels`
/// and optional document `max_svg_pixels`, scaling down when a caller lowers either limit while
/// capping at [`MAX_INTERMEDIATE_PIXELS`] and keeping a small floor for tiny filtered icons.
fn effective_intermediate_limit(max_image_pixels: u64, max_svg_pixels: Option<u64>) -> u64 {
    let configured = match max_svg_pixels {
        Some(svg_max) => max_image_pixels.min(svg_max),
        None => max_image_pixels,
    };
    configured
        .saturating_mul(INTERMEDIATE_LIMIT_MULTIPLIER)
        .clamp(MIN_INTERMEDIATE_ALLOWANCE, MAX_INTERMEDIATE_PIXELS)
}

/// Units of a `#xywh=` spatial media fragment (Media Fragments URI 1.0 § 4.2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MediaFragmentUnit {
    Pixel,
    Percent,
}

/// A parsed `#xywh=` spatial media fragment attached to a CSS SVG image URL.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct SvgCrop {
    pub unit: MediaFragmentUnit,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl SvgCrop {
    /// Resolves and clamps the crop rectangle into SVG CSS coordinates `[x, y, w, h]` against
    /// `base_size`. Returns `None` if the clamped region has zero area.
    pub(crate) fn resolve(self, base_size: (f32, f32)) -> Option<[f32; 4]> {
        let (sw, sh) = base_size;
        if !(sw.is_finite() && sh.is_finite() && sw > 0.0 && sh > 0.0) {
            return None;
        }
        let [x, y, w, h] = match self.unit {
            MediaFragmentUnit::Pixel => [self.x, self.y, self.w, self.h],
            MediaFragmentUnit::Percent => [
                self.x * sw / 100.0,
                self.y * sh / 100.0,
                self.w * sw / 100.0,
                self.h * sh / 100.0,
            ],
        };
        let x = x.min(sw);
        let y = y.min(sh);
        let w = w.min(sw - x);
        let h = h.min(sh - y);
        (w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0).then_some([x, y, w, h])
    }
}

/// Parses a `#xywh=[pixel:|percent:]x,y,w,h` spatial media fragment.
pub(crate) fn parse_crop(fragment: &str) -> Option<SvgCrop> {
    let value = fragment
        .split('&')
        .find_map(|part| part.strip_prefix("xywh="))?;
    let (unit, numbers) = if let Some(rest) = value.strip_prefix("percent:") {
        (MediaFragmentUnit::Percent, rest)
    } else {
        (
            MediaFragmentUnit::Pixel,
            value.strip_prefix("pixel:").unwrap_or(value),
        )
    };
    let parsed: Vec<f32> = numbers
        .split(',')
        .map(|n| {
            n.trim()
                .parse::<f32>()
                .ok()
                .filter(|v| v.is_finite() && *v >= 0.0)
        })
        .collect::<Option<_>>()?;
    let [x, y, w, h] = <[f32; 4]>::try_from(parsed).ok()?;
    Some(SvgCrop { unit, x, y, w, h })
}

/// Why [`compute_pixel_size`] refused to allocate a fallback pixmap.
enum PixelSizeError {
    TooManyPixels {
        width: f32,
        height: f32,
        max_pixels: u64,
    },
    NotDrawable {
        width: f32,
        height: f32,
    },
}

impl From<PixelSizeError> for SvgError {
    fn from(error: PixelSizeError) -> Self {
        match error {
            PixelSizeError::TooManyPixels {
                width,
                height,
                max_pixels,
            } => Self::TooManyPixels {
                width,
                height,
                max_pixels,
            },
            PixelSizeError::NotDrawable { width, height } => Self::NotDrawable { width, height },
        }
    }
}

/// Computes the fallback pixmap dimensions `(pixel_width, pixel_height, total_pixels)` for a
/// displayed CSS size `(width, height)` under `max_pixels` (`max_image_pixels`), following the
/// single documented resolution rule.
fn compute_pixel_size(
    width: f32,
    height: f32,
    max_pixels: u64,
) -> Result<(u32, u32, u64), PixelSizeError> {
    if !(width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0) {
        return Err(PixelSizeError::NotDrawable { width, height });
    }
    if max_pixels == 0 {
        return Err(PixelSizeError::TooManyPixels {
            width,
            height,
            max_pixels,
        });
    }
    let w = f64::from(width);
    let h = f64::from(height);
    let max_side = f64::from(MAX_LONG_SIDE);
    let mut scale = f64::from(SCALE).min(max_side / w.max(h));
    if !scale.is_finite() || scale <= 0.0 {
        return Err(PixelSizeError::NotDrawable { width, height });
    }
    let est = (w * scale) * (h * scale);
    if !est.is_finite() || est <= 0.0 {
        return Err(PixelSizeError::NotDrawable { width, height });
    }
    if est > max_pixels as f64 {
        scale *= (max_pixels as f64 / est).sqrt();
        if !scale.is_finite() || scale <= 0.0 {
            return Err(PixelSizeError::TooManyPixels {
                width,
                height,
                max_pixels,
            });
        }
    }
    // Round down on each axis so rounding never pushes a legal size past `max_pixels`,
    // clamped to [1, MAX_LONG_SIDE], then re-check the exact integer product against
    // `max_pixels` so e.g. 100×1 under limit 10 (31×1 = 31 > 10) is refused.
    let iw = (w * scale).floor().clamp(1.0, max_side) as u32;
    let ih = (h * scale).floor().clamp(1.0, max_side) as u32;
    let pixels = u64::from(iw)
        .checked_mul(u64::from(ih))
        .ok_or(PixelSizeError::TooManyPixels {
            width,
            height,
            max_pixels,
        })?;
    if pixels > max_pixels {
        return Err(PixelSizeError::TooManyPixels {
            width,
            height,
            max_pixels,
        });
    }
    Ok((iw, ih, pixels))
}

/// Cache key for a rendered fallback pixmap within a prepared SVG's `RasterSource`.
///
/// Captures pixel dimensions and the normalized local content transform `(sx, sy, dx, dy)`
/// relative to `(0, 0)`, distinguishing sizes, crops, flips, aspect fits, stretches, and
/// `overflow: visible` extents while staying independent of page `(x, y)` placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FallbackKey {
    pub size: (u32, u32),
    pub transform: [u32; 4],
}

impl FallbackKey {
    pub(crate) fn new(size: (u32, u32), local: (f32, f32, f32, f32)) -> Self {
        Self {
            size,
            transform: [
                (local.0 + 0.0).to_bits(),
                (local.1 + 0.0).to_bits(),
                (local.2 + 0.0).to_bits(),
                (local.3 + 0.0).to_bits(),
            ],
        }
    }
}

#[derive(Debug, Clone)]
enum CachedEntry {
    Drawn {
        image: Arc<Image>,
        /// Non-fatal B1 warnings waiting to be emitted once a render with `images = Some(..)`
        /// occurs (e.g. if the first call came from `shape-outside` with `images = None`).
        pending_warnings: Vec<SvgWarning>,
    },
    PixelsUsedUp,
    RefusedLimit(SvgWarning),
    RefusedCharge,
    RefusedGlyphs,
    NotDrawable,
}

/// Shared rasterisation state for a prepared `usvg::Tree`.
///
/// Used both for SVGs that always render to pixels (`Content::Pixels`, with a `FallbackCharge`)
/// and for pure-vector SVGs (`Content::Items`, with `charge: None`) when a CSS `#xywh=` crop
/// or `image(rtl)` flip asks for pixels.
#[derive(Debug)]
pub(crate) struct RasterSource {
    tree: Box<usvg::Tree>,
    /// Glyph count of `tree` (charged per additional distinct rasterisation).
    glyphs: u64,
    natural: (f32, f32),
    shape_only: bool,
    fit: Option<Fit>,
    max_pixels: u64,
    pixel_budget: Arc<PixelBudget>,
    svg_budget: Arc<SvgBudget>,
    drawn: Mutex<Vec<(FallbackKey, CachedEntry)>>,
    /// Preparation charge for `Content::Pixels` (covers the first rasterisation).
    charge: Option<Arc<FallbackCharge>>,
    /// Whether the first rasterisation covered by `charge` has already occurred.
    first_raster_done: AtomicBool,
}

impl RasterSource {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        tree: Box<usvg::Tree>,
        glyphs: u64,
        natural: (f32, f32),
        shape_only: bool,
        fit: Option<Fit>,
        max_pixels: u64,
        pixel_budget: Arc<PixelBudget>,
        svg_budget: Arc<SvgBudget>,
        charge: Option<Arc<FallbackCharge>>,
    ) -> Self {
        Self {
            tree,
            glyphs,
            natural,
            shape_only,
            fit,
            max_pixels,
            pixel_budget,
            svg_budget,
            drawn: Mutex::new(Vec::new()),
            charge,
            first_raster_done: AtomicBool::new(false),
        }
    }

    pub(crate) fn charge(&self) -> Option<&Arc<FallbackCharge>> {
        self.charge.as_ref()
    }

    pub(crate) fn has_drawn(&self) -> bool {
        self.first_raster_done.load(Ordering::Acquire)
    }

    /// Computes the unclipped painted extent of `tree` in local destination coordinates
    /// relative to `(0, 0)`, unioned with `origin_rect`, for `overflow: visible` inline `<svg>`.
    /// Returns `Ok(None)` if the painted extent overflows drawable coordinates, or `Err(warning)`
    /// if a stroked curve exceeds [`MAX_STROKED_CURVE_DEVICE_PX`] before `usvg` computes its
    /// stroke bounding box.
    pub(crate) fn overflow_extent(
        &self,
        origin_rect: Rect,
        local: (f32, f32, f32, f32),
    ) -> Result<Option<Rect>, SvgWarning> {
        check_tree_stroked_curves(self.tree.root(), &mut HashSet::new())?;
        let Some(bbox) = self.tree.root().abs_layer_bounding_box() else {
            return Ok(Some(origin_rect));
        };
        let (lx, ly, dx, dy) = local;
        let x0 = bbox.left() * lx + dx;
        let x1 = bbox.right() * lx + dx;
        let y0 = bbox.top() * ly + dy;
        let y1 = bbox.bottom() * ly + dy;
        let min_x = x0.min(x1).min(origin_rect.x);
        let min_y = y0.min(y1).min(origin_rect.y);
        let max_x = x0.max(x1).max(origin_rect.right());
        let max_y = y0.max(y1).max(origin_rect.bottom());
        let extent = Rect::new(min_x, min_y, max_x - min_x, max_y - min_y);
        if !extent.x.is_finite()
            || !extent.y.is_finite()
            || !extent.width.is_finite()
            || !extent.height.is_finite()
            || extent.width <= 0.0
            || extent.height <= 0.0
            || extent.x.abs().max(extent.y.abs()) > crate::display::MAX_COORDINATE
            || extent.width > crate::display::MAX_COORDINATE
            || extent.height > crate::display::MAX_COORDINATE
        {
            return Ok(None);
        }
        Ok(Some(extent))
    }

    /// Renders the SVG into a bounded pixmap for a displayed CSS size `(width, height)` with
    /// local content transform `local = (lx, ly, dx, dy)` relative to `(0, 0)`.
    ///
    /// Enforces the single resolution rule, `max_image_pixels`, cumulative `max_svg_pixels`,
    /// per-rasterisation `max_svg_glyphs`, intermediate-memory and filter/pattern ceilings,
    /// renderer-failure warnings, and render deadlines. Reserves before allocating and rolls
    /// back all reservations on any refusal.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn render(
        &self,
        display_size: (f32, f32),
        local: (f32, f32, f32, f32),
        already_used: bool,
        url: Option<&Arc<str>>,
        images: Option<&Images>,
    ) -> Option<Arc<Image>> {
        let (width, height) = display_size;
        let source = match url {
            Some(url) => Source::File(url),
            None => Source::Element,
        };
        let warn = |warning: &SvgWarning| {
            if let Some(images) = images {
                images.warn(warning.text_in(source));
            }
        };
        let warn_glyphs = || {
            if let Some(images) = images {
                let err = SvgError::LimitExceeded {
                    limit: SvgLimit::Glyphs,
                    max: self.svg_budget.configured().glyphs,
                };
                let message = match url {
                    Some(url) => format!("could not draw image `{url}`: {err}"),
                    None => format!("could not draw an `<svg>` element: {err}"),
                };
                images.warn(message);
            }
        };
        let (pw, ph, pixels) = match compute_pixel_size(width, height, self.max_pixels) {
            Ok(dims) => dims,
            Err(PixelSizeError::TooManyPixels { max_pixels, .. }) => {
                if let Some(charge) = &self.charge {
                    charge.give_back();
                }
                warn(&SvgWarning::FallbackOverImageLimit { max_pixels });
                return None;
            }
            Err(PixelSizeError::NotDrawable { .. }) => {
                if let Some(charge) = &self.charge {
                    charge.give_back();
                }
                return None;
            }
        };
        let key = FallbackKey::new((pw, ph), local);
        let mut drawn = self.drawn.lock().ok()?;
        if let Some((_, entry)) = drawn.iter_mut().find(|(known, _)| *known == key) {
            match entry {
                CachedEntry::Drawn {
                    image,
                    pending_warnings,
                } => {
                    if images.is_some() && !pending_warnings.is_empty() {
                        for warning in pending_warnings.drain(..) {
                            warn(&warning);
                        }
                    }
                    return Some(image.clone());
                }
                CachedEntry::PixelsUsedUp => {
                    self.pixel_budget.note_refused_at(url.cloned());
                    return None;
                }
                CachedEntry::RefusedLimit(warning) => {
                    warn(warning);
                    return None;
                }
                CachedEntry::RefusedCharge => {
                    if let Some(charge) = &self.charge {
                        charge.refuse_at(url.cloned());
                    }
                    return None;
                }
                CachedEntry::RefusedGlyphs => {
                    warn_glyphs();
                    return None;
                }
                CachedEntry::NotDrawable => return None,
            }
        }
        // Preparation charges given back and refused when previously attempted: record URL.
        if let Some(charge) = &self.charge
            && charge.refused().is_some()
        {
            charge.refuse_at(url.cloned());
            return None;
        }
        let (sx, sy) = (pw as f32 / width, ph as f32 / height);
        let (lx, ly, dx, dy) = local;
        let transform =
            tiny_skia::Transform::from_row(sx * lx, 0.0, 0.0, sy * ly, sx * dx, sy * dy);
        // Step 1: Pre-render inspection (pattern tiles, filter regions/parameters/chains,
        // intermediate buffers, embedded rasters, and renderer-failure warnings) BEFORE
        // allocating any pixmap or charging document budgets.
        let inspection = match inspect_tree(
            &self.tree,
            (pw, ph),
            transform,
            self.max_pixels,
            Some(self.pixel_budget.max()),
        ) {
            Ok(info) => info,
            Err(limit_warning) => {
                if let Some(charge) = &self.charge {
                    charge.give_back();
                }
                warn(&limit_warning);
                drawn.push((key, CachedEntry::RefusedLimit(limit_warning)));
                return None;
            }
        };
        // Step 2: Atomically reserve output pixels against `max_svg_pixels` BEFORE allocating.
        // For `Content::Pixels` (`charge.is_some()`), embedded rasters inside the fallback tree
        // were rolled back during preparation and are charged on the first rasterisation; for
        // `Content::Items` (`charge.is_none()`), embedded rasters were already committed on
        // preparation so they are not double-charged here.
        let embedded_pixels =
            if self.charge.is_some() && !self.first_raster_done.load(Ordering::Acquire) {
                inspection.embedded_raster_pixels
            } else {
                0
            };
        let total_needed = pixels.saturating_add(embedded_pixels);
        if !self.pixel_budget.take_for(total_needed, url.cloned()) {
            if let Some(charge) = &self.charge {
                charge.give_back();
            }
            drawn.push((key, CachedEntry::PixelsUsedUp));
            return None;
        }
        // Step 3: Allocate pixmap.
        let Some(pixmap) = tiny_skia::Pixmap::new(pw, ph) else {
            self.pixel_budget.release(total_needed);
            if let Some(charge) = &self.charge {
                charge.give_back();
            }
            drawn.push((key, CachedEntry::NotDrawable));
            return None;
        };
        // Step 4: Charge preparation (on first drawing after give-back) and per-rasterisation
        // glyphs (on 2nd+ distinct rasterisation, or when a vector SVG was already painted once).
        let needs_extra_glyphs = match &self.charge {
            Some(charge) => {
                if charge.draw().is_err() {
                    self.pixel_budget.release(total_needed);
                    charge.refuse_at(url.cloned());
                    drawn.push((key, CachedEntry::RefusedCharge));
                    return None;
                }
                self.first_raster_done.load(Ordering::Acquire)
            }
            None => already_used || self.first_raster_done.load(Ordering::Acquire),
        };
        let extra_glyphs = if needs_extra_glyphs { self.glyphs } else { 0 };
        if extra_glyphs > 0 && !self.svg_budget.take_raster_glyphs(extra_glyphs) {
            self.pixel_budget.release(total_needed);
            warn_glyphs();
            drawn.push((key, CachedEntry::RefusedGlyphs));
            return None;
        }
        // Step 5: Render with deadline checks before and after.
        rustyprint_dom::budget::check_deadline();
        let mut rendered = render_into_pixmap(&self.tree, pixmap, transform);
        rendered.natural = Some(self.natural);
        rendered.shape_only = self.shape_only;
        rendered.fit = self.fit;
        let image = Arc::new(rendered);
        rustyprint_dom::budget::check_deadline();
        self.first_raster_done.store(true, Ordering::Release);
        let pending_warnings = if images.is_some() {
            for warning in &inspection.warnings {
                warn(warning);
            }
            Vec::new()
        } else {
            inspection.warnings
        };
        drawn.push((
            key,
            CachedEntry::Drawn {
                image: image.clone(),
                pending_warnings,
            },
        ));
        Some(image)
    }
}

/// Standalone rasterisation for `Image::decode_within(bytes, max_pixels)` (outside a document
/// `Images` context), applying the exact same resolution rule, inspection ceilings, and
/// `resvg::render` path.
pub(crate) fn render_standalone(
    tree: &usvg::Tree,
    display_size: (f32, f32),
    local: (f32, f32, f32, f32),
    max_pixels: u64,
) -> Result<Image, SvgError> {
    let (width, height) = display_size;
    let (pw, ph, _pixels) = compute_pixel_size(width, height, max_pixels)?;
    let (sx, sy) = (pw as f32 / width, ph as f32 / height);
    let (lx, ly, dx, dy) = local;
    let transform = tiny_skia::Transform::from_row(sx * lx, 0.0, 0.0, sy * ly, sx * dx, sy * dy);
    if let Err(warning) = inspect_tree(tree, (pw, ph), transform, max_pixels, None) {
        return Err(SvgError::FallbackRefused(warning));
    }
    let Some(pixmap) = tiny_skia::Pixmap::new(pw, ph) else {
        return Err(SvgError::NotDrawable { width, height });
    };
    rustyprint_dom::budget::check_deadline();
    let image = render_into_pixmap(tree, pixmap, transform);
    rustyprint_dom::budget::check_deadline();
    Ok(image)
}

/// Renders `tree` into `pixmap` under `transform` and converts it to an [`Image`].
fn render_into_pixmap(
    tree: &usvg::Tree,
    mut pixmap: tiny_skia::Pixmap,
    transform: tiny_skia::Transform,
) -> Image {
    resvg::render(tree, transform, &mut pixmap.as_mut());
    let rect = Rect::new(0.0, 0.0, pixmap.width() as f32, pixmap.height() as f32);
    let raster = Raster {
        pixmap,
        rect,
        scale: 1.0,
    };
    raster.into_image()
}

/// Result of pre-render tree inspection.
struct Inspection {
    /// Non-fatal B1 renderer-failure warnings (e.g. zero-size pattern tile, filter outside image).
    warnings: Vec<SvgWarning>,
    /// Total pixel area of distinct embedded raster images inside the fallback tree.
    embedded_raster_pixels: u64,
    #[cfg(test)]
    work_ops: u64,
    #[cfg(test)]
    peak_intermediate: u64,
}

/// Simple, conservative pre-render inspection of `tree` at output size `(width, height)` under
/// `root_transform`.
///
/// Enforces memory ceilings (pattern tiles, filter regions, isolated layers, clips, masks,
/// embedded rasters) and CPU ceilings (filter primitive counts, blur/morphology radii,
/// convolution kernel size, turbulence octaves, cumulative filter ops), and detects simple
/// renderer failures where `resvg` would otherwise silently draw nothing.
///
/// Returns `Err(SvgWarning)` when a limit/ceiling is exceeded (the whole SVG must be refused
/// before rendering), or `Ok(Inspection)` with any non-fatal B1 warnings.
#[derive(Clone, Copy)]
struct Walk {
    transform: tiny_skia::Transform,
    visible: Option<tiny_skia::Rect>,
    target_px: u64,
    layer_bound: u64,
}

fn inspect_tree(
    tree: &usvg::Tree,
    output_size: (u32, u32),
    root_transform: tiny_skia::Transform,
    max_image_pixels: u64,
    max_svg_pixels: Option<u64>,
) -> Result<Inspection, SvgWarning> {
    let output_pixels = u64::from(output_size.0).saturating_mul(u64::from(output_size.1));
    // `resvg-0.50.0/src/lib.rs:39,86-97` sets `max_bbox` to `5w × 5h`; starting at the enclosing
    // square `(5 * max(w, h))^2` keeps `max(W, H) <= sqrt(layer_bound)` under rotations/skews.
    let walk = Walk {
        transform: root_transform,
        visible: tiny_skia::Rect::from_xywh(0.0, 0.0, output_size.0 as f32, output_size.1 as f32),
        target_px: output_pixels,
        layer_bound: square_bound(output_size).saturating_mul(25),
    };
    let mut inspector = TreeInspector {
        output_size,
        output_pixels,
        max_image_pixels,
        max_intermediate: effective_intermediate_limit(max_image_pixels, max_svg_pixels),
        total_filter_primitives: 0,
        work_ops: 0,
        live_intermediate: output_pixels,
        #[cfg(test)]
        peak_intermediate: output_pixels,
        seen_rasters: HashSet::new(),
        embedded_raster_pixels: 0,
        warnings: Vec::new(),
    };
    // Stroke bounding boxes are computed lazily by a full stroke at scale 1 inside `usvg`
    // (`layer_bounding_box` / `stroke_bounding_box`); refuse oversized stroked curves before
    // anything asks for one.
    check_tree_stroked_curves(tree.root(), &mut HashSet::new())?;
    inspector.group(tree.root(), walk)?;
    Ok(Inspection {
        warnings: inspector.warnings,
        embedded_raster_pixels: inspector.embedded_raster_pixels,
        #[cfg(test)]
        work_ops: inspector.work_ops,
        #[cfg(test)]
        peak_intermediate: inspector.peak_intermediate,
    })
}

fn square_bound(dims: (u32, u32)) -> u64 {
    let side = u64::from(dims.0.max(dims.1));
    side.saturating_mul(side)
}

fn rect_pixels(rect: Option<tiny_skia::Rect>, cap: u64) -> u64 {
    let Some(r) = rect else {
        return 0;
    };
    let area = f64::from(r.width()).ceil().max(1.0) * f64::from(r.height()).ceil().max(1.0);
    if !area.is_finite() || area >= cap as f64 {
        cap
    } else {
        (area as u64).max(1)
    }
}

/// Extracts `inv_rest` (`resvg-0.50.0/src/render.rs:62-76`) for a filtered group.
fn filter_inv_rest(transform: tiny_skia::Transform) -> Option<tiny_skia::Transform> {
    let sx = transform.sx.hypot(transform.ky);
    let sy = transform.kx.hypot(transform.sy);
    if !sx.is_finite() || !sy.is_finite() || sx == 0.0 || sy == 0.0 {
        return None;
    }
    tiny_skia::Transform::from_row(
        transform.sx / sx,
        transform.ky / sx,
        transform.kx / sy,
        transform.sy / sy,
        0.0,
        0.0,
    )
    .invert()
}

/// Monotonically grows `layer_bound` for `max_bbox.transform(inv_rest).round_out()`
/// (`resvg-0.50.0/src/render.rs:78`), using `g = max(|a|+|c|, |b|+|d|) >= 1` (+2 px/axis rounding).
fn grow_layer_bound(layer_bound: u64, inv_rest: tiny_skia::Transform) -> u64 {
    let row_x = f64::from(inv_rest.sx.abs()) + f64::from(inv_rest.kx.abs());
    let row_y = f64::from(inv_rest.ky.abs()) + f64::from(inv_rest.sy.abs());
    let g = row_x.max(row_y).max(1.0);
    if !g.is_finite() {
        return u64::MAX;
    }
    let axis_aligned =
        (inv_rest.kx == 0.0 && inv_rest.ky == 0.0) || (inv_rest.sx == 0.0 && inv_rest.sy == 0.0);
    if axis_aligned && g <= 1.0 + 1e-6 {
        return layer_bound;
    }
    let next_side = ((layer_bound as f64).sqrt() * g + 2.0).ceil();
    let next_area = next_side * next_side;
    if !next_area.is_finite() || next_area >= u64::MAX as f64 {
        u64::MAX
    } else {
        (next_area as u64).max(layer_bound)
    }
}

fn work_limit_warning() -> SvgWarning {
    SvgWarning::FilterLimitExceeded {
        reason: Cow::Borrowed("rendering work exceeds the limit of 1800000000 operations"),
    }
}

/// Resolution scale passed to `tiny-skia`'s stroker (`PathStroker::compute_resolution_scale`).
fn stroke_resolution_scale(t: tiny_skia::Transform) -> f64 {
    let sx = f64::from(t.sx).hypot(f64::from(t.kx));
    let sy = f64::from(t.ky).hypot(f64::from(t.sy));
    let scale = sx.max(sy);
    if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    }
}

/// Whether `path` contains a quadratic or cubic curve whose stroked size at `res` exceeds
/// [`MAX_STROKED_CURVE_DEVICE_PX`] (or is non-finite).
fn has_oversized_stroked_curve(path: &usvg::Path, stroke: &usvg::Stroke, res: f64) -> bool {
    let width = f64::from(stroke.width().get());
    let exceeds = |pts: &[tiny_skia::Point]| -> bool {
        let mut x0 = f64::INFINITY;
        let mut y0 = f64::INFINITY;
        let mut x1 = f64::NEG_INFINITY;
        let mut y1 = f64::NEG_INFINITY;
        for p in pts {
            let (x, y) = (f64::from(p.x), f64::from(p.y));
            x0 = x0.min(x);
            y0 = y0.min(y);
            x1 = x1.max(x);
            y1 = y1.max(y);
        }
        let size = res * ((x1 - x0).max(y1 - y0) + width);
        !size.is_finite() || size > MAX_STROKED_CURVE_DEVICE_PX
    };
    let mut start = tiny_skia::Point::zero();
    let mut cur = tiny_skia::Point::zero();
    for seg in path.data().segments() {
        match seg {
            tiny_skia::PathSegment::MoveTo(p) => {
                start = p;
                cur = p;
            }
            tiny_skia::PathSegment::LineTo(p) => {
                cur = p;
            }
            tiny_skia::PathSegment::QuadTo(p0, p1) => {
                if exceeds(&[cur, p0, p1]) {
                    return true;
                }
                cur = p1;
            }
            tiny_skia::PathSegment::CubicTo(p0, p1, p2) => {
                if exceeds(&[cur, p0, p1, p2]) {
                    return true;
                }
                cur = p2;
            }
            tiny_skia::PathSegment::Close => {
                cur = start;
            }
        }
    }
    false
}

/// Refuses any stroked curve anywhere in `group` whose scale-1 size exceeds
/// [`MAX_STROKED_CURVE_DEVICE_PX`], before `usvg`'s lazy `stroke_bounding_box` can stroke it.
fn check_tree_stroked_curves(
    group: &usvg::Group,
    seen: &mut HashSet<usize>,
) -> Result<(), SvgWarning> {
    if !seen.insert(group as *const usvg::Group as usize) {
        return Ok(());
    }
    rustyprint_dom::budget::check_deadline();
    let mut clip = group.clip_path();
    while let Some(c) = clip {
        check_tree_stroked_curves(c.root(), seen)?;
        clip = c.clip_path();
    }
    let mut mask = group.mask();
    while let Some(m) = mask {
        check_tree_stroked_curves(m.root(), seen)?;
        mask = m.mask();
    }
    for filter in group.filters() {
        for primitive in filter.primitives() {
            if let usvg::filter::Kind::Image(fe) = primitive.kind() {
                check_tree_stroked_curves(fe.root(), seen)?;
            }
        }
    }
    for child in group.children() {
        match child {
            usvg::Node::Group(inner) => check_tree_stroked_curves(inner, seen)?,
            usvg::Node::Text(text) => check_tree_stroked_curves(text.flattened(), seen)?,
            usvg::Node::Image(image) => {
                if let usvg::ImageKind::SVG(sub) = image.kind() {
                    check_tree_stroked_curves(sub.root(), seen)?;
                }
            }
            usvg::Node::Path(path) => {
                let paints = [
                    path.fill().map(|f| f.paint()),
                    path.stroke().map(|s| s.paint()),
                ];
                for paint in paints.into_iter().flatten() {
                    if let usvg::Paint::Pattern(pattern) = paint {
                        check_tree_stroked_curves(pattern.root(), seen)?;
                    }
                }
                if let Some(stroke) = path.stroke()
                    && seen.insert(&**path as *const usvg::Path as usize)
                    && has_oversized_stroked_curve(path, stroke, 1.0)
                {
                    return Err(work_limit_warning());
                }
            }
        }
    }
    Ok(())
}

/// Upper bound on the number of dash intervals `tiny-skia` can expand for `stroke` on `path`.
///
/// Counts per contour: for each contour with positive control-polygon length bound `L`,
/// `tiny-skia` resets its dash position at the start of the contour and can step through
/// `dashes.len() * (floor(L / period) + 1)` entries. Path geometry and dash intervals share local
/// coordinates (`resvg-0.50.0/src/path.rs:113`, `tiny-skia-0.12.0/src/painter.rs:345-357`). Zero,
/// negative, odd-length, or non-finite dash arrays/periods mean no dashing
/// (`tiny-skia-path-0.12.0/src/dash.rs:48-61`).
fn stroke_dash_count(path: &usvg::Path, stroke: &usvg::Stroke) -> u64 {
    let Some(dashes) = stroke.dasharray() else {
        return 0;
    };
    if !stroke.dashoffset().is_finite()
        || dashes.len() < 2
        || dashes.len() % 2 != 0
        || dashes.iter().any(|&d| !d.is_finite() || d < 0.0)
    {
        return 0;
    }
    let period_f32: f32 = dashes.iter().copied().sum();
    let period: f64 = dashes.iter().map(|&d| f64::from(d)).sum();
    if !period_f32.is_finite() || period_f32 <= 0.0 || !period.is_finite() || period <= 0.0 {
        return 0;
    }
    let entries = dashes.len() as f64;
    let seg_dist = |a: tiny_skia::Point, b: tiny_skia::Point| -> f64 {
        (f64::from(b.x) - f64::from(a.x)).hypot(f64::from(b.y) - f64::from(a.y))
    };
    let add_contour = |total: &mut u64, contour_len: f64| -> bool {
        if contour_len <= 0.0 {
            return true;
        }
        if !contour_len.is_finite() {
            *total = u64::MAX;
            return false;
        }
        let count = entries * ((contour_len / period).floor() + 1.0);
        if !count.is_finite() || count >= u64::MAX as f64 {
            *total = u64::MAX;
            return false;
        }
        *total = total.saturating_add(count as u64);
        true
    };
    let mut start = tiny_skia::Point::zero();
    let mut cur = tiny_skia::Point::zero();
    let mut contour_len = 0.0_f64;
    let mut total: u64 = 0;
    for seg in path.data().segments() {
        match seg {
            tiny_skia::PathSegment::MoveTo(p) => {
                if !add_contour(&mut total, contour_len) {
                    return u64::MAX;
                }
                start = p;
                cur = p;
                contour_len = 0.0;
            }
            tiny_skia::PathSegment::LineTo(p) => {
                contour_len += seg_dist(cur, p);
                cur = p;
            }
            tiny_skia::PathSegment::QuadTo(p0, p1) => {
                contour_len += seg_dist(cur, p0) + seg_dist(p0, p1);
                cur = p1;
            }
            tiny_skia::PathSegment::CubicTo(p0, p1, p2) => {
                contour_len += seg_dist(cur, p0) + seg_dist(p0, p1) + seg_dist(p1, p2);
                cur = p2;
            }
            tiny_skia::PathSegment::Close => {
                contour_len += seg_dist(cur, start);
                cur = start;
                if !add_contour(&mut total, contour_len) {
                    return u64::MAX;
                }
                contour_len = 0.0;
            }
        }
    }
    let _ = add_contour(&mut total, contour_len);
    total
}

fn dash_work_weight(cap: usvg::LineCap) -> u64 {
    match cap {
        usvg::LineCap::Butt => DASH_WORK_WEIGHT_BUTT,
        usvg::LineCap::Square => DASH_WORK_WEIGHT_SQUARE,
        usvg::LineCap::Round => DASH_WORK_WEIGHT_ROUND,
    }
}

/// Counts `(line_or_close, quad_or_cubic)` segments in `path`.
fn path_segment_counts(path: &usvg::Path) -> (u64, u64) {
    let mut lines: u64 = 0;
    let mut curves: u64 = 0;
    for seg in path.data().segments() {
        match seg {
            tiny_skia::PathSegment::MoveTo(_) => {}
            tiny_skia::PathSegment::LineTo(_) | tiny_skia::PathSegment::Close => {
                lines = lines.saturating_add(1);
            }
            tiny_skia::PathSegment::QuadTo(_, _) | tiny_skia::PathSegment::CubicTo(_, _, _) => {
                curves = curves.saturating_add(1);
            }
        }
    }
    (lines, curves)
}

fn fill_segment_ops(path: &usvg::Path) -> u64 {
    let (lines, curves) = path_segment_counts(path);
    lines
        .saturating_mul(FILL_LINE_SEGMENT_OPS)
        .saturating_add(curves.saturating_mul(FILL_CURVE_SEGMENT_OPS))
}

fn stroke_segment_ops(path: &usvg::Path, stroke: &usvg::Stroke) -> u64 {
    let (lines, curves) = path_segment_counts(path);
    let round_cap = match stroke.linecap() {
        usvg::LineCap::Round => true,
        usvg::LineCap::Butt | usvg::LineCap::Square => false,
    };
    let round_join = match stroke.linejoin() {
        usvg::LineJoin::Round => true,
        usvg::LineJoin::Miter | usvg::LineJoin::MiterClip | usvg::LineJoin::Bevel => false,
    };
    let round_extra = if round_cap || round_join {
        STROKE_ROUND_SEGMENT_EXTRA_OPS
    } else {
        0
    };
    lines
        .saturating_mul(STROKE_LINE_SEGMENT_OPS.saturating_add(round_extra))
        .saturating_add(curves.saturating_mul(STROKE_CURVE_SEGMENT_OPS.saturating_add(round_extra)))
}

fn intersect_rect(a: tiny_skia::Rect, b: tiny_skia::Rect) -> Option<tiny_skia::Rect> {
    let left = a.left().max(b.left());
    let top = a.top().max(b.top());
    let right = a.right().min(b.right());
    let bottom = a.bottom().min(b.bottom());
    if right > left && bottom > top {
        tiny_skia::Rect::from_ltrb(left, top, right, bottom)
    } else {
        None
    }
}

fn union_rect(acc: Option<tiny_skia::Rect>, r: tiny_skia::Rect) -> Option<tiny_skia::Rect> {
    match acc {
        None => Some(r),
        Some(a) => tiny_skia::Rect::from_ltrb(
            a.left().min(r.left()),
            a.top().min(r.top()),
            a.right().max(r.right()),
            a.bottom().max(r.bottom()),
        ),
    }
}

fn intersects_visible(
    rect: Option<tiny_skia::Rect>,
    visible_area: Option<tiny_skia::Rect>,
) -> bool {
    match (rect, visible_area) {
        (Some(r), Some(v)) => intersect_rect(r, v).is_some(),
        (Some(_), None) | (None, Some(_)) | (None, None) => false,
    }
}

fn clip_bounds(clip: &usvg::ClipPath, transform: tiny_skia::Transform) -> Option<tiny_skia::Rect> {
    let own = clip
        .root()
        .bounding_box()
        .and_then(|r| r.transform(transform.pre_concat(clip.transform())))?;
    match clip.clip_path() {
        Some(nested) => intersect_rect(own, clip_bounds(nested, transform)?),
        None => Some(own),
    }
}

fn visible_content_bbox(
    group: &usvg::Group,
    transform: tiny_skia::Transform,
) -> Option<tiny_skia::Rect> {
    if group.opacity().get() <= 0.0 {
        return None;
    }
    let mut acc = None;
    for child in group.children() {
        match child {
            usvg::Node::Group(inner) => {
                let inner_ts = transform.pre_concat(inner.transform());
                let inner_bbox =
                    visible_content_bbox(inner, inner_ts).and_then(|r| match inner.clip_path() {
                        Some(clip) => {
                            clip_bounds(clip, inner_ts).and_then(|c| intersect_rect(r, c))
                        }
                        None => Some(r),
                    });
                if let Some(r) = inner_bbox {
                    acc = union_rect(acc, r);
                }
            }
            usvg::Node::Path(path) => {
                if !path.is_visible() {
                    continue;
                }
                let has_fill = path.fill().is_some_and(|f| f.opacity().get() > 0.0);
                let has_stroke = path.stroke().is_some_and(|s| s.opacity().get() > 0.0);
                let bbox = if has_stroke {
                    path.stroke_bounding_box().or_else(|| path.bounding_box())
                } else if has_fill {
                    path.bounding_box()
                } else {
                    None
                };
                if let Some(r) = bbox.and_then(|r| r.transform(transform)) {
                    acc = union_rect(acc, r);
                }
            }
            usvg::Node::Image(image) => {
                if image.is_visible()
                    && let Some(r) = image.bounding_box().transform(transform)
                {
                    acc = union_rect(acc, r);
                }
            }
            usvg::Node::Text(text) => {
                let flat = text.flattened();
                if let Some(r) = visible_content_bbox(flat, transform.pre_concat(flat.transform()))
                {
                    acc = union_rect(acc, r);
                }
            }
        }
    }
    acc
}

struct TreeInspector {
    output_size: (u32, u32),
    output_pixels: u64,
    max_image_pixels: u64,
    max_intermediate: u64,
    total_filter_primitives: usize,
    work_ops: u64,
    live_intermediate: u64,
    #[cfg(test)]
    peak_intermediate: u64,
    seen_rasters: HashSet<usize>,
    embedded_raster_pixels: u64,
    warnings: Vec<SvgWarning>,
}

impl TreeInspector {
    fn warn(&mut self, warning: SvgWarning) {
        if !self.warnings.contains(&warning) {
            self.warnings.push(warning);
        }
    }

    fn with_intermediate(
        &mut self,
        pixels: u64,
        f: impl FnOnce(&mut Self) -> Result<(), SvgWarning>,
    ) -> Result<(), SvgWarning> {
        let next = self.live_intermediate.saturating_add(pixels);
        if next > self.max_intermediate {
            return Err(SvgWarning::FilterLimitExceeded {
                reason: Cow::Owned(format!(
                    "intermediate rendering buffers exceed the limit of {} pixels",
                    self.max_intermediate
                )),
            });
        }
        let prev = self.live_intermediate;
        self.live_intermediate = next;
        #[cfg(test)]
        {
            self.peak_intermediate = self.peak_intermediate.max(next);
        }
        let res = f(self);
        self.live_intermediate = prev;
        res
    }

    fn charge_ops(&mut self, ops: u64) -> Result<(), SvgWarning> {
        self.work_ops = self.work_ops.saturating_add(ops);
        if self.work_ops > MAX_WORK_OPS {
            return Err(work_limit_warning());
        }
        Ok(())
    }

    /// Upper bound on an isolated group's layer pixel area (`resvg-0.50.0/src/render.rs:106-152`).
    fn layer_extent(group: &usvg::Group, transform: tiny_skia::Transform, layer_bound: u64) -> u64 {
        let Some(raw_bbox) = group.layer_bounding_box() else {
            return 0;
        };
        let Some(bbox) = raw_bbox.transform(transform) else {
            return layer_bound;
        };
        let pad = if group.filters().is_empty() { 4.0 } else { 0.0 };
        let w = (f64::from(bbox.width()).ceil() + pad).max(1.0);
        let h = (f64::from(bbox.height()).ceil() + pad).max(1.0);
        let area = w * h;
        if !area.is_finite() || area >= layer_bound as f64 {
            layer_bound
        } else {
            (area as u64).max(1)
        }
    }

    fn group(&mut self, group: &usvg::Group, parent: Walk) -> Result<(), SvgWarning> {
        rustyprint_dom::budget::check_deadline();
        let transform = parent.transform.pre_concat(group.transform());
        let mut visible = (group.opacity().get() > 0.0)
            .then_some(parent.visible)
            .flatten();
        if let Some(clip) = group.clip_path() {
            visible = visible
                .and_then(|v| clip_bounds(clip, transform).and_then(|c| intersect_rect(v, c)));
        }
        if let Some(mask) = group.mask() {
            let mask_bounds = mask.rect().transform(transform).and_then(|mr| {
                mask.root()
                    .layer_bounding_box()
                    .and_then(|r| r.transform(transform))
                    .and_then(|lr| intersect_rect(mr.to_rect(), lr.to_rect()))
            });
            visible = visible.and_then(|v| mask_bounds.and_then(|m| intersect_rect(v, m)));
        }
        let mut child_walk = Walk {
            transform,
            visible,
            ..parent
        };
        let charge_px = if group.should_isolate() {
            if !group.filters().is_empty() {
                let Some(inv_rest) = filter_inv_rest(transform) else {
                    return Ok(());
                };
                child_walk.layer_bound = grow_layer_bound(child_walk.layer_bound, inv_rest);
                child_walk.transform = inv_rest.pre_concat(transform);
                child_walk.visible = visible.and_then(|v| v.transform(inv_rest));
            }
            let layer_px = Self::layer_extent(group, child_walk.transform, child_walk.layer_bound);
            child_walk.target_px = layer_px;
            layer_px
        } else {
            0
        };
        self.with_intermediate(charge_px, |this| {
            if charge_px > 0 {
                this.charge_ops(charge_px.saturating_mul(LAYER_WORK_WEIGHT))?;
            }
            if group.filters().len() > MAX_FILTERS_PER_GROUP {
                return Err(SvgWarning::FilterLimitExceeded {
                    reason: Cow::Borrowed("more than 8 filters chained on one group"),
                });
            }
            let filter_walk = Walk {
                transform,
                visible,
                ..child_walk
            };
            let filter_scale = child_walk.transform.get_scale();
            for filter in group.filters() {
                this.filter(group, filter, filter_walk, filter_scale)?;
            }
            if let Some(clip) = group.clip_path() {
                this.clip_path(clip, child_walk.target_px, child_walk.layer_bound)?;
            }
            if let Some(mask) = group.mask() {
                this.mask(mask, child_walk)?;
            }
            for child in group.children() {
                match child {
                    usvg::Node::Group(inner) => this.group(inner, child_walk)?,
                    usvg::Node::Path(path) => this.path(path, child_walk)?,
                    usvg::Node::Image(image) => this.image(image, child_walk)?,
                    usvg::Node::Text(text) => this.group(text.flattened(), child_walk)?,
                }
            }
            Ok(())
        })
    }

    fn clip_path(
        &mut self,
        clip: &usvg::ClipPath,
        target_px: u64,
        layer_bound: u64,
    ) -> Result<(), SvgWarning> {
        rustyprint_dom::budget::check_deadline();
        let base = target_px.min(layer_bound);
        // `resvg-0.50.0/src/clip.rs:11,25`: clip_pixmap (4 B/px) + alpha mask (1 B/px) = 1.25x.
        self.with_intermediate(base.saturating_add(base / 4), |this| {
            this.charge_ops(base.saturating_mul(LAYER_WORK_WEIGHT))?;
            this.clip_children(clip.root(), base, layer_bound)?;
            if let Some(nested) = clip.clip_path() {
                this.clip_path(nested, base, layer_bound)?;
            }
            Ok(())
        })
    }

    fn clip_children(
        &mut self,
        parent: &usvg::Group,
        target_px: u64,
        layer_bound: u64,
    ) -> Result<(), SvgWarning> {
        for child in parent.children() {
            match child {
                usvg::Node::Group(g) => {
                    if let Some(inner_clip) = g.clip_path() {
                        // `resvg-0.50.0/src/clip.rs:76` allocates a full target-sized pixmap.
                        self.with_intermediate(target_px, |this| {
                            this.charge_ops(target_px.saturating_mul(LAYER_WORK_WEIGHT))?;
                            this.clip_children(g, target_px, layer_bound)?;
                            this.clip_path(inner_clip, target_px, layer_bound)
                        })?;
                    } else {
                        self.clip_children(g, target_px, layer_bound)?;
                    }
                }
                usvg::Node::Text(t) => self.clip_children(t.flattened(), target_px, layer_bound)?,
                usvg::Node::Path(path) => {
                    // `resvg-0.50.0/src/clip.rs:38-48` fills every visible clip path with a fill.
                    if path.is_visible() && path.fill().is_some() {
                        self.charge_ops(fill_segment_ops(path))?;
                    }
                }
                usvg::Node::Image(_) => {}
            }
        }
        Ok(())
    }

    fn mask(&mut self, mask: &usvg::Mask, walk: Walk) -> Result<(), SvgWarning> {
        rustyprint_dom::budget::check_deadline();
        let base = walk.target_px.min(walk.layer_bound);
        let child = Walk {
            target_px: base,
            ..walk
        };
        // `resvg-0.50.0/src/mask.rs:17,22,44`: mask_pixmap (4 B/px) + 2 masks (2 B/px) = 1.5x.
        self.with_intermediate(base.saturating_add(base / 2), |this| {
            this.charge_ops(base.saturating_mul(LAYER_WORK_WEIGHT))?;
            this.group(mask.root(), child)?;
            if let Some(nested) = mask.mask() {
                this.mask(nested, child)?;
            }
            Ok(())
        })
    }

    fn path(&mut self, path: &usvg::Path, walk: Walk) -> Result<(), SvgWarning> {
        if !path.is_visible() {
            return Ok(());
        }
        if let Some(fill) = path.fill() {
            let bbox = path
                .bounding_box()
                .and_then(|r| r.transform(walk.transform));
            self.charge_ops(
                rect_pixels(bbox, walk.target_px).saturating_add(fill_segment_ops(path)),
            )?;
            let vis = (fill.opacity().get() > 0.0 && intersects_visible(bbox, walk.visible))
                .then_some(walk.visible)
                .flatten();
            self.paint(
                fill.paint(),
                Walk {
                    visible: vis,
                    ..walk
                },
            )?;
        }
        if let Some(stroke) = path.stroke() {
            if has_oversized_stroked_curve(path, stroke, stroke_resolution_scale(walk.transform)) {
                return Err(work_limit_warning());
            }
            let bbox = path
                .stroke_bounding_box()
                .or_else(|| path.bounding_box())
                .and_then(|r| r.transform(walk.transform));
            let dashes = stroke_dash_count(path, stroke);
            let dash_mem_px = dashes.saturating_mul(DASH_MEMORY_PIXELS);
            let dash_ops = dashes.saturating_mul(dash_work_weight(stroke.linecap()));
            let stroke_ops = rect_pixels(bbox, walk.target_px)
                .saturating_mul(2)
                .saturating_add(stroke_segment_ops(path, stroke))
                .saturating_add(dash_ops);
            let vis = (stroke.opacity().get() > 0.0 && intersects_visible(bbox, walk.visible))
                .then_some(walk.visible)
                .flatten();
            self.with_intermediate(dash_mem_px, |this| {
                this.charge_ops(stroke_ops)?;
                this.paint(
                    stroke.paint(),
                    Walk {
                        visible: vis,
                        ..walk
                    },
                )
            })?;
        }
        Ok(())
    }

    fn paint(&mut self, paint: &usvg::Paint, walk: Walk) -> Result<(), SvgWarning> {
        let visible = walk.visible.is_some();
        match paint {
            usvg::Paint::Color(_) => Ok(()),
            usvg::Paint::LinearGradient(lg) => {
                if visible
                    && (lg.stops().is_empty()
                        || lg.transform().invert().is_none()
                        || !(lg.x2() - lg.x1()).hypot(lg.y2() - lg.y1()).is_finite())
                {
                    self.warn(SvgWarning::UnreadableValue);
                }
                Ok(())
            }
            usvg::Paint::RadialGradient(rg) => {
                if visible
                    && (rg.stops().is_empty()
                        || rg.transform().invert().is_none()
                        || !(rg.cx() - rg.fx()).hypot(rg.cy() - rg.fy()).is_finite())
                {
                    self.warn(SvgWarning::UnreadableValue);
                }
                Ok(())
            }
            usvg::Paint::Pattern(pattern) => self.pattern(pattern, walk),
        }
    }

    fn pattern(&mut self, pattern: &usvg::Pattern, walk: Walk) -> Result<(), SvgWarning> {
        rustyprint_dom::budget::check_deadline();
        // `resvg-0.50.0/src/path.rs:184-199`: tile is not clamped to `max_bbox`, and
        // `render_nodes` keeps the parent `ctx.max_bbox` (so `layer_bound` never shrinks).
        let (sx, sy) = walk.transform.pre_concat(pattern.transform()).get_scale();
        let rect = pattern.rect();
        let tw = (f64::from(rect.width()) * f64::from(sx)).round();
        let th = (f64::from(rect.height()) * f64::from(sy)).round();
        let tile_cap = self.max_image_pixels.min(MAX_PATTERN_TILE_PIXELS);
        if !tw.is_finite()
            || !th.is_finite()
            || tw > f64::from(u32::MAX)
            || th > f64::from(u32::MAX)
        {
            return Err(SvgWarning::PatternTileOverLimit {
                width: u32::MAX,
                height: u32::MAX,
                max_pixels: tile_cap,
                over_image_limit: self.max_image_pixels <= MAX_PATTERN_TILE_PIXELS,
            });
        }
        if tw < 1.0 || th < 1.0 {
            if walk.visible.is_some() {
                self.warn(SvgWarning::PatternNotDrawn);
            }
            return Ok(());
        }
        let (iw, ih) = (tw as u32, th as u32);
        let tile_pixels = u64::from(iw).checked_mul(u64::from(ih));
        if tile_pixels.is_none_or(|p| p > tile_cap) {
            let over_image = tile_pixels.is_none_or(|p| p > self.max_image_pixels);
            return Err(SvgWarning::PatternTileOverLimit {
                width: iw,
                height: ih,
                max_pixels: if over_image {
                    self.max_image_pixels
                } else {
                    MAX_PATTERN_TILE_PIXELS
                },
                over_image_limit: over_image,
            });
        }
        let tile_pixels = tile_pixels.unwrap_or(u64::MAX);
        let tile_walk = Walk {
            transform: tiny_skia::Transform::from_scale(
                iw as f32 / rect.width(),
                ih as f32 / rect.height(),
            ),
            visible: walk
                .visible
                .and_then(|_| tiny_skia::Rect::from_xywh(0.0, 0.0, iw as f32, ih as f32)),
            target_px: tile_pixels,
            layer_bound: walk.layer_bound.max(square_bound((iw, ih))),
        };
        self.with_intermediate(tile_pixels, |this| {
            this.charge_ops(
                tile_pixels
                    .saturating_mul(PATTERN_WORK_WEIGHT)
                    .saturating_add(PATTERN_BASE_OPS),
            )?;
            this.group(pattern.root(), tile_walk)
        })
    }

    fn filter(
        &mut self,
        group: &usvg::Group,
        filter: &usvg::filter::Filter,
        walk: Walk,
        scale: (f32, f32),
    ) -> Result<(), SvgWarning> {
        rustyprint_dom::budget::check_deadline();
        let frect = filter.rect();
        let content_meets_visible = walk.visible.is_some()
            && intersects_visible(visible_content_bbox(group, walk.transform), walk.visible);
        let mapped_filter = frect.transform(walk.transform);
        let any_visible = content_meets_visible
            || intersects_visible(mapped_filter.map(|r| r.to_rect()), walk.visible);
        let primitives = filter.primitives();
        if primitives.is_empty() {
            if any_visible {
                self.warn(SvgWarning::FilterNotDrawn {
                    reason: "has no primitives",
                });
            }
            return Ok(());
        }
        if primitives.len() > MAX_FILTER_PRIMITIVES {
            return Err(SvgWarning::FilterLimitExceeded {
                reason: Cow::Borrowed("more than 16 primitives in one filter"),
            });
        }
        self.total_filter_primitives = self
            .total_filter_primitives
            .saturating_add(primitives.len());
        if self.total_filter_primitives > MAX_SVG_FILTER_PRIMITIVES {
            return Err(SvgWarning::FilterLimitExceeded {
                reason: Cow::Borrowed("more than 64 filter primitives in one SVG"),
            });
        }
        let (sx, sy) = scale;
        let fw = f64::from(frect.width()) * f64::from(sx);
        let fh = f64::from(frect.height()) * f64::from(sy);
        if !fw.is_finite() || !fh.is_finite() || fw < 0.0 || fh < 0.0 {
            return Err(SvgWarning::FilterLimitExceeded {
                reason: Cow::Borrowed("filter region is non-finite"),
            });
        }
        let region_cap = self.max_image_pixels.min(MAX_FILTER_REGION_PIXELS).min(
            self.output_pixels
                .saturating_mul(MAX_FILTER_REGION_MULTIPLIER)
                .max(MIN_FILTER_REGION_ALLOWANCE),
        );
        let region_area = fw.ceil() * fh.ceil();
        if !region_area.is_finite() || region_area > region_cap as f64 {
            return Err(SvgWarning::FilterLimitExceeded {
                reason: Cow::Borrowed("filter region is too large"),
            });
        }
        let region_pixels = (region_area as u64).max(1).min(walk.layer_bound);
        let region_dims = (
            fw.ceil().clamp(1.0, f64::from(u32::MAX)) as u32,
            fh.ceil().clamp(1.0, f64::from(u32::MAX)) as u32,
        );
        if content_meets_visible {
            let (cw, ch) = (self.output_size.0 as f32, self.output_size.1 as f32);
            if mapped_filter.is_none_or(|m| {
                m.right() <= 0.0 || m.left() >= cw || m.bottom() <= 0.0 || m.top() >= ch
            }) {
                self.warn(SvgWarning::FilterNotDrawn {
                    reason: "its region lies outside the image",
                });
            }
        }
        // `resvg-0.50.0/src/filter/mod.rs:386-525` keeps every primitive result + up to 2 scratch buffers.
        let filter_mem = region_pixels.saturating_mul((primitives.len() as u64).saturating_add(3));
        let prim_walk = Walk {
            transform: tiny_skia::Transform::from_scale(sx, sy),
            visible: any_visible.then_some(walk.visible).flatten(),
            target_px: region_pixels,
            layer_bound: walk.layer_bound.max(square_bound(region_dims)),
        };
        self.with_intermediate(filter_mem, |this| {
            this.filter_primitives(filter, (sx, sy), prim_walk)
        })
    }

    fn filter_primitives(
        &mut self,
        filter: &usvg::filter::Filter,
        scale: (f32, f32),
        walk: Walk,
    ) -> Result<(), SvgWarning> {
        let visible = walk.visible.is_some();
        let (sx, sy) = scale;
        let region_pixels = walk.target_px;
        let frect = filter.rect();
        let mut defined: Vec<(&str, usvg::NonZeroRect)> = Vec::new();
        for primitive in filter.primitives() {
            rustyprint_dom::budget::check_deadline();
            let prect = primitive.rect();
            if visible
                && ((f64::from(prect.width()) * f64::from(sx)).round() < 1.0
                    || (f64::from(prect.height()) * f64::from(sy)).round() < 1.0)
            {
                self.warn(SvgWarning::FilterNotDrawn {
                    reason: "a filter primitive has an empty subregion",
                });
            }
            let check_in = |input: &usvg::filter::Input, warnings: &mut Vec<SvgWarning>| {
                if let usvg::filter::Input::Reference(name) = input
                    && !defined.iter().any(|(n, _)| *n == name.as_str())
                    && visible
                    && !warnings.contains(&SvgWarning::BrokenReference)
                {
                    warnings.push(SvgWarning::BrokenReference);
                }
            };
            let ops_weight: u64 = match primitive.kind() {
                usvg::filter::Kind::GaussianBlur(fe) => {
                    check_in(fe.input(), &mut self.warnings);
                    check_blur_radius(fe.std_dev_x().get() * sx, fe.std_dev_y().get() * sy)?;
                    12
                }
                usvg::filter::Kind::DropShadow(fe) => {
                    check_in(fe.input(), &mut self.warnings);
                    check_blur_radius(fe.std_dev_x().get() * sx, fe.std_dev_y().get() * sy)?;
                    14
                }
                usvg::filter::Kind::Morphology(fe) => {
                    check_in(fe.input(), &mut self.warnings);
                    let (rx, ry) = (fe.radius_x().get() * sx, fe.radius_y().get() * sy);
                    if !rx.is_finite()
                        || !ry.is_finite()
                        || rx > MAX_MORPHOLOGY_RADIUS
                        || ry > MAX_MORPHOLOGY_RADIUS
                    {
                        return Err(SvgWarning::FilterLimitExceeded {
                            reason: Cow::Borrowed(
                                "morphology radius exceeds the limit of 32 pixels",
                            ),
                        });
                    }
                    let kx = (rx.ceil() as u64).saturating_mul(2).saturating_add(1);
                    let ky = (ry.ceil() as u64).saturating_mul(2).saturating_add(1);
                    (kx.saturating_mul(ky).saturating_add(3) / 4).max(1)
                }
                usvg::filter::Kind::ConvolveMatrix(fe) => {
                    check_in(fe.input(), &mut self.warnings);
                    let (cols, rows) = (fe.matrix().columns(), fe.matrix().rows());
                    let entries = cols.checked_mul(rows);
                    if cols > MAX_CONVOLVE_ORDER
                        || rows > MAX_CONVOLVE_ORDER
                        || entries.is_none_or(|n| n > MAX_CONVOLVE_ENTRIES)
                    {
                        return Err(SvgWarning::FilterLimitExceeded {
                            reason: Cow::Borrowed(
                                "convolution matrix exceeds the limit of 15×15 (at most 81 entries)",
                            ),
                        });
                    }
                    u64::from(entries.unwrap_or(MAX_CONVOLVE_ENTRIES))
                }
                usvg::filter::Kind::Turbulence(fe) => {
                    if fe.num_octaves() > MAX_TURBULENCE_OCTAVES {
                        return Err(SvgWarning::FilterLimitExceeded {
                            reason: Cow::Borrowed("turbulence octaves exceed the limit of 10"),
                        });
                    }
                    u64::from(fe.num_octaves().max(1)).saturating_mul(8)
                }
                usvg::filter::Kind::Tile(fe) => {
                    check_in(fe.input(), &mut self.warnings);
                    if visible
                        && let usvg::filter::Input::Reference(name) = fe.input()
                        && let Some((_, r)) =
                            defined.iter().rev().find(|(n, _)| *n == name.as_str())
                        && (r.right() <= frect.left()
                            || r.left() >= frect.right()
                            || r.bottom() <= frect.top()
                            || r.top() >= frect.bottom())
                    {
                        self.warn(SvgWarning::FilterNotDrawn {
                            reason: "a tile primitive references an out-of-region input",
                        });
                    }
                    4
                }
                usvg::filter::Kind::Image(fe) => {
                    // `resvg-0.50.0/src/filter/mod.rs:881-895`: `layer_bound` never shrinks.
                    self.group(fe.root(), walk)?;
                    4
                }
                usvg::filter::Kind::Blend(fe) => {
                    check_in(fe.input1(), &mut self.warnings);
                    check_in(fe.input2(), &mut self.warnings);
                    4
                }
                usvg::filter::Kind::Composite(fe) => {
                    check_in(fe.input1(), &mut self.warnings);
                    check_in(fe.input2(), &mut self.warnings);
                    4
                }
                usvg::filter::Kind::DisplacementMap(fe) => {
                    check_in(fe.input1(), &mut self.warnings);
                    check_in(fe.input2(), &mut self.warnings);
                    4
                }
                usvg::filter::Kind::Merge(fe) => {
                    for input in fe.inputs() {
                        check_in(input, &mut self.warnings);
                    }
                    u64::try_from(fe.inputs().len().max(1)).unwrap_or(u64::MAX)
                }
                usvg::filter::Kind::Offset(fe) => {
                    check_in(fe.input(), &mut self.warnings);
                    2
                }
                usvg::filter::Kind::ComponentTransfer(fe) => {
                    check_in(fe.input(), &mut self.warnings);
                    4
                }
                usvg::filter::Kind::ColorMatrix(fe) => {
                    check_in(fe.input(), &mut self.warnings);
                    4
                }
                usvg::filter::Kind::DiffuseLighting(fe) => {
                    check_in(fe.input(), &mut self.warnings);
                    6
                }
                usvg::filter::Kind::SpecularLighting(fe) => {
                    check_in(fe.input(), &mut self.warnings);
                    6
                }
                usvg::filter::Kind::Flood(_) => 1,
            };
            self.charge_ops(region_pixels.saturating_mul(ops_weight))?;
            defined.push((primitive.result(), prect));
        }
        Ok(())
    }

    fn image(&mut self, image: &usvg::Image, walk: Walk) -> Result<(), SvgWarning> {
        if !image.is_visible() {
            return Ok(());
        }
        match image.kind() {
            usvg::ImageKind::SVG(sub) => {
                // `resvg-0.50.0/src/image.rs:42-43` allocates a target-sized `sub_pixmap` and
                // calls `resvg::render` (`lib.rs:39,86-97`), growing `max_bbox` by 5× per axis (25× area).
                let sub_px = walk.target_px.min(walk.layer_bound);
                let sub_walk = Walk {
                    target_px: sub_px,
                    layer_bound: walk.layer_bound.saturating_mul(25),
                    ..walk
                };
                self.with_intermediate(sub_px, |this| {
                    this.charge_ops(sub_px.saturating_mul(LAYER_WORK_WEIGHT))?;
                    this.group(sub.root(), sub_walk)
                })
            }
            usvg::ImageKind::PNG(bytes)
            | usvg::ImageKind::JPEG(bytes)
            | usvg::ImageKind::GIF(bytes)
            | usvg::ImageKind::WEBP(bytes) => {
                let dims = if bytes.starts_with(b"GIF") {
                    crate::images::gif_first_frame(bytes)
                        .or_else(|| crate::images::dimensions(bytes))
                } else {
                    crate::images::dimensions(bytes)
                };
                if let Some((w, h)) = dims {
                    let img_pixels = u64::from(w).saturating_mul(u64::from(h));
                    if img_pixels > self.max_image_pixels {
                        return Err(SvgWarning::ImageOverLimit {
                            width: w,
                            height: h,
                            max_pixels: self.max_image_pixels,
                        });
                    }
                    if self.seen_rasters.insert(Arc::as_ptr(bytes) as usize) {
                        self.embedded_raster_pixels =
                            self.embedded_raster_pixels.saturating_add(img_pixels);
                    }
                    self.with_intermediate(img_pixels.saturating_mul(2), |this| {
                        this.charge_ops(img_pixels.saturating_mul(LAYER_WORK_WEIGHT))
                    })?;
                }
                Ok(())
            }
        }
    }
}

fn check_blur_radius(rx: f32, ry: f32) -> Result<(), SvgWarning> {
    if !rx.is_finite() || !ry.is_finite() || rx > MAX_BLUR_STD_DEV || ry > MAX_BLUR_STD_DEV {
        return Err(SvgWarning::FilterLimitExceeded {
            reason: Cow::Borrowed("blur radius exceeds the limit of 256 pixels"),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inspect_svg_at(
        svg: &str,
        out_w: u32,
        out_h: u32,
        scale: f32,
    ) -> Result<Inspection, SvgWarning> {
        let tree = usvg::Tree::from_str(svg, &usvg::Options::default()).unwrap();
        let transform = tiny_skia::Transform::from_scale(scale, scale);
        inspect_tree(
            &tree,
            (out_w, out_h),
            transform,
            100_000_000,
            Some(64_000_000),
        )
    }

    #[test]
    fn representative_filters_pass_inspection_at_page_and_max_fallback_sizes() {
        let filters: &[(&str, &str)] = &[
            (
                "drop-shadow-4",
                "<feDropShadow dx='4' dy='4' stdDeviation='4' flood-opacity='.4'/>",
            ),
            ("blur-small-2", "<feGaussianBlur stdDeviation='2'/>"),
            ("blur-mod-16", "<feGaussianBlur stdDeviation='16'/>"),
            (
                "color-matrix",
                "<feColorMatrix type='saturate' values='0.3'/>",
            ),
            (
                "composite-5prim",
                "<feGaussianBlur in='SourceAlpha' stdDeviation='3' result='b'/>\
                 <feOffset in='b' dx='3' dy='3' result='o'/>\
                 <feFlood flood-color='#112233' flood-opacity='0.5' result='c'/>\
                 <feComposite in='c' in2='o' operator='in' result='s'/>\
                 <feMerge><feMergeNode in='s'/><feMergeNode in='SourceGraphic'/></feMerge>",
            ),
            (
                "morphology-r1",
                "<feMorphology operator='dilate' radius='1'/>",
            ),
            (
                "morphology-r2",
                "<feMorphology operator='dilate' radius='2'/>",
            ),
            (
                "displacement-map",
                "<feTurbulence type='fractalNoise' baseFrequency='0.02' numOctaves='2' result='n'/>\
                 <feDisplacementMap in='SourceGraphic' in2='n' scale='12'/>",
            ),
            (
                "diffuse-lighting",
                "<feDiffuseLighting lighting-color='white' surfaceScale='3'>\
                 <feDistantLight azimuth='45' elevation='55'/></feDiffuseLighting>",
            ),
            (
                "specular-lighting",
                "<feSpecularLighting lighting-color='white' surfaceScale='3' \
                 specularConstant='0.8' specularExponent='20'>\
                 <feDistantLight azimuth='45' elevation='55'/></feSpecularLighting>",
            ),
            (
                "convolve-3x3",
                "<feConvolveMatrix order='3 3' kernelMatrix='0 -1 0 -1 5 -1 0 -1 0'/>",
            ),
            (
                "turbulence-4oct",
                "<feTurbulence type='fractalNoise' baseFrequency='0.03' numOctaves='4'/>",
            ),
        ];

        struct CaseSize {
            name: &'static str,
            w: u32,
            h: u32,
            rx: u32,
            ry: u32,
            rw: u32,
            rh: u32,
            pw: u32,
            ph: u32,
        }

        let sizes = [
            CaseSize {
                name: "page-690x660",
                w: 690,
                h: 660,
                rx: 20,
                ry: 25,
                rw: 650,
                rh: 600,
                pw: 2760,
                ph: 2640,
            },
            CaseSize {
                name: "max-1024x1024",
                w: 1024,
                h: 1024,
                rx: 42,
                ry: 42,
                rw: 940,
                rh: 940,
                pw: 4096,
                ph: 4096,
            },
            CaseSize {
                name: "max-fullbleed-1024",
                w: 1024,
                h: 1024,
                rx: 0,
                ry: 0,
                rw: 1024,
                rh: 1024,
                pw: 4096,
                ph: 4096,
            },
        ];

        for s in &sizes {
            for &(fname, body) in filters {
                if s.name == "max-fullbleed-1024"
                    && !matches!(fname, "drop-shadow-4" | "composite-5prim")
                {
                    continue;
                }
                let svg = format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='{}' height='{}' \
                     viewBox='0 0 {} {}'><defs><filter id='f'>{body}</filter></defs>\
                     <rect x='{}' y='{}' width='{}' height='{}' rx='12' \
                     fill='#dd1122' filter='url(#f)'/></svg>",
                    s.w, s.h, s.w, s.h, s.rx, s.ry, s.rw, s.rh
                );
                let result = inspect_svg_at(&svg, s.pw, s.ph, 4.0);
                assert!(
                    result.is_ok(),
                    "{}/{fname} should pass pre-render inspection: {:?}",
                    s.name,
                    result.err()
                );
                assert!(
                    result.unwrap().warnings.is_empty(),
                    "{}/{fname} should emit no warnings",
                    s.name
                );
            }
        }
    }

    #[test]
    fn nested_svg_isolated_layer_uses_active_destination_max_bbox() {
        // Outer 200×200 (800×800 output) -> outer overflowing isolated group clamps to 5w×5h
        // = 4000×4000 (16 MP). Inside it, a nested SVG renders via `resvg::render` into that
        // 4000×4000 pixmap, resetting `max_bbox` to 5×4000 = 20000×20000 (400 MP > 256 MP).
        let inner = "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='200'>\
            <g opacity='0.6'><rect x='-10000' y='-10000' width='30000' height='30000' \
            fill='lime'/></g></svg>";
        let inner_b64 = base64_encode_test(inner.as_bytes());
        let outer = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='200'>\
             <g opacity='0.6'><rect x='-2000' y='-2000' width='5000' height='5000' fill='red'/>\
             <image width='200' height='200' href='data:image/svg+xml;base64,{inner_b64}'/>\
             </g></svg>"
        );
        let err = inspect_svg_at(&outer, 800, 800, 4.0)
            .err()
            .expect("nested overflowing isolated layer (400 MP) must be refused");
        assert!(
            err.to_string().contains("intermediate rendering buffers"),
            "unexpected refusal: {err}"
        );
    }

    #[test]
    fn isolated_layer_inside_pattern_uses_monotonic_layer_bound() {
        // 1024×1024 -> 4096×4096 output; 1×1 userSpaceOnUse pattern contains an overflowing
        // isolated group whose renderer clamp remains 5×4096 = 20480×20480 (419.4 MP > 256 MP).
        let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='1024' height='1024' \
            viewBox='0 0 1024 1024'>\
            <defs><pattern id='p' width='1' height='1' patternUnits='userSpaceOnUse'>\
            <g opacity='0.5'><rect x='-10000' y='-10000' width='20000' height='20000' fill='red'/>\
            </g></pattern></defs>\
            <rect width='1024' height='1024' fill='url(#p)'/></svg>";
        let err = inspect_svg_at(svg, 4096, 4096, 4.0)
            .err()
            .expect("isolated layer inside pattern (419.4 MP) must be refused");
        assert!(
            err.to_string().contains("intermediate rendering buffers"),
            "unexpected refusal: {err}"
        );

        // Lowered limits: 600×600 -> 2400×2400 output, 6 MP pixel limits -> 24 MP intermediate
        // ceiling; inner isolated layer clamps to 12000×12000 (144 MP > 24 MP).
        let svg_low = "<svg xmlns='http://www.w3.org/2000/svg' width='600' height='600' \
            viewBox='0 0 600 600'>\
            <defs><pattern id='p' width='1' height='1' patternUnits='userSpaceOnUse'>\
            <g opacity='0.5'><g opacity='0.5'>\
            <rect x='-10000' y='-10000' width='20000' height='20000' fill='red'/>\
            </g></g></pattern></defs>\
            <rect width='600' height='600' fill='url(#p)'/></svg>";
        let tree = usvg::Tree::from_str(svg_low, &usvg::Options::default()).unwrap();
        let err_low = inspect_tree(
            &tree,
            (2400, 2400),
            tiny_skia::Transform::from_scale(4.0, 4.0),
            6_000_000,
            Some(6_000_000),
        )
        .err()
        .expect("isolated layer inside pattern under lowered limits must be refused");
        assert!(
            err_low
                .to_string()
                .contains("intermediate rendering buffers"),
            "unexpected refusal: {err_low}"
        );
    }

    #[test]
    fn nested_rotated_and_skewed_filtered_groups_grow_layer_bound() {
        // 100×100 -> 400×400 output (initial layer bound 2000×2000 = 4 MP).
        // Six nested rotate(45) filtered groups multiply the clamp by 2^6 = 64 -> >256 MP.
        let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100' \
            viewBox='0 0 100 100'>\
            <defs><filter id='f' filterUnits='userSpaceOnUse' x='0' y='0' width='10' height='10'>\
            <feOffset dx='0' dy='0'/></filter></defs>\
            <g filter='url(#f)' transform='rotate(45)'>\
            <g filter='url(#f)' transform='rotate(45)'>\
            <g filter='url(#f)' transform='rotate(45)'>\
            <g filter='url(#f)' transform='rotate(45)'>\
            <g filter='url(#f)' transform='rotate(45)'>\
            <g filter='url(#f)' transform='rotate(45)'>\
            <g opacity='0.5'><rect x='-10000' y='-10000' width='20000' height='20000' fill='blue'/>\
            </g></g></g></g></g></g></g></svg>";
        let err = inspect_svg_at(svg, 400, 400, 4.0)
            .err()
            .expect("6 nested rotate(45) filtered groups must exceed default intermediate limit");
        assert!(
            err.to_string().contains("intermediate rendering buffers"),
            "unexpected refusal: {err}"
        );

        // Skewed filtered group: skewX(85) makes inv_rest expand max_bbox by >100× in area.
        let skewed = "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100' \
            viewBox='0 0 100 100'>\
            <defs><filter id='f' filterUnits='userSpaceOnUse' x='0' y='0' width='10' height='10'>\
            <feOffset dx='0' dy='0'/></filter></defs>\
            <g filter='url(#f)' transform='skewX(85)'>\
            <g opacity='0.5'><rect x='-50000' y='-50000' width='100000' height='100000' fill='blue'/>\
            </g></g></svg>";
        let err_skew = inspect_svg_at(skewed, 400, 400, 4.0)
            .err()
            .expect("skewX(85) filtered group must exceed default intermediate limit");
        assert!(
            err_skew
                .to_string()
                .contains("intermediate rendering buffers"),
            "unexpected refusal: {err_skew}"
        );

        // Non-square aspect ratio (1000×1 -> 4000×4 output) under one rotate(45) filtered group:
        // rotating 20000×20 by 45° creates a ~14156×14156 (~200 MP) max_bbox, exceeding a 16 MP
        // lowered intermediate ceiling.
        let skinny = "<svg xmlns='http://www.w3.org/2000/svg' width='1000' height='1' \
            viewBox='0 0 1000 1'>\
            <defs><filter id='f' filterUnits='userSpaceOnUse' x='0' y='0' width='10' height='1'>\
            <feOffset dx='0' dy='0'/></filter></defs>\
            <g filter='url(#f)' transform='rotate(45)'>\
            <g opacity='0.5'><rect x='-10000' y='-10000' width='20000' height='20000' fill='blue'/>\
            </g></g></svg>";
        let tree_skinny = usvg::Tree::from_str(skinny, &usvg::Options::default()).unwrap();
        let err_skinny = inspect_tree(
            &tree_skinny,
            (4000, 4),
            tiny_skia::Transform::from_scale(4.0, 4.0),
            4_000_000,
            Some(4_000_000),
        )
        .err()
        .expect("rotated skinny SVG filtered group must exceed lowered intermediate limit");
        assert!(
            err_skinny
                .to_string()
                .contains("intermediate rendering buffers"),
            "unexpected refusal: {err_skinny}"
        );
    }

    #[test]
    fn cumulative_pattern_work_and_tightened_work_ceiling() {
        // 1. Flat sibling pattern repetition: 100 uses of a 500×500 pattern (4 MP tile × 100 =
        //    400 MP cumulative pattern pixels) must be refused by the shared work budget.
        let mut flat = String::from(
            "<svg xmlns='http://www.w3.org/2000/svg' width='500' height='500'>\
             <defs><pattern id='p' width='500' height='500' patternUnits='userSpaceOnUse'>\
             <circle cx='250' cy='250' r='200' fill='red'/></pattern></defs>",
        );
        for _ in 0..100 {
            flat.push_str("<rect width='500' height='500' fill='url(#p)'/>");
        }
        flat.push_str("</svg>");
        let err_flat = inspect_svg_at(&flat, 2000, 2000, 4.0)
            .err()
            .expect("100 uses of 2000×2000 pattern tile must exceed work budget");
        assert!(
            err_flat.to_string().contains("work exceeds the limit"),
            "unexpected refusal: {err_flat}"
        );

        // 2. Nested pattern fan-out: 20 × 10 = 200 leaf tiles of 2000×2000 (800 MP cumulative).
        let mut nested = String::from(
            "<svg xmlns='http://www.w3.org/2000/svg' width='500' height='500'><defs>\
             <pattern id='p3' width='500' height='500' patternUnits='userSpaceOnUse'>\
             <circle cx='250' cy='250' r='200' fill='red'/></pattern>\
             <pattern id='p2' width='10' height='10' patternUnits='userSpaceOnUse'>",
        );
        for _ in 0..10 {
            nested.push_str("<rect width='10' height='10' fill='url(#p3)'/>");
        }
        nested.push_str(
            "</pattern><pattern id='p1' width='10' height='10' patternUnits='userSpaceOnUse'>",
        );
        for _ in 0..20 {
            nested.push_str("<rect width='10' height='10' fill='url(#p2)'/>");
        }
        nested.push_str("</pattern></defs><rect width='500' height='500' fill='url(#p1)'/></svg>");
        let err_nested = inspect_svg_at(&nested, 2000, 2000, 4.0)
            .err()
            .expect("20×10 nested pattern fan-out must exceed work budget");
        assert!(
            err_nested.to_string().contains("work exceeds the limit"),
            "unexpected refusal: {err_nested}"
        );

        // 3. Near-ceiling filter (1024×1024 morphology radius=2.5, ~2.26 B ops) is refused under
        //    the tightened 1.8 B work ceiling.
        let near_ops = "<svg xmlns='http://www.w3.org/2000/svg' width='1024' height='1024' \
            viewBox='0 0 1024 1024'>\
            <defs><filter id='f'><feMorphology operator='dilate' radius='2.5'/></filter></defs>\
            <rect x='42' y='42' width='940' height='940' fill='#c0392b' filter='url(#f)'/></svg>";
        let err_near = inspect_svg_at(near_ops, 4096, 4096, 4.0)
            .err()
            .expect("morphology radius=2.5 at 1024×1024 must exceed tightened work ceiling");
        assert!(
            err_near.to_string().contains("work exceeds the limit"),
            "unexpected refusal: {err_near}"
        );

        // 4. Control: 400 uses of a small 6×6 pattern tile (24×24 = 576 px each) pass cleanly.
        let mut small = String::from(
            "<svg xmlns='http://www.w3.org/2000/svg' width='600' height='480'>\
             <defs><pattern id='dots' width='6' height='6' patternUnits='userSpaceOnUse'>\
             <circle cx='3' cy='3' r='1' fill='blue'/></pattern></defs>",
        );
        for i in 0..400 {
            let x = (i % 40) * 12;
            let y = (i / 40) * 12;
            small.push_str(&format!(
                "<rect x='{x}' y='{y}' width='8' height='8' fill='url(#dots)'/>"
            ));
        }
        small.push_str("</svg>");
        let ok = inspect_svg_at(&small, 2400, 1920, 4.0);
        assert!(
            ok.is_ok(),
            "ordinary small pattern uses must pass: {:?}",
            ok.err()
        );

        // 5. Repeated small pattern containing a 100 MP isolated layer (two tiny 1×1 corner rects
        //    keep path fill/segment ops negligible so the layer work charge alone crosses the
        //    1.8 B ceiling: 50 × 100 MP × LAYER_WORK_WEIGHT).
        let mut pat_layer = String::from(
            "<svg xmlns='http://www.w3.org/2000/svg' width='500' height='500'><defs>\
             <pattern id='p' width='1' height='1' patternUnits='userSpaceOnUse'>\
             <g opacity='0.5'>\
             <rect x='-10000' y='-10000' width='1' height='1' fill='red'/>\
             <rect x='10000' y='10000' width='1' height='1' fill='red'/>\
             </g></pattern></defs>",
        );
        for _ in 0..50 {
            pat_layer.push_str("<rect width='500' height='500' fill='url(#p)'/>");
        }
        pat_layer.push_str("</svg>");
        let err_pat_layer = inspect_svg_at(&pat_layer, 2000, 2000, 4.0)
            .err()
            .expect("50 repeated 100 MP isolated layers inside a pattern must exceed work budget");
        assert!(
            err_pat_layer.to_string().contains("work exceeds the limit"),
            "unexpected refusal: {err_pat_layer}"
        );

        // 6. Skewed filtered group uses column scale (matching `resvg::render_group`'s
        //    `inv_rest.pre_concat(transform)`), not row scale: `skewX(85)` scales Y by ~11.47×
        //    so `radius='0.1 7'` at 4× output scale gives ry ≈ 321 px (> 32 px limit), and
        //    `skewY(85)` scales X by ~11.47× so `radius='7 0.1'` gives rx ≈ 321 px.
        for (tf, rad) in [("skewX(85)", "0.1 7"), ("skewY(85)", "7 0.1")] {
            let skew_morph = format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100' \
                 viewBox='0 0 100 100'><defs>\
                 <filter id='f' filterUnits='userSpaceOnUse' x='0' y='0' width='40' height='40'>\
                 <feMorphology operator='dilate' radius='{rad}'/></filter></defs>\
                 <g filter='url(#f)' transform='{tf}'>\
                 <rect x='0' y='0' width='40' height='40' fill='red'/></g></svg>"
            );
            let err_skew_m = inspect_svg_at(&skew_morph, 400, 400, 4.0)
                .err()
                .expect("skewed morphology radius over 32 device px must be refused");
            assert!(
                err_skew_m.to_string().contains("morphology radius"),
                "{tf} {rad}: unexpected refusal: {err_skew_m}"
            );
        }

        // 7. Dense multi-shape pattern tile (100 full-tile circles in a 500×500 pattern used
        //    35 times: 140 MP of tiles, but 14,000 MP of path fills + strokes) must be refused.
        let mut dense_pat = String::from(
            "<svg xmlns='http://www.w3.org/2000/svg' width='500' height='500'><defs>\
             <pattern id='p' width='500' height='500' patternUnits='userSpaceOnUse'>",
        );
        for i in 0..100 {
            let cx = (i * 17) % 500;
            dense_pat.push_str(&format!(
                "<circle cx='{cx}' cy='250' r='240' fill='rgba(255,0,0,0.3)' \
                 stroke='blue' stroke-width='4'/>"
            ));
        }
        dense_pat.push_str("</pattern></defs>");
        for _ in 0..35 {
            dense_pat.push_str("<rect width='500' height='500' fill='url(#p)'/>");
        }
        dense_pat.push_str("</svg>");
        let err_dense = inspect_svg_at(&dense_pat, 2000, 2000, 4.0)
            .err()
            .expect("dense multi-shape pattern must exceed work budget");
        assert!(
            err_dense.to_string().contains("work exceeds the limit"),
            "unexpected refusal: {err_dense}"
        );
    }

    #[test]
    fn stroked_dash_expansion_charges_intermediate_memory_and_work_budget() {
        let grad = "<defs><linearGradient id='g'><stop offset='0%' stop-color='red'/>\
            <stop offset='100%' stop-color='blue'/></linearGradient></defs>";

        // 1. Lowered limits + tiny butt dasharray (reviewer probe 1: 1.98M dashes -> 507 MP > 4 MP).
        let butt_low = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>{grad}\
             <path d='M0 0 L140 140' stroke='url(#g)' stroke-width='4' \
             stroke-dasharray='0.0001 0.0001'/></svg>"
        );
        let tree_butt_low = usvg::Tree::from_str(&butt_low, &usvg::Options::default()).unwrap();
        let err_butt_low = inspect_tree(
            &tree_butt_low,
            (400, 400),
            tiny_skia::Transform::from_scale(4.0, 4.0),
            200_000,
            Some(200_000),
        )
        .err()
        .expect("tiny butt dasharray at lowered limits must exceed intermediate memory ceiling");
        assert!(
            err_butt_low
                .to_string()
                .contains("intermediate rendering buffers"),
            "unexpected refusal: {err_butt_low}"
        );

        // 2. Memory-only isolation for dash expansion (70,711 butt dashes = 18.1 MP > 4 MP
        //    under lowered limits, while work ops = 28.3 M << 1.8 B).
        let butt_mem_only = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>{grad}\
             <path d='M0 0 L100 100' stroke='url(#g)' stroke-width='4' stroke-linecap='butt' \
             stroke-dasharray='0.002 0.002'/></svg>"
        );
        let tree_mem_only =
            usvg::Tree::from_str(&butt_mem_only, &usvg::Options::default()).unwrap();
        let err_mem_only = inspect_tree(
            &tree_mem_only,
            (400, 400),
            tiny_skia::Transform::from_scale(4.0, 4.0),
            200_000,
            Some(200_000),
        )
        .err()
        .expect("70k butt dashes under lowered limits must exceed intermediate memory ceiling");
        assert!(
            err_mem_only
                .to_string()
                .contains("intermediate rendering buffers"),
            "unexpected refusal: {err_mem_only}"
        );

        // 3. Default limits + round caps (reviewer probe 2: 707,107 dashes -> 181 MP <= 256 MP
        //    memory, but 4.24 B > 1.8 B work ops).
        let round_default = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>{grad}\
             <path d='M0 0 L100 100' stroke='url(#g)' stroke-width='4' stroke-linecap='round' \
             stroke-dasharray='0.0002 0.0002'/></svg>"
        );
        let err_round_def = inspect_svg_at(&round_default, 400, 400, 4.0)
            .err()
            .expect("707k round-cap dashes at default limits must exceed work budget");
        assert!(
            err_round_def.to_string().contains("work exceeds the limit"),
            "unexpected refusal: {err_round_def}"
        );

        // 4. Pattern-multiplied butt dash work isolation (70 × 70,711 dashes × 400 = 1.98 B > 1.8 B,
        //    while peak intermediate memory is 18.1 MP << 256 MP).
        let mut pat_butt = String::from(
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'><defs>\
             <pattern id='p' width='10' height='10' patternUnits='userSpaceOnUse'>\
             <path d='M0 0 L100 100' fill='none' stroke='red' stroke-width='2' \
             stroke-linecap='butt' stroke-dasharray='0.002 0.002'/></pattern></defs>",
        );
        for _ in 0..70 {
            pat_butt.push_str("<rect width='10' height='10' fill='url(#p)'/>");
        }
        pat_butt.push_str("</svg>");
        let err_pat_butt = inspect_svg_at(&pat_butt, 400, 400, 4.0)
            .err()
            .expect("repeated butt-cap dashed pattern must exceed work budget");
        assert!(
            err_pat_butt.to_string().contains("work exceeds the limit"),
            "unexpected refusal: {err_pat_butt}"
        );

        // 5. Pattern-multiplied square dash work isolation (10 × 70,711 dashes × 3,000 = 2.12 B,
        //    while peak intermediate memory is 18.1 MP << 256 MP).
        let mut pat_square = String::from(
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'><defs>\
             <pattern id='p' width='10' height='10' patternUnits='userSpaceOnUse'>\
             <path d='M0 0 L100 100' fill='none' stroke='red' stroke-width='2' \
             stroke-linecap='square' stroke-dasharray='0.002 0.002'/></pattern></defs>",
        );
        for _ in 0..10 {
            pat_square.push_str("<rect width='10' height='10' fill='url(#p)'/>");
        }
        pat_square.push_str("</svg>");
        let err_pat_sq = inspect_svg_at(&pat_square, 400, 400, 4.0)
            .err()
            .expect("repeated square-cap dashed pattern must exceed work budget");
        assert!(
            err_pat_sq.to_string().contains("work exceeds the limit"),
            "unexpected refusal: {err_pat_sq}"
        );

        // 6. Reviewer probe 3: round caps near 1M dashes at lowered limits.
        let round_low = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>{grad}\
             <path d='M0 0 L140 140' stroke='url(#g)' stroke-width='4' stroke-linecap='round' \
             stroke-dasharray='0.0001 0.0001'/></svg>"
        );
        let tree_round_low = usvg::Tree::from_str(&round_low, &usvg::Options::default()).unwrap();
        let err_round_low = inspect_tree(
            &tree_round_low,
            (400, 400),
            tiny_skia::Transform::from_scale(4.0, 4.0),
            200_000,
            Some(200_000),
        )
        .err()
        .expect("tiny round dasharray at lowered limits must be refused");
        assert!(
            err_round_low
                .to_string()
                .contains("intermediate rendering buffers"),
            "unexpected refusal: {err_round_low}"
        );

        // 7. Closed cubic curve control polygon length bounds dash count; zero/negative periods
        //    mean no dashing.
        let curved_closed = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>{grad}\
             <path d='M0 0 C50 0 50 100 100 100 Z' fill='none' stroke='url(#g)' stroke-width='4' \
             stroke-linecap='round' stroke-dasharray='0.001 0.001'/></svg>"
        );
        let err_curve = inspect_svg_at(&curved_closed, 400, 400, 4.0)
            .err()
            .expect("closed cubic with tiny round dashes must exceed work budget");
        assert!(
            err_curve.to_string().contains("work exceeds the limit"),
            "unexpected refusal: {err_curve}"
        );

        for invalid_da in ["0 0", "-1 1"] {
            let no_dash = format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>{grad}\
                 <path d='M0 0 L100 100' stroke='url(#g)' stroke-width='4' \
                 stroke-dasharray='{invalid_da}'/></svg>"
            );
            assert!(
                inspect_svg_at(&no_dash, 400, 400, 4.0).is_ok(),
                "invalid dasharray `{invalid_da}` must mean no dashing"
            );
        }

        // 8. Controls: ordinary dashed chart, dotted page border, and 2,000-path dashed map pass.
        let mut chart = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='700' height='940'>{grad}\
             <rect width='700' height='940' fill='url(#g)' opacity='0.1'/>"
        );
        for i in 0..50 {
            let y = 20 + i * 18;
            chart.push_str(&format!(
                "<line x1='40' y1='{y}' x2='660' y2='{y}' stroke='#888' stroke-width='1' \
                 stroke-dasharray='4 2'/>"
            ));
        }
        chart.push_str("</svg>");
        let chart_info =
            inspect_svg_at(&chart, 2800, 3760, 4.0).expect("ordinary dashed chart must pass");
        assert!(
            chart_info.work_ops * 100 < MAX_WORK_OPS * 70
                && chart_info.peak_intermediate * 100 < MAX_INTERMEDIATE_PIXELS * 70,
            "chart shares too high: work={}, mem={}",
            chart_info.work_ops,
            chart_info.peak_intermediate
        );

        let border = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='700' height='940'>{grad}\
             <rect x='20' y='20' width='660' height='900' fill='url(#g)' fill-opacity='0.05' \
             stroke='#222' stroke-width='2' stroke-linecap='round' stroke-dasharray='1 3'/></svg>"
        );
        let border_info = inspect_svg_at(&border, 2800, 3760, 4.0)
            .expect("dotted border with round caps must pass");
        assert!(
            border_info.work_ops * 100 < MAX_WORK_OPS * 70
                && border_info.peak_intermediate * 100 < MAX_INTERMEDIATE_PIXELS * 70,
            "dotted border shares too high: work={}, mem={}",
            border_info.work_ops,
            border_info.peak_intermediate
        );

        for cap in ["butt", "round"] {
            let mut map = format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='700' height='940'>{grad}\
                 <rect width='700' height='940' fill='url(#g)' opacity='0.05'/>"
            );
            for p in 0..2000 {
                let x0 = (p % 40) as f32 * 17.0 + 5.0;
                let y0 = (p / 40) as f32 * 18.0 + 5.0;
                map.push_str(&format!("<path d='M{x0:.1} {y0:.1}"));
                for s in 0..50 {
                    let dx = (s % 10) as f32 * 1.5;
                    let dy = (s / 10) as f32 * 3.0 + (s % 2) as f32 * 1.2;
                    map.push_str(&format!(" L{:.1} {:.1}", x0 + dx, y0 + dy));
                }
                map.push_str(&format!(
                    "' fill='none' stroke='#444' stroke-width='1' stroke-linecap='{cap}' \
                     stroke-dasharray='4 2'/>"
                ));
            }
            map.push_str("</svg>");
            let map_info =
                inspect_svg_at(&map, 2800, 3760, 4.0).expect("2,000-path dashed map must pass");
            assert!(
                map_info.work_ops * 100 < MAX_WORK_OPS * 70
                    && map_info.peak_intermediate * 100 < MAX_INTERMEDIATE_PIXELS * 70,
                "2,000-path dashed map ({cap}) shares too high: work={}, mem={}",
                map_info.work_ops,
                map_info.peak_intermediate
            );
        }
    }

    #[test]
    fn path_segment_counts_charge_work_budget_across_fills_strokes_and_clips() {
        let make_curves = |n: usize| -> String {
            let mut d = String::with_capacity(n * 18 + 8);
            d.push_str("M0 0");
            for i in 0..n {
                let x = i % 10;
                let y = (i * 3) % 10;
                d.push_str(&format!(
                    " C{x} {y} {} {} {} {}",
                    (x + 3) % 10,
                    (y + 5) % 10,
                    (x + 1) % 10,
                    (y + 2) % 10
                ));
            }
            d
        };
        let make_lines = |n: usize| -> String {
            let mut d = String::with_capacity(n * 8 + 8);
            d.push_str("M0 0");
            for i in 0..n {
                d.push_str(&format!(" L{} {}", i % 10, (i * 3) % 10));
            }
            d
        };
        let pat_svg = |inner: &str, uses: usize| -> String {
            let mut s = format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='200'><defs>\
                 <pattern id='p' width='10' height='10' patternUnits='userSpaceOnUse'>{inner}\
                 </pattern></defs>"
            );
            for _ in 0..uses {
                s.push_str("<rect width='10' height='10' fill='url(#p)'/>");
            }
            s.push_str("</svg>");
            s
        };

        // 1. Reviewer probe 2a: 1,900 round-stroked cubic curves in a 10×10 pattern × 1,000 uses.
        let curves_1900 = make_curves(1900);
        let pat_curves = pat_svg(
            &format!(
                "<path d='{curves_1900}' fill='none' stroke='red' stroke-width='3' \
                 stroke-linejoin='round' stroke-linecap='round'/>"
            ),
            1000,
        );
        let err_pat_curves = inspect_svg_at(&pat_curves, 800, 800, 4.0)
            .err()
            .expect("1000×1900 round-stroked curves in pattern must exceed work budget");
        assert!(
            err_pat_curves
                .to_string()
                .contains("work exceeds the limit"),
            "unexpected refusal: {err_pat_curves}"
        );

        // 2. Reviewer probe 2b & FILL_CURVE_SEGMENT_OPS isolation: 1,950 cubic curves inside
        //    <clipPath> in a 10×10 pattern × 950 uses (1.8525M × 1,200 = 2.223 B > 1.8 B).
        let curves_1950 = make_curves(1950);
        let mut clip_pat = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='200'><defs>\
             <clipPath id='c'><path d='{curves_1950}'/></clipPath>\
             <pattern id='p' width='10' height='10' patternUnits='userSpaceOnUse'>\
             <g clip-path='url(#c)'><rect width='10' height='10' fill='red'/></g>\
             </pattern></defs>"
        );
        for _ in 0..950 {
            clip_pat.push_str("<rect width='10' height='10' fill='url(#p)'/>");
        }
        clip_pat.push_str("</svg>");
        let err_clip = inspect_svg_at(&clip_pat, 800, 800, 4.0)
            .err()
            .expect("950×1950 clipped curves in pattern must exceed work budget");
        assert!(
            err_clip.to_string().contains("work exceeds the limit"),
            "unexpected refusal: {err_clip}"
        );

        // 3. FILL_LINE_SEGMENT_OPS isolation: 4,000 filled line segments × 2,000 uses (2.0 B).
        let lines_4000 = make_lines(4000);
        let pat_fill_lines = pat_svg(
            &format!("<path d='{lines_4000}' fill='red' stroke='none'/>"),
            2000,
        );
        let err_fill_lines = inspect_svg_at(&pat_fill_lines, 800, 800, 4.0)
            .err()
            .expect("2000×4000 filled lines in pattern must exceed work budget");
        assert!(
            err_fill_lines
                .to_string()
                .contains("work exceeds the limit"),
            "unexpected refusal: {err_fill_lines}"
        );

        // 4. STROKE_LINE_SEGMENT_OPS isolation: 2,000 butt-stroked lines × 2,000 uses (2.0 B).
        let lines_2000 = make_lines(2000);
        let pat_stroke_lines = pat_svg(
            &format!(
                "<path d='{lines_2000}' fill='none' stroke='red' stroke-width='2' \
                 stroke-linecap='butt' stroke-linejoin='miter'/>"
            ),
            2000,
        );
        let err_stroke_lines = inspect_svg_at(&pat_stroke_lines, 800, 800, 4.0)
            .err()
            .expect("2000×2000 butt-stroked lines in pattern must exceed work budget");
        assert!(
            err_stroke_lines
                .to_string()
                .contains("work exceeds the limit"),
            "unexpected refusal: {err_stroke_lines}"
        );

        // 5. STROKE_CURVE_SEGMENT_OPS isolation: 1,000 butt-stroked cubics × 1,000 uses (2.4 B).
        let curves_1000 = make_curves(1000);
        let pat_stroke_curves = pat_svg(
            &format!(
                "<path d='{curves_1000}' fill='none' stroke='red' stroke-width='2' \
                 stroke-linecap='butt' stroke-linejoin='miter'/>"
            ),
            1000,
        );
        let err_stroke_curves = inspect_svg_at(&pat_stroke_curves, 800, 800, 4.0)
            .err()
            .expect("1000×1000 butt-stroked curves in pattern must exceed work budget");
        assert!(
            err_stroke_curves
                .to_string()
                .contains("work exceeds the limit"),
            "unexpected refusal: {err_stroke_curves}"
        );

        // 6. STROKE_ROUND_SEGMENT_EXTRA_OPS isolation: 1,000 round-stroked cubics × 700 uses
        //    (base 700k × 2,400 = 1.68 B < 1.8 B; with +600 round extra = 2.10 B > 1.8 B).
        let pat_stroke_round = pat_svg(
            &format!(
                "<path d='{curves_1000}' fill='none' stroke='red' stroke-width='2' \
                 stroke-linecap='round' stroke-linejoin='round'/>"
            ),
            700,
        );
        let err_stroke_round = inspect_svg_at(&pat_stroke_round, 800, 800, 4.0)
            .err()
            .expect("700×1000 round-stroked curves must exceed work budget via round-join extra");
        assert!(
            err_stroke_round
                .to_string()
                .contains("work exceeds the limit"),
            "unexpected refusal: {err_stroke_round}"
        );

        // 7. Control: a single drawing with 500,000 path segments drawn once passes cleanly.
        let lines_500k = make_lines(500_000);
        let single_500k = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='700' height='500'>\
             <defs><linearGradient id='g'><stop offset='0%' stop-color='red'/>\
             <stop offset='100%' stop-color='blue'/></linearGradient></defs>\
             <path d='{lines_500k}' fill='url(#g)' stroke='url(#g)' stroke-width='1' \
             stroke-linecap='butt' stroke-linejoin='miter'/></svg>"
        );
        assert!(
            inspect_svg_at(&single_500k, 2800, 2000, 4.0).is_ok(),
            "single 500,000-segment path drawn once must pass with clear margin"
        );
    }

    #[test]
    fn stroked_curves_over_device_size_limit_are_refused() {
        let grad = "<defs><linearGradient id='g'><stop offset='0%' stop-color='red'/>\
            <stop offset='100%' stop-color='blue'/></linearGradient></defs>";

        // 1. Huge local coordinates on a stroked cubic (including inside an isolated group).
        let huge_local = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>{grad}\
             <g opacity='0.5'><path d='M0 0 C100000 0 100000 100000 0 100000' \
             fill='none' stroke='url(#g)' stroke-width='4'/></g></svg>"
        );
        let err_local = inspect_svg_at(&huge_local, 400, 400, 4.0)
            .err()
            .expect("stroked cubic exceeding 65,536 device px must be refused");
        assert!(
            err_local.to_string().contains("work exceeds the limit"),
            "unexpected refusal: {err_local}"
        );

        // 2. Small local coordinates scaled past 65,536 device px by a group transform.
        let huge_scale = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>{grad}\
             <g transform='scale(100000)'><path d='M0 0 Q10 0 10 10' \
             fill='none' stroke='url(#g)' stroke-width='1'/></g></svg>"
        );
        let err_scale = inspect_svg_at(&huge_scale, 400, 400, 4.0)
            .err()
            .expect("scaled stroked quad exceeding 65,536 device px must be refused");
        assert!(
            err_scale.to_string().contains("work exceeds the limit"),
            "unexpected refusal: {err_scale}"
        );

        // 3. Threshold boundary: at scale 4, size = 4 * (16384 + 2) = 65544 > 65536 is refused;
        //    size = 4 * (16000 + 2) = 64008 <= 65536 is accepted.
        let just_over = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>{grad}\
             <path d='M0 0 C16384 0 16384 100 0 100' fill='none' stroke='url(#g)' \
             stroke-width='2'/></svg>"
        );
        assert!(
            inspect_svg_at(&just_over, 400, 400, 4.0).is_err(),
            "stroked cubic just above 65,536 device px must be refused"
        );
        let under = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>{grad}\
             <path d='M0 0 C16000 0 16000 100 0 100' fill='none' stroke='url(#g)' \
             stroke-width='2'/></svg>"
        );
        assert!(
            inspect_svg_at(&under, 400, 400, 4.0).is_ok(),
            "stroked cubic below 65,536 device px must be accepted"
        );

        // 4. Filled-only large curve is not refused by the stroked-curve size check.
        let filled_large = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>{grad}\
             <path d='M0 0 C100000 0 100000 100000 0 100000 Z' fill='url(#g)' stroke='none'/></svg>"
        );
        assert!(
            inspect_svg_at(&filled_large, 400, 400, 4.0).is_ok(),
            "filled-only large curve must not trigger stroked-curve size refusal"
        );

        // 5. Ordinary stroked curves at page size (700×940 -> 2800×3760) and at max fallback size
        //    (1024×1024 -> 4096×4096) remain untouched.
        let page_curves = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='700' height='940'>{grad}\
             <path d='M10 10 C250 10 450 930 690 930 Q350 470 10 930' fill='none' \
             stroke='url(#g)' stroke-width='4' stroke-linecap='round'/></svg>"
        );
        assert!(
            inspect_svg_at(&page_curves, 2800, 3760, 4.0).is_ok(),
            "page-size stroked curves must pass"
        );

        let max_fallback_curves = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='1024' height='1024'>{grad}\
             <path d='M10 10 C340 10 680 1014 1014 1014 Q512 512 10 1014' fill='none' \
             stroke='url(#g)' stroke-width='8' stroke-linecap='round'/></svg>"
        );
        assert!(
            inspect_svg_at(&max_fallback_curves, 4096, 4096, 4.0).is_ok(),
            "max-fallback-size stroked curves must pass"
        );
    }

    #[test]
    fn per_contour_dash_counting_refuses_multi_contour_and_long_period_patterns() {
        let grad = "<defs><linearGradient id='g'><stop offset='0%' stop-color='red'/>\
            <stop offset='100%' stop-color='blue'/></linearGradient></defs>";

        // 1. Many short dashed contours under lowered limits (100,000 contours × 2 entries =
        //    200,000 dashes -> 51.2 MP > 4 MP intermediate ceiling).
        let mut short_100k = String::with_capacity(100_000 * 18);
        for _ in 0..100_000 {
            short_100k.push_str("M10 10 L10.01 10.01 ");
        }
        let svg_short_low = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>{grad}\
             <path d='{short_100k}' fill='none' stroke='url(#g)' stroke-width='4' \
             stroke-dasharray='0.001 1000000'/></svg>"
        );
        let tree_short_low =
            usvg::Tree::from_str(&svg_short_low, &usvg::Options::default()).unwrap();
        let err_short_low = inspect_tree(
            &tree_short_low,
            (400, 400),
            tiny_skia::Transform::from_scale(4.0, 4.0),
            200_000,
            Some(200_000),
        )
        .err()
        .expect("100k short dashed contours under lowered limits must be refused");
        assert!(
            err_short_low
                .to_string()
                .contains("intermediate rendering buffers"),
            "unexpected refusal: {err_short_low}"
        );

        // 2. Many short round-capped dashed contours at default limits (200,000 contours × 2 =
        //    400,000 dashes × 6,000 = 2.4 B > 1.8 B work ceiling).
        let mut short_200k = String::with_capacity(200_000 * 18);
        for _ in 0..200_000 {
            short_200k.push_str("M10 10 L10.01 10.01 ");
        }
        let svg_short_def = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>{grad}\
             <path d='{short_200k}' fill='none' stroke='url(#g)' stroke-width='4' \
             stroke-linecap='round' stroke-dasharray='0.001 1000000'/></svg>"
        );
        let err_short_def = inspect_svg_at(&svg_short_def, 400, 400, 4.0)
            .err()
            .expect("200k short round-capped dashed contours at default limits must be refused");
        assert!(
            err_short_def.to_string().contains("work exceeds the limit"),
            "unexpected refusal: {err_short_def}"
        );

        // 3. Pattern with many tiny entries inside a long period (60 contours × 10,002 entries =
        //    600,120 dashes × 6,000 = 3.6 B > 1.8 B work ceiling).
        let mut tiny_da = String::with_capacity(10_000 * 7 + 20);
        for _ in 0..10_000 {
            tiny_da.push_str("0.0001 ");
        }
        tiny_da.push_str("10000000 10000000");
        let mut c60 = String::with_capacity(60 * 14);
        for _ in 0..60 {
            c60.push_str("M10 10 L12 12 ");
        }
        let svg_tiny_da = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>{grad}\
             <path d='{c60}' fill='none' stroke='url(#g)' stroke-width='4' \
             stroke-linecap='round' stroke-dasharray='{tiny_da}'/></svg>"
        );
        let err_tiny_da = inspect_svg_at(&svg_tiny_da, 400, 400, 4.0)
            .err()
            .expect("tiny dash entries inside a long period must be refused");
        assert!(
            err_tiny_da.to_string().contains("work exceeds the limit"),
            "unexpected refusal: {err_tiny_da}"
        );

        // 4. Pattern with many zero entries inside a long period (300 contours × 8,002 entries =
        //    2.4 M dashes -> 614.5 MP > 256 MP intermediate ceiling).
        let mut zero_da = String::with_capacity(8_000 * 2 + 20);
        for _ in 0..8_000 {
            zero_da.push_str("0 ");
        }
        zero_da.push_str("10000000 10000000");
        let mut c300 = String::with_capacity(300 * 14);
        for _ in 0..300 {
            c300.push_str("M10 10 L11 11 ");
        }
        let svg_zero_da = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>{grad}\
             <path d='{c300}' fill='none' stroke='url(#g)' stroke-width='4' \
             stroke-linecap='round' stroke-dasharray='{zero_da}'/></svg>"
        );
        let err_zero_da = inspect_svg_at(&svg_zero_da, 400, 400, 4.0)
            .err()
            .expect("zero dash entries inside a long period must be refused");
        assert!(
            err_zero_da
                .to_string()
                .contains("intermediate rendering buffers"),
            "unexpected refusal: {err_zero_da}"
        );
    }

    #[test]
    fn page_size_real_drawings_stay_well_below_ceilings() {
        let blur = "<defs><filter id='b'><feGaussianBlur stdDeviation='2'/></filter></defs>\
            <rect x='10' y='10' width='40' height='20' fill='#ccc' filter='url(#b)'/>";

        // 1. 250 dashed curved paths of 10 curves each.
        let mut dashed_curves =
            format!("<svg xmlns='http://www.w3.org/2000/svg' width='700' height='940'>{blur}");
        for p in 0..250 {
            let x0 = (p % 10) as f32 * 66.0 + 20.0;
            let y0 = (p / 10) as f32 * 35.0 + 40.0;
            dashed_curves.push_str(&format!("<path d='M{x0:.1} {y0:.1}"));
            for s in 0..10 {
                let x = x0 + s as f32 * 6.0;
                let y = y0 + if s % 2 == 0 { 8.0 } else { -8.0 };
                dashed_curves.push_str(&format!(
                    " C{:.1} {:.1} {:.1} {:.1} {:.1} {:.1}",
                    x + 2.0,
                    y,
                    x + 4.0,
                    y0,
                    x + 6.0,
                    y0
                ));
            }
            dashed_curves.push_str(
                "' fill='none' stroke='#335577' stroke-width='1.5' \
                 stroke-linecap='round' stroke-dasharray='4 2'/>",
            );
        }
        dashed_curves.push_str("</svg>");

        // 2. 400 round-capped dashed polylines of 50 segments each.
        let mut round_polylines =
            format!("<svg xmlns='http://www.w3.org/2000/svg' width='700' height='940'>{blur}");
        for p in 0..400 {
            let x0 = (p % 20) as f32 * 33.0 + 20.0;
            let y0 = (p / 20) as f32 * 44.0 + 40.0;
            round_polylines.push_str(&format!("<path d='M{x0:.1} {y0:.1}"));
            for s in 0..50 {
                let dx = (s % 10) as f32 * 2.8;
                let dy = (s / 10) as f32 * 6.0 + (s % 2) as f32 * 1.5;
                round_polylines.push_str(&format!(" L{:.1} {:.1}", x0 + dx, y0 + dy));
            }
            round_polylines.push_str(
                "' fill='none' stroke='#333' stroke-width='1' \
                 stroke-linecap='round' stroke-dasharray='4 2'/>",
            );
        }
        round_polylines.push_str("</svg>");

        // 3. 400 small rounded icons under one filter.
        let mut icons_400 = String::from(
            "<svg xmlns='http://www.w3.org/2000/svg' width='700' height='940'>\
             <defs><filter id='s'><feGaussianBlur stdDeviation='1.5'/></filter></defs>\
             <g filter='url(#s)'>",
        );
        for i in 0..400 {
            let x = (i % 20) as f32 * 33.0 + 20.0;
            let y = (i / 20) as f32 * 44.0 + 20.0;
            icons_400.push_str(&format!(
                "<rect x='{x:.1}' y='{y:.1}' width='24' height='24' rx='4' ry='4' \
                 fill='#eef3f8' stroke='#224488' stroke-width='1.5'/>\
                 <path d='M{:.1} {:.1} C{:.1} {:.1} {:.1} {:.1} {:.1} {:.1}' \
                 fill='none' stroke='#224488' stroke-width='1.5' stroke-linecap='round'/>",
                x + 5.0,
                y + 12.0,
                x + 9.0,
                y + 5.0,
                x + 15.0,
                y + 19.0,
                x + 19.0,
                y + 12.0
            ));
        }
        icons_400.push_str("</g></svg>");

        // 4. One path of 5,000 stroked curves.
        let mut curves_5000 = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='700' height='940'>{blur}\
             <path d='M20 40"
        );
        for i in 0..5000 {
            let col = i % 100;
            let row = i / 100;
            let x = 20.0 + col as f32 * 6.5;
            let y = 40.0 + row as f32 * 17.0;
            if col == 0 && row > 0 {
                curves_5000.push_str(&format!(" M{x:.1} {y:.1}"));
            }
            curves_5000.push_str(&format!(
                " C{:.1} {:.1} {:.1} {:.1} {:.1} {:.1}",
                x + 2.0,
                y + 6.0,
                x + 4.5,
                y - 6.0,
                x + 6.5,
                y
            ));
        }
        curves_5000.push_str(
            "' fill='none' stroke='#224488' stroke-width='1.5' stroke-linecap='round'/></svg>",
        );

        for (label, svg) in [
            ("dashed_curves_250x10", &dashed_curves),
            ("round_dashed_polylines_400x50", &round_polylines),
            ("rounded_icons_400_filtered", &icons_400),
            ("single_path_5000_stroked_curves", &curves_5000),
        ] {
            let info = inspect_svg_at(svg, 2800, 3760, 4.0)
                .unwrap_or_else(|e| panic!("{label} must be accepted: {e}"));
            assert!(info.warnings.is_empty(), "{label}: {:?}", info.warnings);
            assert!(
                info.work_ops * 100 < MAX_WORK_OPS * 85,
                "{label} work share >= 85%: {} / {}",
                info.work_ops,
                MAX_WORK_OPS
            );
            assert!(
                info.peak_intermediate * 100 < MAX_INTERMEDIATE_PIXELS * 85,
                "{label} memory share >= 85%: {} / {}",
                info.peak_intermediate,
                MAX_INTERMEDIATE_PIXELS
            );
        }
    }

    fn base64_encode_test(input: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
        for chunk in input.chunks(3) {
            let b0 = u32::from(chunk[0]);
            let b1 = if chunk.len() > 1 {
                u32::from(chunk[1])
            } else {
                0
            };
            let b2 = if chunk.len() > 2 {
                u32::from(chunk[2])
            } else {
                0
            };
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
}
