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
    /// The positions the XML parser gives for the outermost element and its first child do
    /// not mark out that element's start tag in the text, as for a child that an entity
    /// declared before it expands to.
    #[error("an SVG image whose outermost element cannot be found in its text")]
    SourceSpan,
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
        let text = "<svg xmlns='http://www.w3.org/2000/svg' width='0' height='0'/>";
        assert_eq!(
            warnings("c.svg", text.as_bytes(), |images| images),
            ["could not decode image `c.svg`: SVG has an invalid size"]
        );
    }

    #[test]
    fn a_file_that_cannot_be_drawn_within_the_limit_on_an_image() {
        let text = "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='20'/>";
        assert_eq!(
            warnings("d.svg", text.as_bytes(), |images| images.with_max_pixels(0)),
            [
                "could not decode image `d.svg`: an SVG image of 100×20 cannot be drawn within 0 pixels"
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
                "an SVG was left blank: it has to be drawn to pixels, and the limit of 1 pixels \
                 for such drawings is used up"
            ]
        );
    }
}
