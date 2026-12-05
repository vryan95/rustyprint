//! Drawing a parsed SVG as display items: its shapes stay shapes and its text stays text,
//! so the picture prints sharply at any size and takes no pixels.
//!
//! What display items cannot express is refused, and the SVG is then drawn to pixels: a
//! gradient, a pattern, a mask, a filter, and a clip path made of several shapes.

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use resvg::usvg;
use rustyprint_css::ComputedValues;

use crate::display::{
    BlendMode, Color, DisplayItem, FillRule, Group, IDENTITY, LineCap, LineJoin, LineStyle, Matrix,
    Path, PathSegment, Point, Rect, Shading, ShadingKind, StrokeShape, SvgShading, drawable,
    multiply,
};
use crate::fonts::FontChoice;
use crate::images::Image;

use super::error::SvgWarning;
use super::fonts::{Fonts, SvgTextStyle};
use super::limits::SvgLimit;
use super::text::{
    DocumentTextMeta, RealTextOutcome, SpanFontKey, count_group_text_nodes, layout_real_text,
};

/// Outcome of decoding an embedded raster image inside a vector SVG.
pub(crate) enum DecodedImage {
    /// Decoded and within both `max_image_pixels` and `max_svg_pixels`.
    Ready(Arc<Image>),
    /// Unavailable or unreadable (already warned).
    Skipped,
    /// Exceeded `max_image_pixels` (the whole SVG must be refused).
    OverLimit(SvgWarning),
    /// Exceeded cumulative `max_svg_pixels` (the whole SVG must be refused).
    PixelsUsedUp,
}

/// What a drawing needs besides the SVG.
pub(crate) struct Context<'a> {
    /// The style of the SVG, whose fonts its text is drawn in.
    pub style: &'a SvgTextStyle,
    /// Effective styles of nested `<image href="data:image/svg+xml,...">` SVGs that declared
    /// local `@font-face` rules, keyed by their `usvg::Tree::fontdb()` `Arc` identity.
    pub nested_styles: &'a [(Arc<usvg::fontdb::Database>, SvgTextStyle)],
    /// Pre-conversion expanded `<text>` bidi and positioning metadata for this SVG.
    pub text_meta: &'a DocumentTextMeta,
    /// Pre-conversion `<text>` metadata for nested `<image href="data:image/svg+xml,...">` SVGs,
    /// keyed by their `usvg::Tree::fontdb()` `Arc` identity.
    pub nested_text_meta: &'a [(Arc<usvg::fontdb::Database>, DocumentTextMeta)],
    /// Shared document-wide font validator and subsetter trial cache.
    pub fonts: &'a Fonts,
    /// Decodes an image file the SVG holds and reserves its pixels against `max_svg_pixels`.
    pub decode: &'a dyn Fn(&[u8]) -> DecodedImage,
    /// How many more path segments and glyphs the document may draw. A drawing takes what
    /// it draws from it.
    pub shapes: &'a Cell<u64>,
    /// Remaining `max_svg_path_segments` budget for this SVG.
    pub remaining_segments: u64,
    /// Remaining `max_svg_glyphs` budget for this SVG.
    pub remaining_glyphs: u64,
    /// Whether `svg_vector_only` strict mode is enabled.
    pub vector_only: bool,
}

/// What an SVG has that display items cannot express.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unsupported {
    /// A filter on a group.
    Filter,
    /// A mask on a group.
    Mask,
    /// A clip path of several shapes, which one path cannot say where they overlap.
    ClipPathOfSeveralShapes,
    /// A clip path whose own shapes are clipped, masked or filtered.
    ClippedClipPath,
    /// A linear or radial gradient paint.
    Gradient,
    /// A pattern paint.
    Pattern,
}

impl Unsupported {
    pub(crate) fn describe(self) -> &'static str {
        match self {
            Self::Filter => "a filter",
            Self::Mask => "a mask",
            Self::ClipPathOfSeveralShapes => "a multi-shape clip path",
            Self::ClippedClipPath => "a clipped or filtered clip path",
            Self::Gradient => "a gradient",
            Self::Pattern => "a pattern",
        }
    }
}

/// Why an SVG is not drawn as display items.
pub(crate) enum Refused {
    /// It has what display items cannot express, and is drawn to pixels unless
    /// `svg_vector_only` is set.
    Unsupported(Unsupported),
    /// It has more shapes than the document has left, and is left blank.
    TooLarge,
    /// It exceeds a caller-configured SVG limit (`max_svg_path_segments` or `max_svg_glyphs`).
    LimitExceeded(SvgLimit),
    /// An embedded raster image exceeded `max_image_pixels`.
    ImageOverLimit(SvgWarning),
    /// Its embedded raster images exceed the document's `max_svg_pixels` allowance.
    PixelsUsedUp,
}

impl From<Unsupported> for Refused {
    fn from(feature: Unsupported) -> Self {
        Refused::Unsupported(feature)
    }
}

/// An SVG as display items.
pub(crate) struct Drawing {
    /// In the SVG's own CSS pixels from its top left corner.
    pub items: Vec<DisplayItem>,
    /// What was left out of it.
    pub warnings: Vec<SvgWarning>,
    /// Path segments emitted into `items`.
    pub path_segments: u64,
    /// Glyphs emitted into `items` (shaped text runs and outlined text glyphs).
    pub glyphs: u64,
}

fn initial_style() -> &'static SvgTextStyle {
    static INITIAL: OnceLock<SvgTextStyle> = OnceLock::new();
    INITIAL.get_or_init(|| SvgTextStyle::plain(Arc::new(ComputedValues::initial())))
}

fn empty_text_meta() -> &'static DocumentTextMeta {
    static EMPTY: OnceLock<DocumentTextMeta> = OnceLock::new();
    EMPTY.get_or_init(DocumentTextMeta::default)
}

/// The display items of `tree`.
pub(crate) fn items(tree: &usvg::Tree, context: &Context) -> Result<Drawing, Refused> {
    let mut painter = Painter {
        context,
        style: context.style,
        text_meta: context.text_meta,
        text_meta_cursor: 0,
        items: Vec::new(),
        left_out: false,
        warnings: Vec::new(),
        shapes: context.shapes.get(),
        segments_used: 0,
        glyphs_used: 0,
        fonts: HashMap::new(),
        in_text_outline: false,
    };
    painter.group(tree.root())?;
    context.shapes.set(painter.shapes);
    let mut warnings = painter.warnings;
    if painter.left_out {
        warnings.push(SvgWarning::CoordinateLeftOut);
    }
    Ok(Drawing {
        items: painter.items,
        warnings,
        path_segments: painter.segments_used,
        glyphs: painter.glyphs_used,
    })
}

/// Counts glyphs across all `<text>` nodes in `group`, for enforcing `max_svg_glyphs` on
/// trees drawn to pixels: those of its children, and those of every subtree that drawing it
/// draws besides: its clip paths, masks and the images of its filters, each with the clip
/// paths and masks applied to them in turn, and the patterns its shapes, those of its text
/// among them, are painted with, unless the shape is not drawn.
/// Markers are already among the children, where the SVG library puts them.
pub(crate) fn count_tree_glyphs(group: &usvg::Group) -> u64 {
    count_tree_glyphs_inner(group, true)
}

/// Counts visible glyphs owned directly by `group` without descending into nested
/// `usvg::ImageKind::SVG` children (which charge their own glyphs when converted or reused).
pub(crate) fn count_own_tree_glyphs(group: &usvg::Group) -> u64 {
    count_tree_glyphs_inner(group, false)
}

fn count_tree_glyphs_inner(group: &usvg::Group, include_nested_svg: bool) -> u64 {
    let mut count = effect_glyphs(group, include_nested_svg);
    for child in group.children() {
        let glyphs = match child {
            usvg::Node::Group(inner) => count_tree_glyphs_inner(inner, include_nested_svg),
            // A shape that is not drawn, as one with `visibility: hidden`, is passed over
            // with its paints, which the SVG renderer then never reads.
            usvg::Node::Path(path) if !path.is_visible() => 0,
            usvg::Node::Path(path) => {
                paint_glyphs(path.fill().map(usvg::Fill::paint), include_nested_svg).saturating_add(
                    paint_glyphs(path.stroke().map(usvg::Stroke::paint), include_nested_svg),
                )
            }
            usvg::Node::Image(image) => match image.kind() {
                usvg::ImageKind::SVG(tree) if include_nested_svg => {
                    count_tree_glyphs_inner(tree.root(), true)
                }
                usvg::ImageKind::SVG(_)
                | usvg::ImageKind::JPEG(_)
                | usvg::ImageKind::PNG(_)
                | usvg::ImageKind::GIF(_)
                | usvg::ImageKind::WEBP(_) => 0,
            },
            // The outlines of the text, which its paints, patterns among them, are drawn on.
            usvg::Node::Text(text) => count_text_glyphs(text).saturating_add(
                count_tree_glyphs_inner(text.flattened(), include_nested_svg),
            ),
        };
        count = count.saturating_add(glyphs);
    }
    count
}

/// The glyphs in the subtrees drawn for the effects on `group`: its clip path and the clip
/// paths that clip that in turn, its mask and the masks on that, and the images its
/// filters draw.
fn effect_glyphs(group: &usvg::Group, include_nested_svg: bool) -> u64 {
    let mut count = 0u64;
    let mut clip = group.clip_path();
    while let Some(path) = clip {
        count = count.saturating_add(count_tree_glyphs_inner(path.root(), include_nested_svg));
        clip = path.clip_path();
    }
    let mut mask = group.mask();
    while let Some(layer) = mask {
        count = count.saturating_add(count_tree_glyphs_inner(layer.root(), include_nested_svg));
        mask = layer.mask();
    }
    for filter in group.filters() {
        for primitive in filter.primitives() {
            if let usvg::filter::Kind::Image(image) = primitive.kind() {
                count =
                    count.saturating_add(count_tree_glyphs_inner(image.root(), include_nested_svg));
            }
        }
    }
    count
}

/// The glyphs in the pattern a shape is painted with, if it is.
fn paint_glyphs(paint: Option<&usvg::Paint>, include_nested_svg: bool) -> u64 {
    match paint {
        Some(usvg::Paint::Pattern(pattern)) => {
            count_tree_glyphs_inner(pattern.root(), include_nested_svg)
        }
        Some(
            usvg::Paint::Color(_) | usvg::Paint::LinearGradient(_) | usvg::Paint::RadialGradient(_),
        )
        | None => 0,
    }
}

/// Counts visible glyphs actually produced for a `usvg::Text` node whose runs are outlined
/// or rasterised.
///
/// Uses `text.layouted()` (the positioned glyphs actually produced by `usvg`'s shaper,
/// including GSUB expansions and ligatures), with flattened visible path count as a floor.
fn count_text_glyphs(text: &usvg::Text) -> u64 {
    let layouted: u64 = text
        .layouted()
        .iter()
        .filter(|span| span.visible)
        .map(|span| u64::try_from(span.positioned_glyphs.len()).unwrap_or(u64::MAX))
        .fold(0u64, u64::saturating_add);
    layouted.max(count_flattened_paths(text.flattened()))
}

fn count_flattened_paths(group: &usvg::Group) -> u64 {
    let mut count = 0u64;
    for child in group.children() {
        match child {
            usvg::Node::Group(inner) => {
                count = count.saturating_add(count_flattened_paths(inner));
            }
            usvg::Node::Path(path) if path.is_visible() => {
                count = count.saturating_add(1);
            }
            usvg::Node::Path(_) | usvg::Node::Image(_) | usvg::Node::Text(_) => {}
        }
    }
    count
}

struct Painter<'a> {
    context: &'a Context<'a>,
    /// Active style for the SVG currently being painted (swapped for nested `<image>` SVGs).
    style: &'a SvgTextStyle,
    /// Active `<text>` metadata for the SVG currently being painted.
    text_meta: &'a DocumentTextMeta,
    /// Cursor into `text_meta.entries` for pre-order matching of `usvg::Node::Text`.
    text_meta_cursor: usize,
    items: Vec<DisplayItem>,
    /// Whether something was left out for a number that cannot be drawn.
    left_out: bool,
    /// Warnings collected while building display items (e.g. strict-mode embedded raster skip).
    warnings: Vec<SvgWarning>,
    /// How many more path segments and glyphs may be drawn.
    shapes: u64,
    /// Path segments emitted so far for this SVG.
    segments_used: u64,
    /// Glyphs emitted so far for this SVG.
    glyphs_used: u64,
    /// The engine's choice for each `(usvg::Font, font_size, optical_sizing)` the text asks for.
    fonts: HashMap<SpanFontKey, FontChoice>,
    /// Whether the painter is currently emitting flattened glyph outlines for a `<text>` node
    /// (where gradient paints still fall back to pixels).
    in_text_outline: bool,
}

impl Painter<'_> {
    /// Adds what paints, unless one of its numbers is not a number or has overflowed:
    /// that is left out, since no file can hold it.
    fn paint(&mut self, item: DisplayItem) {
        if item.is_drawable() {
            self.items.push(item);
        } else {
            self.left_out = true;
        }
    }

    fn warn(&mut self, warning: SvgWarning) {
        if !self.warnings.contains(&warning) {
            self.warnings.push(warning);
        }
    }

    /// Takes `count` path segments or glyphs from what the document has left.
    fn take(&mut self, count: usize) -> Result<(), Refused> {
        self.shapes = self
            .shapes
            .checked_sub(count as u64)
            .ok_or(Refused::TooLarge)?;
        Ok(())
    }

    /// Charges `count` emitted path segments against `remaining_segments` and `shapes`.
    fn take_segments(&mut self, count: usize) -> Result<(), Refused> {
        let count_u64 = u64::try_from(count).unwrap_or(u64::MAX);
        let next = self.segments_used.saturating_add(count_u64);
        if next > self.context.remaining_segments {
            return Err(Refused::LimitExceeded(SvgLimit::PathSegments));
        }
        self.take(count)?;
        self.segments_used = next;
        Ok(())
    }

    /// Charges `count` glyphs against `remaining_glyphs`.
    fn take_glyphs(&mut self, count: u64) -> Result<(), Refused> {
        let next = self.glyphs_used.saturating_add(count);
        if next > self.context.remaining_glyphs {
            return Err(Refused::LimitExceeded(SvgLimit::Glyphs));
        }
        self.glyphs_used = next;
        Ok(())
    }

    fn skip_group_text_nodes(&mut self, group: &usvg::Group) {
        self.text_meta_cursor = self
            .text_meta_cursor
            .saturating_add(count_group_text_nodes(group));
    }

    fn group(&mut self, group: &usvg::Group) -> Result<(), Refused> {
        rustyprint_dom::budget::check_deadline();
        let opacity = group.opacity().get();
        // What is wholly transparent paints nothing, and its text is not text of the page.
        // Advance the text-node index past any text inside any skipped subtree so later
        // nodes stay aligned with `DocumentTextMeta::bound`.
        if opacity == 0.0 {
            self.skip_group_text_nodes(group);
            return Ok(());
        }
        if !group.filters().is_empty() {
            return Err(Unsupported::Filter.into());
        }
        if group.mask().is_some() {
            return Err(Unsupported::Mask.into());
        }
        let start = self.items.len();
        let mut pushed = 0;
        let transform = matrix(group.transform());
        if !drawable(&transform) {
            self.left_out = true;
            self.skip_group_text_nodes(group);
            return Ok(());
        }
        if transform != IDENTITY {
            self.items.push(DisplayItem::PushTransform(transform));
            pushed += 1;
        }
        if let Some(clip) = group.clip_path() {
            let mut clips = Vec::new();
            let mut glyphs = 0;
            let found = clip_paths(clip, &mut clips, &mut glyphs)?;
            // Text in a clip path is laid out and outlined as other text is.
            self.take_glyphs(glyphs)?;
            if !found {
                // Clipped to nothing.
                self.items.truncate(start);
                self.skip_group_text_nodes(group);
                return Ok(());
            }
            if clips.iter().any(|(path, _)| !path.is_drawable()) {
                self.left_out = true;
                self.items.truncate(start);
                self.skip_group_text_nodes(group);
                return Ok(());
            }
            for (path, rule) in clips {
                self.take_segments(path.segments.len())?;
                self.items.push(DisplayItem::PushClipPath { path, rule });
                pushed += 1;
            }
        }
        let blend = blend_mode(group.blend_mode());
        match group.children() {
            // The opacity of a lone shape with one paint is that paint's.
            [usvg::Node::Path(path)]
                if blend == BlendMode::Normal
                    && path.fill().is_some() != path.stroke().is_some() =>
            {
                self.path(path, opacity)?;
            }
            children => {
                let grouped = opacity < 1.0 || blend != BlendMode::Normal || group.isolate();
                if grouped {
                    self.items.push(DisplayItem::PushGroup(Group {
                        opacity,
                        blend,
                        isolated: true,
                        mask: None,
                        svg_scoped_bbox: true,
                    }));
                }
                for child in children {
                    match child {
                        usvg::Node::Group(group) => self.group(group)?,
                        usvg::Node::Path(path) => self.path(path, 1.0)?,
                        usvg::Node::Image(image) => self.image(image)?,
                        usvg::Node::Text(text) => self.text(text)?,
                    }
                }
                if grouped {
                    self.items.push(DisplayItem::PopGroup);
                }
            }
        }
        for _ in 0..pushed {
            self.items.push(DisplayItem::PopClip);
        }
        Ok(())
    }

    /// A shape, its paints made more transparent by `opacity`.
    fn path(&mut self, path: &usvg::Path, opacity: f32) -> Result<(), Refused> {
        if !path.is_visible() {
            return Ok(());
        }
        // A shape that is filled and stroked is written twice, from one outline.
        let paints = usize::from(path.fill().is_some()) + usize::from(path.stroke().is_some());
        self.take_segments(path.data().len() * paints)?;
        let outline = outline(path.data());
        // A paint that is wholly transparent paints nothing.
        let fill = match path.fill() {
            // A single straight line, as of a `<line>`, has no inside to fill.
            Some(_) if !encloses(&outline) => None,
            Some(fill) => {
                match self.resolve_fill_paint(fill.paint(), fill.opacity().get() * opacity)? {
                    FillPaint::Solid(color) => Some(PaintedFill::Solid(DisplayItem::Path {
                        path: outline.clone(),
                        color,
                        rule: fill_rule(fill.rule()),
                    })),
                    FillPaint::Gradient(shading) => {
                        outline.bounds().map(|bounds| PaintedFill::Gradient {
                            path: outline.clone(),
                            rule: fill_rule(fill.rule()),
                            bounds,
                            shading,
                        })
                    }
                    FillPaint::Skip => None,
                }
            }
            None => None,
        };
        let stroke = match path.stroke() {
            Some(stroke) => {
                let color = color(stroke.paint(), stroke.opacity().get() * opacity)?;
                (!color.is_transparent()).then(|| DisplayItem::StrokePath {
                    path: outline,
                    width: stroke.width().get(),
                    color,
                    style: LineStyle::Solid,
                    shape: Some(Arc::new(StrokeShape {
                        cap: match stroke.linecap() {
                            usvg::LineCap::Butt => LineCap::Butt,
                            usvg::LineCap::Round => LineCap::Round,
                            usvg::LineCap::Square => LineCap::Square,
                        },
                        join: match stroke.linejoin() {
                            // A miter past its limit is beveled, which is the nearest there
                            // is to clipping it.
                            usvg::LineJoin::Miter | usvg::LineJoin::MiterClip => LineJoin::Miter,
                            usvg::LineJoin::Round => LineJoin::Round,
                            usvg::LineJoin::Bevel => LineJoin::Bevel,
                        },
                        miter_limit: stroke.miterlimit().get(),
                        dashes: stroke.dasharray().map(<[f32]>::to_vec).unwrap_or_default(),
                        dash_offset: stroke.dashoffset(),
                    })),
                })
            }
            None => None,
        };
        match path.paint_order() {
            usvg::PaintOrder::FillAndStroke => {
                if let Some(fill) = fill {
                    self.paint_fill(fill);
                }
                if let Some(stroke) = stroke {
                    self.paint(stroke);
                }
            }
            usvg::PaintOrder::StrokeAndFill => {
                if let Some(stroke) = stroke {
                    self.paint(stroke);
                }
                if let Some(fill) = fill {
                    self.paint_fill(fill);
                }
            }
        }
        Ok(())
    }

    fn paint_fill(&mut self, fill: PaintedFill) {
        match fill {
            PaintedFill::Solid(item) => self.paint(item),
            PaintedFill::Gradient {
                path,
                rule,
                bounds,
                shading,
            } => {
                let gradient = DisplayItem::Gradient {
                    rect: bounds,
                    shading,
                };
                if path.is_drawable() && gradient.is_drawable() {
                    self.items.push(DisplayItem::PushClipPath { path, rule });
                    self.items.push(gradient);
                    self.items.push(DisplayItem::PopClip);
                } else {
                    self.left_out = true;
                }
            }
        }
    }

    /// Resolves a shape's fill paint into a solid color, a native opaque gradient shading,
    /// or `Skip` (transparent or degenerate-unpainted). Refuses unsupported paints before
    /// anything is emitted so the whole SVG falls back cleanly.
    fn resolve_fill_paint(
        &mut self,
        paint: &usvg::Paint,
        opacity: f32,
    ) -> Result<FillPaint, Unsupported> {
        match paint {
            usvg::Paint::Color(c) => {
                let color = Color::rgba(c.red, c.green, c.blue, alpha(opacity));
                if color.is_transparent() {
                    Ok(FillPaint::Skip)
                } else {
                    Ok(FillPaint::Solid(color))
                }
            }
            usvg::Paint::LinearGradient(lg) => {
                if self.in_text_outline {
                    return Err(Unsupported::Gradient);
                }
                check_supported_gradient(lg)?;
                let fill_alpha = alpha(opacity);
                if fill_alpha == 0 {
                    return Ok(FillPaint::Skip);
                }
                let stops = lg.stops();
                let Some(first) = stops.first() else {
                    self.warn(SvgWarning::UnreadableValue);
                    return Ok(FillPaint::Skip);
                };
                if stops.len() == 1 {
                    let c = first.color();
                    return Ok(FillPaint::Solid(Color::rgba(
                        c.red, c.green, c.blue, fill_alpha,
                    )));
                }
                let transform = matrix(lg.transform());
                let len = (lg.x2() - lg.x1()).hypot(lg.y2() - lg.y1());
                if !transform.iter().all(|v| v.is_finite()) || !len.is_finite() {
                    self.warn(SvgWarning::UnreadableValue);
                    return Ok(FillPaint::Skip);
                }
                if !drawable(&transform) {
                    return Err(Unsupported::Gradient);
                }
                if lg.transform().invert().is_none() {
                    self.warn(SvgWarning::UnreadableValue);
                    return Ok(FillPaint::Skip);
                }
                if len <= GRADIENT_DEGENERATE_THRESHOLD {
                    let Some(last) = stops.last() else {
                        return Ok(FillPaint::Skip);
                    };
                    let c = last.color();
                    return Ok(FillPaint::Solid(Color::rgba(
                        c.red, c.green, c.blue, fill_alpha,
                    )));
                }
                native_shading(Shading {
                    kind: ShadingKind::Axial {
                        start: Point::new(lg.x1(), lg.y1()),
                        end: Point::new(lg.x2(), lg.y2()),
                    },
                    stops: bracket_stops(stops),
                    svg: Some(SvgShading {
                        transform,
                        focal: None,
                        alpha: fill_alpha,
                    }),
                })
            }
            usvg::Paint::RadialGradient(rg) => {
                if self.in_text_outline {
                    return Err(Unsupported::Gradient);
                }
                check_supported_gradient(rg)?;
                let fill_alpha = alpha(opacity);
                if fill_alpha == 0 {
                    return Ok(FillPaint::Skip);
                }
                let stops = rg.stops();
                let Some(first) = stops.first() else {
                    self.warn(SvgWarning::UnreadableValue);
                    return Ok(FillPaint::Skip);
                };
                if stops.len() == 1 {
                    let c = first.color();
                    return Ok(FillPaint::Solid(Color::rgba(
                        c.red, c.green, c.blue, fill_alpha,
                    )));
                }
                let transform = matrix(rg.transform());
                let center = Point::new(rg.cx(), rg.cy());
                let focal = Point::new(rg.fx(), rg.fy());
                let r0 = rg.fr().get();
                let r1 = rg.r().get();
                let dist = (center.x - focal.x).hypot(center.y - focal.y);
                if !transform.iter().all(|v| v.is_finite())
                    || !dist.is_finite()
                    || !r0.is_finite()
                    || !r1.is_finite()
                {
                    self.warn(SvgWarning::UnreadableValue);
                    return Ok(FillPaint::Skip);
                }
                if !drawable(&transform) {
                    return Err(Unsupported::Gradient);
                }
                if rg.transform().invert().is_none() {
                    self.warn(SvgWarning::UnreadableValue);
                    return Ok(FillPaint::Skip);
                }
                if dist <= GRADIENT_DEGENERATE_THRESHOLD
                    && (r0 - r1).abs() <= GRADIENT_DEGENERATE_THRESHOLD
                {
                    if r1 > GRADIENT_DEGENERATE_THRESHOLD
                        && let Some(last) = stops.last()
                    {
                        let first_c =
                            Color::rgb(first.color().red, first.color().green, first.color().blue);
                        let last_c =
                            Color::rgb(last.color().red, last.color().green, last.color().blue);
                        return native_shading(Shading {
                            kind: ShadingKind::Radial {
                                center,
                                r0: 0.0,
                                r1,
                                scale_y: 1.0,
                            },
                            stops: vec![(0.0, first_c), (1.0 - 1.0e-5, first_c), (1.0, last_c)],
                            svg: Some(SvgShading {
                                transform,
                                focal: None,
                                alpha: fill_alpha,
                            }),
                        });
                    }
                    return Ok(FillPaint::Skip);
                }
                native_shading(Shading {
                    kind: ShadingKind::Radial {
                        center,
                        r0,
                        r1,
                        scale_y: 1.0,
                    },
                    stops: bracket_stops(stops),
                    svg: Some(SvgShading {
                        transform,
                        focal: Some(focal),
                        alpha: fill_alpha,
                    }),
                })
            }
            usvg::Paint::Pattern(_) => Err(Unsupported::Pattern),
        }
    }

    /// An image the SVG holds, in a box of its own size from its top left corner.
    fn image(&mut self, image: &usvg::Image) -> Result<(), Refused> {
        if !image.is_visible() {
            return Ok(());
        }
        let rect = Rect::new(0.0, 0.0, image.size().width(), image.size().height());
        match image.kind() {
            usvg::ImageKind::JPEG(bytes)
            | usvg::ImageKind::PNG(bytes)
            | usvg::ImageKind::GIF(bytes)
            | usvg::ImageKind::WEBP(bytes) => {
                if self.context.vector_only {
                    self.warn(SvgWarning::VectorOnlyFallback {
                        feature: "an embedded raster image",
                    });
                    return Ok(());
                }
                let decoded = match (self.context.decode)(bytes) {
                    DecodedImage::Ready(image) => Some(image),
                    DecodedImage::Skipped => None,
                    DecodedImage::OverLimit(warning) => {
                        return Err(Refused::ImageOverLimit(warning));
                    }
                    DecodedImage::PixelsUsedUp => return Err(Refused::PixelsUsedUp),
                };
                if let Some(decoded) = decoded {
                    // The file's own orientation, as `image-orientation: from-image`
                    // shows an image of the page. One turned a quarter is as tall as its
                    // pixels are wide, and keeps that shape in the box of its pixels.
                    let orientation = decoded.orientation;
                    let rect = if Image::turned(orientation) {
                        let scale = (rect.width / rect.height).min(rect.height / rect.width);
                        let (width, height) = (rect.height * scale, rect.width * scale);
                        Rect::new(
                            (rect.width - width) / 2.0,
                            (rect.height - height) / 2.0,
                            width,
                            height,
                        )
                    } else {
                        rect
                    };
                    self.take(1)?;
                    self.paint(DisplayItem::Image {
                        image: decoded,
                        rect,
                        smooth: match image.rendering_mode() {
                            usvg::ImageRendering::OptimizeQuality
                            | usvg::ImageRendering::Smooth
                            | usvg::ImageRendering::HighQuality => true,
                            usvg::ImageRendering::OptimizeSpeed
                            | usvg::ImageRendering::CrispEdges
                            | usvg::ImageRendering::Pixelated => false,
                        },
                        orientation,
                        alpha: 255,
                    });
                }
            }
            usvg::ImageKind::SVG(tree) => {
                if !drawable(&[rect.width, rect.height]) {
                    self.left_out = true;
                    return Ok(());
                }
                let nested_style = match self
                    .context
                    .nested_styles
                    .iter()
                    .find(|(db, _)| Arc::ptr_eq(db, tree.fontdb()))
                {
                    Some((_, style)) => style,
                    None => initial_style(),
                };
                let nested_meta = match self
                    .context
                    .nested_text_meta
                    .iter()
                    .find(|(db, _)| Arc::ptr_eq(db, tree.fontdb()))
                {
                    Some((_, meta)) => meta,
                    None => empty_text_meta(),
                };
                let outer_style = std::mem::replace(&mut self.style, nested_style);
                let outer_meta = std::mem::replace(&mut self.text_meta, nested_meta);
                let outer_cursor = std::mem::replace(&mut self.text_meta_cursor, 0);
                let outer_fonts = std::mem::take(&mut self.fonts);
                self.items.push(DisplayItem::PushClip(rect));
                let result = self.group(tree.root());
                self.style = outer_style;
                self.text_meta = outer_meta;
                self.text_meta_cursor = outer_cursor;
                self.fonts = outer_fonts;
                result?;
                self.items.push(DisplayItem::PopClip);
            }
        }
        Ok(())
    }

    /// Text, as real PDF text runs for the Section 5.4 MUST profile (metered against
    /// `max_svg_glyphs` as glyphs are shaped), or else as the outlines of its glyphs.
    fn text(&mut self, text: &usvg::Text) -> Result<(), Refused> {
        let mut pending_warnings: Vec<SvgWarning> = Vec::new();
        let remaining_glyphs = self.context.remaining_glyphs;
        let mut glyphs_used = self.glyphs_used;
        let mut shapes = self.shapes;
        let mut charge = |count: usize| -> Result<(), Refused> {
            let count_u64 = u64::try_from(count).unwrap_or(u64::MAX);
            let next = glyphs_used.saturating_add(count_u64);
            if next > remaining_glyphs {
                return Err(Refused::LimitExceeded(SvgLimit::Glyphs));
            }
            shapes = shapes.checked_sub(count_u64).ok_or(Refused::TooLarge)?;
            glyphs_used = next;
            Ok(())
        };
        let mut warn = |warning: SvgWarning| {
            if !pending_warnings.contains(&warning) {
                pending_warnings.push(warning);
            }
        };
        let outcome = layout_real_text(
            text,
            self.text_meta,
            &mut self.text_meta_cursor,
            self.style,
            self.context.fonts,
            &mut self.fonts,
            &mut warn,
            &mut charge,
        )?;
        self.glyphs_used = glyphs_used;
        self.shapes = shapes;
        for warning in pending_warnings {
            self.warn(warning);
        }
        match outcome {
            RealTextOutcome::Runs(runs) => {
                for run in runs {
                    self.paint(DisplayItem::Text(run));
                }
                Ok(())
            }
            RealTextOutcome::Outline { anchor_shift_x } => {
                let glyphs = count_text_glyphs(text);
                self.take_glyphs(glyphs)?;
                let was_text_outline = std::mem::replace(&mut self.in_text_outline, true);
                let result = if anchor_shift_x != 0.0 {
                    self.items.push(DisplayItem::PushTransform([
                        1.0,
                        0.0,
                        0.0,
                        1.0,
                        anchor_shift_x,
                        0.0,
                    ]));
                    let result = self.group(text.flattened());
                    self.items.push(DisplayItem::PopClip);
                    result
                } else {
                    self.group(text.flattened())
                };
                self.in_text_outline = was_text_outline;
                result
            }
            RealTextOutcome::ShapingTruncated => Err(Refused::LimitExceeded(SvgLimit::Glyphs)),
        }
    }
}

/// The shapes a clip path clips to, each to be applied in turn, in the coordinates of the
/// clipped group, with the glyphs of its text added to `glyphs`. `false` if it has no shape,
/// and so clips everything away.
fn clip_paths(
    clip: &usvg::ClipPath,
    out: &mut Vec<(Path, FillRule)>,
    glyphs: &mut u64,
) -> Result<bool, Unsupported> {
    if let Some(outer) = clip.clip_path()
        && !clip_paths(outer, out, glyphs)?
    {
        return Ok(false);
    }
    let mut shapes = Vec::new();
    clip_shapes(clip.root(), matrix(clip.transform()), &mut shapes, glyphs)?;
    // Several shapes clip to all of them together, which one path cannot say where they
    // overlap.
    if shapes.len() > 1 {
        return Err(Unsupported::ClipPathOfSeveralShapes);
    }
    let found = !shapes.is_empty();
    out.extend(shapes);
    Ok(found)
}

/// The shapes of a clip path's `group`, moved by `transform`, with the glyphs of its text
/// added to `glyphs`.
fn clip_shapes(
    group: &usvg::Group,
    transform: Matrix,
    out: &mut Vec<(Path, FillRule)>,
    glyphs: &mut u64,
) -> Result<(), Unsupported> {
    if group.clip_path().is_some() || group.mask().is_some() || !group.filters().is_empty() {
        return Err(Unsupported::ClippedClipPath);
    }
    let transform = multiply(transform, matrix(group.transform()));
    for child in group.children() {
        match child {
            usvg::Node::Path(path) if path.is_visible() => {
                let rule = path
                    .fill()
                    .map_or(usvg::FillRule::NonZero, usvg::Fill::rule);
                out.push((outline(path.data()).transformed(transform), fill_rule(rule)));
            }
            usvg::Node::Group(group) => clip_shapes(group, transform, out, glyphs)?,
            usvg::Node::Text(text) => {
                *glyphs = glyphs.saturating_add(count_text_glyphs(text));
                clip_shapes(text.flattened(), transform, out, glyphs)?;
            }
            usvg::Node::Path(_) | usvg::Node::Image(_) => {}
        }
    }
    Ok(())
}

/// Distance threshold below which linear gradient endpoints or concentric radial circles
/// are treated as degenerate, matching `tiny-skia`'s `DEGENERATE_THRESHOLD` (`1 / 2^15`).
const GRADIENT_DEGENERATE_THRESHOLD: f32 = 1.0 / 32_768.0;

enum FillPaint {
    Solid(Color),
    Gradient(Arc<Shading>),
    Skip,
}

enum PaintedFill {
    Solid(DisplayItem),
    Gradient {
        path: Path,
        rule: FillRule,
        bounds: Rect,
        shading: Arc<Shading>,
    },
}

/// Checks whether a resolved `usvg` gradient can be emitted as a native PDF shading:
/// `pad` spread and every stop fully opaque.
fn check_supported_gradient(gradient: &usvg::BaseGradient) -> Result<(), Unsupported> {
    match gradient.spread_method() {
        usvg::SpreadMethod::Pad => {}
        usvg::SpreadMethod::Reflect | usvg::SpreadMethod::Repeat => {
            return Err(Unsupported::Gradient);
        }
    }
    if !gradient.stops().iter().all(|s| s.opacity().get() == 1.0) {
        return Err(Unsupported::Gradient);
    }
    Ok(())
}

/// Accepts `shading` for the native vector route only when all of its coordinates and
/// transform entries are within the PDF's drawable range; otherwise routes the SVG to pixels
/// so no shape is left unpainted.
fn native_shading(shading: Shading) -> Result<FillPaint, Unsupported> {
    if !shading.is_drawable() {
        return Err(Unsupported::Gradient);
    }
    Ok(FillPaint::Gradient(Arc::new(shading)))
}

/// Converts resolved opaque `usvg` gradient stops to `[0.0, 1.0]`-bracketed `(offset, Color)`
/// pairs so PDF's `[0, 1]` stitching domain holds the outer colors constant when the first
/// stop is after `0` or the last stop is before `1`.
fn bracket_stops(stops: &[usvg::Stop]) -> Vec<(f32, Color)> {
    let mut out = Vec::with_capacity(stops.len() + 2);
    if let Some(first) = stops.first()
        && first.offset().get() > 0.0
    {
        let c = first.color();
        out.push((0.0, Color::rgb(c.red, c.green, c.blue)));
    }
    for stop in stops {
        let c = stop.color();
        out.push((stop.offset().get(), Color::rgb(c.red, c.green, c.blue)));
    }
    if let Some(last) = stops.last()
        && last.offset().get() < 1.0
    {
        let c = last.color();
        out.push((1.0, Color::rgb(c.red, c.green, c.blue)));
    }
    out
}

/// A solid paint with `opacity`. Any other paint is refused.
fn color(paint: &usvg::Paint, opacity: f32) -> Result<Color, Unsupported> {
    match paint {
        usvg::Paint::Color(c) => Ok(Color::rgba(c.red, c.green, c.blue, alpha(opacity))),
        usvg::Paint::LinearGradient(_) | usvg::Paint::RadialGradient(_) => {
            Err(Unsupported::Gradient)
        }
        usvg::Paint::Pattern(_) => Err(Unsupported::Pattern),
    }
}

fn alpha(opacity: f32) -> u8 {
    (opacity.clamp(0.0, 1.0) * 255.0).round() as u8
}

fn fill_rule(rule: usvg::FillRule) -> FillRule {
    match rule {
        usvg::FillRule::NonZero => FillRule::NonZero,
        usvg::FillRule::EvenOdd => FillRule::EvenOdd,
    }
}

fn matrix(transform: usvg::Transform) -> Matrix {
    [
        transform.sx,
        transform.ky,
        transform.kx,
        transform.sy,
        transform.tx,
        transform.ty,
    ]
}

/// Whether a shape has an inside to fill: a curve, or a contour of two lines or more. A
/// curve and the line that closes it enclose an area, as in `M0 0 Q50 50 100 0`.
fn encloses(outline: &Path) -> bool {
    let mut lines = 0;
    outline.segments.iter().any(|segment| match segment {
        PathSegment::MoveTo(_) => {
            lines = 0;
            false
        }
        PathSegment::LineTo(_) => {
            lines += 1;
            lines >= 2
        }
        PathSegment::CubicTo(..) => true,
        PathSegment::Close => false,
    })
}

/// The contours of a shape. A quadratic curve is the cubic curve of the same shape.
fn outline(path: &usvg::tiny_skia_path::Path) -> Path {
    use usvg::tiny_skia_path::PathSegment as Segment;
    let point = |p: usvg::tiny_skia_path::Point| Point::new(p.x, p.y);
    let mut pen = Point::default();
    let mut start = pen;
    let mut segments = Vec::with_capacity(path.len());
    for (index, segment) in path.segments().enumerate() {
        // A path may be most of a large file.
        if index % 4096 == 4095 {
            rustyprint_dom::budget::check_deadline();
        }
        segments.push(match segment {
            Segment::MoveTo(p) => {
                pen = point(p);
                start = pen;
                PathSegment::MoveTo(pen)
            }
            Segment::LineTo(p) => {
                pen = point(p);
                PathSegment::LineTo(pen)
            }
            Segment::QuadTo(control, p) => {
                let (control, end) = (point(control), point(p));
                let toward = |from: Point| {
                    Point::new(
                        from.x + (control.x - from.x) * 2.0 / 3.0,
                        from.y + (control.y - from.y) * 2.0 / 3.0,
                    )
                };
                let curve = PathSegment::CubicTo(toward(pen), toward(end), end);
                pen = end;
                curve
            }
            Segment::CubicTo(a, b, p) => {
                pen = point(p);
                PathSegment::CubicTo(point(a), point(b), pen)
            }
            Segment::Close => {
                pen = start;
                PathSegment::Close
            }
        });
    }
    Path {
        segments: segments.into(),
    }
}

fn blend_mode(mode: usvg::BlendMode) -> BlendMode {
    match mode {
        usvg::BlendMode::Normal => BlendMode::Normal,
        usvg::BlendMode::Multiply => BlendMode::Multiply,
        usvg::BlendMode::Screen => BlendMode::Screen,
        usvg::BlendMode::Overlay => BlendMode::Overlay,
        usvg::BlendMode::Darken => BlendMode::Darken,
        usvg::BlendMode::Lighten => BlendMode::Lighten,
        usvg::BlendMode::ColorDodge => BlendMode::ColorDodge,
        usvg::BlendMode::ColorBurn => BlendMode::ColorBurn,
        usvg::BlendMode::HardLight => BlendMode::HardLight,
        usvg::BlendMode::SoftLight => BlendMode::SoftLight,
        usvg::BlendMode::Difference => BlendMode::Difference,
        usvg::BlendMode::Exclusion => BlendMode::Exclusion,
        usvg::BlendMode::Hue => BlendMode::Hue,
        usvg::BlendMode::Saturation => BlendMode::Saturation,
        usvg::BlendMode::Color => BlendMode::Color,
        usvg::BlendMode::Luminosity => BlendMode::Luminosity,
        usvg::BlendMode::PlusLighter => BlendMode::PlusLighter,
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;
    use crate::svg::{Resources, parse};

    fn inject_sfnt_table(base: &[u8], new_tag: [u8; 4], payload: Vec<u8>) -> Vec<u8> {
        let num_tables = u16::from_be_bytes([base[4], base[5]]) as usize;
        let mut tables: Vec<([u8; 4], Vec<u8>)> = Vec::with_capacity(num_tables + 1);
        for i in 0..num_tables {
            let rec = 12 + i * 16;
            let tag = [base[rec], base[rec + 1], base[rec + 2], base[rec + 3]];
            if tag == new_tag {
                continue;
            }
            let offset =
                u32::from_be_bytes([base[rec + 8], base[rec + 9], base[rec + 10], base[rec + 11]])
                    as usize;
            let length = u32::from_be_bytes([
                base[rec + 12],
                base[rec + 13],
                base[rec + 14],
                base[rec + 15],
            ]) as usize;
            let mut data = base[offset..offset + length].to_vec();
            if &tag == b"head" && data.len() >= 12 {
                data[8..12].copy_from_slice(&[0, 0, 0, 0]);
            }
            tables.push((tag, data));
        }
        tables.push((new_tag, payload));
        tables.sort_by_key(|(tag, _)| *tag);

        let count = tables.len() as u16;
        let entry_selector = count.ilog2() as u16;
        let search_range = 16u16 << entry_selector;
        let range_shift = count * 16 - search_range;
        let checksum = |bytes: &[u8]| -> u32 {
            let mut sum = 0u32;
            for chunk in bytes.chunks(4) {
                let mut b = [0u8; 4];
                b[..chunk.len()].copy_from_slice(chunk);
                sum = sum.wrapping_add(u32::from_be_bytes(b));
            }
            sum
        };

        let dir_size = 12 + tables.len() * 16;
        let mut out = Vec::new();
        out.extend_from_slice(&base[0..4]);
        out.extend_from_slice(&count.to_be_bytes());
        out.extend_from_slice(&search_range.to_be_bytes());
        out.extend_from_slice(&entry_selector.to_be_bytes());
        out.extend_from_slice(&range_shift.to_be_bytes());
        let mut offset = dir_size;
        let mut head_off = None;
        for (tag, data) in &tables {
            if tag == b"head" {
                head_off = Some(offset);
            }
            out.extend_from_slice(tag);
            out.extend_from_slice(&checksum(data).to_be_bytes());
            out.extend_from_slice(&(offset as u32).to_be_bytes());
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            offset += (data.len() + 3) & !3;
        }
        for (_, data) in &tables {
            out.extend_from_slice(data);
            while !out.len().is_multiple_of(4) {
                out.push(0);
            }
        }
        if let Some(ho) = head_off {
            let adj = 0xB1B0_AFBAu32.wrapping_sub(checksum(&out));
            out[ho + 8..ho + 12].copy_from_slice(&adj.to_be_bytes());
        }
        out
    }

    fn build_opsz24_16x_var_ttf() -> Vec<u8> {
        let var_ttf = include_bytes!("../../../../tests/fixtures/css-at-rules/assets/var.ttf");
        let lookups = 4usize; // 2^4 = 16x on 'A' (gid 2)
        let make_mult = || {
            let cov = [0u8, 1, 0, 1, 0, 2]; // Format 1, 1 glyph: gid 2
            let seq = [0u8, 2, 0, 2, 0, 2]; // 2 glyphs: [2, 2]
            let mut sub = Vec::new();
            sub.extend_from_slice(&1u16.to_be_bytes());
            sub.extend_from_slice(&8u16.to_be_bytes());
            sub.extend_from_slice(&1u16.to_be_bytes());
            sub.extend_from_slice(&14u16.to_be_bytes());
            sub.extend_from_slice(&cov);
            sub.extend_from_slice(&seq);
            let mut lk = Vec::new();
            lk.extend_from_slice(&2u16.to_be_bytes()); // MultipleSubst
            lk.extend_from_slice(&0u16.to_be_bytes());
            lk.extend_from_slice(&1u16.to_be_bytes());
            lk.extend_from_slice(&8u16.to_be_bytes());
            lk.extend_from_slice(&sub);
            lk
        };
        let lookup_bytes: Vec<Vec<u8>> = (0..lookups).map(|_| make_mult()).collect();

        let mut script_list = Vec::new();
        script_list.extend_from_slice(&1u16.to_be_bytes());
        script_list.extend_from_slice(b"DFLT");
        for v in [8u16, 4, 0, 0, 0xFFFF, 1, 0] {
            script_list.extend_from_slice(&v.to_be_bytes());
        }

        let mut feat_list = Vec::new();
        feat_list.extend_from_slice(&1u16.to_be_bytes());
        feat_list.extend_from_slice(b"calt");
        for v in [8u16, 0, 0] {
            feat_list.extend_from_slice(&v.to_be_bytes());
        }

        let mut lookup_list = Vec::new();
        lookup_list.extend_from_slice(&(lookups as u16).to_be_bytes());
        let mut cur = 2 + 2 * lookups;
        for lk in &lookup_bytes {
            lookup_list.extend_from_slice(&(cur as u16).to_be_bytes());
            cur += lk.len();
        }
        for lk in &lookup_bytes {
            lookup_list.extend_from_slice(lk);
        }

        // Axis 2 (`opsz`) normalized in [0.2, 0.35]: matches opsz=24, not default 16.
        let f2dot14 = |v: f32| -> i16 { (v * 16384.0).round().clamp(-16384.0, 16384.0) as i16 };
        let mut cond = Vec::new();
        cond.extend_from_slice(&1u16.to_be_bytes());
        cond.extend_from_slice(&2u16.to_be_bytes());
        cond.extend_from_slice(&f2dot14(0.2).to_be_bytes());
        cond.extend_from_slice(&f2dot14(0.35).to_be_bytes());

        let mut cond_set = Vec::new();
        cond_set.extend_from_slice(&1u16.to_be_bytes());
        cond_set.extend_from_slice(&6u32.to_be_bytes());
        cond_set.extend_from_slice(&cond);

        let mut alt_feat = Vec::new();
        alt_feat.extend_from_slice(&0u16.to_be_bytes());
        alt_feat.extend_from_slice(&(lookups as u16).to_be_bytes());
        for i in 0..lookups {
            alt_feat.extend_from_slice(&(i as u16).to_be_bytes());
        }
        let mut fts = Vec::new();
        for v in [1u16, 0, 1, 0] {
            fts.extend_from_slice(&v.to_be_bytes());
        }
        fts.extend_from_slice(&12u32.to_be_bytes());
        fts.extend_from_slice(&alt_feat);

        let mut fv = Vec::new();
        fv.extend_from_slice(&1u16.to_be_bytes());
        fv.extend_from_slice(&0u16.to_be_bytes());
        fv.extend_from_slice(&1u32.to_be_bytes());
        fv.extend_from_slice(&16u32.to_be_bytes());
        fv.extend_from_slice(&(16 + cond_set.len() as u32).to_be_bytes());
        fv.extend_from_slice(&cond_set);
        fv.extend_from_slice(&fts);

        let s_off = 14u16;
        let f_off = s_off + script_list.len() as u16;
        let l_off = f_off + feat_list.len() as u16;
        let fv_off = u32::from(l_off) + lookup_list.len() as u32;
        let mut gsub = Vec::new();
        gsub.extend_from_slice(&1u16.to_be_bytes());
        gsub.extend_from_slice(&1u16.to_be_bytes());
        gsub.extend_from_slice(&s_off.to_be_bytes());
        gsub.extend_from_slice(&f_off.to_be_bytes());
        gsub.extend_from_slice(&l_off.to_be_bytes());
        gsub.extend_from_slice(&fv_off.to_be_bytes());
        gsub.extend_from_slice(&script_list);
        gsub.extend_from_slice(&feat_list);
        gsub.extend_from_slice(&lookup_list);
        gsub.extend_from_slice(&fv);

        inject_sfnt_table(var_ttf, *b"GSUB", gsub)
    }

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

    #[test]
    fn real_text_propagates_span_font_size_optical_sizing_and_variations() {
        let opsz_ttf = build_opsz24_16x_var_ttf();
        let uri = format!("data:font/ttf;base64,{}", b64(&opsz_ttf));

        let draw_svg = |text_attrs: &str, remaining_glyphs: u64| -> Result<Drawing, Refused> {
            let svg = format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='300' height='80'>\
                 <style>@font-face {{ font-family: 'VarOpsz'; src: url('{uri}'); }}</style>\
                 <text x='10' y='50' font-family='VarOpsz' {text_attrs}>AAAAAAAAAA</text>\
                 </svg>"
            );
            let parsed = parse(svg.as_bytes(), 1_000_000, Resources::default()).expect("parses");
            let tree = parsed.tree.expect("tree");
            let shapes = Cell::new(100_000u64);
            let ctx = Context {
                style: &parsed.style,
                nested_styles: &parsed.nested_styles,
                text_meta: &parsed.text_meta,
                nested_text_meta: &parsed.nested_text_meta,
                fonts: &parsed.fonts,
                decode: &|_| DecodedImage::Skipped,
                shapes: &shapes,
                remaining_segments: 1_000_000,
                remaining_glyphs,
                vector_only: false,
            };
            items(&tree, &ctx)
        };

        // 1) Auto optical sizing at font-size="24": real-text must shape at opsz=24 -> 160 glyphs.
        let drawing = match draw_svg("font-size='24'", 160) {
            Ok(d) => d,
            Err(Refused::LimitExceeded(l)) => panic!("unexpected limit exceeded: {l:?}"),
            Err(Refused::TooLarge) => panic!("unexpected TooLarge"),
            Err(Refused::Unsupported(f)) => panic!("unexpected Unsupported: {}", f.describe()),
            Err(Refused::ImageOverLimit(w)) => panic!("unexpected ImageOverLimit: {w}"),
            Err(Refused::PixelsUsedUp) => panic!("unexpected PixelsUsedUp"),
        };
        assert_eq!(
            drawing.glyphs, 160,
            "real-text at font-size=24 must shape with opsz=24 (160 glyphs), got {}",
            drawing.glyphs
        );
        let text_runs: Vec<_> = drawing
            .items
            .iter()
            .filter_map(|it| match it {
                DisplayItem::Text(run) => Some(run),
                _ => None,
            })
            .collect();
        assert!(!text_runs.is_empty(), "must emit real TextRun items");
        assert!(
            text_runs.iter().all(|r| (r.size - 24.0).abs() < 0.01),
            "every run must have size 24"
        );
        assert_eq!(text_runs.iter().map(|r| r.glyphs.len()).sum::<usize>(), 160);

        // 2) Limit 159 must refuse on the real-text route.
        let refused = draw_svg("font-size='24'", 159);
        assert!(
            matches!(refused, Err(Refused::LimitExceeded(SvgLimit::Glyphs))),
            "160 glyphs with limit 159 must be refused with Glyphs"
        );

        // 3) `font-optical-sizing: none` at font-size="24" must keep default opsz (10 glyphs).
        let Ok(no_opsz) = draw_svg("font-size='24' font-optical-sizing='none'", 160) else {
            panic!("optical-sizing:none must draw");
        };
        assert_eq!(
            no_opsz.glyphs, 10,
            "font-optical-sizing:none must not set opsz=24 (expected 10 glyphs)"
        );

        // 4) Explicit `font-variation-settings: 'opsz' 24` at font-size="12" must expand to 160.
        let Ok(explicit_var) = draw_svg(
            "font-size='12' style=\"font-variation-settings: 'opsz' 24\"",
            160,
        ) else {
            panic!("explicit font-variation-settings must draw");
        };
        assert_eq!(
            explicit_var.glyphs, 160,
            "explicit font-variation-settings 'opsz' 24 must expand to 160 glyphs"
        );
    }
}
