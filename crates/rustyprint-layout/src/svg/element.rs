//! An `<svg>` element in a document (SVG 2 § 5.1.3): a replaced element whose picture is
//! drawn from the element and its descendants.
//!
//! The subtree is written out as an SVG file and drawn as one, by `svg/mod.rs`. The cascade has
//! already given every SVG element its computed style, from the document's stylesheets,
//! `style` attributes and presentation attributes, so each element is written with that
//! style in place of its own presentation attributes.

use std::sync::Arc;

use rustyprint_css::cascade::Styles;
use rustyprint_css::properties::types::{
    ClipPath, Display, FilterFunction, FontStyle, ImageValue, Overflow, Paint, Size,
};
use rustyprint_css::properties::{ComputedValues, LonghandId};
use rustyprint_css::values::{AbsoluteColor, Color, ColorContext};
use rustyprint_dom::{Document, Element, NodeData, NodeId, local_name, ns};

use crate::images::Images;
use crate::svg::size::{LengthReading, read_root_length};
use crate::svg::{SvgError, SvgLimit, SvgPicture, SvgWarning};

/// The properties an SVG element is written with, which are also the presentation
/// attributes and `style` declarations it is written without, each with the way its
/// computed value is written.
const PROPERTIES: &[(LonghandId, Serializer)] = &[
    (LonghandId::Color, Serializer::Svg(color)),
    (LonghandId::Fill, Serializer::Svg(fill)),
    (LonghandId::FillOpacity, Serializer::Svg(fill_opacity)),
    (LonghandId::FillRule, Serializer::Css),
    (LonghandId::ClipRule, Serializer::Css),
    (LonghandId::Stroke, Serializer::Svg(stroke)),
    (LonghandId::StrokeOpacity, Serializer::Svg(stroke_opacity)),
    (LonghandId::StrokeWidth, Serializer::Svg(stroke_width)),
    (
        LonghandId::StrokeDasharray,
        Serializer::Svg(stroke_dasharray),
    ),
    (
        LonghandId::StrokeDashoffset,
        Serializer::Svg(stroke_dashoffset),
    ),
    (LonghandId::StrokeLinecap, Serializer::Css),
    (LonghandId::StrokeLinejoin, Serializer::Css),
    (
        LonghandId::StrokeMiterlimit,
        Serializer::Svg(stroke_miterlimit),
    ),
    (LonghandId::PaintOrder, Serializer::Svg(paint_order)),
    (LonghandId::Visibility, Serializer::Css),
    (LonghandId::FontFamily, Serializer::Css),
    (LonghandId::FontSize, Serializer::Svg(font_size)),
    (LonghandId::FontWeight, Serializer::Svg(font_weight)),
    (LonghandId::FontStyle, Serializer::Svg(font_style)),
    (LonghandId::Direction, Serializer::Css),
    (LonghandId::UnicodeBidi, Serializer::Css),
    (LonghandId::TextAnchor, Serializer::Css),
    (
        LonghandId::DominantBaseline,
        Serializer::Svg(dominant_baseline),
    ),
    (LonghandId::ShapeRendering, Serializer::Css),
    (LonghandId::Opacity, Serializer::Svg(opacity)),
    (LonghandId::MixBlendMode, Serializer::Css),
    (LonghandId::Display, Serializer::Svg(display)),
    (LonghandId::OverflowX, Serializer::Svg(overflow)),
];

/// How the computed value of a property in [`PROPERTIES`] is written for SVG.
#[derive(Clone, Copy)]
enum Serializer {
    /// As CSS serializes it, which SVG reads the same way.
    Css,
    /// As SVG reads it, which differs from CSS. `None` for a value that says nothing in SVG.
    Svg(fn(&ComputedValues) -> Option<String>),
}

/// The picture of the `<svg>` element `node`, whose style is `style`, or `None` with a
/// warning if it cannot be drawn.
pub(crate) fn picture(
    document: &Document,
    styles: &Styles,
    images: &Images,
    node: NodeId,
    style: &Arc<ComputedValues>,
) -> Option<Arc<SvgPicture>> {
    let mut writer = Writer {
        document,
        styles,
        out: String::new(),
        empty: false,
        initial: ComputedValues::initial(),
        max_bytes: images.svg_inline_byte_limit(),
        over: false,
        warnings: Vec::new(),
    };
    if document.has_svg_foreign_object(node) {
        writer.warn(SvgWarning::ForeignObjectIgnored);
    }
    writer.element(node, None);
    if writer.over {
        let error = SvgError::LimitExceeded {
            limit: SvgLimit::Bytes,
            max: u64::try_from(images.svg_limits().bytes).unwrap_or(u64::MAX),
        };
        images.warn(format!("could not draw an `<svg>` element: {error}"));
        return None;
    }
    if writer.empty {
        for warning in writer.warnings {
            images.warn(warning.text_in(crate::svg::Source::Element));
        }
        return None;
    }
    let has_view_box = document
        .element(node)
        .is_some_and(|el| crate::svg::size::has_effective_view_box(el.attr("viewBox")));
    if !has_view_box {
        return Some(Arc::new(SvgPicture::deferred(
            writer.out,
            style.clone(),
            writer.warnings,
        )));
    }
    images.svg_element(&writer.out, style, writer.warnings)
}

/// Writes an `<svg>` element and its descendants as an SVG file.
struct Writer<'a> {
    document: &'a Document,
    styles: &'a Styles,
    out: String,
    /// Whether the outermost element has no width or no height.
    empty: bool,
    /// The values of properties that do not inherit, where an element does not set them.
    initial: ComputedValues,
    /// The most bytes the SVG file may have (`max_svg_bytes`).
    max_bytes: usize,
    /// Whether the file has grown past `max_bytes`, which stops the writing.
    over: bool,
    /// Warnings for stripped elements or attributes such as `<script>`, `on*`, or `<foreignObject>`.
    warnings: Vec<SvgWarning>,
}

impl Writer<'_> {
    fn warn(&mut self, warning: SvgWarning) {
        if !self.warnings.contains(&warning) {
            self.warnings.push(warning);
        }
    }

    /// Writes an element inside the element whose style is `parent`, or the outermost
    /// `<svg>` without one.
    fn element(&mut self, node: NodeId, parent: Option<&ComputedValues>) {
        if !self.room(0) {
            return;
        }
        let Some(element) = self.document.element(node) else {
            return;
        };
        // Content of other namespaces, such as HTML in a `<foreignObject>`, is not drawn.
        if element.name.ns != ns!(svg) {
            return;
        }
        if element.name.local == local_name!("script") {
            self.warn(SvgWarning::ScriptIgnored);
            return;
        }
        if element.name.local == local_name!("foreignObject") {
            self.warn(SvgWarning::ForeignObjectIgnored);
            return;
        }
        let name = &*element.name.local;
        // HTML allows names that no SVG file can have, as in `<rect"x>`. Such an element is
        // not one SVG knows, so it is left out and the rest is drawn.
        if !is_xml_name(name) {
            return;
        }
        rustyprint_dom::budget::check_deadline();
        let style = self.styles.get(node).cloned();
        self.out.push('<');
        self.out.push_str(name);
        if parent.is_none() {
            self.out.push_str(
                r#" xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink""#,
            );
            self.size(node, element, style.as_deref());
        }
        let mut declarations = String::new();
        for attribute in &element.attrs {
            let local = &*attribute.name.local;
            let prefix = match attribute.name.ns {
                ns!() => "",
                ns!(xlink) => "xlink:",
                ns!(xml) => "xml:",
                // Namespace declarations are written on the outermost element.
                _ => continue,
            };
            let sized = parent.is_none() && matches!(local, "width" | "height");
            if prefix.is_empty() && (local == "xmlns" || sized) {
                continue;
            }
            // As for an element: an attribute HTML reads as `"x` or `a:b` is left out.
            if !is_xml_name(local) {
                continue;
            }
            // Event handler attributes (`on*`) are inert and never copied into SVG markup.
            if prefix.is_empty() && is_event_handler(local) {
                self.warn(SvgWarning::EventHandlerIgnored {
                    attribute: local.to_owned(),
                });
                continue;
            }
            if prefix.is_empty()
                && let Some(elem_style) = &style
            {
                let lower = local.to_ascii_lowercase();
                if is_carried(&lower) {
                    continue;
                }
                if parent.is_none()
                    && matches!(lower.as_str(), "clip-path" | "filter" | "mask")
                    && !is_root_svg_style_prop(&lower, elem_style)
                {
                    continue;
                }
                if local == "style" {
                    declarations = if parent.is_none() {
                        rustyprint_css::svg_urls::strip_style_declarations(
                            &attribute.value,
                            &|name| !is_root_svg_style_prop(name, elem_style),
                        )
                    } else {
                        rustyprint_css::svg_urls::strip_style_declarations(
                            &attribute.value,
                            &is_carried,
                        )
                    };
                    continue;
                }
            }
            self.attribute(&format!("{prefix}{local}"), &attribute.value);
        }
        if let Some(style) = &style {
            let specified = |id: LonghandId| self.styles.svg_specified(node, id);
            let mut computed = String::new();
            for &(id, serializer) in PROPERTIES {
                if parent.is_none()
                    && matches!(
                        id,
                        LonghandId::Opacity | LonghandId::MixBlendMode | LonghandId::OverflowX
                    )
                {
                    // The outermost `<svg>` box applies its own opacity, blend mode and
                    // viewport clipping on the page.
                    continue;
                }
                let authored = if id == LonghandId::OverflowX {
                    specified(LonghandId::OverflowX) || specified(LonghandId::OverflowY)
                } else if id == LonghandId::Fill {
                    specified(LonghandId::Fill)
                        || (paint_is_deferred(&style.fill)
                            && parent
                                .is_some_and(|p| paint(p, &p.fill) != paint(style, &style.fill)))
                } else if id == LonghandId::Stroke {
                    specified(LonghandId::Stroke)
                        || (paint_is_deferred(&style.stroke)
                            && parent.is_some_and(|p| {
                                paint(p, &p.stroke) != paint(style, &style.stroke)
                            }))
                } else if id == LonghandId::FillOpacity {
                    specified(LonghandId::FillOpacity)
                        || (parent.is_none() && alpha(style, &style.fill) < 1.0)
                        || (specified(LonghandId::Fill)
                            && (alpha(style, &style.fill) < 1.0
                                || parent.is_some_and(|p| alpha(p, &p.fill) < 1.0)))
                        || parent.is_some_and(|p| alpha(p, &p.fill) != alpha(style, &style.fill))
                } else if id == LonghandId::StrokeOpacity {
                    specified(LonghandId::StrokeOpacity)
                        || (parent.is_none() && alpha(style, &style.stroke) < 1.0)
                        || (specified(LonghandId::Stroke)
                            && (alpha(style, &style.stroke) < 1.0
                                || parent.is_some_and(|p| alpha(p, &p.stroke) < 1.0)))
                        || parent
                            .is_some_and(|p| alpha(p, &p.stroke) != alpha(style, &style.stroke))
                } else {
                    specified(id)
                };
                let Some(own) = value(style, id, serializer) else {
                    continue;
                };
                // On the outermost `<svg>`, inherited values coming from a host ancestor
                // (differing from initial) must enter the SVG document. On descendants, only
                // properties actually authored on that element are written, so unstyled
                // elements keep SVG defaults and still inherit (including through `<use>`).
                let from_host = parent.is_none()
                    && id.inherited()
                    && value(&self.initial, id, serializer).as_ref() != Some(&own);
                // `dominant-baseline` is not inherited in SVG 1.1, so write it wherever a
                // non-auto value applies.
                let baseline =
                    id == LonghandId::DominantBaseline && own != "auto" && parent.is_some();
                if authored || from_host || baseline {
                    let write_name = if id == LonghandId::OverflowX {
                        "overflow"
                    } else {
                        id.name()
                    };
                    computed.push_str(write_name);
                    computed.push(':');
                    computed.push_str(&own);
                    computed.push(';');
                }
            }
            if !computed.is_empty() {
                if !declarations.trim().is_empty() {
                    computed.push_str(declarations.trim());
                }
                declarations = computed;
            }
        }
        if !declarations.trim().is_empty() {
            self.attribute("style", declarations.trim());
        }
        self.out.push('>');
        for child in self.document.children(node) {
            match self.document.node(child).data() {
                NodeData::Text(text) => {
                    // Escaping only lengthens the text, so one too long to fit is not
                    // written at all.
                    if self.room(text.len()) {
                        escape(&mut self.out, text);
                    }
                }
                NodeData::Element(_) => self.element(child, style.as_deref().or(parent)),
                NodeData::Document
                | NodeData::Doctype { .. }
                | NodeData::Comment(_)
                | NodeData::ProcessingInstruction { .. } => {}
            }
        }
        self.out.push_str("</");
        self.out.push_str(name);
        self.out.push('>');
    }

    /// Whether `more` bytes still fit in the file; if not, the writing stops.
    fn room(&mut self, more: usize) -> bool {
        if self.out.len().saturating_add(more) > self.max_bytes {
            self.over = true;
        }
        !self.over
    }

    /// Validates the root `width`/`height` attributes of the outermost `<svg>` for degenerate
    /// values without writing root `width`/`height` into the serialized markup: a `viewBox`
    /// SVG stays in `viewBox` space, and a viewBox-less inline `<svg>` receives its resolved
    /// CSS viewport `(width, height)` at paint time so percentage geometry resolves against
    /// its used box with 1:1 CSS pixel user units.
    fn size(&mut self, node: NodeId, element: &Element, style: Option<&ComputedValues>) {
        let font_size = style.map_or(crate::svg::fonts::MEDIUM_FONT_SIZE, |s| s.font_size);
        let axes = [
            (
                "width",
                LonghandId::Width,
                style.is_some_and(|s| !matches!(s.width, Size::Auto)),
            ),
            (
                "height",
                LonghandId::Height,
                style.is_some_and(|s| !matches!(s.height, Size::Auto)),
            ),
        ];
        for (attr, id, computed_non_auto) in axes {
            // When CSS specifies a valid `width`/`height` (including logical `inline-size` /
            // `block-size`), the presentation attribute lost the cascade (SVG 2 §§ 6.6, 7.8):
            // do not warn or blank the drawing.
            if self.styles.svg_specified(node, id) || computed_non_auto {
                continue;
            }
            match read_root_length(element.attr(attr), font_size) {
                // Zero dimensions do not disable rendering here: CSS percentages or `min-*`
                // may still give the element a positive used box, so layout decides.
                LengthReading::Huge => {
                    self.warn(SvgWarning::CoordinateLeftOut);
                    self.empty = true;
                }
                LengthReading::Invalid => {
                    self.warn(SvgWarning::UnreadableValue);
                    self.empty = true;
                }
                LengthReading::Absent
                | LengthReading::Definite(_)
                | LengthReading::Percent(_)
                | LengthReading::Zero => {}
            }
        }
    }

    fn attribute(&mut self, name: &str, value: &str) {
        if !self.room(name.len() + value.len()) {
            return;
        }
        self.out.push(' ');
        self.out.push_str(name);
        self.out.push_str("=\"");
        escape(&mut self.out, value);
        self.out.push('"');
    }
}

/// Whether `name` is an `on*` event handler attribute.
pub(super) fn is_event_handler(name: &str) -> bool {
    name.len() > 2
        && name
            .get(..2)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("on"))
        && name
            .get(2..)
            .is_some_and(|rest| rest.bytes().all(|b| b.is_ascii_alphabetic()))
}

/// Whether the lowercased property `name` is carried from the host CSS cascade onto inline
/// `<svg>` elements.
pub(crate) fn is_carried(name: &str) -> bool {
    matches!(name, "overflow" | "overflow-x" | "overflow-y" | "font")
        || PROPERTIES.iter().any(|(id, _)| id.name() == name)
}

/// Uncarried SVG presentation properties that `usvg` reads from a `style="..."` attribute.
/// Any other property (custom `--*`, unknown, vendor-prefixed, or CSS layout property) is
/// ignored by `usvg` or would cause its declaration tokenizer to abort on following entries.
const USVG_UNCARRIED_STYLE_PROPS: &[&str] = &[
    "alignment-baseline",
    "background-color",
    "baseline-shift",
    "clip-path",
    "color-interpolation",
    "color-interpolation-filters",
    "color-rendering",
    "filter",
    "flood-color",
    "flood-opacity",
    "font-kerning",
    "font-optical-sizing",
    "font-size-adjust",
    "font-stretch",
    "font-variant",
    "font-variation-settings",
    "glyph-orientation-horizontal",
    "glyph-orientation-vertical",
    "image-rendering",
    "isolation",
    "letter-spacing",
    "lighting-color",
    "marker",
    "marker-end",
    "marker-mid",
    "marker-start",
    "mask",
    "mask-type",
    "stop-color",
    "stop-opacity",
    "text-decoration",
    "text-overflow",
    "text-rendering",
    "transform",
    "transform-origin",
    "vector-effect",
    "white-space",
    "word-spacing",
    "writing-mode",
];

/// Whether the lowercased property `name` is an uncarried SVG presentation property that
/// `usvg` reads from CSS (disjoint from [`is_carried`]).
pub(crate) fn is_usvg_uncarried_style_prop(name: &str) -> bool {
    USVG_UNCARRIED_STYLE_PROPS.contains(&name)
}

/// Whether the lowercased property `name` is understood by `usvg` inside a `style="..."`
/// attribute (either carried by our host cascade or an uncarried `usvg` presentation property).
pub(crate) fn is_usvg_style_prop(name: &str) -> bool {
    is_carried(name) || is_usvg_uncarried_style_prop(name)
}

/// Whether the lowercased property `name` on the root inline `<svg>`'s `style="..."` attribute
/// should be kept for `usvg` because it is an uncarried SVG presentation property that the HTML
/// box itself does not implement (for example `clip-path: url(#c)` or `filter: url(#f)`).
fn is_root_svg_style_prop(name: &str, style: &ComputedValues) -> bool {
    if !is_usvg_uncarried_style_prop(name) {
        return false;
    }
    match name {
        // The HTML box itself paints its background, isolation group and CSS transforms.
        "background-color" | "isolation" | "transform" | "transform-origin" => false,
        // The HTML box clips basic shapes (`ClipPath::Shape`), but leaves `url(#id)` to `usvg`.
        "clip-path" => !matches!(style.clip_path, ClipPath::Shape { .. }),
        // The HTML box applies CSS filter functions, but leaves `url(#id)` filters to `usvg`.
        "filter" => {
            style.filter.is_empty()
                || style
                    .filter
                    .iter()
                    .any(|f| matches!(f, FilterFunction::Url(_)))
        }
        // The HTML box applies image/gradient masks, but leaves `#id` SVG `<mask>` refs to `usvg`.
        "mask" => !style.mask_image.iter().any(|img| match img {
            ImageValue::None => false,
            ImageValue::Url(u) => !u.starts_with('#'),
            ImageValue::Gradient(_)
            | ImageValue::SpecifiedGradient(_)
            | ImageValue::Image(_)
            | ImageValue::ImageSet(_)
            | ImageValue::CrossFade(_)
            | ImageValue::Element(_)
            | ImageValue::Paint(_) => true,
        }),
        _ => true,
    }
}

/// The computed value of the property `id`, written by `serializer`, or `None` for one
/// that says nothing in SVG, such as any `display` but `none`.
fn value(style: &ComputedValues, id: LonghandId, serializer: Serializer) -> Option<String> {
    match serializer {
        Serializer::Css => Some(style.serialize(id)),
        Serializer::Svg(write) => write(style),
    }
}

/// A color as SVG reads it, without its transparency.
fn hex([r, g, b, _]: [u8; 4]) -> String {
    format!("#{r:02x}{g:02x}{b:02x}")
}

/// Resolves `color` against `style`'s `color` and `color-scheme`.
fn resolve_color(style: &ComputedValues, color: &Color) -> AbsoluteColor {
    color.resolve_in(&ColorContext {
        current: style.color,
        dark: style.color_scheme.dark(),
    })
}

/// Whether `paint` carries a deferred color (such as `color-mix()` referencing `currentColor`
/// or `light-dark()`) that must be resolved per element because `usvg` cannot read it directly.
fn paint_is_deferred(paint: &Paint) -> bool {
    matches!(
        paint,
        Paint::Color(Color::Deferred(_)) | Paint::Url(_, Some(Color::Deferred(_)))
    )
}

/// A paint as SVG reads it, preserving `currentColor` as a keyword so descendants resolve it
/// against their own `color` (CSS Color 4 § 6.4), and resolving other colors against `style`.
fn paint(style: &ComputedValues, paint: &Paint) -> String {
    match paint {
        Paint::None => "none".to_owned(),
        Paint::Color(Color::CurrentColor) => "currentColor".to_owned(),
        Paint::Color(color) => hex(resolve_color(style, color).to_rgba8()),
        Paint::ContextFill => "context-fill".to_owned(),
        Paint::ContextStroke => "context-stroke".to_owned(),
        Paint::Url(url, fallback) => match fallback {
            Some(Color::CurrentColor) => format!("url({url}) currentColor"),
            Some(color) => format!("url({url}) {}", hex(resolve_color(style, color).to_rgba8())),
            None => format!("url({url})"),
        },
    }
}

/// A paint's own transparency, which SVG states apart from the color.
fn alpha(style: &ComputedValues, paint: &Paint) -> f32 {
    match paint {
        Paint::Color(color) => resolve_color(style, color).alpha,
        Paint::None | Paint::ContextFill | Paint::ContextStroke | Paint::Url(..) => 1.0,
    }
}

// The serializers of the properties SVG reads differently from CSS, named after them.

fn color(style: &ComputedValues) -> Option<String> {
    Some(hex(style.color.to_rgba8()))
}

fn fill(style: &ComputedValues) -> Option<String> {
    Some(paint(style, &style.fill))
}

fn stroke(style: &ComputedValues) -> Option<String> {
    Some(paint(style, &style.stroke))
}

fn fill_opacity(style: &ComputedValues) -> Option<String> {
    Some((style.fill_opacity * alpha(style, &style.fill)).to_string())
}

fn stroke_opacity(style: &ComputedValues) -> Option<String> {
    Some((style.stroke_opacity * alpha(style, &style.stroke)).to_string())
}

fn stroke_width(style: &ComputedValues) -> Option<String> {
    Some(style.stroke_width.to_string())
}

fn stroke_dasharray(style: &ComputedValues) -> Option<String> {
    if style.stroke_dasharray.is_empty() {
        return Some("none".to_owned());
    }
    let dashes: Vec<String> = style.stroke_dasharray.iter().map(f32::to_string).collect();
    Some(dashes.join(" "))
}

fn stroke_dashoffset(style: &ComputedValues) -> Option<String> {
    Some(style.stroke_dashoffset.to_string())
}

fn stroke_miterlimit(style: &ComputedValues) -> Option<String> {
    Some(style.stroke_miterlimit.to_string())
}

fn paint_order(style: &ComputedValues) -> Option<String> {
    const NAMES: [&str; 3] = ["fill", "stroke", "markers"];
    if style.paint_order == [0, 1, 2] {
        return Some("normal".to_owned());
    }
    let parts: Vec<&str> = style
        .paint_order
        .iter()
        .filter_map(|&i| NAMES.get(usize::from(i)).copied())
        .collect();
    Some(parts.join(" "))
}

fn overflow(style: &ComputedValues) -> Option<String> {
    let visible = matches!(style.overflow_x, Overflow::Visible)
        && matches!(style.overflow_y, Overflow::Visible);
    Some(if visible { "visible" } else { "hidden" }.to_owned())
}

fn dominant_baseline(style: &ComputedValues) -> Option<String> {
    use rustyprint_css::properties::types::DominantBaseline as Baseline;
    let value = match style.dominant_baseline {
        Baseline::Auto => "auto",
        Baseline::Alphabetic => "alphabetic",
        Baseline::Ideographic => "ideographic",
        Baseline::Middle => "middle",
        Baseline::Central => "central",
        Baseline::Mathematical => "mathematical",
        Baseline::Hanging => "hanging",
        Baseline::TextTop | Baseline::TextBeforeEdge => "text-before-edge",
        Baseline::TextBottom | Baseline::TextAfterEdge => "text-after-edge",
    };
    Some(value.to_owned())
}

fn font_size(style: &ComputedValues) -> Option<String> {
    Some(format!("{}px", style.font_size))
}

fn font_weight(style: &ComputedValues) -> Option<String> {
    Some(style.font_weight.round().to_string())
}

fn font_style(style: &ComputedValues) -> Option<String> {
    Some(
        match style.font_style {
            FontStyle::Normal => "normal",
            FontStyle::Italic => "italic",
            FontStyle::Oblique(_) => "oblique",
        }
        .to_owned(),
    )
}

fn opacity(style: &ComputedValues) -> Option<String> {
    Some(style.opacity.to_string())
}

fn display(style: &ComputedValues) -> Option<String> {
    (style.display == Display::None).then(|| "none".to_owned())
}

/// Whether `name` can be the name of an element or attribute in an XML file, without a
/// prefix (Namespaces in XML § 3, `NCName`). HTML allows many names that are not.
fn is_xml_name(name: &str) -> bool {
    let start = |c: char| {
        matches!(c,
            'A'..='Z' | '_' | 'a'..='z' | '\u{C0}'..='\u{D6}' | '\u{D8}'..='\u{F6}'
            | '\u{F8}'..='\u{2FF}' | '\u{370}'..='\u{37D}' | '\u{37F}'..='\u{1FFF}'
            | '\u{200C}'..='\u{200D}' | '\u{2070}'..='\u{218F}' | '\u{2C00}'..='\u{2FEF}'
            | '\u{3001}'..='\u{D7FF}' | '\u{F900}'..='\u{FDCF}' | '\u{FDF0}'..='\u{FFFD}'
            | '\u{10000}'..='\u{EFFFF}')
    };
    let part = |c: char| {
        start(c)
            || matches!(c,
                '-' | '.' | '0'..='9' | '\u{B7}' | '\u{300}'..='\u{36F}' | '\u{203F}'..='\u{2040}')
    };
    let mut chars = name.chars();
    chars.next().is_some_and(start) && chars.all(part)
}

/// Writes text as XML character data (leaving quotes literal so text content does not grow).
pub(super) fn escape_text(out: &mut String, text: &str) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            // Characters XML does not allow.
            c if c < ' ' && !matches!(c, '\t' | '\n' | '\r') => {}
            '\u{FFFE}' | '\u{FFFF}' => {}
            c => out.push(c),
        }
    }
}

/// Writes text as XML character data or an attribute value.
pub(super) fn escape(out: &mut String, text: &str) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            // Characters XML does not allow.
            c if c < ' ' && !matches!(c, '\t' | '\n' | '\r') => {}
            '\u{FFFE}' | '\u{FFFF}' => {}
            c => out.push(c),
        }
    }
}
