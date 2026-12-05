//! SVG images. An `<svg>` element or SVG file is drawn as shapes and text where it can be,
//! so it prints sharply and takes no pixels; what shapes cannot express, such as a gradient,
//! filter, or `#xywh=` spatial crop, is drawn to pixels through the single bounded fallback
//! route in [`fallback`]. Text is in the fonts the engine draws page text in.

mod aspect;
pub(crate) mod draw;
pub(crate) mod element;
mod error;
pub(crate) mod fallback;
mod fonts;
mod guard;
mod limits;
mod loss;
mod refs;
mod segments;
mod size;
mod sniff;
mod style;
mod tags;
mod text;

pub(crate) use error::{Source, SvgError, SvgWarning};
pub(crate) use fallback::FallbackTracker;
pub use fallback::SvgFallbacks;
pub use fonts::SvgFontValidator;
pub(crate) use fonts::{Fonts, SvgTextStyle};
pub(crate) use guard::Checked;
pub(crate) use limits::{FallbackCharge, MAX_SHAPES, PixelBudget, SvgBudget, SvgLimit, SvgUsage};
pub use limits::{HARD_MAX_SVG_DEPTH, SvgLimits};
pub(crate) use size::{ContentSpace, IntrinsicSize};
pub(crate) use sniff::{Sniffed, classify, classify_candidate, is_svg_candidate, prefix_is_svg};

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use resvg::usvg;
use rustyprint_css::ComputedValues;
#[cfg(test)]
use usvg::fontdb;

use crate::display::{DisplayItem, Rect};
use crate::images::{Fit, Image};
use fonts::{MEDIUM_FONT_SIZE, font_resolver};
#[cfg(test)]
use sniff::SCAN_DEADLINE_STRIDE;
use sniff::parse_xml;

/// What an SVG is drawn with besides its own markup.
#[derive(Default)]
pub(crate) struct Resources {
    /// The style whose fonts the text is drawn in: its `@font-face` rules and its
    /// fallbacks. Without one, as for an SVG file, text uses the bundled fonts.
    pub style: Option<Arc<ComputedValues>>,
    /// The fonts given to the document's SVGs so far.
    pub fonts: Fonts,
    /// Whether this SVG came from an inline `<svg>` element whose `<style>` sheets already
    /// participated in the host CSS cascade.
    pub inline: bool,
    /// Used CSS viewport `(width, height)` for a viewBox-less inline `<svg>`, injected on the
    /// root tag before `usvg` conversion so percentage lengths resolve against the used box.
    pub viewport: Option<(f32, f32)>,
}

/// An SVG read into shapes.
pub(crate) struct Parsed {
    /// Converted `usvg::Tree`, or `None` when the SVG renders nothing (e.g. `width="0"`).
    pub tree: Option<usvg::Tree>,
    /// Intrinsic sizing of the root `<svg>`.
    pub intrinsic: IntrinsicSize,
    /// Coordinate space of `tree`.
    pub content_space: ContentSpace,
    pub fit: Option<Fit>,
    /// Effective style for drawing text (host style when inline, plus any `@font-face` rules
    /// loaded from this SVG's `<style>` sheets and its variable-font metadata).
    pub style: SvgTextStyle,
    /// Styles of nested `<image href="data:image/svg+xml,...">` SVGs that declared their own
    /// `@font-face` rules, keyed by their `usvg::Tree::fontdb()` `Arc` identity.
    pub nested_styles: Vec<(Arc<usvg::fontdb::Database>, SvgTextStyle)>,
    /// Pre-conversion expanded `<text>` bidi and positioning metadata for this SVG.
    pub text_meta: text::DocumentTextMeta,
    /// Pre-conversion `<text>` metadata for nested `<image href="data:image/svg+xml,...">` SVGs.
    pub nested_text_meta: Vec<(Arc<usvg::fontdb::Database>, text::DocumentTextMeta)>,
    /// Shared document-wide font validator and subsetter trial cache for drawing text.
    pub fonts: Fonts,
    /// What was left out of it, such as an image over the limit.
    pub warnings: Vec<SvgWarning>,
    /// Total cumulative resource usage of this SVG and any nested SVGs it accepted.
    pub usage: SvgUsage,
}

/// Restates a `LimitExceeded` error so it reports the configured limit rather than the
/// remaining allowance.
pub(crate) fn restate_limit(error: SvgError, configured: &SvgLimits) -> SvgError {
    match error {
        SvgError::LimitExceeded { limit, max } => SvgError::LimitExceeded {
            limit,
            max: configured.max_of(limit).unwrap_or(max),
        },
        error @ (SvgError::Utf8(_)
        | SvgError::Xml(_)
        | SvgError::Svg(_)
        | SvgError::TooManyPixels { .. }
        | SvgError::NotDrawable { .. }
        | SvgError::FallbackRefused(_)
        | SvgError::ImageOverLimit { .. }
        | SvgError::PixelsUsedUp
        | SvgError::SourceSpan
        | SvgError::UnsupportedEncoding(_)
        | SvgError::ExternalEntity { .. }
        | SvgError::ParameterEntity { .. }
        | SvgError::EntityLoop { .. }
        | SvgError::Doctype
        | SvgError::CyclicReference { .. }) => error,
    }
}

/// Reads an SVG file, whose images may have at most `max_pixels` pixels each, within the
/// default [`SvgLimits`].
///
/// As for an SVG image in a browser, nothing outside the file is loaded: an image the SVG
/// links to by URL is drawn only if `resources` holds it, which it does for an `<svg>`
/// element in a document.
#[cfg(test)]
pub(crate) fn parse(
    bytes: &[u8],
    max_pixels: u64,
    resources: Resources,
) -> Result<Parsed, SvgError> {
    parse_within(bytes, max_pixels, &SvgLimits::DEFAULT, resources)
}

/// Reads an SVG file within `limits`, whose images may have at most `max_pixels` pixels each.
#[cfg(test)]
pub(crate) fn parse_within(
    bytes: &[u8],
    max_pixels: u64,
    limits: &SvgLimits,
    resources: Resources,
) -> Result<Parsed, SvgError> {
    parse_within_budget(bytes, max_pixels, limits, limits, resources)
}

/// Reads an SVG file against `remaining` limits while reporting `configured` limits in any
/// refusal warning.
#[cfg(test)]
pub(crate) fn parse_within_budget(
    bytes: &[u8],
    max_pixels: u64,
    remaining: &SvgLimits,
    configured: &SvgLimits,
    resources: Resources,
) -> Result<Parsed, SvgError> {
    let checked = guard::read(bytes, remaining).map_err(|e| restate_limit(e, configured))?;
    parse_document_within(checked, max_pixels, remaining, configured, resources)
}

/// What the SVGs that one SVG holds in `<image>` elements share: the remaining limits, the
/// configured limits (for error messages), what the SVG and those read so far have used of
/// them, and what each image it holds came to, by its bytes, so that one used many times is
/// read once.
struct Nest {
    limits: SvgLimits,
    configured: SvgLimits,
    used: limits::SvgUsage,
    max_pixels: u64,
    known: HashMap<Vec<u8>, Held>,
    /// Document-level shared `Fonts` (without the outer SVG's local `@font-face` rules) for
    /// isolated nested `<image>` SVG conversion.
    base_fonts: Fonts,
    /// Effective styles of nested `<image>` SVGs that declared local `@font-face` rules.
    nested_styles: Vec<(Arc<usvg::fontdb::Database>, SvgTextStyle)>,
    /// Pre-conversion `<text>` metadata for nested `<image>` SVGs.
    nested_text_meta: Vec<(Arc<usvg::fontdb::Database>, text::DocumentTextMeta)>,
    /// How deep the deepest SVG read so far reaches, counting the depth of the SVGs holding
    /// it, while an SVG that holds it is being read.
    reached: usize,
    /// How many held SVGs have been refused for their depth so far.
    too_deep: u64,
    /// First embedded raster refusal for `max_image_pixels`, which refuses the whole SVG.
    image_over_limit: Option<(u32, u32, u64)>,
    /// Document `max_svg_pixels` budget for reserving embedded rasters before validation decode.
    pixel_budget: Option<Arc<PixelBudget>>,
    /// Embedded raster byte keys already reserved or previously charged in this document.
    charged_rasters: std::collections::HashSet<crate::images::FileKey>,
    /// Total pixels temporarily reserved in `pixel_budget` during conversion (released on exit).
    staged_pixels: u64,
    /// Whether an embedded raster reservation exceeded `max_svg_pixels`.
    pixels_used_up: bool,
}

/// What an image held in an SVG came to, kept by its bytes. Whether a held SVG fits the
/// limit on depth depends on how deep the SVG holding it is, so that is checked each time
/// it is met; nothing else about it does.
enum Held {
    /// A raster image, or an SVG refused for a reason that does not depend on where it is.
    Fixed(Option<usvg::ImageKind>),
    /// An SVG that passed its checks but for depth, `depth` deep by itself, and what it was
    /// read into the last time it fitted, if it has.
    Svg { depth: usize, read: Option<HeldSvg> },
}

/// A held SVG read into shapes.
struct HeldSvg {
    /// Cached converted tree, or `None` when a second reuse could not fit in the remaining
    /// glyph budget at the time it was cached (avoiding a deep clone that may not be served).
    kind: Option<usvg::ImageKind>,
    /// How deep it reaches, the SVGs it holds included, from its outermost element.
    reach: usize,
    /// How deep the SVG holding it was when it was read.
    at: usize,
    /// Whether an SVG it holds was refused for its depth, which a holder of another depth
    /// might not refuse.
    cut: bool,
    /// Structural element cost of cloning `kind` on reuse.
    elements: usize,
    /// `<use>` expansion cost of cloning `kind` on reuse.
    use_elements: u64,
    /// Path segment cost of cloning `kind` on reuse.
    path_segments: u64,
    /// Glyph cost of cloning `kind` on reuse.
    glyphs: u64,
}

impl HeldSvg {
    /// Whether reading it again under a holder `at` deep would come to the same, within
    /// `max_depth`: nothing in it was refused for depth and all of it fits, or it was read
    /// under a holder of the same depth.
    fn fits(&self, at: usize, max_depth: usize) -> bool {
        if self.cut {
            self.at == at
        } else {
            at.saturating_add(self.reach) <= max_depth
        }
    }
}

/// Builds `usvg::Options` bound to `style`, `fonts`, and the shared nested-image resolver.
fn make_usvg_options(
    nest: &Arc<Mutex<Nest>>,
    warnings: &Arc<Mutex<Vec<SvgWarning>>>,
    remaining: &SvgLimits,
    style: SvgTextStyle,
    fonts: Fonts,
) -> usvg::Options<'static> {
    let data = {
        let warnings = warnings.clone();
        let nest = nest.clone();
        move |mime: &str, bytes: Arc<Vec<u8>>, _options: &usvg::Options| {
            held_image(&nest, &warnings, mime, bytes)
        }
    };
    let mut options = usvg::Options {
        image_href_resolver: usvg::ImageHrefResolver {
            // An image held in the SVG, or in an SVG it holds, is under the limit on any
            // image, and an SVG it holds under the same limits as the SVG itself.
            resolve_data: Box::new(data),
            // References inside SVG resolve only to same-document fragments and `data:` URIs.
            resolve_string: Box::new(|_, _| None),
        },
        fontdb: fonts.database(),
        font_resolver: font_resolver(style, fonts, warnings.clone()),
        // The font of text that names none, as for page text.
        font_family: "serif".into(),
        font_size: MEDIUM_FONT_SIZE,
        max_depth: u32::try_from(
            remaining
                .effective_depth()
                .saturating_mul(2)
                .saturating_add(4),
        )
        .unwrap_or(u32::MAX),
        ..usvg::Options::default()
    };
    if let Some(default_size) = usvg::Size::from_wh(size::DEFAULT_SIZE.0, size::DEFAULT_SIZE.1) {
        options.default_size = default_size;
    }
    options
}

/// What an image held in an SVG is read into, if anything, with what was left out of it
/// told to `refused`. An SVG is checked as the SVG holding it was, against what is left of
/// the limits; a raster image is decoded once to check it, within the limit on pixels.
fn held_image(
    nest: &Arc<Mutex<Nest>>,
    refused: &Arc<Mutex<Vec<SvgWarning>>>,
    mime: &str,
    bytes: Arc<Vec<u8>>,
) -> Option<usvg::ImageKind> {
    let warn = |warning: SvgWarning| {
        if let Ok(mut refused) = refused.lock() {
            refused.push(warning);
        }
    };
    {
        let mut nest = nest.lock().ok()?;
        let (at, max_depth) = (nest.used.depth, nest.limits.effective_depth());
        match nest.known.get(bytes.as_slice()) {
            Some(Held::Fixed(kind)) => return kind.clone(),
            Some(Held::Svg { depth, .. }) if at.saturating_add(*depth) > max_depth => {
                nest.too_deep += 1;
                drop(nest);
                warn(too_deep(max_depth));
                return None;
            }
            Some(Held::Svg {
                read: Some(read), ..
            }) if read.fits(at, max_depth) => {
                // Cloning `usvg::ImageKind::SVG` deep-clones the nested `usvg::Tree`; charge
                // its structural and glyph costs against the remaining budgets first.
                let over_limit =
                    if nest.used.elements.saturating_add(read.elements) > nest.limits.elements {
                        Some(SvgLimit::Elements)
                    } else if nest.used.use_elements.saturating_add(read.use_elements)
                        > nest.limits.use_elements
                    {
                        Some(SvgLimit::UseElements)
                    } else if nest.used.path_segments.saturating_add(read.path_segments)
                        > nest.limits.path_segments
                    {
                        Some(SvgLimit::PathSegments)
                    } else if nest.used.glyphs.saturating_add(read.glyphs) > nest.limits.glyphs {
                        Some(SvgLimit::Glyphs)
                    } else {
                        None
                    };
                if let Some(limit) = over_limit {
                    let max = nest.configured.max_of(limit).unwrap_or(u64::MAX);
                    drop(nest);
                    warn(SvgWarning::NestedSvgNotDrawn {
                        reason: SvgError::LimitExceeded { limit, max }.to_string(),
                    });
                    return None;
                }
                if let Some(kind) = read.kind.clone() {
                    let elements = read.elements;
                    let use_elements = read.use_elements;
                    let path_segments = read.path_segments;
                    let glyphs = read.glyphs;
                    let reached = at.saturating_add(read.reach);
                    nest.used.elements = nest.used.elements.saturating_add(elements);
                    nest.used.use_elements = nest.used.use_elements.saturating_add(use_elements);
                    nest.used.path_segments = nest.used.path_segments.saturating_add(path_segments);
                    nest.used.glyphs = nest.used.glyphs.saturating_add(glyphs);
                    nest.reached = nest.reached.max(reached);
                    return Some(kind);
                }
                // `read.kind` was omitted when cached because a second reuse did not fit at
                // that moment; since the remaining budget now allows it, fall through to
                // `held_svg` to re-read instead of silently dropping the image.
            }
            // Met where it was not read: read again, below.
            Some(Held::Svg { .. }) | None => {}
        }
    }
    if mime == "image/svg+xml" || is_svg_candidate(&bytes) {
        held_svg(nest, refused, &bytes, &warn).unwrap_or_else(|error| {
            warn(SvgWarning::NestedSvgNotDrawn {
                reason: error.to_string(),
            });
            // Refused for a reason that does not depend on where it is. One read before
            // and refused now for what the SVGs read since have used keeps what it was.
            if let Ok(mut nest) = nest.lock() {
                nest.known
                    .entry(bytes.as_ref().clone())
                    .or_insert(Held::Fixed(None));
            }
            None
        })
    } else {
        let key = crate::images::FileKey::of(&bytes);
        let (max_pixels, pixel_budget, already_charged) = {
            let nest = nest.lock().ok()?;
            if nest.image_over_limit.is_some() || nest.pixels_used_up {
                return None;
            }
            (
                nest.max_pixels,
                nest.pixel_budget.clone(),
                nest.charged_rasters.contains(&key),
            )
        };
        let budget = (!already_charged).then_some(pixel_budget).flatten();
        let (kind, reserved) =
            match held_raster(max_pixels, budget.as_deref(), bytes.clone(), &warn) {
                HeldRaster::Ready { kind, reserved } => (kind.map(|k| *k), reserved),
                HeldRaster::OverLimit {
                    width,
                    height,
                    max_pixels,
                } => {
                    if let Ok(mut nest) = nest.lock() {
                        nest.image_over_limit
                            .get_or_insert((width, height, max_pixels));
                    }
                    return None;
                }
                HeldRaster::PixelsUsedUp => {
                    if let Ok(mut nest) = nest.lock() {
                        nest.pixels_used_up = true;
                    }
                    return None;
                }
            };
        if let Ok(mut nest) = nest.lock() {
            if reserved > 0 {
                nest.staged_pixels = nest.staged_pixels.saturating_add(reserved);
                nest.charged_rasters.insert(key);
            }
            nest.known
                .insert(bytes.as_ref().clone(), Held::Fixed(kind.clone()));
        }
        kind
    }
}

/// The warning for a held SVG too deep for where it is held.
fn too_deep(max_depth: usize) -> SvgWarning {
    SvgWarning::NestedSvgNotDrawn {
        reason: SvgError::LimitExceeded {
            limit: SvgLimit::Depth,
            max: u64::try_from(max_depth).unwrap_or(u64::MAX),
        }
        .to_string(),
    }
}

/// An SVG held in an SVG, checked against what is left of the limits of the SVG holding
/// it. Its bytes, elements and path segments count towards those limits, and its depth is
/// added to that of the SVG holding it while it is read. What it comes to is kept by its
/// bytes, with its own depth, for the next time it is met.
fn held_svg(
    nest: &Arc<Mutex<Nest>>,
    refused: &Arc<Mutex<Vec<SvgWarning>>>,
    bytes: &[u8],
    warn: &dyn Fn(SvgWarning),
) -> Result<Option<usvg::ImageKind>, SvgError> {
    let Some((limits, configured, left, used, base_fonts)) = nest.lock().ok().map(|nest| {
        (
            nest.limits,
            nest.configured,
            nest.limits.after(&nest.used),
            nest.used,
            nest.base_fonts.clone(),
        )
    }) else {
        return Ok(None);
    };
    // An error names the configured limit, not what was left of it.
    let full = |error: SvgError| restate_limit(error, &configured);
    // Checked for everything against remaining allowances and its own depth against the
    // effective depth cap; combined depth with its holder is checked next.
    let anywhere = SvgLimits {
        depth: limits.effective_depth(),
        ..left
    };
    let checked = guard::read(bytes, &anywhere).map_err(full)?;
    let report = guard::check_tree_full(&checked.xml, &anywhere).map_err(full)?;
    let mut usage = report.usage;
    usage.bytes = bytes.len();
    let at = used.depth;
    let depth = usage.depth;
    let max_depth = limits.effective_depth();
    if at.saturating_add(depth) > max_depth {
        if let Ok(mut nest) = nest.lock() {
            nest.too_deep += 1;
            // Keep what it was read into where it fitted.
            match nest.known.get_mut(bytes) {
                Some(Held::Svg { .. }) => {}
                Some(Held::Fixed(_)) | None => {
                    nest.known
                        .insert(bytes.to_vec(), Held::Svg { depth, read: None });
                }
            }
        }
        warn(too_deep(max_depth));
        return Ok(None);
    }
    // What its checks left out, such as an external document type definition or reference.
    checked.warnings.into_iter().for_each(warn);
    report.warnings.into_iter().for_each(warn);
    let Some((reached, too_deep_before)) = nest.lock().ok().map(|mut nest| {
        nest.used = used.and(&usage);
        let reached = std::mem::replace(&mut nest.reached, at.saturating_add(depth));
        (reached, nest.too_deep)
    }) else {
        return Ok(None);
    };
    let tree = convert_xml(
        &checked.xml,
        report.stripped_xml.as_deref(),
        report.expanded_text_chars,
        report.max_text_chunk_chars,
        &anywhere,
        &configured,
        nest,
        refused,
        &base_fonts,
    );
    let Ok(mut nest) = nest.lock() else {
        return Ok(None);
    };
    let (tree, style_entry, meta_entry) = match tree {
        Ok((tree, left_out, style_entry, meta_entry)) => {
            left_out.into_iter().for_each(warn);
            (tree, style_entry, meta_entry)
        }
        Err(error) => {
            nest.used = used;
            nest.reached = reached;
            return Err(error);
        }
    };
    if let Some(entry) = style_entry {
        nest.nested_styles.push(entry);
    }
    if let Some(entry) = meta_entry {
        nest.nested_text_meta.push(entry);
    }
    let reach = nest.reached.saturating_sub(at);
    let cut = nest.too_deep != too_deep_before;
    nest.reached = nest.reached.max(reached);
    // What the SVG held used stays used, except its depth: an SVG held beside it is not
    // inside it.
    let total_elements = nest.used.elements.saturating_sub(used.elements);
    let total_use_elements = nest.used.use_elements.saturating_sub(used.use_elements);
    let total_path_segments = nest.used.path_segments.saturating_sub(used.path_segments);
    let total_glyphs = nest.used.glyphs.saturating_sub(used.glyphs);
    nest.used.depth = used.depth;
    let kind = usvg::ImageKind::SVG(tree);
    let can_reuse = nest.used.glyphs.saturating_add(total_glyphs) <= nest.limits.glyphs;
    let read = HeldSvg {
        kind: can_reuse.then(|| kind.clone()),
        reach,
        at,
        cut,
        elements: total_elements,
        use_elements: total_use_elements,
        path_segments: total_path_segments,
        glyphs: total_glyphs,
    };
    nest.known.insert(
        bytes.to_vec(),
        Held::Svg {
            depth,
            read: Some(read),
        },
    );
    Ok(Some(kind))
}

/// Result of checking a raster image held inside an SVG.
enum HeldRaster {
    /// Allowed (or skipped for non-limit decode/format reasons, already warned), with the pixel
    /// reservation still held in `pixel_budget` (0 if skipped or no budget).
    Ready {
        kind: Option<Box<usvg::ImageKind>>,
        reserved: u64,
    },
    /// Exceeded `max_image_pixels` (whole SVG must be refused).
    OverLimit {
        width: u32,
        height: u32,
        max_pixels: u64,
    },
    /// Exceeded cumulative `max_svg_pixels` before decoding (whole SVG must be refused).
    PixelsUsedUp,
}

/// A raster image held in an SVG: refused if its header says it has more than
/// `max_pixels` pixels, or for a GIF, if its first frame does; reserves from `pixel_budget`
/// using header dimensions before decoding, and releases unused capacity on refusal or error.
fn held_raster(
    max_pixels: u64,
    pixel_budget: Option<&PixelBudget>,
    bytes: Arc<Vec<u8>>,
    warn: &dyn Fn(SvgWarning),
) -> HeldRaster {
    let header_dims = crate::images::dimensions(&bytes);
    if let Some((width, height)) = header_dims
        && u64::from(width) * u64::from(height) > max_pixels
    {
        return HeldRaster::OverLimit {
            width,
            height,
            max_pixels,
        };
    }
    // A GIF's decoders allocate for its first frame, which may be larger than its screen.
    let gif_frame = if bytes.starts_with(b"GIF") {
        match crate::images::gif_first_frame(&bytes) {
            Some((width, height)) if u64::from(width) * u64::from(height) > max_pixels => {
                return HeldRaster::OverLimit {
                    width,
                    height,
                    max_pixels,
                };
            }
            Some(frame) => Some(frame),
            None => {
                warn(SvgWarning::InvalidImage {
                    reason: "the GIF has no image that can be found".into(),
                });
                return HeldRaster::Ready {
                    kind: None,
                    reserved: 0,
                };
            }
        }
    } else {
        None
    };
    let reserved = match (pixel_budget, gif_frame.or(header_dims)) {
        (Some(budget), Some((w, h))) => {
            let px = u64::from(w).saturating_mul(u64::from(h));
            if !budget.take(px) {
                return HeldRaster::PixelsUsedUp;
            }
            px
        }
        (Some(_), None) | (None, Some(_)) | (None, None) => 0,
    };
    match crate::images::check_decodes(&bytes, max_pixels) {
        Ok((format, width, height)) => {
            let actual = u64::from(width).saturating_mul(u64::from(height));
            let final_reserved = if let Some(budget) = pixel_budget {
                if actual > reserved {
                    if !budget.take(actual - reserved) {
                        if reserved > 0 {
                            budget.release(reserved);
                        }
                        return HeldRaster::PixelsUsedUp;
                    }
                } else if reserved > actual {
                    budget.release(reserved - actual);
                }
                actual
            } else {
                0
            };
            let kind = crate::images::held_image_kind(format, bytes).map(Box::new);
            if kind.is_none() {
                if final_reserved > 0
                    && let Some(budget) = pixel_budget
                {
                    budget.release(final_reserved);
                }
                warn(SvgWarning::ImageFormatNotDrawn);
                return HeldRaster::Ready {
                    kind: None,
                    reserved: 0,
                };
            }
            HeldRaster::Ready {
                kind,
                reserved: final_reserved,
            }
        }
        Err(crate::images::CheckDecodeError::OverLimit {
            width,
            height,
            max_pixels,
        }) => {
            if reserved > 0
                && let Some(budget) = pixel_budget
            {
                budget.release(reserved);
            }
            HeldRaster::OverLimit {
                width,
                height,
                max_pixels,
            }
        }
        Err(crate::images::CheckDecodeError::Invalid(reason)) => {
            if reserved > 0
                && let Some(budget) = pixel_budget
            {
                budget.release(reserved);
            }
            warn(SvgWarning::InvalidImage { reason });
            HeldRaster::Ready {
                kind: None,
                reserved: 0,
            }
        }
    }
}

/// Converts an already-parsed SVG XML document into shapes, after checking it against
/// `remaining` limits while reporting `configured` limits in any refusal warning.
pub(crate) fn parse_document_within(
    checked: Checked<'_>,
    max_pixels: u64,
    remaining: &SvgLimits,
    configured: &SvgLimits,
    resources: Resources,
) -> Result<Parsed, SvgError> {
    parse_document_inner(checked, max_pixels, remaining, configured, resources, None)
}

/// Like [`parse_document_within`], also reserving embedded raster pixels against `pixel_budget`
/// before validation decoding (skipping rasters already present in `charged_rasters`).
pub(crate) fn parse_document_with_pixels(
    checked: Checked<'_>,
    max_pixels: u64,
    remaining: &SvgLimits,
    configured: &SvgLimits,
    resources: Resources,
    pixel_budget: Option<(
        Arc<PixelBudget>,
        std::collections::HashSet<crate::images::FileKey>,
    )>,
) -> Result<Parsed, SvgError> {
    parse_document_inner(
        checked,
        max_pixels,
        remaining,
        configured,
        resources,
        pixel_budget,
    )
}

/// Reads an SVG file against `remaining` limits while reserving embedded raster pixels against
/// `pixel_budget` before validation decoding.
pub(crate) fn parse_within_budget_and_pixels(
    bytes: &[u8],
    max_pixels: u64,
    remaining: &SvgLimits,
    configured: &SvgLimits,
    resources: Resources,
    pixel_budget: Option<(
        Arc<PixelBudget>,
        std::collections::HashSet<crate::images::FileKey>,
    )>,
) -> Result<Parsed, SvgError> {
    let checked = guard::read(bytes, remaining).map_err(|e| restate_limit(e, configured))?;
    parse_document_inner(
        checked,
        max_pixels,
        remaining,
        configured,
        resources,
        pixel_budget,
    )
}

fn parse_document_inner(
    checked: Checked<'_>,
    max_pixels: u64,
    remaining: &SvgLimits,
    configured: &SvgLimits,
    resources: Resources,
    pixel_reservation: Option<(
        Arc<PixelBudget>,
        std::collections::HashSet<crate::images::FileKey>,
    )>,
) -> Result<Parsed, SvgError> {
    let Checked {
        text,
        xml,
        warnings: mut checked_warnings,
    } = checked;
    let report =
        guard::check_tree_full(&xml, remaining).map_err(|e| restate_limit(e, configured))?;
    let mut usage = report.usage;
    usage.bytes = text.len();
    checked_warnings.extend(report.warnings);
    let Resources {
        style,
        fonts,
        inline,
        viewport,
    } = resources;
    let (pixel_budget, charged_rasters) = match pixel_reservation {
        Some((budget, charged)) => (Some(budget), charged),
        None => (None, std::collections::HashSet::new()),
    };
    let warnings: Arc<Mutex<Vec<SvgWarning>>> = Arc::new(Mutex::new(checked_warnings));
    let nest = Arc::new(Mutex::new(Nest {
        limits: *remaining,
        configured: *configured,
        used: usage,
        max_pixels,
        known: HashMap::new(),
        base_fonts: fonts.clone(),
        nested_styles: Vec::new(),
        nested_text_meta: Vec::new(),
        reached: usage.depth,
        too_deep: 0,
        image_over_limit: None,
        pixel_budget: pixel_budget.clone(),
        charged_rasters,
        staged_pixels: 0,
        pixels_used_up: false,
    }));
    let font_size = style.as_ref().map_or(MEDIUM_FONT_SIZE, |s| s.font_size);
    let base_style = style.unwrap_or_else(|| Arc::new(ComputedValues::initial()));
    let clean_xml = match report.stripped_xml.as_deref() {
        Some(clean) => {
            let parse_opts = usvg::roxmltree::ParsingOptions {
                allow_dtd: false,
                nodes_limit: u32::try_from(remaining.nodes()).unwrap_or(u32::MAX),
                entity_resolver: None,
            };
            Some(usvg::roxmltree::Document::parse_with_options(
                clean, parse_opts,
            )?)
        }
        None => None,
    };
    let effective_xml = clean_xml.as_ref().unwrap_or(&xml);
    let effective_text = report.stripped_xml.as_deref().unwrap_or(text);
    // One that would be read into more shapes than a document may draw is not read at
    // all, since reading is what takes the time and the memory: `<use>` can repeat a
    // large path ten thousand times. It keeps its size, and is blank. Honour any caller
    // limit raised above `MAX_SHAPES`.
    let shape_cap = MAX_SHAPES.max(configured.path_segments.saturating_add(configured.glyphs));
    let too_many = expanded_shapes(effective_xml) > shape_cap;
    let sizing = size::analyze_root(effective_xml.root_element(), font_size);
    let (effective_style, font_ignored, parse_fonts) = if !too_many && !sizing.empty {
        let sheets = refs::style_texts(effective_xml);
        let loaded =
            fonts::load_svg_font_faces(&sheets, fonts::max_decoded_bytes(configured.bytes), &fonts);
        let has_local_faces = !loaded.faces.is_empty();
        let has_host_faces = !base_style.font_rules.faces.is_empty();
        let has_declared_faces = has_local_faces || has_host_faces;
        let merged = fonts::with_svg_faces(base_style, loaded.faces, loaded.variable_fonts);
        let parse_fonts = if has_declared_faces {
            fonts.fork()
        } else {
            fonts
        };
        (merged, loaded.ignored, parse_fonts)
    } else {
        (SvgTextStyle::plain(base_style), false, fonts)
    };
    let options = make_usvg_options(
        &nest,
        &warnings,
        remaining,
        effective_style.clone(),
        parse_fonts.clone(),
    );
    #[allow(clippy::type_complexity)]
    let converted: Result<
        (
            Option<usvg::Tree>,
            ContentSpace,
            Vec<SvgWarning>,
            text::DocumentTextMeta,
        ),
        SvgError,
    > = if too_many {
        let tree = if sizing.empty {
            None
        } else {
            let blank = root_alone(text, &xml)?;
            let blank_xml = parse_xml(&blank)?;
            Some(usvg::Tree::from_xmltree(&blank_xml, &options)?)
        };
        let space = match (&tree, sizing.unscaled) {
            (Some(t), false) => ContentSpace::Scaled(t.size().width(), t.size().height()),
            (Some(_), true) | (None, _) => ContentSpace::Unscaled,
        };
        Ok((tree, space, Vec::new(), text::DocumentTextMeta::default()))
    } else if sizing.empty {
        Ok((
            None,
            ContentSpace::Unscaled,
            Vec::new(),
            text::DocumentTextMeta::default(),
        ))
    } else {
        text::precheck_text_glyphs(
            effective_xml,
            &effective_style,
            report.expanded_text_chars,
            report.max_text_chunk_chars,
            remaining.glyphs,
            configured.glyphs,
        )?;
        // What the SVG library will leave out of it, found on the XML it is handed: only for
        // one that is read, since one refused for its shapes is blank.
        let mut left_out = loss::scan(effective_xml, inline);
        if font_ignored && !left_out.contains(&SvgWarning::FontFaceIgnored) {
            left_out.push(SvgWarning::FontFaceIgnored);
        }
        let mut text_meta = text::extract_metadata(effective_xml, effective_style.style.direction);
        let rewritten = rewrite_for_usvg(
            effective_text,
            effective_xml,
            sizing.strip_root_size,
            inline,
            viewport,
        );
        let tree = match rewritten.as_deref() {
            Some(stripped) => {
                let parse_opts = usvg::roxmltree::ParsingOptions {
                    allow_dtd: false,
                    nodes_limit: u32::try_from(remaining.nodes()).unwrap_or(u32::MAX),
                    entity_resolver: None,
                };
                usvg::roxmltree::Document::parse_with_options(stripped, parse_opts)
                    .map_err(SvgError::from)
                    .and_then(|doc| {
                        usvg::Tree::from_xmltree(&doc, &options).map_err(SvgError::from)
                    })
            }
            None => usvg::Tree::from_xmltree(effective_xml, &options).map_err(SvgError::from),
        };
        tree.map(|tree| {
            text_meta.bind_tree(&tree);
            let space = if sizing.unscaled {
                ContentSpace::Unscaled
            } else {
                ContentSpace::Scaled(tree.size().width(), tree.size().height())
            };
            (Some(tree), space, left_out, text_meta)
        })
    };
    drop(options);
    let (
        total_usage,
        nested_styles,
        nested_text_meta,
        image_over_limit,
        pixels_used_up,
        staged_pixels,
    ) = nest
        .lock()
        .map(|mut n| {
            (
                n.used,
                std::mem::take(&mut n.nested_styles),
                std::mem::take(&mut n.nested_text_meta),
                n.image_over_limit,
                n.pixels_used_up,
                n.staged_pixels,
            )
        })
        .unwrap_or((usage, Vec::new(), Vec::new(), None, false, 0));
    // Always release the temporary validation reservation so later draw/fallback accounting
    // reserves once and refusals leave nothing charged.
    if staged_pixels > 0
        && let Some(budget) = &pixel_budget
    {
        budget.release(staged_pixels);
    }
    if let Some((width, height, max_pixels)) = image_over_limit {
        return Err(SvgError::ImageOverLimit {
            width,
            height,
            max_pixels,
        });
    }
    if pixels_used_up {
        return Err(SvgError::PixelsUsedUp);
    }
    let (tree, content_space, left_out, text_meta) = converted?;
    let mut warnings = warnings
        .lock()
        .map(|mut warnings| std::mem::take(&mut *warnings))
        .unwrap_or_default();
    for warning in sizing.warnings {
        if !warnings.contains(&warning) {
            warnings.push(warning);
        }
    }
    if too_many {
        warnings.push(SvgWarning::TooManyShapes);
    } else {
        for warning in left_out {
            if !warnings.contains(&warning) {
                warnings.push(warning);
            }
        }
    }
    Ok(Parsed {
        tree,
        intrinsic: sizing.intrinsic,
        content_space,
        fit: sizing.fit,
        style: effective_style,
        nested_styles,
        text_meta,
        nested_text_meta,
        fonts: parse_fonts,
        warnings,
        usage: total_usage,
    })
}

/// Converts a nested `<image>` SVG (`xml` or its sanitized replacement `stripped`) with
/// isolated fonts and its own `data:` `@font-face` rules, returning the converted tree,
/// loss warnings, and any local font style entry keyed by `tree.fontdb()`.
#[allow(clippy::type_complexity, clippy::too_many_arguments)]
fn convert_xml(
    xml: &usvg::roxmltree::Document,
    stripped: Option<&str>,
    expanded_text_chars: u64,
    max_text_chunk_chars: u64,
    limits: &SvgLimits,
    configured: &SvgLimits,
    nest: &Arc<Mutex<Nest>>,
    refused: &Arc<Mutex<Vec<SvgWarning>>>,
    base_fonts: &Fonts,
) -> Result<
    (
        usvg::Tree,
        Vec<SvgWarning>,
        Option<(Arc<usvg::fontdb::Database>, SvgTextStyle)>,
        Option<(Arc<usvg::fontdb::Database>, text::DocumentTextMeta)>,
    ),
    SvgError,
> {
    let convert_doc = |doc: &usvg::roxmltree::Document| {
        let sheets = refs::style_texts(doc);
        let loaded = fonts::load_svg_font_faces(
            &sheets,
            fonts::max_decoded_bytes(configured.bytes),
            base_fonts,
        );
        let has_local_faces = !loaded.faces.is_empty();
        let nested_style = fonts::with_svg_faces(
            Arc::new(ComputedValues::initial()),
            loaded.faces,
            loaded.variable_fonts,
        );
        text::precheck_text_glyphs(
            doc,
            &nested_style,
            expanded_text_chars,
            max_text_chunk_chars,
            limits.glyphs,
            configured.glyphs,
        )?;
        let mut left_out = loss::scan(doc, false);
        if loaded.ignored && !left_out.contains(&SvgWarning::FontFaceIgnored) {
            left_out.push(SvgWarning::FontFaceIgnored);
        }
        let mut nested_meta =
            text::extract_metadata(doc, rustyprint_css::properties::types::Direction::Ltr);
        let has_text_meta = !nested_meta.entries.is_empty();
        let nested_fonts = if has_local_faces || has_text_meta {
            base_fonts.fork()
        } else {
            base_fonts.clone()
        };
        let options = make_usvg_options(nest, refused, limits, nested_style.clone(), nested_fonts);
        let tree = usvg::Tree::from_xmltree(doc, &options)?;
        let actual_own = draw::count_own_tree_glyphs(tree.root());
        if let Ok(mut n) = nest.lock() {
            n.used.glyphs = n.used.glyphs.saturating_add(actual_own);
            if n.used.glyphs > n.limits.glyphs {
                return Err(SvgError::LimitExceeded {
                    limit: SvgLimit::Glyphs,
                    max: configured.glyphs,
                });
            }
        }
        nested_meta.bind_tree(&tree);
        let style_entry = has_local_faces.then(|| (tree.fontdb().clone(), nested_style));
        let meta_entry = has_text_meta.then(|| (tree.fontdb().clone(), nested_meta));
        Ok((tree, left_out, style_entry, meta_entry))
    };
    match stripped {
        Some(clean) => {
            let parse_opts = usvg::roxmltree::ParsingOptions {
                allow_dtd: false,
                nodes_limit: u32::try_from(limits.nodes()).unwrap_or(u32::MAX),
                entity_resolver: None,
            };
            let clean_xml = usvg::roxmltree::Document::parse_with_options(clean, parse_opts)?;
            convert_doc(&clean_xml)
        }
        None => convert_doc(xml),
    }
}

/// Analyses the root `<svg>` element of an already-checked SVG document using the default
/// font size, to determine intrinsic sizing and whether conversion should wait for the concrete
/// CSS viewport.
pub(crate) fn analyze_checked_root(checked: &Checked<'_>) -> size::RootSizing {
    size::analyze_root(checked.xml.root_element(), MEDIUM_FONT_SIZE)
}

/// Validates an already-checked SVG tree against `remaining` tree limits (elements, depth,
/// `<use>` expansions) without committing charges, reporting `configured` limits on refusal.
pub(crate) fn check_tree_within(
    checked: &Checked<'_>,
    remaining: &SvgLimits,
    configured: &SvgLimits,
) -> Result<(), SvgError> {
    guard::check_tree_full(&checked.xml, remaining)
        .map(|_| ())
        .map_err(|e| restate_limit(e, configured))
}

/// Prepares `text` for `usvg::Tree::from_xmltree`: strips root `width`/`height` when root
/// sizing overrides `usvg` or a concrete viewport replaces them, and for inline `<svg>` strips
/// carried property declarations from `<style>` elements so `usvg` cannot override the host CSS
/// cascade (for instance, `usvg` lets an `!important` rule in `<style>` override an `!important`
/// inline `style` attribute). Returns `None` if no rewrite is needed.
fn rewrite_for_usvg(
    text: &str,
    xml: &usvg::roxmltree::Document,
    strip_root_size: bool,
    inline: bool,
    viewport: Option<(f32, f32)>,
) -> Option<String> {
    let mut current: Option<String> = None;
    if (strip_root_size || viewport.is_some())
        && let Some(stripped) = size::strip_root_size_attrs(text, xml.root_element())
    {
        current = Some(stripped);
    }
    if let Some((vw, vh)) = viewport {
        let base_doc;
        let (base_text, base_xml) = match current.as_deref() {
            Some(s) => {
                base_doc = parse_xml(s).ok()?;
                (s, &base_doc)
            }
            None => (text, xml),
        };
        if let Some(sized) = size::set_root_viewport(base_text, base_xml.root_element(), vw, vh) {
            current = Some(sized);
        }
    }
    if inline && xml.descendants().any(refs::is_style_sheet) {
        let base_doc;
        let (base_text, base_xml) = match current.as_deref() {
            Some(s) => {
                base_doc = parse_xml(s).ok()?;
                (s, &base_doc)
            }
            None => (text, xml),
        };
        if let Some(stripped) = strip_carried_style_declarations(base_text, base_xml) {
            current = Some(stripped);
        }
    }
    if inline {
        let base_doc;
        let (base_text, base_xml) = match current.as_deref() {
            Some(s) => {
                base_doc = parse_xml(s).ok()?;
                (s, &base_doc)
            }
            None => (text, xml),
        };
        if let Some(sanitized) = sanitize_inline_style_attributes(base_text, base_xml) {
            current = Some(sanitized);
        }
    }
    current
}

/// Filters `style="..."` attributes in an inline `<svg>` right before `usvg` conversion (after
/// `guard`, `refs`, and `loss::scan` have inspected the original attributes) so custom
/// properties, unknown/vendor-prefixed properties, or values that `simplecss` cannot tokenize
/// cannot cut short computed or surviving SVG declarations.
fn sanitize_inline_style_attributes(text: &str, xml: &usvg::roxmltree::Document) -> Option<String> {
    let mut edits: Vec<(std::ops::Range<usize>, String)> = Vec::new();
    for node in xml.descendants() {
        if !node.is_element() {
            continue;
        }
        let Some(attr) = node
            .attributes()
            .find(|a| a.name() == "style" && a.namespace().is_none())
        else {
            continue;
        };
        let raw = attr.value();
        let filtered =
            rustyprint_css::svg_urls::filter_style_declarations(raw, &element::is_usvg_style_prop);
        if filtered != raw {
            let replacement = if filtered.is_empty() {
                String::new()
            } else {
                let mut escaped = String::with_capacity(filtered.len() + 8);
                escaped.push_str(r#"style=""#);
                element::escape(&mut escaped, &filtered);
                escaped.push('"');
                escaped
            };
            edits.push((attr.range(), replacement));
        }
    }
    if edits.is_empty() {
        return None;
    }
    edits.sort_by_key(|(r, _)| r.start);
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    for (range, replacement) in edits {
        if range.start < cursor {
            continue;
        }
        out.push_str(text.get(cursor..range.start)?);
        out.push_str(&replacement);
        cursor = range.end;
    }
    out.push_str(text.get(cursor..)?);
    Some(out)
}

/// Strips carried CSS property declarations from every SVG `<style>` element in `xml`,
/// returning `None` when nothing changed.
fn strip_carried_style_declarations(text: &str, xml: &usvg::roxmltree::Document) -> Option<String> {
    let mut edits: Vec<(std::ops::Range<usize>, String)> = Vec::new();
    for node in xml.descendants() {
        if !refs::is_style_sheet(node) {
            continue;
        }
        let (Some(first), Some(last)) = (node.first_child(), node.last_child()) else {
            continue;
        };
        let start = first.range().start;
        let end = last.range().end;
        if start > end || !text.is_char_boundary(start) || !text.is_char_boundary(end) {
            continue;
        }
        let css: String = node
            .children()
            .filter(usvg::roxmltree::Node::is_text)
            .filter_map(|c| c.text())
            .collect();
        let stripped = rustyprint_css::svg_urls::filter_stylesheet_declarations(
            &css,
            &element::is_usvg_uncarried_style_prop,
        );
        if stripped != css {
            let mut escaped = String::with_capacity(stripped.len());
            element::escape_text(&mut escaped, &stripped);
            edits.push((start..end, escaped));
        }
    }
    if edits.is_empty() {
        return None;
    }
    edits.sort_by_key(|(r, _)| r.start);
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    for (range, replacement) in edits {
        if range.start < cursor {
            continue;
        }
        out.push_str(text.get(cursor..range.start)?);
        out.push_str(&replacement);
        cursor = range.end;
    }
    out.push_str(text.get(cursor..)?);
    Some(out)
}

/// The outermost element of the SVG `text` without its content.
///
/// The positions come from the XML parser, which gives a node that an entity expands to the
/// position of the entity's text in its declaration, so they are checked before use.
fn root_alone(text: &str, xml: &usvg::roxmltree::Document) -> Result<String, SvgError> {
    let root = xml.root_element();
    let all = root.range();
    let content = root
        .first_child()
        .map_or(all.end, |child| child.range().start);
    let open = text.get(all.start..content).ok_or(SvgError::SourceSpan)?;
    // The name as it is written, with its prefix if it has one.
    let name = open
        .strip_prefix('<')
        .ok_or(SvgError::SourceSpan)?
        .split(|c: char| c.is_whitespace() || matches!(c, '>' | '/'))
        .next()
        .unwrap_or("svg");
    Ok(match open.trim_end().strip_suffix("/>") {
        Some(_) => open.to_owned(),
        None => format!("{open}</{name}>"),
    })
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
            // several times that, so a quarter of the length is not far under. The value is
            // the one usvg reads (`refs::usvg_attr`): one of the same local name in a
            // namespace it skips is skipped here too.
            let written =
                |name: &str| refs::usvg_attr(node, name).map_or(0, |d| d.value().len() as u64 / 4);
            let mut count = match node.tag_name().name() {
                "path" => written("d"),
                "polyline" | "polygon" => written("points"),
                "rect" | "circle" | "ellipse" | "line" => 8,
                _ if node.is_text() => node.text().map_or(0, |text| text.len() as u64),
                _ => 0,
            };
            if node.tag_name().name() == "use" {
                // The `href` usvg follows: the unprefixed one over `xlink:href`, and none in
                // another namespace (`refs::usvg_attr`). Its `id` is the one `svgtypes::IRI`
                // reads from the value as written (`refs::href_id`).
                let link = refs::usvg_attr(node, "href");
                let target = link
                    .and_then(|link| refs::href_id(link.value()))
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
    // usvg's `<use>` draws the first element with an `id`, the first `id` by local name in
    // any namespace (`svgtree/parse.rs` `parse`), and so does the count.
    let mut by_id = HashMap::new();
    for node in xml.descendants() {
        if let Some(id) = node.attribute("id") {
            by_id.entry(id).or_insert(node);
        }
    }
    let mut count = Count {
        by_id,
        known: HashMap::new(),
        open: Vec::new(),
    };
    count.of(xml.root_element())
}

/// Computes the default CSS display size `(width, height)` of a parsed SVG.
fn default_display_size(intrinsic: IntrinsicSize, content_space: ContentSpace) -> (f32, f32) {
    intrinsic.resolved().unwrap_or(match content_space {
        ContentSpace::Scaled(w, h) => (w, h),
        ContentSpace::Unscaled => (
            intrinsic.width.unwrap_or(size::DEFAULT_SIZE.0),
            intrinsic.height.unwrap_or(size::DEFAULT_SIZE.1),
        ),
    })
}

/// Computes the default local content transform `(lx, ly, dx, dy)` mapping `usvg` canvas space
/// into `(0, 0, width, height)`.
fn default_local_transform(
    content_space: ContentSpace,
    fit: Option<Fit>,
    display_size: (f32, f32),
) -> (f32, f32, f32, f32) {
    let (width, height) = display_size;
    match content_space {
        ContentSpace::Unscaled => (1.0, 1.0, 0.0, 0.0),
        ContentSpace::Scaled(cw, ch) => {
            if cw <= 0.0 || ch <= 0.0 {
                return (1.0, 1.0, 0.0, 0.0);
            }
            let canvas = Rect::new(0.0, 0.0, width, height);
            let placed = match fit {
                Some(fit) => fit.place((cw, ch), canvas),
                None => canvas,
            };
            (placed.width / cw, placed.height / ch, placed.x, placed.y)
        }
    }
}

/// Decodes an already-checked SVG file to pixels outside a document context (`Image::decode`),
/// passing through the same resolution rule and inspection ceilings as in-document fallbacks.
pub(crate) fn decode_standalone_svg(
    checked: Checked<'_>,
    max_pixels: u64,
) -> Result<Image, SvgError> {
    let limits = SvgLimits::DEFAULT;
    let parsed =
        parse_document_within(checked, max_pixels, &limits, &limits, Resources::default())?;
    let Some(tree) = parsed.tree else {
        return Err(SvgError::Svg(usvg::Error::InvalidSize));
    };
    let glyphs = draw::count_tree_glyphs(tree.root());
    if glyphs > limits.glyphs {
        return Err(SvgError::LimitExceeded {
            limit: SvgLimit::Glyphs,
            max: limits.glyphs,
        });
    }
    let display_size = default_display_size(parsed.intrinsic, parsed.content_space);
    let local = default_local_transform(parsed.content_space, parsed.fit, display_size);
    let mut image = fallback::render_standalone(&tree, display_size, local, max_pixels)?;
    image.natural = Some(display_size);
    image.shape_only = parsed.intrinsic.shape_only();
    image.fit = parsed.fit;
    Ok(image)
}

/// The picture of an `<svg>` element, or of an SVG file.
#[derive(Debug)]
pub struct SvgPicture {
    /// Intrinsic sizing of the root `<svg>`.
    intrinsic: IntrinsicSize,
    /// Coordinate space of the converted `usvg::Tree`.
    content_space: ContentSpace,
    fit: Option<Fit>,
    /// What it draws, shared by the pictures of one SVG file at several URLs.
    content: Arc<Content>,
    /// Whether it is the picture of an element, whose descendants the document styles.
    element: bool,
    /// The URL of the SVG file it is the picture of, for warnings about drawing it.
    url: Option<Arc<str>>,
    /// The URL the content was first painted at, shared by the pictures of one SVG file at
    /// several URLs: the one its warnings name.
    painted_at: Arc<OnceLock<Arc<str>>>,
    /// Optional `#xywh=` spatial media fragment crop.
    crop: Option<fallback::SvgCrop>,
    /// Whether `image(rtl ...)` flips this image horizontally.
    flip: bool,
    /// Optional `image-set()` resolution multiplier (dppx).
    dppx: Option<f32>,
}

#[derive(Debug)]
enum Content {
    /// Shapes and text, in the drawing's own CSS pixels, plus an optional shared
    /// [`fallback::RasterSource`] so CSS `#xywh=` crops, `image(rtl)` flips, or `Images::get`
    /// draw pixels from the same prepared tree through the single fallback route.
    Items {
        items: Arc<[DisplayItem]>,
        raster: Option<Box<fallback::RasterSource>>,
        /// Emitted path segments per placement (charged on 2nd+ placement).
        path_segments: u64,
        /// Emitted glyphs per placement (charged on 2nd+ placement).
        glyphs: u64,
        /// Document-wide cumulative budget for additional placements.
        budget: Arc<SvgBudget>,
        /// First placement is already accounted for at preparation time.
        first_paint_charged: AtomicBool,
        /// Whether an overflowed placement transform has already emitted `CoordinateLeftOut`.
        placement_overflow_warned: AtomicBool,
    },
    /// A drawing that shapes cannot express, drawn to pixels through the single fallback route.
    Pixels { raster: Box<fallback::RasterSource> },
    /// A viewBox-less inline `<svg>` whose `usvg` conversion waits until layout resolves its
    /// used viewport `(width, height)` so percentage lengths on shapes resolve against it.
    Deferred {
        markup: Arc<str>,
        style: Arc<ComputedValues>,
        writer_warnings: Mutex<Vec<SvgWarning>>,
    },
    /// An external or `data:` SVG file without a `viewBox` or complete natural size whose `usvg`
    /// conversion waits until CSS establishes its concrete viewport `(width, height)`.
    DeferredFile { id: usize, bytes: Arc<[u8]> },
}

/// What the warnings about what an SVG holds wait on: its content being painted somewhere
/// in the document. One drawn as shapes is painted once it is placed on a page; one drawn
/// to pixels once it is drawn.
#[derive(Clone)]
pub(crate) struct Hold(Arc<Content>, Arc<OnceLock<Arc<str>>>);

impl Hold {
    /// Whether the SVG has been painted.
    pub(crate) fn shown(&self) -> bool {
        match &*self.0 {
            Content::Items {
                first_paint_charged,
                raster,
                ..
            } => {
                first_paint_charged.load(Ordering::Acquire)
                    || raster.as_ref().is_some_and(|r| r.has_drawn())
            }
            Content::Pixels { raster } => {
                raster.has_drawn() || raster.charge().is_some_and(|c| c.drawn())
            }
            Content::Deferred { .. } | Content::DeferredFile { .. } => false,
        }
    }

    /// The URL of the SVG file it was first painted at, if it is a file and was painted.
    pub(crate) fn painted_at(&self) -> Option<Arc<str>> {
        self.1.get().cloned()
    }

    /// Whether it is the hold of the same SVG content.
    pub(crate) fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// Prepared SVG picture together with its usage and warnings. The caller commits the usage,
/// through [`SvgPicture::fallback_charge`] for a picture drawn to pixels, which can give it
/// back.
pub(crate) struct PreparedPicture {
    pub picture: SvgPicture,
    pub usage: SvgUsage,
    pub warnings: Vec<SvgWarning>,
}

/// Why building an [`SvgPicture`] refused the whole SVG without committing resource usage.
pub(crate) enum BuildError {
    /// A caller-configured resource limit was exceeded.
    Limit(SvgError),
    /// A feature required rasterisation while `svg_vector_only` was set.
    VectorOnly(&'static str),
    /// An embedded raster image exceeded `max_image_pixels`.
    ImageOverLimit(SvgWarning),
    /// An embedded raster exceeded the document's `max_svg_pixels` budget.
    PixelsUsedUp,
}

impl SvgPicture {
    /// Builds the picture of a parsed `<svg>` element using its effective style (carrying any
    /// host and SVG-local `@font-face` rules).
    ///
    /// Returns `Err(BuildError::Limit(..))`, `Err(BuildError::VectorOnly(..))`, or
    /// `Err(BuildError::PixelsUsedUp)` for whole-SVG refusal, discarding all staged items and
    /// warnings so nothing partial is drawn and no cumulative counters are inflated.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn build(
        parsed: Parsed,
        decode: &dyn Fn(&[u8]) -> draw::DecodedImage,
        max_pixels: u64,
        pixel_budget: &Arc<PixelBudget>,
        svg_budget: &Arc<SvgBudget>,
        shapes: &Cell<u64>,
        vector_only: bool,
    ) -> Result<PreparedPicture, BuildError> {
        use draw::Refused;
        let remaining = svg_budget.remaining();
        let configured = svg_budget.configured();
        let mut usage = parsed.usage;
        let mut warnings = parsed.warnings;
        let context = draw::Context {
            style: &parsed.style,
            nested_styles: &parsed.nested_styles,
            text_meta: &parsed.text_meta,
            nested_text_meta: &parsed.nested_text_meta,
            fonts: &parsed.fonts,
            decode,
            shapes,
            remaining_segments: remaining.path_segments,
            remaining_glyphs: remaining.glyphs,
            vector_only,
        };
        let natural = default_display_size(parsed.intrinsic, parsed.content_space);
        let shape_only = parsed.intrinsic.shape_only();
        let fit = parsed.fit;
        let empty_items = || Content::Items {
            items: Arc::from([]),
            raster: None,
            path_segments: 0,
            glyphs: 0,
            budget: svg_budget.clone(),
            first_paint_charged: AtomicBool::new(false),
            placement_overflow_warned: AtomicBool::new(false),
        };
        let content = match parsed.tree {
            None => empty_items(),
            Some(tree) => match draw::items(&tree, &context) {
                Ok(drawing) => {
                    usage.path_segments = usage.path_segments.max(drawing.path_segments);
                    usage.glyphs = drawing.glyphs;
                    for warning in drawing.warnings {
                        if !warnings.contains(&warning) {
                            warnings.push(warning);
                        }
                    }
                    let raster = fallback::RasterSource::new(
                        Box::new(tree),
                        drawing.glyphs,
                        natural,
                        shape_only,
                        fit,
                        max_pixels,
                        pixel_budget.clone(),
                        svg_budget.clone(),
                        None,
                    );
                    Content::Items {
                        items: drawing.items.into(),
                        raster: Some(Box::new(raster)),
                        path_segments: drawing.path_segments,
                        glyphs: drawing.glyphs,
                        budget: svg_budget.clone(),
                        first_paint_charged: AtomicBool::new(false),
                        placement_overflow_warned: AtomicBool::new(false),
                    }
                }
                Err(Refused::LimitExceeded(limit)) => {
                    return Err(BuildError::Limit(SvgError::LimitExceeded {
                        limit,
                        max: configured.max_of(limit).unwrap_or(u64::MAX),
                    }));
                }
                Err(Refused::ImageOverLimit(warning)) => {
                    return Err(BuildError::ImageOverLimit(warning));
                }
                Err(Refused::PixelsUsedUp) => {
                    return Err(BuildError::PixelsUsedUp);
                }
                Err(Refused::TooLarge) => {
                    warnings.push(SvgWarning::TooManyShapes);
                    empty_items()
                }
                // Nothing of it shows, as in a hidden element that makes nothing visible, so
                // there is nothing to draw to pixels.
                Err(Refused::Unsupported(_)) if !shows(tree.root()) => empty_items(),
                Err(Refused::Unsupported(feature)) if vector_only => {
                    return Err(BuildError::VectorOnly(feature.describe()));
                }
                Err(Refused::Unsupported(_)) => {
                    let glyphs = draw::count_tree_glyphs(tree.root());
                    if glyphs > remaining.glyphs {
                        return Err(BuildError::Limit(SvgError::LimitExceeded {
                            limit: SvgLimit::Glyphs,
                            max: configured.glyphs,
                        }));
                    }
                    usage.glyphs = glyphs;
                    let charge = Arc::new(FallbackCharge::new(usage, svg_budget.clone()));
                    let raster = fallback::RasterSource::new(
                        Box::new(tree),
                        glyphs,
                        natural,
                        shape_only,
                        fit,
                        max_pixels,
                        pixel_budget.clone(),
                        svg_budget.clone(),
                        Some(charge),
                    );
                    Content::Pixels {
                        raster: Box::new(raster),
                    }
                }
            },
        };
        Ok(PreparedPicture {
            picture: Self {
                intrinsic: parsed.intrinsic,
                content_space: parsed.content_space,
                fit: parsed.fit,
                content: Arc::new(content),
                element: true,
                url: None,
                painted_at: Arc::new(OnceLock::new()),
                crop: None,
                flip: false,
                dppx: None,
            },
            usage,
            warnings,
        })
    }

    /// A viewBox-less inline `<svg>` deferred until layout establishes its used viewport.
    pub(crate) fn deferred(
        markup: String,
        style: Arc<ComputedValues>,
        writer_warnings: Vec<SvgWarning>,
    ) -> Self {
        Self {
            intrinsic: IntrinsicSize {
                width: None,
                height: None,
                ratio: None,
            },
            content_space: ContentSpace::Unscaled,
            fit: None,
            content: Arc::new(Content::Deferred {
                markup: Arc::from(markup),
                style,
                writer_warnings: Mutex::new(writer_warnings),
            }),
            element: true,
            url: None,
            painted_at: Arc::new(OnceLock::new()),
            crop: None,
            flip: false,
            dppx: None,
        }
    }

    /// If this picture is a deferred viewBox-less inline `<svg>`, returns its markup, element
    /// style, and any remaining writer warnings (drained once).
    pub(crate) fn deferred_parts(&self) -> Option<(&str, &Arc<ComputedValues>, Vec<SvgWarning>)> {
        match &*self.content {
            Content::Deferred {
                markup,
                style,
                writer_warnings,
            } => {
                let warnings = writer_warnings
                    .lock()
                    .map(|mut w| std::mem::take(&mut *w))
                    .unwrap_or_default();
                Some((markup, style, warnings))
            }
            Content::Items { .. } | Content::Pixels { .. } | Content::DeferredFile { .. } => None,
        }
    }

    /// An external or `data:` SVG file without a `viewBox` or complete natural size, deferred
    /// until CSS establishes its concrete source viewport.
    pub(crate) fn deferred_file(
        id: usize,
        bytes: Arc<[u8]>,
        url: &str,
        intrinsic: IntrinsicSize,
    ) -> Self {
        Self {
            intrinsic,
            content_space: ContentSpace::Unscaled,
            fit: None,
            content: Arc::new(Content::DeferredFile { id, bytes }),
            element: false,
            url: Some(Arc::from(url)),
            painted_at: Arc::new(OnceLock::new()),
            crop: None,
            flip: false,
            dppx: None,
        }
    }

    /// If this picture is a deferred unsized external/`data:` SVG file, returns its interned
    /// source identity, raw bytes and source URL.
    pub(crate) fn deferred_file_parts(&self) -> Option<(usize, &[u8], &str)> {
        match (&*self.content, self.url.as_deref()) {
            (Content::DeferredFile { id, bytes }, Some(url)) => Some((*id, bytes, url)),
            (
                Content::Items { .. }
                | Content::Pixels { .. }
                | Content::Deferred { .. }
                | Content::DeferredFile { .. },
                _,
            ) => None,
        }
    }

    /// What the warnings about what the picture holds wait on: its being painted.
    pub(crate) fn hold(&self) -> Hold {
        Hold(self.content.clone(), self.painted_at.clone())
    }

    /// Whether this picture always renders via the pixel fallback route (`Content::Pixels`).
    pub(crate) fn is_pixels(&self) -> bool {
        matches!(&*self.content, Content::Pixels { .. })
    }

    /// The preparation charges of a picture drawn to pixels; `None` for a picture drawn as
    /// shapes, whose charges its preparer commits.
    pub(crate) fn fallback_charge(&self) -> Option<&Arc<FallbackCharge>> {
        match &*self.content {
            Content::Pixels { raster } => raster.charge(),
            Content::Items { .. } | Content::Deferred { .. } | Content::DeferredFile { .. } => None,
        }
    }

    /// The picture as that of an SVG file, which the document's styles do not reach.
    pub(crate) fn of_file(self, url: &str) -> Self {
        Self {
            element: false,
            url: Some(Arc::from(url)),
            ..self
        }
    }

    /// The same picture, of the same SVG file at another URL: drawn from the same content,
    /// with its own URL to warn of.
    pub(crate) fn at_url(&self, url: &str) -> Self {
        Self {
            intrinsic: self.intrinsic,
            content_space: self.content_space,
            fit: self.fit,
            content: self.content.clone(),
            element: self.element,
            url: Some(Arc::from(url)),
            painted_at: self.painted_at.clone(),
            crop: self.crop,
            flip: self.flip,
            dppx: self.dppx,
        }
    }

    /// Returns a view of this picture cropped by a `#xywh=` spatial media fragment.
    pub(crate) fn with_crop(&self, crop: fallback::SvgCrop) -> Self {
        Self {
            intrinsic: self.intrinsic,
            content_space: self.content_space,
            fit: self.fit,
            content: self.content.clone(),
            element: self.element,
            url: self.url.clone(),
            painted_at: self.painted_at.clone(),
            crop: Some(crop),
            flip: self.flip,
            dppx: self.dppx,
        }
    }

    /// Returns a view of this picture flipped horizontally (`image(rtl ...)`).
    pub(crate) fn with_flip(&self, flip: bool) -> Self {
        Self {
            intrinsic: self.intrinsic,
            content_space: self.content_space,
            fit: self.fit,
            content: self.content.clone(),
            element: self.element,
            url: self.url.clone(),
            painted_at: self.painted_at.clone(),
            crop: self.crop,
            flip,
            dppx: self.dppx,
        }
    }

    /// Returns a view of this picture with an `image-set()` resolution multiplier.
    pub(crate) fn with_dppx(&self, dppx: f32) -> Self {
        Self {
            intrinsic: self.intrinsic,
            content_space: self.content_space,
            fit: self.fit,
            content: self.content.clone(),
            element: self.element,
            url: self.url.clone(),
            painted_at: self.painted_at.clone(),
            crop: self.crop,
            flip: self.flip,
            dppx: Some(dppx),
        }
    }

    /// Copies CSS image modifiers (`crop`, `flip`, `dppx`) from `other` (e.g. onto a resolved
    /// deferred SVG file).
    pub(crate) fn with_modifiers_from(&self, other: &Self) -> Self {
        Self {
            intrinsic: self.intrinsic,
            content_space: self.content_space,
            fit: self.fit,
            content: self.content.clone(),
            element: self.element,
            url: self.url.clone(),
            painted_at: self.painted_at.clone(),
            crop: other.crop,
            flip: other.flip,
            dppx: other.dppx,
        }
    }

    /// Whether it is the picture of an `<svg>` element, where a hidden element may hold
    /// what its own style makes visible.
    pub(crate) fn is_element(&self) -> bool {
        self.element
    }

    /// Intrinsic sizing of the root `<svg>`.
    pub(crate) fn intrinsic(&self) -> IntrinsicSize {
        self.intrinsic
    }

    /// Single-axis intrinsic width or height, accounting for crop and `image-set()` dppx.
    pub(crate) fn intrinsic_axes(&self) -> (Option<f32>, Option<f32>) {
        if self.crop.is_some() {
            return (None, None);
        }
        let scale = self.dppx_scale();
        (
            self.intrinsic.width.map(|w| w * scale),
            self.intrinsic.height.map(|h| h * scale),
        )
    }

    /// Default CSS display size of this SVG before any crop or dppx scaling.
    pub(crate) fn default_display_size(&self) -> (f32, f32) {
        default_display_size(self.intrinsic, self.content_space)
    }

    fn dppx_scale(&self) -> f32 {
        match self.dppx {
            Some(dppx) if dppx.is_finite() && dppx > 0.0 => 1.0 / dppx,
            Some(_) | None => 1.0,
        }
    }

    /// Concrete natural `(width, height)` in CSS pixels, or `None` if the SVG does not
    /// establish both dimensions.
    pub(crate) fn natural_size(&self) -> Option<(f32, f32)> {
        let scale = self.dppx_scale();
        if let Some(crop) = self.crop {
            let [_, _, cw, ch] = crop.resolve(self.default_display_size())?;
            return Some((cw * scale, ch * scale));
        }
        self.intrinsic
            .resolved()
            .map(|(w, h)| (w * scale, h * scale))
    }

    /// Concrete size in CSS pixels within a default object area (CSS Images 3 § 5.3.1).
    pub(crate) fn size_in(&self, area: (f32, f32)) -> Option<(f32, f32)> {
        if self.crop.is_some() {
            return self.natural_size();
        }
        if self.intrinsic.shape_only() {
            return self.intrinsic.size_in(area);
        }
        let scale = self.dppx_scale();
        self.intrinsic
            .size_in(area)
            .map(|(w, h)| (w * scale, h * scale))
    }

    /// The size of the drawing in CSS pixels (its natural size, `viewBox` size, or 300×150).
    pub fn size(&self) -> (f32, f32) {
        self.natural_size()
            .unwrap_or_else(|| self.default_display_size())
    }

    /// Whether the picture has a shape and no size of its own: a `viewBox` alone.
    pub fn shape_only(&self) -> bool {
        self.crop.is_none() && self.intrinsic.shape_only()
    }

    /// Rasterises this prepared SVG at its default display size through the single fallback
    /// route (for `Images::get`).
    pub(crate) fn rasterize_default(
        &self,
        images: Option<&crate::images::Images>,
    ) -> Option<Arc<Image>> {
        let display_size = self.default_display_size();
        let local = default_local_transform(self.content_space, self.fit, display_size);
        match &*self.content {
            Content::Items {
                raster: Some(raster),
                first_paint_charged,
                ..
            } => {
                let already_used = first_paint_charged.load(Ordering::Acquire);
                let image =
                    raster.render(display_size, local, already_used, self.url.as_ref(), images)?;
                first_paint_charged.store(true, Ordering::Release);
                self.note_painted();
                Some(image)
            }
            Content::Pixels { raster } => {
                let image = raster.render(display_size, local, false, self.url.as_ref(), images)?;
                self.note_painted();
                Some(image)
            }
            Content::Items { raster: None, .. }
            | Content::Deferred { .. }
            | Content::DeferredFile { .. } => None,
        }
    }

    /// Notes, the first time an SVG file is painted, the URL it is painted at.
    fn note_painted(&self) {
        if let Some(url) = &self.url {
            // Set once: the first URL painted is the one named.
            let _ = self.painted_at.set(url.clone());
        }
    }

    /// Computes the local content transform `(scale_x, scale_y, dx, dy)` mapping `usvg` canvas
    /// coordinates into an origin-based rectangle of size `(width, height)`.
    fn base_local_transform(
        &self,
        width: f32,
        height: f32,
        source_size: Option<(f32, f32)>,
        apply_fit: bool,
    ) -> Option<(f32, f32, f32, f32)> {
        let origin_rect = Rect::new(0.0, 0.0, width, height);
        match self.content_space {
            ContentSpace::Unscaled => match source_size {
                Some((sw, sh)) if sw > 0.0 && sh > 0.0 => Some((width / sw, height / sh, 0.0, 0.0)),
                Some(_) | None => Some((1.0, 1.0, 0.0, 0.0)),
            },
            ContentSpace::Scaled(cw, ch) => {
                if cw <= 0.0 || ch <= 0.0 {
                    return None;
                }
                let placed = if apply_fit {
                    match self.fit {
                        Some(fit) => fit.place((cw, ch), origin_rect),
                        None => origin_rect,
                    }
                } else if let (Some(fit), Some((nw, nh))) = (self.fit, self.intrinsic.resolved())
                    && nw > 0.0
                    && nh > 0.0
                {
                    let base = fit.place((cw, ch), Rect::new(0.0, 0.0, nw, nh));
                    Rect::new(
                        base.x * width / nw,
                        base.y * height / nh,
                        base.width * width / nw,
                        base.height * height / nh,
                    )
                } else {
                    origin_rect
                };
                Some((placed.width / cw, placed.height / ch, placed.x, placed.y))
            }
        }
    }

    /// Paints the picture in `rect`. When `apply_fit` is true, `preserveAspectRatio` fits the
    /// `viewBox` into `rect`; when false (`paint_stretched`), the SVG is stretched to `rect`
    /// along each axis. When `clip` is true, content is clipped to `rect`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn paint(
        &self,
        rect: Rect,
        apply_fit: bool,
        clip: bool,
        smooth: bool,
        images: Option<&crate::images::Images>,
        items: &mut Vec<DisplayItem>,
    ) {
        self.paint_from_area(rect, None, apply_fit, clip, smooth, images, items);
    }

    /// Paints the picture in `rect`, mapping an unsized, viewBox-less SVG from `source_size`
    /// (such as a border-image area chosen for nine-slice painting) to `rect` with both scales.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn paint_from_area(
        &self,
        rect: Rect,
        source_size: Option<(f32, f32)>,
        apply_fit: bool,
        clip: bool,
        smooth: bool,
        images: Option<&crate::images::Images>,
        items: &mut Vec<DisplayItem>,
    ) {
        self.paint_from_area_inner(
            rect,
            source_size,
            apply_fit,
            clip,
            smooth,
            false,
            images,
            items,
        );
    }

    /// Paints the rasterised picture of this SVG in `rect` (for coverage sampling such as
    /// `shape-outside`, so silhouettes agree regardless of whether the SVG uses the vector
    /// or pixel route).
    pub(crate) fn paint_pixels(
        &self,
        rect: Rect,
        apply_fit: bool,
        clip: bool,
        smooth: bool,
        items: &mut Vec<DisplayItem>,
    ) {
        self.paint_from_area_inner(rect, None, apply_fit, clip, smooth, true, None, items);
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_from_area_inner(
        &self,
        rect: Rect,
        source_size: Option<(f32, f32)>,
        apply_fit: bool,
        clip: bool,
        smooth: bool,
        force_pixels: bool,
        images: Option<&crate::images::Images>,
        items: &mut Vec<DisplayItem>,
    ) {
        if rect.width <= 0.0 || rect.height <= 0.0 {
            return;
        }
        let origin_rect = Rect::new(0.0, 0.0, rect.width, rect.height);
        // Compute the local content fit with the destination at the origin so the raster
        // cache key and local transform never depend on fractional page placement offsets.
        let local = if let Some(crop) = self.crop {
            let base_size = source_size
                .filter(|&(sw, sh)| sw > 0.0 && sh > 0.0)
                .unwrap_or_else(|| self.default_display_size());
            let Some([cx, cy, cw, ch]) = crop.resolve(base_size) else {
                return;
            };
            let Some((bx, by, bdx, bdy)) =
                self.base_local_transform(base_size.0, base_size.1, source_size, apply_fit)
            else {
                return;
            };
            let (rx, ry) = (rect.width / cw, rect.height / ch);
            (bx * rx, by * ry, (bdx - cx) * rx, (bdy - cy) * ry)
        } else {
            let Some(local) =
                self.base_local_transform(rect.width, rect.height, source_size, apply_fit)
            else {
                return;
            };
            local
        };
        let (scale_x, scale_y, dx, dy) = local;
        let needs_pixels = force_pixels || self.crop.is_some() || self.flip;
        let orientation = if self.flip { 2 } else { 1 };
        match &*self.content {
            Content::Items {
                items: drawing,
                path_segments,
                glyphs,
                budget,
                first_paint_charged,
                placement_overflow_warned,
                ..
            } if !needs_pixels => {
                let clip_item = DisplayItem::PushClip(rect);
                let transform = DisplayItem::PushTransform([
                    scale_x,
                    0.0,
                    0.0,
                    scale_y,
                    rect.x + dx,
                    rect.y + dy,
                ]);
                if !clip_item.is_drawable() || !transform.is_drawable() {
                    if !drawing.is_empty()
                        && !placement_overflow_warned.swap(true, Ordering::AcqRel)
                        && let Some(images) = images
                    {
                        let source = match (self.element, self.url.as_deref()) {
                            (true, _) | (false, None) => Source::Element,
                            (false, Some(url)) => Source::File(url),
                        };
                        images.warn(SvgWarning::CoordinateLeftOut.text_in(source));
                    }
                    return;
                }
                // First placement is charged at preparation time; subsequent placements clone
                // all emitted display items into the page, so charge their segments and glyphs.
                if first_paint_charged.swap(true, Ordering::AcqRel)
                    && !budget.take_placement(*path_segments, *glyphs)
                {
                    return;
                }
                budget.note_painted(*path_segments, *glyphs);
                if clip {
                    items.push(clip_item);
                }
                items.push(transform);
                if let Some(images) = images {
                    for item in drawing.iter() {
                        if let DisplayItem::Image { image, .. } = item {
                            images.record_svg_fallback(image);
                        }
                    }
                }
                items.extend(drawing.iter().cloned());
                items.push(DisplayItem::PopClip);
                if clip {
                    items.push(DisplayItem::PopClip);
                }
                self.note_painted();
            }
            Content::Items {
                raster,
                first_paint_charged,
                ..
            } => {
                if images.is_some_and(crate::images::Images::svg_vector_only) {
                    if let Some(images) = images {
                        images.warn(
                            SvgWarning::VectorOnlyFallback {
                                feature: "rasterised SVG image",
                            }
                            .to_string(),
                        );
                    }
                    return;
                }
                let Some(raster) = raster else {
                    return;
                };
                let already_used = first_paint_charged.load(Ordering::Acquire);
                if let Some(image) = raster.render(
                    (rect.width, rect.height),
                    local,
                    already_used,
                    self.url.as_ref(),
                    images,
                ) {
                    let item = DisplayItem::Image {
                        image: image.clone(),
                        rect,
                        smooth,
                        orientation,
                        alpha: 255,
                    };
                    if item.is_drawable() {
                        if let Some(images) = images {
                            images.record_svg_fallback(&image);
                        }
                        items.push(item);
                        first_paint_charged.store(true, Ordering::Release);
                        self.note_painted();
                    }
                }
            }
            Content::Pixels { raster } => {
                let (draw_rect, render_size, render_local) = if !clip && self.crop.is_none() {
                    match raster.overflow_extent(origin_rect, local) {
                        Ok(Some(extent)) => (
                            Rect::new(
                                rect.x + extent.x,
                                rect.y + extent.y,
                                extent.width,
                                extent.height,
                            ),
                            (extent.width, extent.height),
                            (local.0, local.1, local.2 - extent.x, local.3 - extent.y),
                        ),
                        Ok(None) => {
                            if let Some(images) = images {
                                let source = match (self.element, self.url.as_deref()) {
                                    (true, _) | (false, None) => Source::Element,
                                    (false, Some(url)) => Source::File(url),
                                };
                                images.warn(SvgWarning::CoordinateLeftOut.text_in(source));
                            }
                            return;
                        }
                        Err(limit_warning) => {
                            if let Some(charge) = raster.charge() {
                                charge.give_back();
                            }
                            if let Some(images) = images {
                                let source = match (self.element, self.url.as_deref()) {
                                    (true, _) | (false, None) => Source::Element,
                                    (false, Some(url)) => Source::File(url),
                                };
                                images.warn(limit_warning.text_in(source));
                            }
                            return;
                        }
                    }
                } else {
                    (rect, (rect.width, rect.height), local)
                };
                if let Some(image) =
                    raster.render(render_size, render_local, false, self.url.as_ref(), images)
                {
                    let item = DisplayItem::Image {
                        image: image.clone(),
                        rect: draw_rect,
                        smooth,
                        orientation,
                        alpha: 255,
                    };
                    if item.is_drawable() {
                        if let Some(images) = images {
                            images.record_svg_fallback(&image);
                        }
                        items.push(item);
                        self.note_painted();
                    }
                }
            }
            Content::Deferred { .. } | Content::DeferredFile { .. } => {}
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_gif_s_first_frame_is_found_past_its_color_table_and_extensions() {
        let mut gif = b"GIF89a".to_vec();
        // A screen of 1 by 1 with a global color table of two colors.
        gif.extend_from_slice(&[1, 0, 1, 0, 0x80, 0, 0]);
        gif.extend_from_slice(&[0; 6]);
        // A graphic control extension, then a comment in two blocks.
        gif.extend_from_slice(&[0x21, 0xF9, 4, 0, 0, 0, 0, 0]);
        gif.extend_from_slice(&[0x21, 0xFE, 2, b'h', b'i', 1, b'!', 0]);
        // The image descriptor of a frame of 300 by 2.
        gif.extend_from_slice(&[0x2C, 0, 0, 0, 0, 0x2C, 0x01, 2, 0, 0]);
        assert_eq!(crate::images::gif_first_frame(&gif), Some((300, 2)));
        // Cut short anywhere before the frame's size, or not a GIF: none.
        for cut in 0..gif.len() - 1 {
            assert_eq!(crate::images::gif_first_frame(&gif[..cut]), None, "{cut}");
        }
        assert_eq!(crate::images::gif_first_frame(b"\x89PNG\r\n\x1a\n"), None);
        // A trailer before any frame: none.
        assert_eq!(
            crate::images::gif_first_frame(b"GIF87a\x01\x00\x01\x00\x00\x00\x00\x3B"),
            None
        );
    }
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
        assert_eq!((image.width, image.height), (800, 200));
        // The left half is the red path, and the right half is empty.
        assert_eq!(rgba(&image, 100, 100), [255, 0, 0, 255]);
        assert_eq!(rgba(&image, 700, 100)[3], 0);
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
        assert_eq!((inside.width, inside.height), (80, 80));
        assert_eq!(rgba(&inside, 40, 40), [0, 0, 255, 255]);

        let dir = std::env::temp_dir().join(format!("rustyprint-svg-a&b-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("img&1.png");
        std::fs::write(&path, &photo).unwrap();
        let path_str = path.to_str().unwrap();
        let outside = holding(path_str);
        let linked = holding(&path_to_file_uri(path_str));
        std::fs::remove_file(&path).ok();
        std::fs::remove_dir(&dir).ok();
        assert_eq!(rgba(&outside, 40, 40)[3], 0);
        assert_eq!(rgba(&linked, 40, 40)[3], 0);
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

/// An SVG with more shapes than may be drawn is read as its outermost element alone, cut
/// from its text at the positions the XML parser gives.
#[cfg(test)]
mod root_alone_tests {
    use super::*;
    use crate::images::Images;

    /// An SVG of 40 by 30 whose `<use>` elements repeat text far more than [`MAX_SHAPES`]
    /// characters while staying within `max_svg_use_elements` and `max_svg_path_segments`,
    /// after `prolog` and with `first` as its first child.
    fn too_many(prolog: &str, first: &str) -> String {
        let text = "a".repeat(1_000);
        let uses = "<use href='#t'/>".repeat(5_000);
        format!(
            "{prolog}<svg xmlns='http://www.w3.org/2000/svg' width='40' height='30'>\
             {first}<defs><text id='t'>{text}</text></defs>{uses}</svg>"
        )
    }

    #[test]
    fn an_svg_over_the_limit_keeps_its_size_and_is_blank() {
        let text = too_many("", "<g/>");
        let parsed = parse(text.as_bytes(), u64::MAX, Resources::default()).unwrap();
        assert_eq!(parsed.warnings, [SvgWarning::TooManyShapes]);
        let tree = parsed.tree.as_ref().expect("blank root tree");
        assert_eq!(tree.size(), usvg::Size::from_wh(40.0, 30.0).unwrap());
        assert!(!tree.root().has_children());
    }

    #[test]
    fn a_first_child_from_an_entity_is_an_error_and_not_a_panic() {
        // The parser gives the child the position of its text in the declaration, which
        // is before the outermost element.
        let text = too_many("<!DOCTYPE svg [<!ENTITY e '<g/>'>]>", "&e;");
        let xml = parse_xml(&text).unwrap();
        let root = xml.root_element();
        let child = root.first_child().unwrap();
        assert!(child.range().start < root.range().start);
        let error = parse(text.as_bytes(), u64::MAX, Resources::default()).err();
        assert!(matches!(error, Some(SvgError::SourceSpan)), "{error:?}");
    }

    #[test]
    fn the_image_loader_warns_of_it() {
        let text = too_many("<!DOCTYPE svg [<!ENTITY e '<g/>'>]>", "&e;");
        let bytes = text.into_bytes();
        let load = move |_: &str| Some(bytes.clone());
        let images = Images::new(&load);
        assert!(images.get("f.svg").is_none());
        assert_eq!(
            images.warnings(),
            [
                "could not decode image `f.svg`: an SVG image whose outermost element cannot be \
                 found in its text"
            ]
        );
    }
}

#[cfg(test)]
mod shape_count_tests {
    use super::*;

    const ROOT: &str = "<svg xmlns='http://www.w3.org/2000/svg' \
        xmlns:svg='http://www.w3.org/2000/svg' xmlns:xlink='http://www.w3.org/1999/xlink' \
        xmlns:x='http://example.com/ns' width='40' height='30'";

    fn shapes(svg: &str) -> u64 {
        expanded_shapes(&usvg::roxmltree::Document::parse(svg).unwrap())
    }

    /// Whether `parse` leaves the SVG blank for having more shapes than [`MAX_SHAPES`].
    fn blanked(svg: &str) -> bool {
        let parsed = parse(svg.as_bytes(), u64::MAX, Resources::default()).unwrap();
        parsed.warnings.contains(&SvgWarning::TooManyShapes)
            && parsed
                .tree
                .as_ref()
                .is_none_or(|tree| !tree.root().has_children())
    }

    /// 5,000 `<use>` elements, each with the attributes `link`, of a text of 1,000 characters
    /// (`#t`) beside one of a single character (`#s`): five million glyphs when each draws `#t`.
    fn uses(link: &str) -> String {
        let text = "a".repeat(1_000);
        let uses = format!("<use {link}/>").repeat(5_000);
        format!("{ROOT}><defs><text id='t'>{text}</text><text id='s'>a</text></defs>{uses}</svg>")
    }

    /// The `href` of a `<use>` is counted as usvg reads it: the unprefixed one over
    /// `xlink:href`, whatever their order, and none in another namespace. Each document is
    /// counted as the one with only `href='#t'`, and left blank as it is.
    #[test]
    fn use_href_is_counted_as_usvg_reads_it() {
        let plain = uses("href='#t'");
        let count = shapes(&plain);
        assert!(count > MAX_SHAPES, "{count}");
        assert!(blanked(&plain));
        let mut failures = Vec::new();
        for link in [
            "x:href='#s' href='#t'",
            "svg:href='#s' href='#t'",
            "xml:href='#s' href='#t'",
            "xlink:href='#s' href='#t'",
            "href='#t' x:href='#s'",
            "href='#t' xlink:href='#s'",
            "xlink:href='#t'",
            "x:href='#s' xlink:href='#t'",
        ] {
            let svg = uses(link);
            let seen = shapes(&svg);
            if seen != count {
                failures.push(format!("{link}: counted {seen}, {count} with href alone"));
            } else if !blanked(&svg) {
                failures.push(format!("{link}: not left blank"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// `d` and `points` are counted as usvg reads them: one in another namespace, before or
    /// after the one it reads, is skipped. 4,000 `<use>` of a shape of 300 segments, each
    /// written in 15 characters, which is over [`MAX_SHAPES`] as written.
    #[test]
    fn path_data_is_counted_as_usvg_reads_it() {
        let d = format!("M0 0{}", " L100000 100000".repeat(300));
        let points = "100000,100000 ".repeat(300);
        let doc = |element: &str| {
            format!(
                "{ROOT}><defs>{element}</defs>{}</svg>",
                "<use href='#p'/>".repeat(4_000)
            )
        };
        let mut failures = Vec::new();
        for (name, value) in [("d", &d), ("points", &points)] {
            let tag = if name == "d" { "path" } else { "polyline" };
            let plain = doc(&format!("<{tag} id='p' {name}='{value}'/>"));
            let count = shapes(&plain);
            assert!(count > MAX_SHAPES, "{name}: {count}");
            assert!(blanked(&plain), "{name}");
            for (order, attrs) in [
                ("before", format!("x:{name}='M0 0' {name}='{value}'")),
                ("after", format!("{name}='{value}' x:{name}='M0 0'")),
            ] {
                let svg = doc(&format!("<{tag} id='p' {attrs}/>"));
                let seen = shapes(&svg);
                if seen != count {
                    failures.push(format!(
                        "{name}, foreign {order}: counted {seen}, {count} without it"
                    ));
                } else if !blanked(&svg) {
                    failures.push(format!("{name}, foreign {order}: not left blank"));
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// Of two elements with one `id`, usvg's `<use>` draws the first (`svgtree/parse.rs`
    /// `parse`, `or_insert`). The count follows the same one: it equals the count of the same
    /// document with the second element's `id` changed, and leaves it blank as that one is.
    #[test]
    fn use_of_a_duplicated_id_is_counted_as_usvg_draws_it() {
        let text = "a".repeat(1_000);
        let uses = "<use href='#t'/>".repeat(5_000);
        let doc = |second: &str| {
            format!(
                "{ROOT}><defs><text id='t'>{text}</text><text id='{second}'>a</text></defs>\
                 {uses}</svg>"
            )
        };
        let unique = doc("u");
        let duplicated = doc("t");
        assert_eq!(shapes(&duplicated), shapes(&unique));
        assert_eq!(blanked(&duplicated), blanked(&unique));
    }

    /// usvg reads the fragment of a `<use>` with `svgtypes::IRI`, which keeps a U+1680, a tab
    /// or a newline at its end in the `id` it looks up. The count follows the same element: an
    /// `id` and a link both ending in one are counted as the plain `id`, and the document is
    /// left blank as that one is.
    #[test]
    fn use_fragment_is_counted_as_usvg_reads_it() {
        let text = "a".repeat(1_000);
        let doc = |id: &str| {
            let uses = format!("<use xlink:href='#{id}'/>").repeat(5_000);
            format!("{ROOT}><defs><text id='{id}'>{text}</text></defs>{uses}</svg>")
        };
        let plain = doc("t");
        let count = shapes(&plain);
        assert!(count > MAX_SHAPES, "{count}");
        assert!(blanked(&plain));
        let mut failures = Vec::new();
        for (label, id) in [
            ("U+1680", "t&#x1680;"),
            ("U+3000", "t&#x3000;"),
            ("U+FEFF", "t&#xFEFF;"),
            ("tab", "t&#x9;"),
            ("newline", "t&#xA;"),
        ] {
            let svg = doc(id);
            let seen = shapes(&svg);
            if seen != count {
                failures.push(format!("{label}: counted {seen}, {count} for the plain id"));
            } else if !blanked(&svg) {
                failures.push(format!("{label}: not left blank"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn nested_svg_images_and_cache_hits_charge_cumulative_glyph_budget() {
        fn b64(bytes: &[u8]) -> String {
            const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let mut out = String::new();
            for chunk in bytes.chunks(3) {
                let b0 = usize::from(chunk[0]);
                let b1 = usize::from(chunk.get(1).copied().unwrap_or(0));
                let b2 = usize::from(chunk.get(2).copied().unwrap_or(0));
                out.push(char::from(T[b0 >> 2]));
                out.push(char::from(T[((b0 & 3) << 4) | (b1 >> 4)]));
                out.push(if chunk.len() > 1 {
                    char::from(T[((b1 & 0xf) << 2) | (b2 >> 6)])
                } else {
                    '='
                });
                out.push(if chunk.len() > 2 {
                    char::from(T[b2 & 0x3f])
                } else {
                    '='
                });
            }
            out
        }
        let svg_uri = |svg: &str| format!("data:image/svg+xml;base64,{}", b64(svg.as_bytes()));

        let limits = SvgLimits {
            glyphs: 100,
            ..SvgLimits::DEFAULT
        };

        // 1) Two distinct nested SVGs of 60 glyphs each: second exceeds 100 and is refused.
        let n1 = svg_uri(&format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
             <text x='1' y='12' font-size='10'>{}</text></svg>",
            "A".repeat(60)
        ));
        let n2 = svg_uri(&format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
             <text x='1' y='12' font-size='10'>{}</text></svg>",
            "B".repeat(60)
        ));
        let outer_distinct = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='40'>\
             <image href='{n1}' width='40' height='20'/>\
             <image href='{n2}' x='45' width='40' height='20'/></svg>"
        );
        let parsed = parse_within(
            outer_distinct.as_bytes(),
            1_000_000,
            &limits,
            Resources::default(),
        )
        .expect("outer parses");
        assert!(
            parsed.warnings.iter().any(|w| matches!(
                w,
                SvgWarning::NestedSvgNotDrawn { reason } if reason.contains("max_svg_glyphs")
            )),
            "second distinct nested SVG must be refused with max_svg_glyphs, got {:?}",
            parsed.warnings
        );
        let tree = parsed.tree.expect("outer tree");
        assert_eq!(draw::count_tree_glyphs(tree.root()), 60);

        // 2) Single nested SVG of 60 glyphs reused via <use> (2x -> 120 > 100): cache hit refused.
        let outer_use_2x = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='40'>\
             <defs><image id='n' href='{n1}' width='40' height='20'/></defs>\
             <use href='#n'/><use href='#n' x='45'/></svg>"
        );
        let parsed_2x = parse_within(
            outer_use_2x.as_bytes(),
            1_000_000,
            &limits,
            Resources::default(),
        )
        .expect("outer parses");
        assert!(
            parsed_2x.warnings.iter().any(|w| matches!(
                w,
                SvgWarning::NestedSvgNotDrawn { reason } if reason.contains("max_svg_glyphs")
            )),
            "2x cached nested reuse must be refused with max_svg_glyphs, got {:?}",
            parsed_2x.warnings
        );
        assert_eq!(
            draw::count_tree_glyphs(parsed_2x.tree.expect("tree").root()),
            60
        );

        // 3) Single nested SVG of 40 glyphs reused 3x via <use> (40 + 40 <= 100, 3rd = 120 > 100).
        let n40 = svg_uri(&format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
             <text x='1' y='12' font-size='10'>{}</text></svg>",
            "C".repeat(40)
        ));
        let outer_use_3x = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='140' height='40'>\
             <defs><image id='n' href='{n40}' width='40' height='20'/></defs>\
             <use href='#n'/><use href='#n' x='45'/><use href='#n' x='90'/></svg>"
        );
        let parsed_3x = parse_within(
            outer_use_3x.as_bytes(),
            1_000_000,
            &limits,
            Resources::default(),
        )
        .expect("outer parses");
        assert!(
            parsed_3x.warnings.iter().any(|w| matches!(
                w,
                SvgWarning::NestedSvgNotDrawn { reason } if reason.contains("max_svg_glyphs")
            )),
            "3x cached nested reuse must be refused with max_svg_glyphs, got {:?}",
            parsed_3x.warnings
        );
        assert_eq!(
            draw::count_tree_glyphs(parsed_3x.tree.expect("tree").root()),
            80
        );

        // 4) Rollback-then-reuse: nested X embeds A (60 glyphs -> cached with kind: None since
        //    60 + 60 > 100) plus 60 own glyphs (120 > 100), so X fails and rolls back
        //    `nest.used.glyphs` to 0. Outer then references A directly (60 <= 100): A must be
        //    re-read and drawn, never silently dropped.
        let inner_a = svg_uri(&format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
             <text x='1' y='12' font-size='10'>{}</text></svg>",
            "D".repeat(60)
        ));
        let wrapper_x = svg_uri(&format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='60' height='40'>\
             <image href='{inner_a}' width='40' height='20'/>\
             <text x='1' y='32' font-size='10'>{}</text></svg>",
            "E".repeat(60)
        ));
        let outer_rollback = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='60'>\
             <image href='{wrapper_x}' width='60' height='40'/>\
             <image href='{inner_a}' x='65' width='40' height='20'/></svg>"
        );
        let parsed_rb = parse_within(
            outer_rollback.as_bytes(),
            1_000_000,
            &limits,
            Resources::default(),
        )
        .expect("outer rollback parses");
        let glyph_warnings = parsed_rb
            .warnings
            .iter()
            .filter(|w| {
                matches!(
                    w,
                    SvgWarning::NestedSvgNotDrawn { reason } if reason.contains("max_svg_glyphs")
                )
            })
            .count();
        assert_eq!(
            glyph_warnings, 1,
            "expected exactly 1 max_svg_glyphs warning (for X only), got {:?}",
            parsed_rb.warnings
        );
        assert_eq!(
            draw::count_tree_glyphs(parsed_rb.tree.expect("tree").root()),
            60,
            "outer reference to A after X's rollback must draw A (60 glyphs), never silently drop it"
        );
    }
}
