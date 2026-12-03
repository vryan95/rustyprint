//! Why an SVG cannot be drawn, and what was left out of one that is. Each is shown to the
//! user as a warning, in the words its `Display` gives.

use std::fmt;

use resvg::usvg;

use super::limits::MAX_SHAPES;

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
    #[error("an SVG image of {width}×{height} cannot be drawn within {max_pixels} pixels")]
    TooManyPixels {
        width: f32,
        height: f32,
        max_pixels: u64,
    },
    /// No pixels could be made to draw it to.
    #[error("an SVG image of {width}×{height} cannot be drawn")]
    NotDrawable { width: f32, height: f32 },
    /// The pixels it may be drawn to were all taken.
    #[error("an SVG image without pixels to draw it to")]
    NoPixels,
}

/// What was left out of an SVG that is drawn, or why one was left blank.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum SvgWarning {
    /// The SVGs of the document draw more path segments and glyphs than [`MAX_SHAPES`], and
    /// this one was left blank.
    TooManyShapes,
    /// The pixels the SVGs of the document may be drawn to, `max_pixels` of them, are used
    /// up, and a drawing was left blank.
    PixelsUsedUp { max_pixels: u64 },
    /// Something with a coordinate that is not a number, or too large to draw, was left out.
    CoordinateLeftOut,
    /// An image the SVG holds has more pixels than an image may have, and was left out.
    ImageOverLimit {
        width: u32,
        height: u32,
        max_pixels: u64,
    },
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
                "an SVG was left blank: it has to be drawn to pixels, and the limit of \
                 {max_pixels} pixels for such drawings is used up"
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
                "an image in an SVG is {width}×{height} pixels, more than the limit of \
                 {max_pixels}"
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
            "an SVG image of 300×150.5 cannot be drawn within 1000 pixels"
        );
        assert_eq!(
            SvgError::NotDrawable {
                width: 1e9,
                height: 2.0,
            }
            .to_string(),
            "an SVG image of 1000000000×2 cannot be drawn"
        );
        assert_eq!(
            SvgError::NoPixels.to_string(),
            "an SVG image without pixels to draw it to"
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
            "an SVG was left blank: it has to be drawn to pixels, and the limit of 2500 \
             pixels for such drawings is used up"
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
            "an image in an SVG is 4000×3000 pixels, more than the limit of 1000000"
        );
    }
}
