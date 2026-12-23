//! SVG images: an SVG file is drawn to pixels, with more of them than its size in CSS
//! pixels so that it prints sharply.

use resvg::{tiny_skia, usvg};

use crate::images::{Fit, Image, ImageData};

/// The image pixels drawn for each CSS pixel of the SVG's size: 384 per inch.
const SCALE: f32 = 4.0;
/// A small SVG, such as an icon, is drawn with at least this many pixels along its longer
/// side, since it may be shown much larger than its own size.
const MIN_LONG_SIDE: f32 = 1024.0;
/// The most pixels along the longer side.
const MAX_LONG_SIDE: f32 = 4096.0;
/// The most a drawing may cost to draw, as [`Cost`] counts it: about a second. A drawing
/// that costs more is drawn with fewer pixels, down to one for each CSS pixel, and one that
/// still costs more is not drawn. Drawing cannot be stopped once it has started, so this is
/// what keeps an SVG image within the render's deadline.
const MAX_COST: f64 = 4.0e9;
/// What a shape or a layer costs whatever its size.
const SHAPE_COST: f64 = 5_000.0;
/// What each row of pixels a shape covers costs, beside the pixels themselves. Measured:
/// a shape filled and stroked takes 0.3 µs for each row, whatever its width.
const ROW_COST: f64 = 500.0;
/// What each pixel of a layer costs: making it, drawing into it and putting it back.
const LAYER_COST: f64 = 4.0;

/// Whether `bytes` is an XML file, which for an image means SVG: markup after an optional
/// byte order mark and white space.
pub(crate) fn is_svg(bytes: &[u8]) -> bool {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    bytes
        .iter()
        .find(|byte| !byte.is_ascii_whitespace())
        .is_some_and(|&byte| byte == b'<')
}

/// Draws an SVG file with at most `max_pixels` pixels.
///
/// As for an SVG image in a browser, nothing outside the file is loaded: an image the SVG
/// links to by URL is not drawn. Text is not drawn either.
pub(crate) fn rasterize(bytes: &[u8], max_pixels: u64) -> Result<Image, String> {
    rasterize_within(bytes, max_pixels, MAX_COST)
}

/// Draws an SVG file with at most `max_pixels` pixels, at a cost of `max_cost` at the most.
fn rasterize_within(bytes: &[u8], max_pixels: u64, max_cost: f64) -> Result<Image, String> {
    let options = usvg::Options {
        image_href_resolver: usvg::ImageHrefResolver {
            resolve_data: usvg::ImageHrefResolver::default_data_resolver(),
            resolve_string: Box::new(|_, _| None),
        },
        ..usvg::Options::default()
    };
    let text = std::str::from_utf8(bytes).map_err(|error| error.to_string())?;
    let xml = usvg::roxmltree::Document::parse_with_options(
        text,
        usvg::roxmltree::ParsingOptions {
            allow_dtd: true,
            ..Default::default()
        },
    )
    .map_err(|error| error.to_string())?;
    let fit = fit(xml.root_element());
    let tree = usvg::Tree::from_xmltree(&xml, &options).map_err(|error| error.to_string())?;
    let (width, height) = (tree.size().width(), tree.size().height());
    let long = width.max(height);
    let mut scale = SCALE.max(MIN_LONG_SIDE / long).min(MAX_LONG_SIDE / long);
    let pixels = f64::from(width * scale) * f64::from(height * scale);
    if pixels > max_pixels as f64 {
        scale *= (max_pixels as f64 / pixels).sqrt() as f32;
    }
    // Fewer pixels for a drawing that would take too long or too much memory with these.
    let mut cost = Cost::default();
    cost.add_group(tree.root(), (f64::from(width), f64::from(height)));
    let most = cost.largest_scale(max_cost, max_pixels as f64);
    if f64::from(scale) > most {
        if most < 1.0 {
            return Err(format!(
                "an SVG image of {width}×{height} is too costly to draw: it has too many \
                 shapes or layers, or filters over too large an area"
            ));
        }
        scale = most as f32;
    }
    rustyprint_dom::budget::check_deadline();
    // Rounded down, so that rounding never passes the limit.
    let size = |length: f32| ((length * scale).floor() as u32).max(1);
    let (pixel_width, pixel_height) = (size(width), size(height));
    // At least one pixel on each side may still be more than the limit.
    if u64::from(pixel_width) * u64::from(pixel_height) > max_pixels {
        return Err(format!(
            "an SVG image of {width}×{height} cannot be drawn within {max_pixels} pixels"
        ));
    }
    let mut pixmap = tiny_skia::Pixmap::new(pixel_width, pixel_height)
        .ok_or_else(|| format!("an SVG image of {width}×{height} cannot be drawn"))?;
    let transform =
        tiny_skia::Transform::from_scale(pixel_width as f32 / width, pixel_height as f32 / height);
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    let count = pixmap.pixels().len();
    let mut samples = Vec::with_capacity(count * 3);
    let mut alpha = Vec::with_capacity(count);
    for pixel in pixmap.pixels() {
        let color = pixel.demultiply();
        samples.extend_from_slice(&[color.red(), color.green(), color.blue()]);
        alpha.push(color.alpha());
    }
    let opaque = alpha.iter().all(|&a| a == 255);
    Ok(Image {
        width: pixel_width,
        height: pixel_height,
        data: ImageData::Pixels {
            samples,
            gray: false,
            alpha: (!opaque).then_some(alpha),
        },
        orientation: 1,
        resolution: None,
        natural: Some((width, height)),
        shape_only: shape_only(xml.root_element()),
        fit,
    })
}

/// What a drawing costs to draw, by how it grows with the pixels drawn for each CSS pixel.
/// A unit is about a pixel filled: a megapixel filled takes 0.3 ms.
#[derive(Default)]
struct Cost {
    /// What grows with the area: pixels filled, layers, and what filters work on, counted
    /// as many times over as the filter is slower than a fill.
    area: f64,
    /// What grows with the height: the rows of pixels that shapes cover.
    rows: f64,
    /// What stays the same.
    fixed: f64,
    /// The area of the largest layer a filter is applied to, which is not cut down to the
    /// drawing and is held in memory several times over.
    largest_layer: f64,
}

impl Cost {
    /// Adds a group, which is drawn as a layer of its own, and what is in it. `canvas` is
    /// the size of the drawing: nothing outside it is drawn, except under a filter.
    fn add_group(&mut self, group: &usvg::Group, canvas: (f64, f64)) {
        let whole = canvas.0 * canvas.1;
        let layer = group.abs_layer_bounding_box().map_or(whole, |bounds| {
            f64::from(bounds.width()) * f64::from(bounds.height())
        });
        self.fixed += SHAPE_COST;
        if group.filters().is_empty() {
            self.area += LAYER_COST * layer.min(whole);
        } else {
            let filters: f64 = group.filters().iter().map(|f| filter_cost(f)).sum();
            self.area += layer * (LAYER_COST + filters);
            self.largest_layer = self.largest_layer.max(layer);
        }
        for node in group.children() {
            self.fixed += SHAPE_COST;
            match node {
                usvg::Node::Group(group) => self.add_group(group, canvas),
                usvg::Node::Path(path) => {
                    let (width, height) = path.abs_stroke_bounding_box().map_or(canvas, |bounds| {
                        (f64::from(bounds.width()), f64::from(bounds.height()))
                    });
                    let (width, height) = (width.min(canvas.0), height.min(canvas.1));
                    let layers = f64::from(u8::from(path.fill().is_some()))
                        + f64::from(u8::from(path.stroke().is_some()));
                    self.area += layers * width * height;
                    self.rows += layers * height * ROW_COST;
                }
                usvg::Node::Image(_) | usvg::Node::Text(_) => self.area += LAYER_COST * whole,
            }
        }
    }

    /// The most pixels along a CSS pixel that the drawing can be drawn with at a cost of
    /// `max_cost`, with layers of `max_pixels` at the most. Less than one if there is none.
    fn largest_scale(&self, max_cost: f64, max_pixels: f64) -> f64 {
        // The scale at which `area`·s² + `rows`·s + `fixed` is `max_cost`.
        let left = max_cost - self.fixed;
        let by_cost = if left <= 0.0 {
            0.0
        } else if self.area <= 0.0 {
            if self.rows > 0.0 {
                left / self.rows
            } else {
                f64::INFINITY
            }
        } else {
            let root = (self.rows * self.rows + 4.0 * self.area * left).sqrt();
            (root - self.rows) / (2.0 * self.area)
        };
        by_cost.min((max_pixels / self.largest_layer.max(1.0)).sqrt())
    }
}

/// How many times slower than a fill a filter is for each pixel of its region, roughly.
/// Measured for noise: 700 times, and 160 more for each octave.
fn filter_cost(filter: &usvg::filter::Filter) -> f64 {
    use usvg::filter::Kind;
    let primitive = |primitive: &usvg::filter::Primitive| match primitive.kind() {
        Kind::Turbulence(noise) => 700.0 + 160.0 * f64::from(noise.num_octaves()),
        // Every pixel looks at every pixel within the radius, or under the matrix.
        Kind::Morphology(morphology) => {
            let side = |radius: f32| 2.0 * f64::from(radius) + 1.0;
            5.0 * side(morphology.radius_x().get()) * side(morphology.radius_y().get())
        }
        Kind::ConvolveMatrix(convolve) => {
            let matrix = convolve.matrix();
            5.0 * f64::from(matrix.columns()) * f64::from(matrix.rows())
        }
        Kind::DiffuseLighting(_) | Kind::SpecularLighting(_) => 50.0,
        _ => 20.0,
    };
    filter.primitives().iter().map(primitive).sum()
}

/// Whether the SVG has a shape and no size of its own: a `viewBox`, and neither a `width`
/// nor a `height` that is a length. A percentage, as in `width="100%"`, is not a size.
fn shape_only(root: usvg::roxmltree::Node) -> bool {
    let sized = |name: &str| {
        root.attribute(name)
            .is_some_and(|value| !value.trim().ends_with('%'))
    };
    root.has_attribute("viewBox") && !sized("width") && !sized("height")
}

/// How the SVG keeps its shape in a box of another shape. It does so when it has a
/// `viewBox`, as `preserveAspectRatio` says; `none`, or no `viewBox`, stretches it.
///
/// The picture placed is the SVG at its own size. For an SVG whose `width` and `height`
/// are not in the proportion of its `viewBox`, that is the `viewBox` already placed in
/// that size, where a browser places the `viewBox` in the box itself.
fn fit(root: usvg::roxmltree::Node) -> Option<Fit> {
    root.attribute("viewBox")?;
    let value = root.attribute("preserveAspectRatio").unwrap_or("xMidYMid");
    let mut words = value
        .split_ascii_whitespace()
        .filter(|word| *word != "defer");
    let align = words.next().unwrap_or("xMidYMid");
    let slice = words.next() == Some("slice");
    let (x, y) = align.strip_prefix('x')?.split_once('Y')?;
    let along = |word: &str| match word {
        "Min" => Some(0.0),
        "Mid" => Some(0.5),
        "Max" => Some(1.0),
        _ => None,
    };
    Some(Fit {
        align: (along(x)?, along(y)?),
        slice,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn svg(attributes: &str, content: &str) -> String {
        format!(r#"<svg xmlns="http://www.w3.org/2000/svg" {attributes}>{content}</svg>"#)
    }

    fn draw(svg: &str) -> Result<Image, String> {
        rasterize(svg.as_bytes(), 100_000_000)
    }

    /// Drawn within a hundredth of the cost a drawing may have, to keep the tests quick.
    fn draw_cheaply(svg: &str) -> Result<Image, String> {
        rasterize_within(svg.as_bytes(), 100_000_000, MAX_COST / 100.0)
    }

    fn noise(octaves: u32, side: u32) -> String {
        svg(
            &format!(r#"width="{side}" height="{side}""#),
            &format!(
                r#"<filter id="f"><feTurbulence baseFrequency="0.9" numOctaves="{octaves}"/></filter><rect width="{side}" height="{side}" filter="url(#f)"/>"#
            ),
        )
    }

    fn shapes(count: usize) -> String {
        let shape = r#"<path d="M0 0 L100 100 L0 100Z" fill="red" stroke="blue"/>"#;
        svg(r#"width="100" height="100""#, &shape.repeat(count))
    }

    #[test]
    fn an_ordinary_drawing_keeps_its_resolution() {
        // A logo with a drop shadow costs next to nothing: 200 by 100, drawn 1024 wide.
        let shadow = svg(
            r#"width="200" height="100""#,
            r#"<filter id="f" x="-20%" y="-20%" width="140%" height="140%"><feDropShadow dx="2" dy="2" stdDeviation="3"/></filter><rect x="20" y="20" width="160" height="60" fill="red" filter="url(#f)"/>"#,
        );
        let image = draw(&shadow).unwrap();
        assert_eq!((image.width, image.height), (1024, 512));
        // So do two hundred shapes that each cover the drawing.
        let image = draw(&shapes(200)).unwrap();
        assert_eq!((image.width, image.height), (1024, 1024));
    }

    #[test]
    fn a_costly_drawing_is_drawn_with_fewer_pixels() {
        // Noise over 100 by 100, and two hundred shapes that each cover the drawing, cost
        // more than is allowed here at 1024 pixels a side, and less at a pixel a unit.
        for drawing in [noise(2, 100), shapes(200)] {
            let image = draw_cheaply(&drawing).unwrap();
            assert!(image.width < 1024 && image.width >= 100, "{}", image.width);
            assert_eq!(image.width, image.height);
            assert_eq!(image.natural, Some((100.0, 100.0)));
        }
    }

    #[test]
    fn a_drawing_too_costly_at_any_size_is_not_drawn() {
        // Noise of 200 octaves over 1000 by 1000, and a filter over a region thousands of
        // times the drawing, are refused whatever the size they would be drawn at.
        let region = svg(
            r#"width="4000" height="4000""#,
            r#"<filter id="f" x="-1000%" y="-1000%" width="2100%" height="2100%"><feGaussianBlur stdDeviation="2000"/><feMorphology radius="500"/></filter><rect width="4000" height="4000" fill="red" filter="url(#f)"/>"#,
        );
        for drawing in [noise(200, 1000), region] {
            let error = draw(&drawing).expect_err("not drawn");
            assert!(error.contains("too costly to draw"), "{error}");
        }
        // As are too many shapes: here, three thousand for a hundredth of the cost allowed.
        let error = draw_cheaply(&shapes(3_000)).expect_err("not drawn");
        assert!(error.contains("too costly to draw"), "{error}");
    }
}
