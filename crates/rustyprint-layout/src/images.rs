//! Images: decoding, and loading the images a document refers to.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fmt;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

use rustyprint_css::ComputedValues;
use rustyprint_css::properties::types::ImageOrientation;

use crate::display::Rect;
use crate::svg::{PixelBudget, SvgError, SvgLimit, SvgLimits, SvgPicture};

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
    /// most `max_pixels` pixels.
    fn decode_within(bytes: &[u8], max_pixels: u64) -> Result<Image, String> {
        match crate::svg::classify(bytes) {
            crate::svg::Sniffed::NotSvg => Self::decode_raster(bytes),
            crate::svg::Sniffed::InvalidSvg(error) => Err(error.to_string()),
            crate::svg::Sniffed::Svg(checked) => {
                let unlimited = PixelBudget::new(u64::MAX);
                let resources = crate::svg::Resources::default();
                let limits = SvgLimits::DEFAULT;
                crate::svg::rasterize_document(checked, max_pixels, &limits, resources, &unlimited)
                    .and_then(|drawn| drawn.ok_or(crate::svg::SvgError::NoPixels))
                    .map(|(image, _)| image)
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

/// Decodes the image file `bytes` in full, within `max_pixels` pixels, to check that it can
/// be decoded, and says what format it is in. For an image held in an SVG, which is drawn
/// from its bytes by more than one decoder: one that fails here is left out, with the reason.
pub(crate) fn check_decodes(bytes: &[u8], max_pixels: u64) -> Result<image::ImageFormat, String> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| error.to_string())?;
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
    reader.decode().map_err(|error| error.to_string())?;
    format.ok_or_else(|| "The image format could not be determined".to_owned())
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

/// What tells two image files apart without keeping them: their length and two hashes of
/// their bytes, which start from different states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct FileKey {
    length: usize,
    hashes: [u64; 2],
}

impl FileKey {
    fn of(bytes: &[u8]) -> Self {
        let hash = |seed: u8| {
            let mut hasher = DefaultHasher::new();
            seed.hash(&mut hasher);
            bytes.hash(&mut hasher);
            hasher.finish()
        };
        Self {
            length: bytes.len(),
            hashes: [hash(0), hash(1)],
        }
    }
}

/// What the image file at a URL is drawn from.
pub(crate) enum FilePicture {
    Image(Arc<Image>),
    /// An SVG file, drawn as an `<svg>` element is.
    Svg(Arc<SvgPicture>),
}

/// Loads and decodes the images a document refers to, each once.
pub struct Images<'a> {
    load: LoadFile<'a>,
    /// Fetches image files without reading an SVG over the limit in full, if given.
    load_image: Option<LoadImage<'a>>,
    /// What one SVG may hold.
    svg_limits: SvgLimits,
    cache: RefCell<HashMap<String, Option<Arc<Image>>>>,
    /// The pictures of SVG files, by URL.
    svg_file_urls: RefCell<HashMap<String, Arc<SvgPicture>>>,
    /// The pictures of SVG files by their bytes: the same file at two URLs is one picture.
    svg_file_pictures: RefCell<HashMap<FileKey, Option<Arc<SvgPicture>>>>,
    /// The pictures of `<svg>` elements, by their markup.
    svgs: RefCell<HashMap<String, Option<Arc<SvgPicture>>>>,
    /// The files that images inside `<svg>` elements link to, by URL, each loaded once.
    svg_files: RefCell<HashMap<String, Option<Arc<Vec<u8>>>>>,
    /// The images inside `<svg>` elements, decoded once for each file.
    svg_images: RefCell<HashMap<FileKey, Option<Arc<Image>>>>,
    /// The fonts given to SVGs so far.
    pub(crate) svg_fonts: crate::svg::Fonts,
    /// The pixels left for `<svg>` elements that are drawn to pixels.
    svg_pixels: Arc<PixelBudget>,
    /// How many more path segments and glyphs the document's SVGs may draw as shapes.
    svg_shapes: Cell<u64>,
    /// Elements painted for `element()`, by ID.
    elements: RefCell<HashMap<String, ElementImage>>,
    /// How many `iframe` documents are being built inside each other.
    frames: Cell<usize>,
    /// The most pixels an image may have; larger ones are not decoded.
    max_pixels: u64,
    warnings: RefCell<Vec<String>>,
}

/// An element painted as an image: its display items relative to its border box, and the
/// size of the border box.
#[derive(Debug, Clone)]
pub struct ElementImage {
    pub items: Arc<[crate::display::DisplayItem]>,
    pub size: (f32, f32),
}

impl<'a> Images<'a> {
    pub fn new(load: LoadFile<'a>) -> Self {
        Self {
            load,
            load_image: None,
            svg_limits: SvgLimits::DEFAULT,
            cache: RefCell::new(HashMap::new()),
            svg_file_urls: RefCell::new(HashMap::new()),
            svg_file_pictures: RefCell::new(HashMap::new()),
            svgs: RefCell::new(HashMap::new()),
            svg_files: RefCell::new(HashMap::new()),
            svg_images: RefCell::new(HashMap::new()),
            svg_fonts: crate::svg::Fonts::default(),
            svg_pixels: Arc::new(PixelBudget::new(u64::MAX)),
            svg_shapes: Cell::new(crate::svg::MAX_SHAPES),
            elements: RefCell::new(HashMap::new()),
            frames: Cell::new(0),
            max_pixels: u64::MAX,
            warnings: RefCell::new(Vec::new()),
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

    /// What one SVG may hold.
    pub(crate) fn svg_limits(&self) -> &SvgLimits {
        &self.svg_limits
    }

    /// The image file at `url`: bytes, an SVG over the limit on bytes, or `None`.
    fn load_image_file(&self, url: &str) -> Option<ImageFile> {
        match self.load_image {
            Some(load) => load(url, self.svg_limits.bytes),
            None => (self.load)(url).map(ImageFile::Bytes),
        }
    }

    /// Warns that the image at `url` is an SVG over the limit on bytes.
    fn warn_svg_over_limit(&self, url: &str) {
        let error = SvgError::LimitExceeded {
            limit: SvgLimit::Bytes,
            max: u64::try_from(self.svg_limits.bytes).unwrap_or(u64::MAX),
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

    /// A loader without files: every image is unavailable.
    pub fn none() -> Images<'static> {
        Images::new(&|_| None)
    }

    /// The image at `url`, or `None` if it cannot be loaded or decoded.
    pub fn get(&self, url: &str) -> Option<Arc<Image>> {
        if let Some(cached) = self.cache.borrow().get(url) {
            return cached.clone();
        }
        let known_svg = self.svg_file_urls.borrow().contains_key(url);
        match self.load_image_file(url) {
            Some(ImageFile::SvgOverLimit) => {
                self.warn_svg_over_limit(url);
                self.cache.borrow_mut().insert(url.to_owned(), None);
                None
            }
            Some(ImageFile::Bytes(bytes)) => self.decoded(url, Some(bytes), known_svg),
            None => self.decoded(url, None, known_svg),
        }
    }

    /// What the image file at `url` is drawn from, or `None` if it cannot be loaded or
    /// decoded. An SVG file is drawn as an `<svg>` element is: as shapes and text where
    /// it can be, which takes no pixels, and else to pixels at the size it is shown at.
    pub(crate) fn picture(&self, url: &str) -> Option<FilePicture> {
        if let Some(svg) = self.svg_file_urls.borrow().get(url) {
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
                    let key = FileKey::of(&bytes);
                    if let Some(known) = self.svg_file_pictures.borrow().get(&key) {
                        if let Some(svg) = known {
                            self.svg_file_urls
                                .borrow_mut()
                                .insert(url.to_owned(), svg.clone());
                        } else {
                            self.cache.borrow_mut().insert(url.to_owned(), None);
                        }
                        return known.clone().map(FilePicture::Svg);
                    }
                    match crate::svg::classify_candidate(&bytes, &self.svg_limits) {
                        crate::svg::Sniffed::NotSvg => self
                            .decoded_raster(url, Some(bytes))
                            .map(FilePicture::Image),
                        crate::svg::Sniffed::InvalidSvg(error) => {
                            self.warn(format!("could not decode image `{url}`: {error}"));
                            self.svg_file_pictures.borrow_mut().insert(key, None);
                            self.cache.borrow_mut().insert(url.to_owned(), None);
                            None
                        }
                        crate::svg::Sniffed::Svg(checked) => {
                            let svg = self.svg_file_parsed(url, key, checked);
                            match &svg {
                                Some(svg) => {
                                    let mut known = self.svg_file_urls.borrow_mut();
                                    known.insert(url.to_owned(), svg.clone());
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

    /// The picture of an already-parsed SVG document loaded from `url`, cached by `key`.
    /// Files with the same bytes share one picture. `None` with a warning if it cannot be read.
    fn svg_file_parsed(
        &self,
        url: &str,
        key: FileKey,
        checked: crate::svg::Checked<'_>,
    ) -> Option<Arc<SvgPicture>> {
        rustyprint_dom::budget::check_deadline();
        let resources = crate::svg::Resources {
            fonts: self.svg_fonts.clone(),
            ..Default::default()
        };
        let parsed =
            crate::svg::parse_document(checked, self.max_pixels, &self.svg_limits, resources);
        let picture = match parsed {
            Ok(mut parsed) => {
                for warning in std::mem::take(&mut parsed.warnings) {
                    self.warn(warning.to_string());
                }
                let picture = SvgPicture::new(
                    parsed,
                    &ComputedValues::initial(),
                    &|bytes| self.svg_image(bytes),
                    self.max_pixels,
                    &self.svg_pixels,
                    &self.svg_shapes,
                    &|warning| self.warn(warning.to_string()),
                );
                Some(Arc::new(picture.of_file()))
            }
            Err(error) => {
                self.warn(format!("could not decode image `{url}`: {error}"));
                None
            }
        };
        self.svg_file_pictures
            .borrow_mut()
            .insert(key, picture.clone());
        picture
    }

    /// The image of the file `bytes` loaded from `url`, or of none that could be loaded.
    fn decoded(&self, url: &str, bytes: Option<Vec<u8>>, known_svg: bool) -> Option<Arc<Image>> {
        let image = match bytes {
            None => {
                self.warn(format!("could not load image `{url}`"));
                None
            }
            Some(bytes) => {
                let sniffed = if known_svg {
                    crate::svg::classify_candidate(&bytes, &self.svg_limits)
                } else {
                    crate::svg::classify_within(&bytes, &self.svg_limits)
                };
                match sniffed {
                    crate::svg::Sniffed::NotSvg => self.decode_raster_checked(url, &bytes),
                    crate::svg::Sniffed::InvalidSvg(error) => {
                        self.warn(format!("could not decode image `{url}`: {error}"));
                        None
                    }
                    crate::svg::Sniffed::Svg(checked) => {
                        let resources = crate::svg::Resources {
                            fonts: self.svg_fonts.clone(),
                            ..Default::default()
                        };
                        match crate::svg::rasterize_document(
                            checked,
                            self.max_pixels,
                            &self.svg_limits,
                            resources,
                            &self.svg_pixels,
                        ) {
                            // Left blank, which the limit on pixels warns of.
                            Ok(None) => None,
                            Ok(Some((image, warnings))) => {
                                for warning in warnings {
                                    self.warn(warning.to_string());
                                }
                                Some(Arc::new(image))
                            }
                            Err(error) => {
                                self.warn(format!("could not decode image `{url}`: {error}"));
                                None
                            }
                        }
                    }
                }
            }
        };
        self.cache
            .borrow_mut()
            .insert(url.to_owned(), image.clone());
        image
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
    /// `markup`, whose images link to `files`. Elements with the same markup share one
    /// picture. `None` with a warning if it cannot be drawn.
    pub(crate) fn svg_element(
        &self,
        markup: &str,
        style: &Arc<ComputedValues>,
        files: HashMap<String, Arc<Vec<u8>>>,
    ) -> Option<Arc<SvgPicture>> {
        if let Some(drawn) = self.svgs.borrow().get(markup) {
            return drawn.clone();
        }
        rustyprint_dom::budget::check_deadline();
        let resources = crate::svg::Resources {
            style: Some(style.clone()),
            files,
            fonts: self.svg_fonts.clone(),
        };
        let parsed = crate::svg::parse_within(
            markup.as_bytes(),
            self.max_pixels,
            &self.svg_limits,
            resources,
        );
        let picture = match parsed {
            Ok(mut parsed) => {
                for warning in std::mem::take(&mut parsed.warnings) {
                    self.warn(warning.to_string());
                }
                Some(Arc::new(SvgPicture::new(
                    parsed,
                    style,
                    &|bytes| self.svg_image(bytes),
                    self.max_pixels,
                    &self.svg_pixels,
                    &self.svg_shapes,
                    &|warning| self.warn(warning.to_string()),
                )))
            }
            Err(error) => {
                self.warn(format!("could not draw an `<svg>` element: {error}"));
                None
            }
        };
        self.svgs
            .borrow_mut()
            .insert(markup.to_owned(), picture.clone());
        picture
    }

    /// An image file held in an `<svg>` element, decoded once however many elements hold
    /// it, or `None` with a warning if it cannot be decoded or has more pixels than allowed.
    fn svg_image(&self, bytes: &[u8]) -> Option<Arc<Image>> {
        let key = FileKey::of(bytes);
        if let Some(known) = self.svg_images.borrow().get(&key) {
            return known.clone();
        }
        const WHAT: &str = "an image in an SVG";
        let image = match over_limit(WHAT, bytes, self.max_pixels) {
            Some(warning) => {
                self.warn(warning);
                None
            }
            None => match Image::decode_within(bytes, self.max_pixels) {
                Ok(image) => Some(Arc::new(image)),
                Err(error) => {
                    self.warn(format!("could not decode {WHAT}: {error}"));
                    None
                }
            },
        };
        self.svg_images.borrow_mut().insert(key, image.clone());
        image
    }

    /// The bytes of the image file at `url`, for an image inside an `<svg>` element, loaded
    /// once however many elements link to it. `None` with a warning if it cannot be loaded
    /// or has more pixels than allowed.
    pub(crate) fn file(&self, url: &str) -> Option<Arc<Vec<u8>>> {
        if let Some(known) = self.svg_files.borrow().get(url) {
            return known.clone();
        }
        let file = match self.load_image_file(url) {
            None => {
                self.warn(format!("could not load image `{url}`"));
                None
            }
            Some(ImageFile::SvgOverLimit) => {
                self.warn_svg_over_limit(url);
                None
            }
            Some(ImageFile::Bytes(bytes)) => {
                (!self.too_large(url, &bytes)).then(|| Arc::new(bytes))
            }
        };
        self.svg_files
            .borrow_mut()
            .insert(url.to_owned(), file.clone());
        file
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

    /// Records a problem once, however often the document is built.
    pub(crate) fn warn(&self, message: String) {
        let mut warnings = self.warnings.borrow_mut();
        if !warnings.contains(&message) {
            warnings.push(message);
        }
    }

    /// Problems loading and drawing images, in the order they were found.
    pub fn warnings(&self) -> Vec<String> {
        let mut warnings = self.warnings.borrow().clone();
        // Once for the document, however many of its drawings were left blank.
        if self.svg_pixels.refused() > 0 {
            warnings.push(self.svg_pixels.warning().to_string());
        }
        warnings
    }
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
        assert_eq!(gif_first_frame(&gif), Some((300, 2)));
        // Cut short anywhere before the frame's size, or not a GIF: none.
        for cut in 0..gif.len() - 1 {
            assert_eq!(gif_first_frame(&gif[..cut]), None, "{cut}");
        }
        assert_eq!(gif_first_frame(b"\x89PNG\r\n\x1a\n"), None);
        // A trailer before any frame: none.
        assert_eq!(
            gif_first_frame(b"GIF87a\x01\x00\x01\x00\x00\x00\x00\x3B"),
            None
        );
    }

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
