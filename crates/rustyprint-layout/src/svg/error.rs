//! Why an SVG cannot be drawn, and what was left out of one that is. Each is shown to the
//! user as a warning, in the words its `Display` gives.

use std::fmt;

use resvg::usvg;

use super::limits::{MAX_SHAPES, SvgLimit};

/// Why an SVG cannot be read or drawn at all. The picture is then not drawn, with a warning
/// that names the file or element and gives this.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SvgError {
    /// The file is not UTF-8 text.
    #[error(transparent)]
    Utf8(#[from] std::str::Utf8Error),
    /// The file is not well-formed XML.
    #[error(transparent)]
    Xml(#[from] usvg::roxmltree::Error),
    /// The XML is not an SVG that can be read into shapes.
    #[error(transparent)]
    Svg(#[from] usvg::Error),
    /// Even one pixel along each side of the drawing is more than an image may have.
    #[error(
        "an SVG image of {width}×{height} cannot be drawn within the limit `max_image_pixels` of \
         {max_pixels} pixels"
    )]
    TooManyPixels {
        width: f32,
        height: f32,
        max_pixels: u64,
    },
    /// No pixels could be made to draw it to.
    #[error("an SVG image of {width}×{height} cannot be drawn")]
    NotDrawable { width: f32, height: f32 },
    /// A pre-render safety or memory ceiling refused the fallback.
    #[error("{0}")]
    FallbackRefused(SvgWarning),
    /// An embedded raster image inside the SVG exceeded `max_image_pixels`.
    #[error(
        "an image in an SVG is {width}×{height} pixels, more than the limit `max_image_pixels` \
         of {max_pixels}"
    )]
    ImageOverLimit {
        width: u32,
        height: u32,
        max_pixels: u64,
    },
    /// An embedded raster image inside the SVG exceeded cumulative `max_svg_pixels`.
    #[error("the document pixel budget for SVGs is used up")]
    PixelsUsedUp,
    /// The positions the XML parser gives for the outermost element and its first child do
    /// not mark out that element's start tag in the text, as for a child that an entity
    /// declared before it expands to.
    #[error("an SVG image whose outermost element cannot be found in its text")]
    SourceSpan,
    /// The SVG goes past one of its limits, whose largest allowed value is `max`. It is not
    /// read any further.
    #[error("{}", limit.describe(*max))]
    LimitExceeded { limit: SvgLimit, max: u64 },
    /// The SVG is not in UTF-8, or says it is in an encoding that reads its text otherwise.
    #[error("{}", .0.describe())]
    UnsupportedEncoding(Encoding),
    /// The SVG declares an entity whose text is in another file, which is never read.
    #[error("the SVG declares the external entity `{name}`, which is not read")]
    ExternalEntity { name: String },
    /// The SVG declares a parameter entity, which only the document type declaration uses
    /// and which is never expanded.
    #[error("the SVG declares the parameter entity `{name}`, which is not read")]
    ParameterEntity { name: String },
    /// An entity of the SVG refers to itself, directly or through others.
    #[error("the SVG's entity `{name}` refers to itself")]
    EntityLoop { name: String },
    /// The SVG's document type declaration cannot be read, so its entities cannot be bounded.
    #[error("the SVG's document type declaration cannot be read")]
    Doctype,
    /// A reference among the SVG's patterns, markers, masks, clip paths and filters, or from a
    /// filter to the element it draws, leads back to where it started, so how much the SVG
    /// draws is not estimated.
    #[error(
        "the SVG's `<{}>` reference to `#{id}` forms a cycle, so what it draws cannot be bounded",
        kind.tag()
    )]
    CyclicReference { kind: CyclicRefKind, id: String },
}

/// An encoding an SVG is in, or says it is in, other than UTF-8.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Encoding {
    /// UTF-16, as its byte order mark says.
    Utf16,
    /// UTF-32, as its byte order mark says.
    Utf32,
    /// The encoding its XML declaration names, for text that is not plain ASCII and so would
    /// read differently in it than in UTF-8.
    Declared(String),
}

impl Encoding {
    fn describe(&self) -> String {
        match self {
            Self::Utf16 => "the SVG is in UTF-16; only UTF-8 SVG files are read".into(),
            Self::Utf32 => "the SVG is in UTF-32; only UTF-8 SVG files are read".into(),
            Self::Declared(name) => format!(
                "the SVG declares the encoding `{name}` but is not plain ASCII; only UTF-8 SVG \
                 files are read"
            ),
        }
    }
}

impl SvgLimit {
    /// What going past the limit, whose largest allowed value is `max`, says.
    fn describe(self, max: u64) -> String {
        match self {
            Self::Bytes => {
                format!("the SVG is larger than the limit `max_svg_bytes` of {max} bytes")
            }
            Self::Depth => {
                format!("the SVG nests elements deeper than the limit `max_svg_depth` of {max}")
            }
            Self::Elements => {
                format!("the SVG has more elements than the limit `max_svg_elements` of {max}")
            }
            Self::Nodes => format!(
                "the SVG has more nodes (elements, text and comments) than the limit of {max}, \
                 set by `max_svg_elements`"
            ),
            Self::UseElements => format!(
                "the SVG expands `<use>` elements past the limit `max_svg_use_elements` of {max}"
            ),
            Self::PathSegments => format!(
                "the SVG has more path segments than the limit `max_svg_path_segments` of {max}"
            ),
            Self::Glyphs => {
                format!("the SVG has more glyphs than the limit `max_svg_glyphs` of {max}")
            }
            Self::EffectDepth => format!(
                "the SVG chains linked masks, clip paths, patterns, filters or markers deeper \
                 than the limit of {max}"
            ),
            Self::EntityReferences => {
                format!("the SVG's entities expand to more references than the limit of {max}")
            }
            Self::EntityBytes => {
                format!("the SVG's entities expand to more text than the limit of {max} bytes")
            }
            Self::EntityNames => format!(
                "the SVG's entity declarations take more than the limit of {max} bytes of names"
            ),
            Self::StyleOperations => format!(
                "the SVG's style sheets would take more operations to match against its \
                 elements than the limit of {max}"
            ),
            Self::StyleComments => format!(
                "a selector in the SVG's style sheets chains more comments than the limit of \
                 {max}"
            ),
            Self::Namespaces => {
                format!("the SVG declares more namespace prefixes than the limit of {max}")
            }
            Self::Attributes => {
                format!("the SVG has an element with more attributes than the limit of {max}")
            }
            Self::StyleChecks => format!(
                "the SVG's style sheets would be checked against its elements more times than \
                 the limit of {max}"
            ),
        }
    }
}

/// Where an external or file reference appeared inside an SVG.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ExternalRefKind {
    StylesheetPi,
    ImageHref,
    FeImageHref,
    UseHref,
    LinkHref,
    ElementHref,
    StyleUrl,
    StyleImport,
    FontFaceSource,
    PresentationUrl,
}

impl ExternalRefKind {
    fn describe(self) -> &'static str {
        match self {
            Self::StylesheetPi => "an `<?xml-stylesheet?>` processing instruction",
            Self::ImageHref => "`<image>`",
            Self::FeImageHref => "`<feImage>`",
            Self::UseHref => "`<use>`",
            Self::LinkHref => "`<a>`",
            Self::ElementHref => "an SVG `href` attribute",
            Self::StyleUrl => "an SVG style `url()`",
            Self::StyleImport => "an SVG `@import` rule",
            Self::FontFaceSource => "an SVG `@font-face` font source",
            Self::PresentationUrl => "an SVG presentation attribute `url()`",
        }
    }
}

/// Which SVG resource or element formed a reference cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum CyclicRefKind {
    Use,
    Pattern,
    Mask,
    ClipPath,
    Filter,
    LinearGradient,
    RadialGradient,
    Marker,
    /// An `<feImage>` drawing an element.
    FeImage,
}

impl CyclicRefKind {
    fn tag(self) -> &'static str {
        match self {
            Self::Use => "use",
            Self::Pattern => "pattern",
            Self::Mask => "mask",
            Self::ClipPath => "clipPath",
            Self::Filter => "filter",
            Self::LinearGradient => "linearGradient",
            Self::RadialGradient => "radialGradient",
            Self::Marker => "marker",
            Self::FeImage => "feImage",
        }
    }
}

/// What was left out of an SVG that is drawn, or why one was left blank.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum SvgWarning {
    /// The SVGs of the document draw more path segments and glyphs than [`MAX_SHAPES`], and
    /// this one was left blank.
    TooManyShapes,
    /// The pixels the SVGs of the document may be drawn to, `max_pixels` of them, are used
    /// up, and a drawing was left blank.
    PixelsUsedUp { max_pixels: u64 },
    /// The path segments the SVGs of the document may draw, `max_segments` of them, are used
    /// up, and a placement was left blank.
    PathSegmentsUsedUp { max_segments: u64 },
    /// The glyphs the SVGs of the document may draw, `max_glyphs` of them, are used up, and a
    /// placement was left blank.
    GlyphsUsedUp { max_glyphs: u64 },
    /// An SVG feature required rasterisation while `svg_vector_only` was set, so it was not
    /// drawn.
    VectorOnlyFallback { feature: &'static str },
    /// Something with a coordinate that is not a number, or too large to draw, was left out.
    CoordinateLeftOut,
    /// An image the SVG holds has more pixels than an image may have, and was left out.
    ImageOverLimit {
        width: u32,
        height: u32,
        max_pixels: u64,
    },
    /// An image the SVG holds cannot be decoded, for the reason the decoder gives, and was
    /// left out.
    InvalidImage { reason: String },
    /// An SVG held in the SVG, in an `<image>`, was not drawn, for the reason given: the
    /// text of the [`SvgError`] that refused it.
    NestedSvgNotDrawn { reason: String },
    /// The SVG names an external document type definition other than SVG's own, which is
    /// never read; the SVG is drawn without it.
    ExternalDtdNotRead { system_id: String },
    /// An external or file reference inside an SVG was refused and not followed.
    ExternalReference {
        kind: ExternalRefKind,
        target: String,
    },
    /// A same-document reference formed a cycle and was ignored.
    CyclicReference { kind: CyclicRefKind, id: String },
    /// A `<script>` element inside an SVG was ignored.
    ScriptIgnored,
    /// An `on*` event handler attribute inside an SVG was ignored.
    EventHandlerIgnored { attribute: String },
    /// A `<foreignObject>` element inside an SVG was not drawn.
    ForeignObjectIgnored,
    /// The SVG holds SMIL animation elements, or CSS animations, transitions or `@keyframes`.
    /// They were ignored, and the file's own values drawn, as static SVG renderers do.
    AnimationIgnored,
    /// An element that is not drawn as the file stands (`display: none`,
    /// `visibility: hidden` or `opacity: 0`) is the target of an animation of that same
    /// property, so the drawing is likely incomplete without it.
    HiddenUnlessAnimated,
    /// An element in the SVG namespace that is not one the SVG library draws, and what it
    /// holds, was left out.
    UnknownElement,
    /// An SVG font (`<font>`, `<glyph>`, `<font-face>` and related elements) was ignored.
    SvgFontIgnored,
    /// An `@font-face` rule in the SVG's style sheets was ignored.
    FontFaceIgnored,
    /// A same-document reference names no element of the kind it needs, or is written so
    /// that the SVG library cannot read it, and what it applies to was not drawn as written.
    BrokenReference,
    /// A value the engine's CSS reads, such as a colour or a length in a unit, could not be
    /// read by the SVG library, and what it applies to was not drawn as written.
    UnreadableValue,
    /// A filter primitive takes `BackgroundImage`, `BackgroundAlpha`, `FillPaint` or
    /// `StrokePaint`, which the SVG library replaces with the element itself.
    FilterInputNotDrawn,
    /// An image the SVG holds is in a format the SVG library does not draw, such as BMP.
    ImageFormatNotDrawn,
    /// An `<image>` or `<feImage>` that is drawn names a `data:` URI whose content cannot be
    /// decoded, so the SVG library leaves it out.
    DataUriNotDecoded,
    /// A style rule in the SVG's style sheets that applies to a static print rendering, or
    /// may, was not applied: one inside an at-rule such as `@media print`, or one whose
    /// selector the SVG library's CSS reader cannot read, both of which it skips, or whose
    /// selector holds `:lang()` or `:link`, which it reads but never matches.
    StyleRuleIgnored,
    /// A `<textPath>` along a closed path has a negative `startOffset`, which SVG 2 wraps
    /// around the closed path but the SVG library omits.
    TextPathNegativeOffset,
    /// A pixel fallback could not be sized within `max_image_pixels` even after rounding down.
    FallbackOverImageLimit { max_pixels: u64 },
    /// A pattern tile in an SVG exceeds `max_image_pixels` (or the internal tile pixel ceiling)
    /// and the SVG was refused before rendering.
    PatternTileOverLimit {
        width: u32,
        height: u32,
        max_pixels: u64,
        over_image_limit: bool,
    },
    /// A filter in an SVG exceeds a rendering ceiling (primitive count, parameter bound, region
    /// size, intermediate buffer memory, or operation count) and the SVG was refused before
    /// rendering.
    FilterLimitExceeded {
        reason: std::borrow::Cow<'static, str>,
    },
    /// A filter in an SVG could not be drawn as written (no primitives, empty region, region
    /// outside the image, or out-of-region tile input).
    FilterNotDrawn { reason: &'static str },
    /// A pattern in an SVG could not be drawn because its scaled tile rounds to zero pixels.
    PatternNotDrawn,
}

/// Which SVG a warning is about, as it is named in the warning.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Source<'a> {
    /// An SVG file at a URL, a `data:` URI among them.
    File(&'a str),
    /// An `<svg>` element of the document.
    Element,
}

impl SvgWarning {
    /// Whether it is about the use of a limit, which is reported whether or not the SVG is
    /// painted, since the work it limits was done; any other is about what the SVG holds,
    /// and is reported once it is painted.
    pub(crate) fn is_limit(&self) -> bool {
        match self {
            Self::TooManyShapes
            | Self::PixelsUsedUp { .. }
            | Self::PathSegmentsUsedUp { .. }
            | Self::GlyphsUsedUp { .. }
            | Self::ImageOverLimit { .. }
            | Self::FallbackOverImageLimit { .. }
            | Self::PatternTileOverLimit { .. }
            | Self::FilterLimitExceeded { .. } => true,
            Self::VectorOnlyFallback { .. }
            | Self::CoordinateLeftOut
            | Self::InvalidImage { .. }
            | Self::NestedSvgNotDrawn { .. }
            | Self::ExternalDtdNotRead { .. }
            | Self::ExternalReference { .. }
            | Self::CyclicReference { .. }
            | Self::ScriptIgnored
            | Self::EventHandlerIgnored { .. }
            | Self::ForeignObjectIgnored
            | Self::AnimationIgnored
            | Self::HiddenUnlessAnimated
            | Self::UnknownElement
            | Self::SvgFontIgnored
            | Self::FontFaceIgnored
            | Self::BrokenReference
            | Self::UnreadableValue
            | Self::FilterInputNotDrawn
            | Self::ImageFormatNotDrawn
            | Self::DataUriNotDecoded
            | Self::StyleRuleIgnored
            | Self::TextPathNegativeOffset
            | Self::FilterNotDrawn { .. }
            | Self::PatternNotDrawn => false,
        }
    }

    /// Whether its text names the SVG it is about: each class of feature that is left out
    /// does, and those that were warned of before this naming keep their text.
    fn names_image(&self) -> bool {
        match self {
            Self::PixelsUsedUp { .. }
            | Self::FallbackOverImageLimit { .. }
            | Self::PatternTileOverLimit { .. }
            | Self::FilterLimitExceeded { .. }
            | Self::FilterNotDrawn { .. }
            | Self::PatternNotDrawn
            | Self::AnimationIgnored
            | Self::HiddenUnlessAnimated
            | Self::UnknownElement
            | Self::SvgFontIgnored
            | Self::FontFaceIgnored
            | Self::BrokenReference
            | Self::UnreadableValue
            | Self::FilterInputNotDrawn
            | Self::ImageFormatNotDrawn
            | Self::DataUriNotDecoded
            | Self::StyleRuleIgnored
            | Self::TextPathNegativeOffset => true,
            Self::TooManyShapes
            | Self::PathSegmentsUsedUp { .. }
            | Self::GlyphsUsedUp { .. }
            | Self::ImageOverLimit { .. }
            | Self::VectorOnlyFallback { .. }
            | Self::CoordinateLeftOut
            | Self::InvalidImage { .. }
            | Self::NestedSvgNotDrawn { .. }
            | Self::ExternalDtdNotRead { .. }
            | Self::ExternalReference { .. }
            | Self::CyclicReference { .. }
            | Self::ScriptIgnored
            | Self::EventHandlerIgnored { .. }
            | Self::ForeignObjectIgnored => false,
        }
    }

    /// The warning as reported for the SVG `source`: its text, followed, for a class of
    /// feature left out, by the image it is in. A `data:` URI is named by its media type and
    /// encoding, not its content.
    pub(crate) fn text_in(&self, source: Source<'_>) -> String {
        if !self.names_image() {
            return self.to_string();
        }
        match source {
            Source::File(url) => {
                let url = match url.get(..5) {
                    Some(scheme) if scheme.eq_ignore_ascii_case("data:") => {
                        let head = url.split(',').next().unwrap_or(url);
                        format!("{head},…")
                    }
                    Some(_) | None => url.to_owned(),
                };
                format!("{self} (in the SVG image `{url}`)")
            }
            Source::Element => format!("{self} (in an `<svg>` element)"),
        }
    }
}

impl fmt::Display for SvgWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooManyShapes => write!(
                f,
                "an SVG was left blank: the SVGs of the document draw more than {MAX_SHAPES} \
                 path segments and glyphs, counting what each `<use>` repeats"
            ),
            Self::PixelsUsedUp { max_pixels } => write!(
                f,
                "an SVG was left blank: it has to be drawn to pixels, and the limit \
                 `max_svg_pixels` of {max_pixels} pixels for such drawings is used up"
            ),
            Self::PathSegmentsUsedUp { max_segments } => write!(
                f,
                "an SVG was left blank: the SVGs of the document draw more path segments than \
                 the limit `max_svg_path_segments` of {max_segments}"
            ),
            Self::GlyphsUsedUp { max_glyphs } => write!(
                f,
                "an SVG was left blank: the SVGs of the document draw more glyphs than the \
                 limit `max_svg_glyphs` of {max_glyphs}"
            ),
            Self::VectorOnlyFallback { feature } => write!(
                f,
                "an SVG feature ({feature}) requires rasterisation and was not drawn because \
                 `svg_vector_only` is set"
            ),
            Self::CoordinateLeftOut => f.write_str(
                "part of an SVG was left out: it has a coordinate that is not a number, or is \
                 too large to draw",
            ),
            Self::ImageOverLimit {
                width,
                height,
                max_pixels,
            } => write!(
                f,
                "an image in an SVG is {width}×{height} pixels, more than the limit \
                 `max_image_pixels` of {max_pixels}"
            ),
            Self::InvalidImage { reason } => {
                write!(f, "could not decode an image in an SVG: {reason}")
            }
            Self::NestedSvgNotDrawn { reason } => {
                write!(f, "an SVG in an SVG was not drawn: {reason}")
            }
            Self::ExternalDtdNotRead { system_id } => write!(
                f,
                "an SVG names the external document type definition `{system_id}`, which was \
                 not read"
            ),
            Self::ExternalReference { kind, target } => write!(
                f,
                "an external or file reference in {} (`{target}`) was not followed",
                kind.describe()
            ),
            Self::CyclicReference { kind, id } => write!(
                f,
                "a `<{}>` reference to `#{id}` forms a cycle and was ignored",
                kind.tag()
            ),
            Self::ScriptIgnored => f.write_str("a `<script>` element in an SVG was ignored"),
            Self::EventHandlerIgnored { attribute } => write!(
                f,
                "an event handler attribute `{attribute}` in an SVG was ignored"
            ),
            Self::ForeignObjectIgnored => {
                f.write_str("a `<foreignObject>` element in an SVG was not drawn")
            }
            Self::AnimationIgnored => f.write_str(
                "animation in an SVG was ignored: it is drawn as it stands before any animation \
                 runs",
            ),
            Self::HiddenUnlessAnimated => f.write_str(
                "part of an SVG is hidden unless animated, and was not drawn: the image is \
                 likely incomplete",
            ),
            Self::UnknownElement => f.write_str(
                "an SVG element this engine does not draw was left out, with what it holds",
            ),
            Self::SvgFontIgnored => f.write_str(
                "an SVG font (`<font>`, `<glyph>` or `<font-face>`) in an SVG was ignored",
            ),
            Self::FontFaceIgnored => f.write_str(
                "an `@font-face` rule in an SVG was ignored: only decodable `data:` font sources \
                 in supported formats are loaded",
            ),
            Self::BrokenReference => f.write_str(
                "a reference in an SVG leads nowhere, or cannot be read, so what it applies to \
                 was not drawn as written",
            ),
            Self::UnreadableValue => f.write_str(
                "a value in an SVG could not be read, so what it applies to was not drawn as \
                 written",
            ),
            Self::FilterInputNotDrawn => f.write_str(
                "a filter in an SVG takes an input that is not drawn (`BackgroundImage`, \
                 `BackgroundAlpha`, `FillPaint` or `StrokePaint`); the element itself was used \
                 instead",
            ),
            Self::ImageFormatNotDrawn => f.write_str(
                "an image in an SVG is in a format that is not drawn in SVG images (only PNG, \
                 JPEG, GIF and WebP are), and was left out",
            ),
            Self::DataUriNotDecoded => f.write_str(
                "could not decode an image in an SVG: its `data:` URI could not be decoded",
            ),
            Self::StyleRuleIgnored => f.write_str(
                "a style rule in an SVG was not applied, so what it styles was not drawn as \
                 written",
            ),
            Self::TextPathNegativeOffset => f.write_str(
                "text on a closed `<textPath>` with a negative `startOffset` was not drawn",
            ),
            Self::FallbackOverImageLimit { max_pixels } => write!(
                f,
                "an SVG was left blank: it cannot be drawn within the limit `max_image_pixels` \
                 of {max_pixels} pixels"
            ),
            Self::PatternTileOverLimit {
                width,
                height,
                max_pixels,
                over_image_limit,
            } => {
                if *over_image_limit {
                    write!(
                        f,
                        "an SVG was left blank: a pattern tile is {width}×{height} pixels, more \
                         than the limit `max_image_pixels` of {max_pixels}"
                    )
                } else {
                    write!(
                        f,
                        "an SVG was left blank: a pattern tile is {width}×{height} pixels, more \
                         than the pattern tile limit of {max_pixels}"
                    )
                }
            }
            Self::FilterLimitExceeded { reason } => write!(
                f,
                "an SVG was left blank: a filter exceeds rendering limits ({reason})"
            ),
            Self::FilterNotDrawn { reason } => {
                write!(f, "a filter in an SVG could not be drawn ({reason})")
            }
            Self::PatternNotDrawn => f.write_str(
                "a pattern in an SVG could not be drawn because its tile rounds to zero pixels",
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_read_as_the_warnings_they_give() {
        // A character cut short.
        let cut = &"<svg>\u{e9}".as_bytes()[..6];
        let utf8 = std::str::from_utf8(cut).unwrap_err();
        assert_eq!(SvgError::from(utf8).to_string(), utf8.to_string());
        let xml = usvg::roxmltree::Document::parse("<svg").unwrap_err();
        assert_eq!(SvgError::from(xml.clone()).to_string(), xml.to_string());
        assert_eq!(
            SvgError::from(usvg::Error::NotAnUtf8Str).to_string(),
            usvg::Error::NotAnUtf8Str.to_string()
        );
        assert_eq!(
            SvgError::from(usvg::Error::InvalidSize).to_string(),
            usvg::Error::InvalidSize.to_string()
        );
        assert_eq!(
            SvgError::TooManyPixels {
                width: 300.0,
                height: 150.5,
                max_pixels: 1000,
            }
            .to_string(),
            "an SVG image of 300×150.5 cannot be drawn within the limit `max_image_pixels` of \
             1000 pixels"
        );
        assert_eq!(
            SvgError::NotDrawable {
                width: 1e9,
                height: 2.0,
            }
            .to_string(),
            "an SVG image of 1000000000×2 cannot be drawn"
        );
    }

    #[test]
    fn a_source_span_error_reads_as_a_warning() {
        assert_eq!(
            SvgError::SourceSpan.to_string(),
            "an SVG image whose outermost element cannot be found in its text"
        );
    }

    #[test]
    fn warnings_read_as_before() {
        assert_eq!(
            SvgWarning::TooManyShapes.to_string(),
            "an SVG was left blank: the SVGs of the document draw more than 4000000 path \
             segments and glyphs, counting what each `<use>` repeats"
        );
        assert_eq!(
            SvgWarning::PixelsUsedUp { max_pixels: 2_500 }.to_string(),
            "an SVG was left blank: it has to be drawn to pixels, and the limit `max_svg_pixels` \
             of 2500 pixels for such drawings is used up"
        );
        assert_eq!(
            SvgWarning::CoordinateLeftOut.to_string(),
            "part of an SVG was left out: it has a coordinate that is not a number, or is too \
             large to draw"
        );
        assert_eq!(
            SvgWarning::ImageOverLimit {
                width: 4000,
                height: 3000,
                max_pixels: 1_000_000,
            }
            .to_string(),
            "an image in an SVG is 4000×3000 pixels, more than the limit `max_image_pixels` of \
             1000000"
        );
    }
}

/// The warnings the image loader records for SVG files, whole, as the user reads them.
#[cfg(test)]
mod loader_tests {
    use crate::images::Images;

    /// The warnings recorded for loading the SVG `bytes` as the image `url`.
    fn warnings(url: &str, bytes: &[u8], limit: impl Fn(Images) -> Images) -> Vec<String> {
        let bytes = bytes.to_vec();
        let load = move |_: &str| Some(bytes.clone());
        let images = limit(Images::new(&load));
        assert!(images.get(url).is_none());
        images.warnings()
    }

    #[test]
    fn a_file_that_is_not_utf8() {
        let mut bytes = b"<svg xmlns='http://www.w3.org/2000/svg'>".to_vec();
        bytes.extend([0xff]);
        bytes.extend(b"</svg>");
        assert_eq!(
            warnings("a.svg", &bytes, |images| images),
            ["could not decode image `a.svg`: invalid utf-8 sequence of 1 bytes from index 40"]
        );
    }

    #[test]
    fn a_file_that_is_not_well_formed() {
        let text = "<svg xmlns='http://www.w3.org/2000/svg'><g></svg>";
        let error = resvg::usvg::roxmltree::Document::parse(text).unwrap_err();
        assert_eq!(
            warnings("b.svg", text.as_bytes(), |images| images),
            [format!("could not decode image `b.svg`: {error}")]
        );
    }

    #[test]
    fn a_file_without_a_size() {
        // Under the unified route, a 0×0 SVG is a valid empty SVG (renders nothing without
        // warning) in a document `Images` loader, while standalone `Image::decode` reports
        // `InvalidSize` because it must produce a non-empty `Image`.
        let text = "<svg xmlns='http://www.w3.org/2000/svg' width='0' height='0'/>";
        assert!(warnings("c.svg", text.as_bytes(), |images| images).is_empty());
        assert_eq!(
            crate::images::Image::decode(text.as_bytes()).unwrap_err(),
            "SVG has an invalid size"
        );
    }

    #[test]
    fn a_file_that_cannot_be_drawn_within_the_limit_on_an_image() {
        let text = "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='20'/>";
        assert_eq!(
            warnings("d.svg", text.as_bytes(), |images| images.with_max_pixels(0)),
            [
                "an SVG was left blank: it cannot be drawn within the limit `max_image_pixels` \
                 of 0 pixels (in the SVG image `d.svg`)"
            ]
        );
    }

    #[test]
    fn a_file_left_blank_when_the_pixels_for_svgs_are_used_up() {
        let text = "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='20'/>";
        assert_eq!(
            warnings("e.svg", text.as_bytes(), |images| images
                .with_max_svg_pixels(1)),
            [
                "an SVG was left blank: it has to be drawn to pixels, and the limit \
                 `max_svg_pixels` of 1 pixels for such drawings is used up (in the SVG image \
                 `e.svg`)"
            ]
        );
    }
}
