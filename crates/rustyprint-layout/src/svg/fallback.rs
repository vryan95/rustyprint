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
/// Maximum estimated filter pixel operations during a single `resvg::render` call
/// (calibrated against release render timings across representative page-size and 4096 × 4096
/// filters at ~200–300 M ops/s).
pub(crate) const MAX_FILTER_OPS: u64 = 2_500_000_000;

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
    /// Returns `None` if the painted extent overflows drawable coordinates.
    pub(crate) fn overflow_extent(
        &self,
        origin_rect: Rect,
        local: (f32, f32, f32, f32),
    ) -> Option<Rect> {
        let Some(bbox) = self.tree.root().abs_layer_bounding_box() else {
            return Some(origin_rect);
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
            return None;
        }
        Some(extent)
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
fn inspect_tree(
    tree: &usvg::Tree,
    output_size: (u32, u32),
    root_transform: tiny_skia::Transform,
    max_image_pixels: u64,
    max_svg_pixels: Option<u64>,
) -> Result<Inspection, SvgWarning> {
    let output_pixels = dims_pixels(output_size);
    let max_intermediate = effective_intermediate_limit(max_image_pixels, max_svg_pixels);
    let mut inspector = TreeInspector {
        output_pixels,
        max_image_pixels,
        max_intermediate,
        total_filter_primitives: 0,
        filter_ops: 0,
        live_intermediate: output_pixels,
        peak_intermediate: output_pixels,
        seen_rasters: HashSet::new(),
        embedded_raster_pixels: 0,
        warnings: Vec::new(),
    };
    let canvas = tiny_skia::Rect::from_xywh(0.0, 0.0, output_size.0 as f32, output_size.1 as f32);
    inspector.group(
        tree.root(),
        root_transform,
        canvas,
        output_size,
        output_size,
    )?;
    Ok(Inspection {
        warnings: inspector.warnings,
        embedded_raster_pixels: inspector.embedded_raster_pixels,
    })
}

fn dims_pixels(dims: (u32, u32)) -> u64 {
    u64::from(dims.0).saturating_mul(u64::from(dims.1))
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
    output_pixels: u64,
    max_image_pixels: u64,
    max_intermediate: u64,
    total_filter_primitives: usize,
    filter_ops: u64,
    live_intermediate: u64,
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

    fn push_intermediate(&mut self, pixels: u64) -> Result<(), SvgWarning> {
        self.live_intermediate = self.live_intermediate.saturating_add(pixels);
        self.peak_intermediate = self.peak_intermediate.max(self.live_intermediate);
        if self.peak_intermediate > self.max_intermediate {
            return Err(SvgWarning::FilterLimitExceeded {
                reason: Cow::Owned(format!(
                    "intermediate rendering buffers exceed the limit of {} pixels",
                    self.max_intermediate
                )),
            });
        }
        Ok(())
    }

    fn pop_intermediate(&mut self, pixels: u64) {
        self.live_intermediate = self.live_intermediate.saturating_sub(pixels);
    }

    fn charge_ops(&mut self, ops: u64) -> Result<(), SvgWarning> {
        self.filter_ops = self.filter_ops.saturating_add(ops);
        if self.filter_ops > MAX_FILTER_OPS {
            return Err(SvgWarning::FilterLimitExceeded {
                reason: Cow::Borrowed("filter work exceeds the limit of 2500000000 operations"),
            });
        }
        Ok(())
    }

    /// Estimates the dimensions of an isolated group's `sub_pixmap` in `resvg`
    /// (`resvg/src/render.rs:106-152`, clamped to `max_bbox` = `5 * max_bbox_dims`).
    fn layer_dims(
        group: &usvg::Group,
        transform: tiny_skia::Transform,
        max_bbox_dims: (u32, u32),
    ) -> (u32, u32) {
        let max_w = (f64::from(max_bbox_dims.0) * 5.0).min(f64::from(u32::MAX));
        let max_h = (f64::from(max_bbox_dims.1) * 5.0).min(f64::from(u32::MAX));
        let Some(bbox) = group
            .layer_bounding_box()
            .and_then(|r| r.transform(transform))
        else {
            return max_bbox_dims;
        };
        let w = f64::from(bbox.width()).ceil() + 4.0;
        let h = f64::from(bbox.height()).ceil() + 4.0;
        if w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0 {
            (w.clamp(1.0, max_w) as u32, h.clamp(1.0, max_h) as u32)
        } else {
            (max_w as u32, max_h as u32)
        }
    }

    fn group(
        &mut self,
        group: &usvg::Group,
        parent_transform: tiny_skia::Transform,
        visible_area: Option<tiny_skia::Rect>,
        parent_target_dims: (u32, u32),
        max_bbox_dims: (u32, u32),
    ) -> Result<(), SvgWarning> {
        rustyprint_dom::budget::check_deadline();
        let transform = parent_transform.pre_concat(group.transform());
        let mut visible_area = if group.opacity().get() > 0.0 {
            visible_area
        } else {
            None
        };
        if let Some(clip) = group.clip_path() {
            visible_area = visible_area
                .and_then(|v| clip_bounds(clip, transform).and_then(|c| intersect_rect(v, c)));
        }
        if let Some(mask) = group.mask() {
            let mask_bounds = mask.rect().transform(transform).and_then(|mr| {
                mask.root()
                    .layer_bounding_box()
                    .and_then(|r| r.transform(transform))
                    .and_then(|lr| intersect_rect(mr.to_rect(), lr.to_rect()))
            });
            visible_area =
                visible_area.and_then(|v| mask_bounds.and_then(|m| intersect_rect(v, m)));
        }
        let isolated = if group.should_isolate() {
            let dims = Self::layer_dims(group, transform, max_bbox_dims);
            let layer_px = dims_pixels(dims);
            self.push_intermediate(layer_px)?;
            Some((dims, layer_px))
        } else {
            None
        };
        let target_dims = match isolated {
            Some((dims, _)) => dims,
            None => parent_target_dims,
        };
        let result = self.group_inner(group, transform, target_dims, max_bbox_dims, visible_area);
        if let Some((_, layer_px)) = isolated {
            self.pop_intermediate(layer_px);
        }
        result
    }

    fn group_inner(
        &mut self,
        group: &usvg::Group,
        transform: tiny_skia::Transform,
        target_dims: (u32, u32),
        max_bbox_dims: (u32, u32),
        visible_area: Option<tiny_skia::Rect>,
    ) -> Result<(), SvgWarning> {
        if group.filters().len() > MAX_FILTERS_PER_GROUP {
            return Err(SvgWarning::FilterLimitExceeded {
                reason: Cow::Borrowed("more than 8 filters chained on one group"),
            });
        }
        for filter in group.filters() {
            self.filter(group, filter, transform, max_bbox_dims, visible_area)?;
        }
        if let Some(clip) = group.clip_path() {
            self.clip_path(clip, transform, target_dims, max_bbox_dims)?;
        }
        if let Some(mask) = group.mask() {
            self.mask(mask, transform, target_dims, max_bbox_dims, visible_area)?;
        }
        for child in group.children() {
            match child {
                usvg::Node::Group(inner) => {
                    self.group(inner, transform, visible_area, target_dims, max_bbox_dims)?
                }
                usvg::Node::Path(path) => self.path(path, transform, visible_area)?,
                usvg::Node::Image(image) => {
                    self.image(image, transform, visible_area, target_dims)?
                }
                usvg::Node::Text(text) => self.group(
                    text.flattened(),
                    transform,
                    visible_area,
                    target_dims,
                    max_bbox_dims,
                )?,
            }
        }
        Ok(())
    }

    fn clip_path(
        &mut self,
        clip: &usvg::ClipPath,
        transform: tiny_skia::Transform,
        target_dims: (u32, u32),
        max_bbox_dims: (u32, u32),
    ) -> Result<(), SvgWarning> {
        rustyprint_dom::budget::check_deadline();
        let target_px = dims_pixels(target_dims);
        // `resvg/src/clip.rs:11,25`: clip_pixmap (4 B/px) + alpha mask (1 B/px) ≈ 1.25x target.
        let clip_px = target_px.saturating_add(target_px / 4);
        self.push_intermediate(clip_px)?;
        let res = (|| {
            // Paints and filters inside `<clipPath>` are ignored by SVG, so pass `None` to
            // suppress paint/filter warnings while still enforcing memory and CPU ceilings.
            self.group(
                clip.root(),
                transform.pre_concat(clip.transform()),
                None,
                target_dims,
                max_bbox_dims,
            )?;
            if let Some(nested) = clip.clip_path() {
                self.clip_path(nested, transform, target_dims, max_bbox_dims)?;
            }
            Ok(())
        })();
        self.pop_intermediate(clip_px);
        res
    }

    fn mask(
        &mut self,
        mask: &usvg::Mask,
        transform: tiny_skia::Transform,
        target_dims: (u32, u32),
        max_bbox_dims: (u32, u32),
        visible_area: Option<tiny_skia::Rect>,
    ) -> Result<(), SvgWarning> {
        rustyprint_dom::budget::check_deadline();
        let target_px = dims_pixels(target_dims);
        // `resvg/src/mask.rs:17,22,44`: mask_pixmap (4 B/px) + 2 masks (2 B/px) ≈ 1.5x target.
        let mask_px = target_px.saturating_add(target_px / 2);
        self.push_intermediate(mask_px)?;
        let res = (|| {
            self.group(
                mask.root(),
                transform,
                visible_area,
                target_dims,
                max_bbox_dims,
            )?;
            if let Some(nested) = mask.mask() {
                self.mask(nested, transform, target_dims, max_bbox_dims, visible_area)?;
            }
            Ok(())
        })();
        self.pop_intermediate(mask_px);
        res
    }

    fn path(
        &mut self,
        path: &usvg::Path,
        transform: tiny_skia::Transform,
        visible_area: Option<tiny_skia::Rect>,
    ) -> Result<(), SvgWarning> {
        if !path.is_visible() {
            return Ok(());
        }
        if let Some(fill) = path.fill() {
            let fill_visible = fill.opacity().get() > 0.0
                && intersects_visible(
                    path.bounding_box().and_then(|r| r.transform(transform)),
                    visible_area,
                );
            self.paint(
                fill.paint(),
                transform,
                fill_visible.then_some(visible_area).flatten(),
            )?;
        }
        if let Some(stroke) = path.stroke() {
            let stroke_visible = stroke.opacity().get() > 0.0
                && intersects_visible(
                    path.stroke_bounding_box()
                        .or_else(|| path.bounding_box())
                        .and_then(|r| r.transform(transform)),
                    visible_area,
                );
            self.paint(
                stroke.paint(),
                transform,
                stroke_visible.then_some(visible_area).flatten(),
            )?;
        }
        Ok(())
    }

    fn paint(
        &mut self,
        paint: &usvg::Paint,
        transform: tiny_skia::Transform,
        visible_area: Option<tiny_skia::Rect>,
    ) -> Result<(), SvgWarning> {
        let visible = visible_area.is_some();
        match paint {
            usvg::Paint::Color(_) => Ok(()),
            usvg::Paint::LinearGradient(lg) => {
                let len = (lg.x2() - lg.x1()).hypot(lg.y2() - lg.y1());
                if visible
                    && (lg.stops().is_empty()
                        || lg.transform().invert().is_none()
                        || !len.is_finite())
                {
                    self.warn(SvgWarning::UnreadableValue);
                }
                Ok(())
            }
            usvg::Paint::RadialGradient(rg) => {
                let len = (rg.cx() - rg.fx()).hypot(rg.cy() - rg.fy());
                if visible
                    && (rg.stops().is_empty()
                        || rg.transform().invert().is_none()
                        || !len.is_finite())
                {
                    self.warn(SvgWarning::UnreadableValue);
                }
                Ok(())
            }
            usvg::Paint::Pattern(pattern) => self.pattern(pattern, transform, visible_area),
        }
    }

    fn pattern(
        &mut self,
        pattern: &usvg::Pattern,
        transform: tiny_skia::Transform,
        visible_area: Option<tiny_skia::Rect>,
    ) -> Result<(), SvgWarning> {
        rustyprint_dom::budget::check_deadline();
        // Mirrors `resvg/src/path.rs:184-194` tile size calculation.
        let (sx, sy) = transform.pre_concat(pattern.transform()).get_scale();
        let rect = pattern.rect();
        let tw = (f64::from(rect.width()) * f64::from(sx)).round();
        let th = (f64::from(rect.height()) * f64::from(sy)).round();
        let over_image_limit = self.max_image_pixels <= MAX_PATTERN_TILE_PIXELS;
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
                over_image_limit,
            });
        }
        if tw < 1.0 || th < 1.0 {
            // `resvg/src/path.rs:190-193`: IntSize::from_wh returns None -> shape silently skipped.
            if visible_area.is_some() {
                self.warn(SvgWarning::PatternNotDrawn);
            }
            return Ok(());
        }
        let iw = tw as u32;
        let ih = th as u32;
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
        self.push_intermediate(tile_pixels)?;
        let tile_ts =
            tiny_skia::Transform::from_scale(iw as f32 / rect.width(), ih as f32 / rect.height());
        let tile_visible =
            visible_area.and_then(|_| tiny_skia::Rect::from_xywh(0.0, 0.0, iw as f32, ih as f32));
        let res = self.group(pattern.root(), tile_ts, tile_visible, (iw, ih), (iw, ih));
        self.pop_intermediate(tile_pixels);
        res
    }

    fn filter(
        &mut self,
        group: &usvg::Group,
        filter: &usvg::filter::Filter,
        transform: tiny_skia::Transform,
        canvas_dims: (u32, u32),
        visible_area: Option<tiny_skia::Rect>,
    ) -> Result<(), SvgWarning> {
        rustyprint_dom::budget::check_deadline();
        let frect = filter.rect();
        let content_meets_visible = visible_area.is_some()
            && intersects_visible(visible_content_bbox(group, transform), visible_area);
        let mapped_filter = frect.transform(transform);
        let filter_meets_visible =
            intersects_visible(mapped_filter.map(|r| r.to_rect()), visible_area);
        let any_visible = content_meets_visible || filter_meets_visible;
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
        let (sx, sy) = transform.get_scale();
        // Simple region bounds check: check scaled region area and whether it intersects the
        // output canvas `[0, w) × [0, h)`.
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
        let region_pixels = (region_area as u64).max(1);
        let region_dims = (
            fw.ceil().clamp(1.0, f64::from(u32::MAX)) as u32,
            fh.ceil().clamp(1.0, f64::from(u32::MAX)) as u32,
        );
        // Only warn for a filter region outside the image when the filtered element's own
        // visible content meets the visible area (so off-canvas artboard leftovers stay silent).
        if content_meets_visible {
            let canvas_w = canvas_dims.0 as f32;
            let canvas_h = canvas_dims.1 as f32;
            let outside = match mapped_filter {
                Some(mapped) => {
                    mapped.right() <= 0.0
                        || mapped.left() >= canvas_w
                        || mapped.bottom() <= 0.0
                        || mapped.top() >= canvas_h
                }
                None => true,
            };
            if outside {
                self.warn(SvgWarning::FilterNotDrawn {
                    reason: "its region lies outside the image",
                });
            }
        }
        // `resvg/src/filter/mod.rs:386-525` keeps every primitive's result pixmap alive until
        // the filter finishes, plus up to 2 working buffers (e.g. `iir_blur` f64 buffer).
        let filter_mem = region_pixels.saturating_mul((primitives.len() as u64).saturating_add(3));
        self.push_intermediate(filter_mem)?;
        let prim_visible = any_visible.then_some(visible_area).flatten();
        let res = self.filter_primitives(
            filter,
            transform,
            (sx, sy),
            region_pixels,
            region_dims,
            prim_visible,
        );
        self.pop_intermediate(filter_mem);
        res
    }

    fn filter_primitives(
        &mut self,
        filter: &usvg::filter::Filter,
        transform: tiny_skia::Transform,
        scale: (f32, f32),
        region_pixels: u64,
        region_dims: (u32, u32),
        visible_area: Option<tiny_skia::Rect>,
    ) -> Result<(), SvgWarning> {
        let visible = visible_area.is_some();
        let (sx, sy) = scale;
        let frect = filter.rect();
        let mut defined: Vec<(&str, usvg::NonZeroRect)> = Vec::new();
        for primitive in filter.primitives() {
            rustyprint_dom::budget::check_deadline();
            let prect = primitive.rect();
            let pw = (f64::from(prect.width()) * f64::from(sx)).round();
            let ph = (f64::from(prect.height()) * f64::from(sy)).round();
            if visible && (pw < 1.0 || ph < 1.0) {
                self.warn(SvgWarning::FilterNotDrawn {
                    reason: "a filter primitive has an empty subregion",
                });
            }
            let check_input = |input: &usvg::filter::Input, warnings: &mut Vec<SvgWarning>| {
                if let usvg::filter::Input::Reference(name) = input
                    && !defined.iter().any(|(n, _)| *n == name.as_str())
                    && visible
                    && !warnings.contains(&SvgWarning::BrokenReference)
                {
                    warnings.push(SvgWarning::BrokenReference);
                }
            };
            match primitive.kind() {
                usvg::filter::Kind::GaussianBlur(fe) => {
                    check_input(fe.input(), &mut self.warnings);
                    let rx = fe.std_dev_x().get() * sx;
                    let ry = fe.std_dev_y().get() * sy;
                    if !rx.is_finite()
                        || !ry.is_finite()
                        || rx > MAX_BLUR_STD_DEV
                        || ry > MAX_BLUR_STD_DEV
                    {
                        return Err(SvgWarning::FilterLimitExceeded {
                            reason: Cow::Borrowed("blur radius exceeds the limit of 256 pixels"),
                        });
                    }
                    self.charge_ops(region_pixels.saturating_mul(12))?;
                }
                usvg::filter::Kind::DropShadow(fe) => {
                    check_input(fe.input(), &mut self.warnings);
                    let rx = fe.std_dev_x().get() * sx;
                    let ry = fe.std_dev_y().get() * sy;
                    if !rx.is_finite()
                        || !ry.is_finite()
                        || rx > MAX_BLUR_STD_DEV
                        || ry > MAX_BLUR_STD_DEV
                    {
                        return Err(SvgWarning::FilterLimitExceeded {
                            reason: Cow::Borrowed("blur radius exceeds the limit of 256 pixels"),
                        });
                    }
                    self.charge_ops(region_pixels.saturating_mul(14))?;
                }
                usvg::filter::Kind::Morphology(fe) => {
                    check_input(fe.input(), &mut self.warnings);
                    let rx = fe.radius_x().get() * sx;
                    let ry = fe.radius_y().get() * sy;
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
                    // Each morphology tap is a simple channel min/max (~4× cheaper per tap than
                    // a general pixel-op unit calibrated against box blur).
                    let weight = kx.saturating_mul(ky).saturating_add(3) / 4;
                    self.charge_ops(region_pixels.saturating_mul(weight.max(1)))?;
                }
                usvg::filter::Kind::ConvolveMatrix(fe) => {
                    check_input(fe.input(), &mut self.warnings);
                    let cols = fe.matrix().columns();
                    let rows = fe.matrix().rows();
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
                    let entries = u64::from(entries.unwrap_or(MAX_CONVOLVE_ENTRIES));
                    self.charge_ops(region_pixels.saturating_mul(entries))?;
                }
                usvg::filter::Kind::Turbulence(fe) => {
                    if fe.num_octaves() > MAX_TURBULENCE_OCTAVES {
                        return Err(SvgWarning::FilterLimitExceeded {
                            reason: Cow::Borrowed("turbulence octaves exceed the limit of 10"),
                        });
                    }
                    self.charge_ops(
                        region_pixels
                            .saturating_mul(8)
                            .saturating_mul(u64::from(fe.num_octaves().max(1))),
                    )?;
                }
                usvg::filter::Kind::Tile(fe) => {
                    check_input(fe.input(), &mut self.warnings);
                    if visible
                        && let usvg::filter::Input::Reference(name) = fe.input()
                        && let Some((_, in_rect)) =
                            defined.iter().rev().find(|(n, _)| *n == name.as_str())
                    {
                        let disjoint = in_rect.right() <= frect.left()
                            || in_rect.left() >= frect.right()
                            || in_rect.bottom() <= frect.top()
                            || in_rect.top() >= frect.bottom();
                        if disjoint {
                            self.warn(SvgWarning::FilterNotDrawn {
                                reason: "a tile primitive references an out-of-region input",
                            });
                        }
                    }
                    self.charge_ops(region_pixels.saturating_mul(4))?;
                }
                usvg::filter::Kind::Image(fe) => {
                    self.group(fe.root(), transform, visible_area, region_dims, region_dims)?;
                    self.charge_ops(region_pixels.saturating_mul(4))?;
                }
                usvg::filter::Kind::Blend(fe) => {
                    check_input(fe.input1(), &mut self.warnings);
                    check_input(fe.input2(), &mut self.warnings);
                    self.charge_ops(region_pixels.saturating_mul(4))?;
                }
                usvg::filter::Kind::Composite(fe) => {
                    check_input(fe.input1(), &mut self.warnings);
                    check_input(fe.input2(), &mut self.warnings);
                    self.charge_ops(region_pixels.saturating_mul(4))?;
                }
                usvg::filter::Kind::DisplacementMap(fe) => {
                    check_input(fe.input1(), &mut self.warnings);
                    check_input(fe.input2(), &mut self.warnings);
                    self.charge_ops(region_pixels.saturating_mul(4))?;
                }
                usvg::filter::Kind::Merge(fe) => {
                    for input in fe.inputs() {
                        check_input(input, &mut self.warnings);
                    }
                    let count = u64::try_from(fe.inputs().len().max(1)).unwrap_or(u64::MAX);
                    self.charge_ops(region_pixels.saturating_mul(count))?;
                }
                usvg::filter::Kind::Offset(fe) => {
                    check_input(fe.input(), &mut self.warnings);
                    self.charge_ops(region_pixels.saturating_mul(2))?;
                }
                usvg::filter::Kind::ComponentTransfer(fe) => {
                    check_input(fe.input(), &mut self.warnings);
                    self.charge_ops(region_pixels.saturating_mul(4))?;
                }
                usvg::filter::Kind::ColorMatrix(fe) => {
                    check_input(fe.input(), &mut self.warnings);
                    self.charge_ops(region_pixels.saturating_mul(4))?;
                }
                usvg::filter::Kind::DiffuseLighting(fe) => {
                    check_input(fe.input(), &mut self.warnings);
                    self.charge_ops(region_pixels.saturating_mul(6))?;
                }
                usvg::filter::Kind::SpecularLighting(fe) => {
                    check_input(fe.input(), &mut self.warnings);
                    self.charge_ops(region_pixels.saturating_mul(6))?;
                }
                usvg::filter::Kind::Flood(_) => {
                    self.charge_ops(region_pixels)?;
                }
            }
            defined.push((primitive.result(), prect));
        }
        Ok(())
    }

    fn image(
        &mut self,
        image: &usvg::Image,
        transform: tiny_skia::Transform,
        visible_area: Option<tiny_skia::Rect>,
        target_dims: (u32, u32),
    ) -> Result<(), SvgWarning> {
        if !image.is_visible() {
            return Ok(());
        }
        match image.kind() {
            usvg::ImageKind::SVG(sub) => {
                // `resvg/src/image.rs:42-43` allocates a `sub_pixmap` matching its active
                // destination pixmap and calls `resvg::render`, which resets `max_bbox` to
                // `5 * sub_pixmap` dimensions.
                let sub_px = dims_pixels(target_dims);
                self.push_intermediate(sub_px)?;
                let res = self.group(
                    sub.root(),
                    transform,
                    visible_area,
                    target_dims,
                    target_dims,
                );
                self.pop_intermediate(sub_px);
                res
            }
            usvg::ImageKind::PNG(bytes)
            | usvg::ImageKind::JPEG(bytes)
            | usvg::ImageKind::GIF(bytes)
            | usvg::ImageKind::WEBP(bytes) => {
                let ptr = Arc::as_ptr(bytes) as usize;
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
                    if self.seen_rasters.insert(ptr) {
                        self.embedded_raster_pixels =
                            self.embedded_raster_pixels.saturating_add(img_pixels);
                    }
                    // Decode peak: RGBA pixmap + optional format decode buffer (2x).
                    let scratch = img_pixels.saturating_mul(2);
                    self.push_intermediate(scratch)?;
                    self.pop_intermediate(scratch);
                }
                Ok(())
            }
        }
    }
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
