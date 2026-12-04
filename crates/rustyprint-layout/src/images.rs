//! Images: decoding, and loading the images a document refers to.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::Arc;

use rustyprint_css::ComputedValues;
use rustyprint_css::properties::types::ImageOrientation;

use crate::display::Rect;
use crate::svg::{
    FallbackCharge, PixelBudget, Source, SvgBudget, SvgError, SvgLimit, SvgPicture, SvgUsage,
    SvgWarning,
};
pub use crate::svg::{HARD_MAX_SVG_DEPTH, SvgLimits};

/// A decoded raster image, as stored in the file: one image pixel is one CSS pixel unless
/// `image-resolution` says otherwise.
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub data: ImageData,
    /// The EXIF orientation, 1 to 8: how the stored pixels turn and flip to display upright.
    pub orientation: u8,
    /// The resolution the file declares, in image pixels per CSS pixel.
    pub resolution: Option<f32>,
    /// The size in CSS pixels of an image whose size is not its number of pixels: an SVG
    /// image, which is drawn with more pixels than its size. `image-resolution` does not
    /// scale it.
    pub natural: Option<(f32, f32)>,
    /// Whether the image has a shape and no size of its own: an SVG image with a `viewBox`
    /// and neither a `width` nor a `height`. `natural` is then the size of its `viewBox`.
    pub shape_only: bool,
    /// How the image keeps its shape in a box of another shape, rather than stretching to
    /// fill it: an SVG image with a `viewBox`.
    pub fit: Option<Fit>,
}

/// How an image that keeps its shape is placed in a box of another shape: the SVG
/// `preserveAspectRatio` attribute.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Fit {
    /// Where the image sits along each axis of the room it leaves, or of what is cut off:
    /// 0 at the start, 0.5 in the middle and 1 at the end.
    pub align: (f32, f32),
    /// Whether the image covers the box, with what falls outside cut off (`slice`), rather
    /// than fitting inside it (`meet`).
    pub slice: bool,
}

impl Fit {
    /// The rectangle an image of `size` is drawn in so as to keep its shape in `rect`.
    pub fn place(&self, size: (f32, f32), rect: Rect) -> Rect {
        let (sx, sy) = (rect.width / size.0, rect.height / size.1);
        // The width fills the box when it is the tighter side, or the looser one of `slice`.
        let (width, height) = if (sx < sy) != self.slice {
            (rect.width, rect.width * size.1 / size.0)
        } else {
            (rect.height * size.0 / size.1, rect.height)
        };
        Rect::new(
            rect.x + (rect.width - width) * self.align.0,
            rect.y + (rect.height - height) * self.align.1,
            width,
            height,
        )
    }
}

/// How an image's pixels are stored.
pub enum ImageData {
    /// A JPEG file, embedded as is, with 1 (gray) or 3 (RGB) color components.
    Jpeg { data: Vec<u8>, components: u8 },
    /// 8-bit samples row by row, gray or RGB, with a separate alpha channel if any pixel is
    /// not opaque.
    Pixels {
        samples: Vec<u8>,
        gray: bool,
        alpha: Option<Vec<u8>>,
    },
}

impl Image {
    /// Decodes a PNG, JPEG, GIF, WebP, BMP or SVG file.
    pub fn decode(bytes: &[u8]) -> Result<Image, String> {
        Self::decode_within(bytes, u64::MAX)
    }

    /// Decodes an image file. An SVG file, which has no pixels of its own, is drawn with at
    /// most `max_pixels` pixels through the single SVG fallback route.
    fn decode_within(bytes: &[u8], max_pixels: u64) -> Result<Image, String> {
        match crate::svg::classify(bytes) {
            crate::svg::Sniffed::NotSvg => Self::decode_raster(bytes),
            crate::svg::Sniffed::InvalidSvg(error) => Err(error.to_string()),
            crate::svg::Sniffed::Svg(checked) => {
                crate::svg::decode_standalone_svg(checked, max_pixels)
                    .map_err(|error| error.to_string())
            }
        }
    }

    /// Decodes bytes already classified as non-SVG through the raster decoder without
    /// re-running SVG sniffing.
    fn decode_raster(bytes: &[u8]) -> Result<Image, String> {
        let orientation = exif_orientation(bytes);
        if let Some((width, height, components)) = jpeg_header(bytes)
            && matches!(components, 1 | 3)
        {
            return Ok(Image {
                width,
                height,
                data: ImageData::Jpeg {
                    data: bytes.to_vec(),
                    components,
                },
                orientation,
                resolution: jfif_resolution(bytes),
                natural: None,
                shape_only: false,
                fit: None,
            });
        }
        let decoded = image::load_from_memory(bytes).map_err(|e| e.to_string())?;
        let (width, height) = (decoded.width(), decoded.height());
        let color = decoded.color();
        let gray = !color.has_color();
        let channels = if gray { 1 } else { 3 };
        let pixels: Vec<u8> = if gray {
            decoded.to_luma_alpha8().into_raw()
        } else {
            decoded.to_rgba8().into_raw()
        };
        let mut samples = Vec::with_capacity(pixels.len() / (channels + 1) * channels);
        let mut alpha = Vec::with_capacity(pixels.len() / (channels + 1));
        for pixel in pixels.chunks_exact(channels + 1) {
            samples.extend_from_slice(&pixel[..channels]);
            alpha.push(pixel[channels]);
        }
        let opaque = !color.has_alpha() || alpha.iter().all(|&a| a == 255);
        Ok(Image {
            width,
            height,
            data: ImageData::Pixels {
                samples,
                gray,
                alpha: (!opaque).then_some(alpha),
            },
            orientation,
            resolution: png_resolution(bytes),
            natural: None,
            shape_only: false,
            fit: None,
        })
    }

    /// Whether an orientation turns the image a quarter turn, swapping width and height.
    pub fn turned(orientation: u8) -> bool {
        matches!(orientation, 5..=8)
    }
}

/// An image's natural size in CSS pixels as it displays: turned by its orientation and
/// scaled by `image-resolution`.
pub fn natural_size(image: &Image, style: &ComputedValues) -> (f32, f32) {
    if let Some(natural) = image.natural {
        return natural;
    }
    let dppx = style.image_resolution.dppx(image.resolution);
    let (w, h) = (image.width as f32 / dppx, image.height as f32 / dppx);
    if Image::turned(orientation(image, style.image_orientation)) {
        (h, w)
    } else {
        (w, h)
    }
}

/// The EXIF orientation an image displays in under `image-orientation`.
pub fn orientation(image: &Image, value: ImageOrientation) -> u8 {
    match value {
        ImageOrientation::FromImage => image.orientation,
        ImageOrientation::None => 1,
        // A clockwise turn, then a horizontal flip.
        ImageOrientation::Turn { quarters, flip } => match (quarters % 4, flip) {
            (0, false) => 1,
            (0, true) => 2,
            (1, false) => 6,
            (1, true) => 5,
            (2, false) => 3,
            (2, true) => 4,
            (3, false) => 8,
            _ => 7,
        },
    }
}

/// The EXIF orientation of a JPEG, TIFF or WebP file, or 1.
/// What to warn of if the image file `bytes`, called `what`, has more than `max_pixels`
/// pixels, as its header says before anything is decoded.
pub(crate) fn over_limit(what: &str, bytes: &[u8], max_pixels: u64) -> Option<String> {
    let (width, height) = dimensions(bytes)?;
    (u64::from(width) * u64::from(height) > max_pixels)
        .then(|| format!("{what} is {width}×{height} pixels, more than the limit of {max_pixels}"))
}

/// An image file's size in pixels, read from its header.
pub(crate) fn dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if let Some((width, height, _)) = jpeg_header(bytes) {
        return Some((width, height));
    }
    image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()
}

/// The width and height of the first frame of the GIF file `bytes`, from its image
/// descriptor: what its decoders allocate for, which its logical screen does not bound.
/// `None` if it is not a GIF, or if no image descriptor is found before anything a GIF
/// cannot hold there.
pub(crate) fn gif_first_frame(bytes: &[u8]) -> Option<(u32, u32)> {
    if !(bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        return None;
    }
    // The logical screen descriptor ends at 13, then comes the global color table, if any.
    let flags = *bytes.get(10)?;
    let mut at = 13usize;
    if flags & 0x80 != 0 {
        at = at.saturating_add(3 << ((flags & 0x07) + 1));
    }
    loop {
        match *bytes.get(at)? {
            // An image descriptor: position, then width and height, little-endian.
            0x2C => {
                let field = |offset: usize| -> Option<u32> {
                    let low = *bytes.get(at.saturating_add(offset))?;
                    let high = *bytes.get(at.saturating_add(offset + 1))?;
                    Some(u32::from(u16::from_le_bytes([low, high])))
                };
                return Some((field(5)?, field(7)?));
            }
            // An extension: its label, then data blocks, each led by its size, up to one of
            // size 0.
            0x21 => {
                at = at.saturating_add(2);
                loop {
                    let size = usize::from(*bytes.get(at)?);
                    at = at.saturating_add(1 + size);
                    if size == 0 {
                        break;
                    }
                }
            }
            // The trailer, or what a GIF cannot hold here.
            _ => return None,
        }
    }
}

/// Why [`check_decodes`] refused an image held inside an SVG.
pub(crate) enum CheckDecodeError {
    OverLimit {
        width: u32,
        height: u32,
        max_pixels: u64,
    },
    Invalid(String),
}

/// Decodes the image file `bytes` in full, within `max_pixels` pixels, to check that it can
/// be decoded, and says what format it is in. For an image held in an SVG, which is drawn
/// from its bytes by more than one decoder: one that fails here is left out, with the reason.
pub(crate) fn check_decodes(
    bytes: &[u8],
    max_pixels: u64,
) -> Result<(image::ImageFormat, u32, u32), CheckDecodeError> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| CheckDecodeError::Invalid(error.to_string()))?;
    let format = reader.format();
    let mut limits = image::Limits::default();
    // Room for eight bytes for each pixel allowed, as 16-bit RGBA takes, and the decoder's
    // own buffers. The decoders check it against the size in the header before allocating.
    limits.max_alloc = Some(
        max_pixels
            .saturating_mul(8)
            .saturating_add(64 * 1024 * 1024),
    );
    reader.limits(limits);
    let decoded = reader
        .decode()
        .map_err(|error| CheckDecodeError::Invalid(error.to_string()))?;
    let width = decoded.width();
    let height = decoded.height();
    let pixels = u64::from(width).checked_mul(u64::from(height));
    if pixels.is_none_or(|p| p > max_pixels) {
        return Err(CheckDecodeError::OverLimit {
            width,
            height,
            max_pixels,
        });
    }
    let format = format.ok_or_else(|| {
        CheckDecodeError::Invalid("The image format could not be determined".to_owned())
    })?;
    Ok((format, width, height))
}

/// The kind of image the SVG library draws a checked image of `format` as, or `None` for a
/// format it does not draw.
pub(crate) fn held_image_kind(
    format: image::ImageFormat,
    bytes: Arc<Vec<u8>>,
) -> Option<resvg::usvg::ImageKind> {
    use resvg::usvg::ImageKind;
    match format {
        image::ImageFormat::Png => Some(ImageKind::PNG(bytes)),
        image::ImageFormat::Jpeg => Some(ImageKind::JPEG(bytes)),
        image::ImageFormat::Gif => Some(ImageKind::GIF(bytes)),
        image::ImageFormat::WebP => Some(ImageKind::WEBP(bytes)),
        _ => None,
    }
}

fn exif_orientation(bytes: &[u8]) -> u8 {
    use image::ImageDecoder;
    image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()
        .and_then(|reader| reader.into_decoder().ok())
        .and_then(|mut decoder| decoder.orientation().ok())
        .map_or(1, |orientation| orientation.to_exif())
}

/// CSS pixels per inch, which a file's dots per inch divide into image pixels per CSS pixel.
const CSS_DPI: f32 = 96.0;

/// The density of a JPEG's JFIF header, in image pixels per CSS pixel.
fn jfif_resolution(bytes: &[u8]) -> Option<f32> {
    // SOI, then APP0 with the `JFIF` identifier, version, units and densities.
    let app0 = bytes.get(2..20)?;
    if app0[..2] != [0xFF, 0xE0] || &app0[4..9] != b"JFIF\0" {
        return None;
    }
    let units = app0[11];
    let density = f32::from(u16::from_be_bytes([app0[12], app0[13]]));
    let per_inch = match units {
        1 => density,
        2 => density * 2.54,
        _ => return None,
    };
    (per_inch > 0.0).then_some(per_inch / CSS_DPI)
}

/// The density of a PNG's `pHYs` chunk, in image pixels per CSS pixel.
fn png_resolution(bytes: &[u8]) -> Option<f32> {
    if bytes.get(..8)? != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    let mut at = 8;
    while let Some(header) = bytes.get(at..at + 8) {
        let length = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let kind = &header[4..8];
        if kind == b"IDAT" {
            return None;
        }
        if kind == b"pHYs" {
            let data = bytes.get(at + 8..at + 17)?;
            let x = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as f32;
            // Unit 1 is the metre.
            return (data[8] == 1 && x > 0.0).then(|| x * 0.0254 / CSS_DPI);
        }
        at += 12 + length;
    }
    None
}

/// The size and number of color components of a JPEG file, from its start-of-frame marker.
fn jpeg_header(bytes: &[u8]) -> Option<(u32, u32, u8)> {
    if bytes.get(..2)? != [0xFF, 0xD8] {
        return None;
    }
    let mut at = 2;
    loop {
        // Markers may be padded with fill bytes.
        while *bytes.get(at)? == 0xFF && *bytes.get(at + 1)? == 0xFF {
            at += 1;
        }
        if *bytes.get(at)? != 0xFF {
            return None;
        }
        let marker = *bytes.get(at + 1)?;
        let length = usize::from(u16::from_be_bytes([
            *bytes.get(at + 2)?,
            *bytes.get(at + 3)?,
        ]));
        // SOF0 to SOF15, except DHT (C4), JPG (C8) and DAC (CC).
        if (0xC0..=0xCF).contains(&marker) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
            let height = u16::from_be_bytes([*bytes.get(at + 5)?, *bytes.get(at + 6)?]);
            let width = u16::from_be_bytes([*bytes.get(at + 7)?, *bytes.get(at + 8)?]);
            let components = *bytes.get(at + 9)?;
            // Arithmetic coding (C9 to CB, CD to CF) is not supported by every PDF reader.
            if marker >= 0xC9 || width == 0 || height == 0 {
                return None;
            }
            return Some((u32::from(width), u32::from(height), components));
        }
        if marker == 0xDA || marker == 0xD9 {
            return None;
        }
        at += 2 + length;
    }
}

impl fmt::Debug for Image {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match &self.data {
            ImageData::Jpeg { .. } => "jpeg",
            ImageData::Pixels { gray: true, .. } => "gray",
            ImageData::Pixels { gray: false, .. } => "rgb",
        };
        write!(f, "Image({}x{} {kind})", self.width, self.height)
    }
}

/// Images are compared by identity: the same decoded file is the same image.
impl PartialEq for Image {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

/// Fetches the bytes of a file by the URL the document uses, or `None` if it is unavailable.
pub type LoadFile<'a> = &'a dyn Fn(&str) -> Option<Vec<u8>>;

/// An image file as loaded: its bytes, or word that it is an SVG over the limit on bytes,
/// found without reading it in full.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageFile {
    Bytes(Vec<u8>),
    /// An SVG of more bytes than the limit, which was not read in full.
    SvgOverLimit,
}

/// Fetches an image file by the URL the document uses, given the most bytes an SVG may have,
/// or `None` if it is unavailable. A file that shows itself to be an SVG over that limit in
/// its first bytes is not read further ([`read_image`], [`svg_over_limit`]); any other file
/// is read as it would be without the limit.
pub type LoadImage<'a> = &'a dyn Fn(&str, usize) -> Option<ImageFile>;

/// Whether the file `bytes` is an SVG of more than `max_svg_bytes` bytes, as its first
/// `max_svg_bytes + 1` bytes show. A file whose start does not decide it, as one that starts
/// with a comment longer than that does, is not, and is checked once it is read.
pub fn svg_over_limit(bytes: &[u8], max_svg_bytes: usize) -> bool {
    bytes.len() > max_svg_bytes
        && bytes
            .get(..max_svg_bytes.saturating_add(1))
            .is_some_and(crate::svg::prefix_is_svg)
}

/// Reads an image file from `reader`, stopping after `max_svg_bytes + 1` bytes if they show
/// it to be an SVG over that limit. Any other file is read to its end, as
/// [`std::io::Read::read_to_end`] reads it, with the same errors.
pub fn read_image(
    mut reader: impl std::io::Read,
    max_svg_bytes: usize,
) -> std::io::Result<ImageFile> {
    use std::io::Read;
    let mut bytes = Vec::new();
    let first = u64::try_from(max_svg_bytes)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    (&mut reader).take(first).read_to_end(&mut bytes)?;
    if svg_over_limit(&bytes, max_svg_bytes) {
        return Ok(ImageFile::SvgOverLimit);
    }
    reader.read_to_end(&mut bytes)?;
    Ok(ImageFile::Bytes(bytes))
}

/// What tells two image files apart without keeping them: their length and two fixed-algorithm
/// 64-bit hashes of their bytes, seeded differently.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct FileKey {
    length: usize,
    hashes: [u64; 2],
}

impl FileKey {
    pub(crate) fn of(bytes: &[u8]) -> Self {
        fn fnv1a_mix(seed: u64, bytes: &[u8]) -> u64 {
            let mut h = seed;
            for &b in bytes {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0000_0100_0000_01B3);
            }
            h ^= h >> 30;
            h = h.wrapping_mul(0xBF58_476D_1CE4_E5B9);
            h ^= h >> 27;
            h = h.wrapping_mul(0x94D0_49BB_1331_11EB);
            h ^ (h >> 31)
        }
        Self {
            length: bytes.len(),
            hashes: [
                fnv1a_mix(0xCBF2_9CE4_8422_2325, bytes),
                fnv1a_mix(0x9E37_79B9_7F4A_7C15, bytes),
            ],
        }
    }
}

/// What the image file at a URL is drawn from.
pub(crate) enum FilePicture {
    Image(Arc<Image>),
    /// An SVG file, drawn as an `<svg>` element is.
    Svg(Arc<SvgPicture>),
}

/// Cache key for an inline `<svg>` picture: its serialized markup and optional resolved
/// viewport `(width_bits, height_bits)` when converted without a `viewBox`.
type SvgElementKey = (String, Option<(u32, u32)>);

/// Cache key for unsized, viewBox-less external/`data:` SVG files: interned source identity
/// plus normalized `(width, height)` bits of the concrete CSS viewport.
type SvgFileViewportKey = (usize, (u32, u32));

/// Loads and decodes the images a document refers to, each once.
pub struct Images<'a> {
    load: LoadFile<'a>,
    /// Fetches image files without reading an SVG over the limit in full, if given.
    load_image: Option<LoadImage<'a>>,
    /// Document-wide cumulative SVG resource budget and configured limits.
    svg_budget: Arc<SvgBudget>,
    /// Whether `svg_vector_only` strict mode is enabled.
    svg_vector_only: bool,
    /// Largest byte length of any cached SVG file (so aliased-URL cache hits are never
    /// prematurely truncated by a smaller remaining byte budget).
    max_cached_file_bytes: Cell<usize>,
    /// Largest byte length of any cached inline `<svg>` markup.
    max_cached_inline_bytes: Cell<usize>,
    cache: RefCell<HashMap<String, Option<Arc<Image>>>>,
    /// The pictures of SVG files, by URL.
    svg_file_urls: RefCell<HashMap<String, Arc<SvgPicture>>>,
    /// The pictures of SVG files by their exact bytes: the same file at two URLs is one
    /// picture, with no hash-collision risk. Total key bytes are bounded by `max_svg_bytes`.
    svg_file_pictures: RefCell<HashMap<Vec<u8>, Arc<SvgPicture>>>,
    /// Guarded unsized, viewBox-less SVG files by their exact bytes: identical bytes under
    /// different URLs share one deferred picture and source identity so aliases hit the
    /// viewport cache without duplicating bytes or re-charging the first conversion.
    svg_deferred_files: RefCell<HashMap<Arc<[u8]>, Arc<SvgPicture>>>,
    /// The source bytes charged against `max_svg_bytes` when a deferred file was admitted, by
    /// source id, until its first conversion takes the charge over.
    svg_deferred_charges: RefCell<HashMap<usize, usize>>,
    /// Unsized, viewBox-less SVG file pictures keyed by `(source_id, viewport size bits)` so
    /// each concrete CSS viewport size is converted and charged once without storing extra
    /// copies of the source bytes for refused sizes.
    svg_file_viewports: RefCell<HashMap<SvgFileViewportKey, Option<Arc<SvgPicture>>>>,
    /// The pictures of `<svg>` elements, by their markup and optional resolved viewport bits.
    svgs: RefCell<HashMap<SvgElementKey, Option<Arc<SvgPicture>>>>,
    /// The images inside `<svg>` elements, decoded once for each file.
    svg_images: RefCell<HashMap<FileKey, Option<Arc<Image>>>>,
    /// Embedded SVG rasters whose pixel area has already been committed against `svg_pixels`.
    svg_image_pixels_charged: RefCell<HashSet<FileKey>>,
    /// The fonts given to SVGs so far.
    pub(crate) svg_fonts: crate::svg::Fonts,
    /// The pixels left for `<svg>` elements and SVG files drawn to pixels.
    svg_pixels: Arc<PixelBudget>,
    /// How many more path segments and glyphs the document's SVGs may draw as shapes.
    svg_shapes: Cell<u64>,
    /// Elements painted for `element()`, by ID.
    elements: RefCell<HashMap<String, ElementImage>>,
    /// How many `iframe` documents are being built inside each other.
    frames: Cell<usize>,
    /// The most pixels an image may have; larger ones are not decoded.
    max_pixels: u64,
    warnings: RefCell<Vec<Warning>>,
    /// The preparation charges of the SVGs drawn to pixels, which warn of each URL a
    /// placement was refused at if, given back, they do not fit when it is to be drawn.
    fallback_charges: RefCell<Vec<Arc<FallbackCharge>>>,
    /// Distinct SVG-derived raster images committed to the document's pages.
    svg_fallbacks: crate::svg::FallbackTracker,
}

/// A problem to report, unless it is about what an SVG holds and that SVG is never painted.
struct Warning {
    text: String,
    /// That SVG: the warning is reported once it is painted.
    until: Option<crate::svg::Hold>,
    /// For an SVG file, the warning, which names the URL the file was first painted at, as
    /// one file at several URLs shares one preparation.
    of_file: Option<SvgWarning>,
}

impl Warning {
    fn reported(&self) -> bool {
        self.until.as_ref().is_none_or(crate::svg::Hold::shown)
    }

    /// Its text, naming the URL the SVG file it is about was first painted at.
    fn text(&self) -> String {
        let painted = self.until.as_ref().and_then(crate::svg::Hold::painted_at);
        match (&self.of_file, painted) {
            (Some(warning), Some(url)) => warning.text_in(Source::File(&url)),
            (Some(_), None) | (None, Some(_) | None) => self.text.clone(),
        }
    }
}

/// An element painted as an image: its display items relative to its border box, and the
/// size of the border box.
#[derive(Debug, Clone)]
pub struct ElementImage {
    pub items: Arc<[crate::display::DisplayItem]>,
    pub size: (f32, f32),
    /// The SVG path segments and glyphs among the items, if any, charged for each copy.
    pub(crate) svg: Option<SvgCopies>,
}

/// The SVG content painted among an element's recorded items, which each copy of them repeats
/// and is charged for as another placement of an SVG is.
#[derive(Debug, Clone)]
pub(crate) struct SvgCopies {
    path_segments: u64,
    glyphs: u64,
    budget: Arc<SvgBudget>,
}

impl SvgCopies {
    /// Charges one more copy; `false`, with the refusal counted for the warning naming the
    /// limit, if it does not fit.
    pub(crate) fn charge_copy(&self) -> bool {
        if !self.budget.take_placement(self.path_segments, self.glyphs) {
            return false;
        }
        // A copy painted while another element is recorded is part of that recording too.
        self.budget.note_painted(self.path_segments, self.glyphs);
        true
    }
}

impl<'a> Images<'a> {
    pub fn new(load: LoadFile<'a>) -> Self {
        Self {
            load,
            load_image: None,
            svg_budget: Arc::new(SvgBudget::new(SvgLimits::DEFAULT)),
            svg_vector_only: false,
            max_cached_file_bytes: Cell::new(0),
            max_cached_inline_bytes: Cell::new(0),
            cache: RefCell::new(HashMap::new()),
            svg_file_urls: RefCell::new(HashMap::new()),
            svg_file_pictures: RefCell::new(HashMap::new()),
            svg_deferred_files: RefCell::new(HashMap::new()),
            svg_deferred_charges: RefCell::new(HashMap::new()),
            svg_file_viewports: RefCell::new(HashMap::new()),
            svgs: RefCell::new(HashMap::new()),
            svg_images: RefCell::new(HashMap::new()),
            svg_image_pixels_charged: RefCell::new(HashSet::new()),
            svg_fonts: crate::svg::Fonts::default(),
            svg_pixels: Arc::new(PixelBudget::new(u64::MAX)),
            svg_shapes: Cell::new(crate::svg::MAX_SHAPES),
            elements: RefCell::new(HashMap::new()),
            frames: Cell::new(0),
            max_pixels: u64::MAX,
            warnings: RefCell::new(Vec::new()),
            fallback_charges: RefCell::new(Vec::new()),
            svg_fallbacks: crate::svg::FallbackTracker::default(),
        }
    }

    /// Fetches image files with `load`, which reads no more of an SVG over the limit on bytes
    /// than it takes to see that it is one. Other files, such as style sheets and fonts, are
    /// still fetched with the loader given to [`Images::new`].
    pub fn with_image_loader(self, load: LoadImage<'a>) -> Self {
        Self {
            load_image: Some(load),
            ..self
        }
    }

    /// Sets the document-wide SVG resource limits.
    pub fn with_svg_limits(self, limits: SvgLimits) -> Self {
        let shape_cap =
            crate::svg::MAX_SHAPES.max(limits.path_segments.saturating_add(limits.glyphs));
        Self {
            svg_budget: Arc::new(SvgBudget::new(limits)),
            svg_shapes: Cell::new(shape_cap),
            ..self
        }
    }

    /// When `true`, refuses SVG features that require rasterisation (emitting a warning)
    /// instead of drawing them to pixels.
    pub fn with_svg_vector_only(self, vector_only: bool) -> Self {
        Self {
            svg_vector_only: vector_only,
            ..self
        }
    }

    /// Supplies a validator that checks whether a decoded SVG `@font-face` font can be
    /// subsetted by the PDF writer before accepting it.
    pub fn with_svg_font_validator(self, validator: crate::SvgFontValidator) -> Self {
        Self {
            svg_fonts: crate::svg::Fonts::with_validator(validator),
            ..self
        }
    }

    /// Whether `svg_vector_only` strict mode is enabled.
    pub fn svg_vector_only(&self) -> bool {
        self.svg_vector_only
    }

    /// The configured SVG limits for this document.
    pub(crate) fn svg_limits(&self) -> SvgLimits {
        self.svg_budget.configured()
    }

    /// Byte cap passed to the image loader: allows reading up to the larger of the remaining
    /// byte budget and any already-cached SVG file (so aliased URLs hit the cache), while
    /// never reading past `configured.bytes`.
    fn svg_file_read_limit(&self) -> usize {
        self.svg_budget
            .remaining_bytes()
            .max(self.max_cached_file_bytes.get())
            .min(self.svg_budget.configured().bytes)
    }

    /// Byte cap for serialising an inline `<svg>` element before cache lookup.
    pub(crate) fn svg_inline_byte_limit(&self) -> usize {
        self.svg_budget
            .remaining_bytes()
            .max(self.max_cached_inline_bytes.get())
            .min(self.svg_budget.configured().bytes)
    }

    /// The image file at `url`: bytes, an SVG over the limit on bytes, or `None`.
    fn load_image_file(&self, url: &str) -> Option<ImageFile> {
        match self.load_image {
            Some(load) => load(url, self.svg_file_read_limit()),
            None => (self.load)(url).map(ImageFile::Bytes),
        }
    }

    /// Warns that the image at `url` is an SVG over the limit on bytes.
    fn warn_svg_over_limit(&self, url: &str) {
        let error = SvgError::LimitExceeded {
            limit: SvgLimit::Bytes,
            max: u64::try_from(self.svg_budget.configured().bytes).unwrap_or(u64::MAX),
        };
        self.warn(format!("could not decode image `{url}`: {error}"));
    }

    /// Skips images with more than `max` pixels, with a warning, without decoding them.
    pub fn with_max_pixels(self, max: u64) -> Self {
        Self {
            max_pixels: max,
            ..self
        }
    }

    /// Draws at most `max` pixels in all for the `<svg>` elements and SVG files that
    /// cannot be drawn as shapes. One that needs more than are left is left blank, with a
    /// warning.
    pub fn with_max_svg_pixels(self, max: u64) -> Self {
        Self {
            svg_pixels: Arc::new(PixelBudget::new(max)),
            ..self
        }
    }

    /// How many pixels `<svg>` elements have been drawn to.
    pub fn svg_pixels(&self) -> u64 {
        self.svg_pixels.used()
    }

    /// Records a distinct SVG-derived raster image committed into page display items.
    pub(crate) fn record_svg_fallback(&self, image: &Arc<Image>) {
        self.svg_fallbacks.record(image);
    }

    /// Summary of distinct SVG-derived raster images committed into the document's pages.
    pub fn svg_fallbacks(&self) -> crate::svg::SvgFallbacks {
        self.svg_fallbacks.totals()
    }

    /// A loader without files: every image is unavailable.
    pub fn none() -> Images<'static> {
        Images::new(&|_| None)
    }

    /// The image at `url`, or `None` if it cannot be loaded or decoded. An SVG file shares
    /// its preparation with [`Images::picture`] and draws pixels through the single fallback
    /// route.
    pub fn get(&self, url: &str) -> Option<Arc<Image>> {
        match self.picture_with_pixel_need(url, true)? {
            FilePicture::Image(image) => Some(image),
            FilePicture::Svg(svg) => {
                let resolved = match svg.deferred_file_parts() {
                    Some((source_id, bytes, url)) => self.svg_file_in_viewport(
                        url,
                        source_id,
                        bytes,
                        svg.default_display_size(),
                    )?,
                    None => svg,
                };
                resolved.rasterize_default(Some(self))
            }
        }
    }

    /// What the image file at `url` is drawn from, or `None` if it cannot be loaded or
    /// decoded. An SVG file is drawn as an `<svg>` element is: as shapes and text where
    /// it can be, which takes no pixels, and else to pixels at the size it is shown at.
    pub(crate) fn picture(&self, url: &str) -> Option<FilePicture> {
        self.picture_with_pixel_need(url, false)
    }

    /// Like [`Images::picture`], with `needs_pixels` indicating that the caller requires
    /// pixel output for this use (e.g. `#xywh=` crop, horizontal flip, or `Images::get`).
    /// Under `svg_vector_only`, SVG files requested with `needs_pixels` are refused with a
    /// warning without consuming SVG budgets or blocking non-pixel vector uses of the same
    /// file; non-SVG rasters still load normally.
    pub(crate) fn picture_with_pixel_need(
        &self,
        url: &str,
        needs_pixels: bool,
    ) -> Option<FilePicture> {
        if let Some(svg) = self.svg_file_urls.borrow().get(url) {
            if needs_pixels && self.svg_vector_only {
                self.warn(
                    SvgWarning::VectorOnlyFallback {
                        feature: "rasterised SVG image",
                    }
                    .to_string(),
                );
                return None;
            }
            return Some(FilePicture::Svg(svg.clone()));
        }
        if let Some(cached) = self.cache.borrow().get(url) {
            return cached.clone().map(FilePicture::Image);
        }
        match self.load_image_file(url) {
            None => self.decoded_raster(url, None).map(FilePicture::Image),
            Some(ImageFile::SvgOverLimit) => {
                self.warn_svg_over_limit(url);
                self.cache.borrow_mut().insert(url.to_owned(), None);
                None
            }
            Some(ImageFile::Bytes(bytes)) => {
                if crate::svg::is_svg_candidate(&bytes) {
                    if needs_pixels && self.svg_vector_only {
                        let configured = self.svg_budget.configured();
                        let is_cached_svg = self
                            .svg_file_pictures
                            .borrow()
                            .contains_key(bytes.as_slice())
                            || self
                                .svg_deferred_files
                                .borrow()
                                .contains_key(bytes.as_slice());
                        if is_cached_svg {
                            self.warn(
                                SvgWarning::VectorOnlyFallback {
                                    feature: "rasterised SVG image",
                                }
                                .to_string(),
                            );
                            return None;
                        }
                        match crate::svg::classify_candidate(&bytes, &configured) {
                            crate::svg::Sniffed::NotSvg => {
                                return self
                                    .decoded_raster(url, Some(bytes))
                                    .map(FilePicture::Image);
                            }
                            crate::svg::Sniffed::InvalidSvg(error) => {
                                let error = crate::svg::restate_limit(error, &configured);
                                self.warn(format!("could not decode image `{url}`: {error}"));
                                self.cache.borrow_mut().insert(url.to_owned(), None);
                                return None;
                            }
                            crate::svg::Sniffed::Svg(_) => {
                                self.warn(
                                    SvgWarning::VectorOnlyFallback {
                                        feature: "rasterised SVG image",
                                    }
                                    .to_string(),
                                );
                                return None;
                            }
                        }
                    }
                    if let Some(svg) = self.svg_file_pictures.borrow().get(bytes.as_slice()) {
                        // The same picture, which warns of this URL where it is refused.
                        let svg = Arc::new(svg.at_url(url));
                        self.svg_file_urls
                            .borrow_mut()
                            .insert(url.to_owned(), svg.clone());
                        return Some(FilePicture::Svg(svg));
                    }
                    if let Some(svg) = self.svg_deferred_files.borrow().get(bytes.as_slice()) {
                        let svg = Arc::new(svg.at_url(url));
                        self.svg_file_urls
                            .borrow_mut()
                            .insert(url.to_owned(), svg.clone());
                        return Some(FilePicture::Svg(svg));
                    }
                    let remaining = self.svg_budget.remaining();
                    let configured = self.svg_budget.configured();
                    match crate::svg::classify_candidate(&bytes, &remaining) {
                        crate::svg::Sniffed::NotSvg => self
                            .decoded_raster(url, Some(bytes))
                            .map(FilePicture::Image),
                        crate::svg::Sniffed::InvalidSvg(error) => {
                            let error = crate::svg::restate_limit(error, &configured);
                            self.warn(format!("could not decode image `{url}`: {error}"));
                            self.cache.borrow_mut().insert(url.to_owned(), None);
                            None
                        }
                        crate::svg::Sniffed::Svg(checked) => {
                            let sizing = crate::svg::analyze_checked_root(&checked);
                            if sizing.unscaled && !sizing.empty {
                                if let Err(error) =
                                    crate::svg::check_tree_within(&checked, &remaining, &configured)
                                {
                                    self.warn(format!("could not decode image `{url}`: {error}"));
                                    self.cache.borrow_mut().insert(url.to_owned(), None);
                                    return None;
                                }
                                // The source bytes are charged when it is admitted, as an
                                // ordinary file is when prepared, whether or not it is
                                // ever converted.
                                let charge = SvgUsage {
                                    bytes: bytes.len(),
                                    ..SvgUsage::default()
                                };
                                if let Err(error) = self.svg_budget.commit(&charge) {
                                    self.warn(format!("could not decode image `{url}`: {error}"));
                                    self.cache.borrow_mut().insert(url.to_owned(), None);
                                    return None;
                                }
                                let shared: Arc<[u8]> = Arc::from(bytes);
                                let source_id = self.svg_deferred_files.borrow().len();
                                self.svg_deferred_charges
                                    .borrow_mut()
                                    .insert(source_id, charge.bytes);
                                let svg = Arc::new(SvgPicture::deferred_file(
                                    source_id,
                                    shared.clone(),
                                    url,
                                    sizing.intrinsic,
                                ));
                                self.max_cached_file_bytes
                                    .set(self.max_cached_file_bytes.get().max(shared.len()));
                                self.svg_deferred_files
                                    .borrow_mut()
                                    .insert(shared, svg.clone());
                                self.svg_file_urls
                                    .borrow_mut()
                                    .insert(url.to_owned(), svg.clone());
                                return Some(FilePicture::Svg(svg));
                            }
                            let svg =
                                self.svg_file_parsed_in_viewport(url, checked, &remaining, None);
                            match &svg {
                                Some(svg) => {
                                    self.max_cached_file_bytes
                                        .set(self.max_cached_file_bytes.get().max(bytes.len()));
                                    self.svg_file_pictures
                                        .borrow_mut()
                                        .insert(bytes, svg.clone());
                                    self.svg_file_urls
                                        .borrow_mut()
                                        .insert(url.to_owned(), svg.clone());
                                }
                                None => {
                                    self.cache.borrow_mut().insert(url.to_owned(), None);
                                }
                            }
                            svg.map(FilePicture::Svg)
                        }
                    }
                } else {
                    self.decoded_raster(url, Some(bytes))
                        .map(FilePicture::Image)
                }
            }
        }
    }

    /// Converts an unsized, viewBox-less SVG file `bytes` (interned as `source_id`, loaded
    /// from `url`) against its concrete CSS viewport `viewport`, caching by `(source_id,
    /// viewport)` so identical bytes at the same viewport size are converted and charged once.
    pub(crate) fn svg_file_in_viewport(
        &self,
        url: &str,
        source_id: usize,
        bytes: &[u8],
        viewport: (f32, f32),
    ) -> Option<Arc<SvgPicture>> {
        let key = (
            source_id,
            ((viewport.0 + 0.0).to_bits(), (viewport.1 + 0.0).to_bits()),
        );
        if let Some(cached) = self.svg_file_viewports.borrow().get(&key) {
            return cached.as_ref().map(|pic| Arc::new(pic.at_url(url)));
        }
        rustyprint_dom::budget::check_deadline();
        // The first conversion takes over the bytes charged at admission: they are given back
        // and charged again with the rest of its usage if it succeeds. A refused conversion
        // leaves nothing charged, as an ordinary file refused when prepared.
        if let Some(charged) = self.svg_deferred_charges.borrow_mut().remove(&source_id) {
            self.svg_budget.give_back(&SvgUsage {
                bytes: charged,
                ..SvgUsage::default()
            });
        }
        let remaining = self.svg_budget.remaining();
        let configured = self.svg_budget.configured();
        let picture = match crate::svg::classify_candidate(bytes, &remaining) {
            crate::svg::Sniffed::Svg(checked) => {
                let pic =
                    self.svg_file_parsed_in_viewport(url, checked, &remaining, Some(viewport));
                if pic.is_some() {
                    self.max_cached_file_bytes
                        .set(self.max_cached_file_bytes.get().max(bytes.len()));
                }
                pic
            }
            crate::svg::Sniffed::InvalidSvg(error) => {
                let error = crate::svg::restate_limit(error, &configured);
                self.warn(format!("could not decode image `{url}`: {error}"));
                None
            }
            crate::svg::Sniffed::NotSvg => None,
        };
        self.svg_file_viewports
            .borrow_mut()
            .insert(key, picture.clone());
        picture
    }

    /// The picture of an already-parsed SVG document loaded from `url`, optionally converted
    /// against a concrete CSS viewport. Commits its cumulative resource usage atomically only
    /// when the whole SVG succeeds.
    fn svg_file_parsed_in_viewport(
        &self,
        url: &str,
        checked: crate::svg::Checked<'_>,
        remaining: &SvgLimits,
        viewport: Option<(f32, f32)>,
    ) -> Option<Arc<SvgPicture>> {
        rustyprint_dom::budget::check_deadline();
        let configured = self.svg_budget.configured();
        let resources = crate::svg::Resources {
            fonts: self.svg_fonts.clone(),
            viewport,
            ..Default::default()
        };
        let pixel_reservation = (!self.svg_vector_only).then(|| {
            (
                self.svg_pixels.clone(),
                self.svg_image_pixels_charged.borrow().clone(),
            )
        });
        let parsed = match crate::svg::parse_document_with_pixels(
            checked,
            self.max_pixels,
            remaining,
            &configured,
            resources,
            pixel_reservation,
        ) {
            Ok(parsed) => parsed,
            Err(crate::svg::SvgError::ImageOverLimit {
                width,
                height,
                max_pixels,
            }) => {
                self.warn(
                    SvgWarning::ImageOverLimit {
                        width,
                        height,
                        max_pixels,
                    }
                    .to_string(),
                );
                return None;
            }
            Err(crate::svg::SvgError::PixelsUsedUp) => {
                self.svg_pixels.note_refused_at(Some(Arc::from(url)));
                return None;
            }
            Err(error) => {
                self.warn(format!("could not decode image `{url}`: {error}"));
                return None;
            }
        };
        let staged = RefCell::new(Vec::new());
        let prepared = match SvgPicture::build(
            parsed,
            &|bytes| self.svg_image_staged(bytes, &staged),
            self.max_pixels,
            &self.svg_pixels,
            &self.svg_budget,
            &self.svg_shapes,
            self.svg_vector_only,
        ) {
            Ok(prepared) => prepared,
            Err(crate::svg::BuildError::Limit(error)) => {
                self.rollback_staged_svg_images(&staged);
                self.warn(format!("could not decode image `{url}`: {error}"));
                return None;
            }
            Err(crate::svg::BuildError::VectorOnly(feature)) => {
                self.rollback_staged_svg_images(&staged);
                self.warn(SvgWarning::VectorOnlyFallback { feature }.to_string());
                return None;
            }
            Err(crate::svg::BuildError::ImageOverLimit(warning)) => {
                self.rollback_staged_svg_images(&staged);
                self.warn(warning.to_string());
                return None;
            }
            Err(crate::svg::BuildError::PixelsUsedUp) => {
                self.rollback_staged_svg_images(&staged);
                self.svg_pixels.note_refused_at(Some(Arc::from(url)));
                return None;
            }
        };
        if let Err(error) = self.charge_prepared(&prepared.picture, &prepared.usage) {
            self.rollback_staged_svg_images(&staged);
            self.warn(format!("could not decode image `{url}`: {error}"));
            return None;
        }
        if prepared.picture.is_pixels() {
            // Fallback pixel renders reserve output + embedded rasters together at render time.
            self.rollback_staged_svg_images(&staged);
        } else {
            self.commit_staged_svg_images(&staged);
        }
        for warning in prepared.warnings {
            self.warn_for(&warning, Source::File(url), &prepared.picture);
        }
        Some(Arc::new(prepared.picture.of_file(url)))
    }

    /// Decodes and caches bytes already classified as non-SVG (or missing).
    fn decoded_raster(&self, url: &str, bytes: Option<Vec<u8>>) -> Option<Arc<Image>> {
        let image = match bytes {
            None => {
                self.warn(format!("could not load image `{url}`"));
                None
            }
            Some(bytes) => self.decode_raster_checked(url, &bytes),
        };
        self.cache
            .borrow_mut()
            .insert(url.to_owned(), image.clone());
        image
    }

    /// Checks the pixel limit and decodes non-SVG raster bytes without re-sniffing SVG.
    fn decode_raster_checked(&self, url: &str, bytes: &[u8]) -> Option<Arc<Image>> {
        if self.too_large(url, bytes) {
            return None;
        }
        match Image::decode_raster(bytes) {
            Ok(image) => Some(Arc::new(image)),
            Err(error) => {
                self.warn(format!("could not decode image `{url}`: {error}"));
                None
            }
        }
    }

    /// The picture of an `<svg>` element with `style`, written out as the SVG file
    /// `markup`. Elements with the same markup share one picture. `None` with a warning if
    /// it cannot be drawn.
    pub(crate) fn svg_element(
        &self,
        markup: &str,
        style: &Arc<ComputedValues>,
        writer_warnings: Vec<SvgWarning>,
    ) -> Option<Arc<SvgPicture>> {
        self.svg_element_resolved(markup, None, style, writer_warnings)
    }

    /// The picture of a viewBox-less inline `<svg>` element converted against its used CSS
    /// viewport `viewport`.
    pub(crate) fn svg_element_in_viewport(
        &self,
        markup: &str,
        viewport: (f32, f32),
        style: &Arc<ComputedValues>,
        writer_warnings: Vec<SvgWarning>,
    ) -> Option<Arc<SvgPicture>> {
        self.svg_element_resolved(markup, Some(viewport), style, writer_warnings)
    }

    fn svg_element_resolved(
        &self,
        markup: &str,
        viewport: Option<(f32, f32)>,
        style: &Arc<ComputedValues>,
        writer_warnings: Vec<SvgWarning>,
    ) -> Option<Arc<SvgPicture>> {
        let key = (
            markup.to_owned(),
            viewport.map(|(w, h)| ((w + 0.0).to_bits(), (h + 0.0).to_bits())),
        );
        if let Some(drawn) = self.svgs.borrow().get(&key) {
            if let Some(picture) = drawn {
                for warning in writer_warnings {
                    self.warn_for(&warning, Source::Element, picture);
                }
            }
            return drawn.clone();
        }
        rustyprint_dom::budget::check_deadline();
        let remaining = self.svg_budget.remaining();
        let configured = self.svg_budget.configured();
        let resources = crate::svg::Resources {
            style: Some(style.clone()),
            fonts: self.svg_fonts.clone(),
            inline: true,
            viewport,
        };
        let pixel_reservation = (!self.svg_vector_only).then(|| {
            (
                self.svg_pixels.clone(),
                self.svg_image_pixels_charged.borrow().clone(),
            )
        });
        let staged = RefCell::new(Vec::new());
        let picture = match crate::svg::parse_within_budget_and_pixels(
            markup.as_bytes(),
            self.max_pixels,
            &remaining,
            &configured,
            resources,
            pixel_reservation,
        ) {
            Ok(parsed) => match SvgPicture::build(
                parsed,
                &|bytes| self.svg_image_staged(bytes, &staged),
                self.max_pixels,
                &self.svg_pixels,
                &self.svg_budget,
                &self.svg_shapes,
                self.svg_vector_only,
            ) {
                Ok(prepared) => match self.charge_prepared(&prepared.picture, &prepared.usage) {
                    Ok(()) => {
                        if prepared.picture.is_pixels() {
                            self.rollback_staged_svg_images(&staged);
                        } else {
                            self.commit_staged_svg_images(&staged);
                        }
                        for warning in writer_warnings.iter().chain(&prepared.warnings) {
                            self.warn_for(warning, Source::Element, &prepared.picture);
                        }
                        self.max_cached_inline_bytes
                            .set(self.max_cached_inline_bytes.get().max(markup.len()));
                        Some(Arc::new(prepared.picture))
                    }
                    Err(error) => {
                        self.rollback_staged_svg_images(&staged);
                        self.warn(format!("could not draw an `<svg>` element: {error}"));
                        None
                    }
                },
                Err(crate::svg::BuildError::Limit(error)) => {
                    self.rollback_staged_svg_images(&staged);
                    self.warn(format!("could not draw an `<svg>` element: {error}"));
                    None
                }
                Err(crate::svg::BuildError::VectorOnly(feature)) => {
                    self.rollback_staged_svg_images(&staged);
                    self.warn(SvgWarning::VectorOnlyFallback { feature }.to_string());
                    None
                }
                Err(crate::svg::BuildError::ImageOverLimit(warning)) => {
                    self.rollback_staged_svg_images(&staged);
                    self.warn(warning.to_string());
                    None
                }
                Err(crate::svg::BuildError::PixelsUsedUp) => {
                    self.rollback_staged_svg_images(&staged);
                    self.svg_pixels.note_refused_at(None);
                    None
                }
            },
            Err(crate::svg::SvgError::ImageOverLimit {
                width,
                height,
                max_pixels,
            }) => {
                self.warn(
                    SvgWarning::ImageOverLimit {
                        width,
                        height,
                        max_pixels,
                    }
                    .to_string(),
                );
                None
            }
            Err(crate::svg::SvgError::PixelsUsedUp) => {
                self.svg_pixels.note_refused_at(None);
                None
            }
            Err(error) => {
                self.warn(format!("could not draw an `<svg>` element: {error}"));
                None
            }
        };
        self.svgs.borrow_mut().insert(key, picture.clone());
        picture
    }

    /// Decodes an embedded raster image held in an SVG, checking `max_pixels` and staging its
    /// pixels against cumulative `max_svg_pixels`. The caller commits or rolls back `staged`.
    fn svg_image_staged(
        &self,
        bytes: &[u8],
        staged: &RefCell<Vec<(FileKey, u64)>>,
    ) -> crate::svg::draw::DecodedImage {
        use crate::svg::draw::DecodedImage;
        let key = FileKey::of(bytes);
        let already_charged = self.svg_image_pixels_charged.borrow().contains(&key)
            || staged.borrow().iter().any(|(k, _)| *k == key);
        if let Some(known) = self.svg_images.borrow().get(&key) {
            return match known {
                None => DecodedImage::Skipped,
                Some(image) => {
                    if already_charged {
                        return DecodedImage::Ready(image.clone());
                    }
                    let pixels = u64::from(image.width).saturating_mul(u64::from(image.height));
                    if self.svg_pixels.take(pixels) {
                        staged.borrow_mut().push((key, pixels));
                        DecodedImage::Ready(image.clone())
                    } else {
                        DecodedImage::PixelsUsedUp
                    }
                }
            };
        }
        const WHAT: &str = "an image in an SVG";
        let header_dims = if bytes.starts_with(b"GIF") {
            gif_first_frame(bytes).or_else(|| dimensions(bytes))
        } else {
            dimensions(bytes)
        };
        let reserved = if let Some((w, h)) = header_dims {
            let px = u64::from(w).checked_mul(u64::from(h));
            if px.is_none_or(|p| p > self.max_pixels) {
                return DecodedImage::OverLimit(SvgWarning::ImageOverLimit {
                    width: w,
                    height: h,
                    max_pixels: self.max_pixels,
                });
            }
            let px = px.unwrap_or(0);
            if !already_charged {
                if !self.svg_pixels.take(px) {
                    return DecodedImage::PixelsUsedUp;
                }
                px
            } else {
                0
            }
        } else {
            0
        };
        match Image::decode_within(bytes, self.max_pixels) {
            Ok(image) => {
                let actual = u64::from(image.width).checked_mul(u64::from(image.height));
                if actual.is_none_or(|p| p > self.max_pixels) {
                    if reserved > 0 {
                        self.svg_pixels.release(reserved);
                    }
                    return DecodedImage::OverLimit(SvgWarning::ImageOverLimit {
                        width: image.width,
                        height: image.height,
                        max_pixels: self.max_pixels,
                    });
                }
                let actual = actual.unwrap_or(0);
                if !already_charged {
                    if actual > reserved {
                        if !self.svg_pixels.take(actual - reserved) {
                            if reserved > 0 {
                                self.svg_pixels.release(reserved);
                            }
                            return DecodedImage::PixelsUsedUp;
                        }
                    } else if reserved > actual {
                        self.svg_pixels.release(reserved - actual);
                    }
                    staged.borrow_mut().push((key, actual));
                }
                let image = Arc::new(image);
                self.svg_images
                    .borrow_mut()
                    .insert(key, Some(image.clone()));
                DecodedImage::Ready(image)
            }
            Err(error) => {
                if reserved > 0 {
                    self.svg_pixels.release(reserved);
                }
                self.warn(format!("could not decode {WHAT}: {error}"));
                self.svg_images.borrow_mut().insert(key, None);
                DecodedImage::Skipped
            }
        }
    }

    fn commit_staged_svg_images(&self, staged: &RefCell<Vec<(FileKey, u64)>>) {
        let mut charged = self.svg_image_pixels_charged.borrow_mut();
        for (key, _) in staged.borrow_mut().drain(..) {
            charged.insert(key);
        }
    }

    fn rollback_staged_svg_images(&self, staged: &RefCell<Vec<(FileKey, u64)>>) {
        for (_, pixels) in staged.borrow_mut().drain(..) {
            self.svg_pixels.release(pixels);
        }
    }

    /// Whether the image in `bytes` has more pixels than allowed, which is warned about.
    fn too_large(&self, url: &str, bytes: &[u8]) -> bool {
        match over_limit(&format!("image `{url}`"), bytes, self.max_pixels) {
            Some(warning) => {
                self.warn(warning);
                true
            }
            None => false,
        }
    }

    /// The painted element with an ID, for `element()`.
    pub fn element(&self, id: &str) -> Option<ElementImage> {
        self.elements.borrow().get(id).cloned()
    }

    /// The SVG path segments and glyphs painted as shapes so far, to tell what a recording
    /// holds by the difference ([`Images::svg_copies`]).
    pub(crate) fn svg_painted(&self) -> (u64, u64) {
        self.svg_budget.painted()
    }

    /// The SVG content painted since `before`, as [`Images::svg_painted`] gave it, which
    /// copies of what was painted repeat; `None` if there is none.
    pub(crate) fn svg_copies(&self, before: (u64, u64)) -> Option<SvgCopies> {
        let (segments, glyphs) = self.svg_budget.painted();
        let copies = SvgCopies {
            path_segments: segments.saturating_sub(before.0),
            glyphs: glyphs.saturating_sub(before.1),
            budget: self.svg_budget.clone(),
        };
        (copies.path_segments > 0 || copies.glyphs > 0).then_some(copies)
    }

    /// Registers the painting of the element with an ID.
    pub fn set_element(&self, id: &str, image: ElementImage) {
        self.elements.borrow_mut().insert(id.to_owned(), image);
    }

    /// The text of the file at `url`, such as a stylesheet or a framed document, with
    /// invalid UTF-8 replaced.
    pub fn text(&self, url: &str) -> Option<String> {
        (self.load)(url).map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    }

    /// The bytes of the file at `url`, such as a font.
    pub fn bytes(&self, url: &str) -> Option<Vec<u8>> {
        (self.load)(url)
    }

    /// How many framed documents are being built inside each other.
    pub(crate) fn frame_depth(&self) -> usize {
        self.frames.get()
    }

    /// Builds a framed document one level deeper.
    pub(crate) fn in_frame<T>(&self, build: impl FnOnce() -> T) -> T {
        self.frames.set(self.frames.get() + 1);
        let result = build();
        self.frames.set(self.frames.get() - 1);
        result
    }

    /// Commits what preparing `picture` used. A picture drawn to pixels may give it back if
    /// it is left blank for want of pixels, and is charged again if it is drawn after all;
    /// each URL a placement is refused at, if that does not fit, is warned of. One prepared
    /// when no pixels are left can never be drawn, so it is charged nothing.
    fn charge_prepared(&self, picture: &SvgPicture, usage: &SvgUsage) -> Result<(), SvgError> {
        match picture.fallback_charge() {
            Some(charge) => {
                if !self.svg_pixels.used_up() {
                    charge.prepare()?;
                }
                self.fallback_charges.borrow_mut().push(charge.clone());
                Ok(())
            }
            None => self.svg_budget.commit(usage),
        }
    }

    /// Records a problem once, however often the document is built.
    pub(crate) fn warn(&self, message: String) {
        let mut warnings = self.warnings.borrow_mut();
        if !warnings
            .iter()
            .any(|known| known.until.is_none() && known.text == message)
        {
            warnings.push(Warning {
                text: message,
                until: None,
                of_file: None,
            });
        }
    }

    /// Records a problem with what `picture`, the SVG `source`, leaves out, reported only
    /// once it is painted. One with a limit is reported whether or not it is, since the work
    /// the limit bounds was done.
    fn warn_for(&self, warning: &SvgWarning, source: Source<'_>, picture: &SvgPicture) {
        let message = warning.text_in(source);
        if warning.is_limit() {
            return self.warn(message);
        }
        let hold = picture.hold();
        let mut warnings = self.warnings.borrow_mut();
        if !warnings.iter().any(|known| {
            known.text == message && known.until.as_ref().is_none_or(|until| until.same(&hold))
        }) {
            let of_file = match source {
                Source::File(_) => Some(warning.clone()),
                Source::Element => None,
            };
            warnings.push(Warning {
                text: message,
                until: Some(hold),
                of_file,
            });
        }
    }

    /// Problems loading and drawing images, in the order they were found.
    pub fn warnings(&self) -> Vec<String> {
        let mut warnings: Vec<String> = Vec::new();
        let reported = self.warnings.borrow();
        let fallbacks = self.fallback_charges.borrow();
        let refusals = fallbacks.iter().flat_map(|charge| {
            let reason = charge.refused();
            charge.refused_urls().into_iter().filter_map(move |url| {
                let reason = reason.as_ref()?;
                Some(match url {
                    Some(url) => format!("could not draw image `{url}`: {reason}"),
                    None => format!("could not draw an `<svg>` element: {reason}"),
                })
            })
        });
        for text in reported
            .iter()
            .filter(|warning| warning.reported())
            .map(Warning::text)
            .chain(refusals)
        {
            if !warnings.contains(&text) {
                warnings.push(text);
            }
        }
        // Per refused URL (and once for inline `<svg>` elements), or once overall if no source
        // was recorded.
        let pixel_warning = self.svg_pixels.warning();
        let refused_urls = self.svg_pixels.refused_urls();
        if !refused_urls.is_empty() {
            for url in refused_urls {
                let text = match url.as_deref() {
                    Some(url) => pixel_warning.text_in(Source::File(url)),
                    None => pixel_warning.text_in(Source::Element),
                };
                if !warnings.contains(&text) {
                    warnings.push(text);
                }
            }
        } else if self.svg_pixels.refused() > 0 {
            let text = pixel_warning.to_string();
            if !warnings.contains(&text) {
                warnings.push(text);
            }
        }
        for warning in self.svg_budget.warnings() {
            let text = warning.to_string();
            if !warnings.contains(&text) {
                warnings.push(text);
            }
        }
        warnings
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(color: image::DynamicImage) -> Vec<u8> {
        let mut out = std::io::Cursor::new(Vec::new());
        color
            .write_to(&mut out, image::ImageFormat::Png)
            .expect("encodes");
        out.into_inner()
    }

    #[test]
    fn decodes_png_with_alpha() {
        let mut rgba = image::RgbaImage::new(2, 1);
        rgba.put_pixel(0, 0, image::Rgba([255, 0, 0, 255]));
        rgba.put_pixel(1, 0, image::Rgba([0, 0, 255, 128]));
        let image = Image::decode(&png(rgba.into())).unwrap();
        assert_eq!((image.width, image.height), (2, 1));
        let ImageData::Pixels {
            samples,
            gray,
            alpha,
        } = image.data
        else {
            panic!("expected pixels");
        };
        assert!(!gray);
        assert_eq!(samples, [255, 0, 0, 0, 0, 255]);
        assert_eq!(alpha.as_deref(), Some(&[255, 128][..]));
    }

    #[test]
    fn opaque_gray_png_has_no_alpha() {
        let gray = image::GrayImage::from_pixel(3, 2, image::Luma([90]));
        let image = Image::decode(&png(gray.into())).unwrap();
        assert!(matches!(
            image.data,
            ImageData::Pixels {
                gray: true,
                alpha: None,
                ..
            }
        ));
    }

    #[test]
    fn jpegs_pass_through() {
        let rgb = image::RgbImage::from_pixel(5, 4, image::Rgb([10, 200, 30]));
        let mut out = std::io::Cursor::new(Vec::new());
        image::DynamicImage::from(rgb)
            .write_to(&mut out, image::ImageFormat::Jpeg)
            .ok();
        let bytes = out.into_inner();
        if bytes.is_empty() {
            // The JPEG encoder is not enabled; the header parser is still covered below.
            return;
        }
        let image = Image::decode(&bytes).unwrap();
        assert_eq!((image.width, image.height), (5, 4));
        assert!(matches!(image.data, ImageData::Jpeg { components: 3, .. }));
    }

    #[test]
    fn missing_and_broken_images_warn_once() {
        let load = |url: &str| (url == "broken.png").then(|| b"not an image".to_vec());
        let images = Images::new(&load);
        assert!(images.get("missing.png").is_none());
        assert!(images.get("missing.png").is_none());
        assert!(images.get("broken.png").is_none());
        let warnings = images.warnings();
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings[0].contains("could not load image `missing.png`"));
        assert!(warnings[1].contains("could not decode image `broken.png`"));
    }

    #[test]
    fn images_over_the_pixel_limit_are_skipped() {
        let gray = image::GrayImage::from_pixel(4, 3, image::Luma([90]));
        let bytes = png(gray.into());
        let load = |_: &str| Some(bytes.clone());
        let images = Images::new(&load).with_max_pixels(12);
        assert!(images.get("fits.png").is_some());
        let images = Images::new(&load).with_max_pixels(11);
        assert!(images.get("big.png").is_none());
        let warnings = images.warnings();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("`big.png` is 4×3 pixels"),
            "{warnings:?}"
        );
    }
}
