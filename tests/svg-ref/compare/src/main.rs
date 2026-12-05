//! Compares a candidate PNG with a reference PNG of the same picture.
//!
//! Usage: `svg-ref-compare <reference.png> <candidate.png> [--diff <out.png>]`
//!
//! The candidate is the reference's size, or a whole multiple n of it in both directions,
//! in which case each n x n block is averaged into one pixel first (a supersampled
//! rasterisation brought back to the reference's grid). Both images are flattened onto
//! white and compared in 8-bit sRGB, channel by channel. Three checks run, and the
//! comparison fails if any does:
//!
//! 1. Neighbourhood range. For each reference pixel and channel, the excess is how far
//!    the reference value lies outside the range (minimum to maximum) of the candidate's
//!    values within one device pixel (its 3x3 neighbourhood). A pixel is bad when its
//!    largest excess is more than its threshold: `FLAT_THRESHOLD` where the reference is
//!    flat around the pixel (every channel within `FLAT_RANGE` over its 3x3
//!    neighbourhood), `EDGE_THRESHOLD` elsewhere. The check fails when bad pixels are
//!    more than `MAX_BAD_FRACTION` of the image, or when any 8x8 window holds
//!    `MAX_BAD_IN_WINDOW` or more. Where an edge lies, the candidate's neighbourhood spans
//!    the edge's colours, so anti-aliasing differences and edges moved by under a device
//!    pixel are tolerated. A thin feature drawn a fraction of a pixel off loses some of its
//!    peak contrast, which the larger edge threshold allows for. In flat areas the range
//!    is one colour, so a colour shift shows. Ink of the reference that the candidate
//!    lacks within one device pixel (a missing stroke, a mirrored shape, a moved label)
//!    shows as a large excess.
//! 2. Local ink. Each channel of each image is blurred with a separable 5x5 tent filter
//!    (weights 1 2 3 2 1). Where the channel's spread over the filter's support, in both
//!    images together, is at least `MIN_SPREAD`, the ink ratio is the difference of the
//!    blurred images divided by that spread; the check fails when it is more than
//!    `MAX_INK_RATIO` anywhere. Moving coverage between neighbouring pixels, as
//!    anti-aliasing does, changes the blurred image little, whereas removing or adding
//!    ink does not cancel: removing one 1-device-pixel stroke gives 3/9 of its contrast,
//!    whatever the contrast, as long as the removed stroke itself sets the local spread
//!    (no stronger feature lies within two pixels) and that spread is at least
//!    `MIN_SPREAD`. This catches one of two adjacent thin strokes removed, which the first
//!    check cannot see, and ink the candidate has that the reference lacks.
//! 3. Line ink. For each channel, the difference of the images is summed over every
//!    window `LINE_LENGTH` pixels long and `LINE_WIDTH` across, lying either way, and
//!    divided by `LINE_LENGTH`; the check fails when that is more than `MAX_LINE_INK`
//!    anywhere. Ink moved across the window's width, as anti-aliasing and sub-pixel
//!    placement move it, cancels; ink removed or added does not. A removed horizontal or
//!    vertical 1-device-pixel stroke at least `LINE_LENGTH` long gives its contrast,
//!    whatever lies beside it. This catches a stroke removed next to a stronger one, where
//!    the second check's spread is set by the neighbour.
//!
//! Prints the measured values and PASS or FAIL. For calibration, `t_flat` and `t_edge`
//! are the smallest flat and edge thresholds at which the first check would pass on the
//! flat and the edge pixels alone ("none" if no threshold would), and `ink_max` is the
//! largest difference of the blurred images, out of 255; `line_ink` is the third check's
//! measure. Exit status: 0 pass, 1 fail,
//! 2 error.

use std::fs::File;
use std::io::BufWriter;
use std::process::ExitCode;

/// Largest excess, out of 255, of a flat reference pixel over the candidate's neighbourhood.
const FLAT_THRESHOLD: u8 = 10;
/// The same for any other reference pixel.
const EDGE_THRESHOLD: u8 = 48;
/// Largest spread, out of 255, of each channel over a flat pixel's 3x3 neighbourhood.
const FLAT_RANGE: u8 = 4;
/// Largest fraction of bad pixels in the whole image.
const MAX_BAD_FRACTION: f64 = 0.001;
/// Side of the square window the bad-pixel count is limited in.
const WINDOW: usize = 8;
/// A window holding this many bad pixels fails.
const MAX_BAD_IN_WINDOW: u32 = 4;
/// Largest ink ratio.
const MAX_INK_RATIO: f64 = 0.20;
/// Least local spread, out of 255, at which the ink ratio is measured.
const MIN_SPREAD: u8 = 32;
/// Tent filter weights of the local ink check.
const TENT: [f64; 5] = [1.0, 2.0, 3.0, 2.0, 1.0];
/// Length, in device pixels, of the windows the line ink check sums over.
const LINE_LENGTH: usize = 32;
/// Width across of those windows.
const LINE_WIDTH: usize = 4;
/// Largest line ink, out of 255 per device pixel of window length.
const MAX_LINE_INK: f64 = 80.0;

struct Image {
    width: usize,
    height: usize,
    /// RGB, row by row.
    pixels: Vec<[u8; 3]>,
}

impl Image {
    fn at(&self, x: usize, y: usize) -> [u8; 3] {
        self.pixels[y * self.width + x]
    }
}

fn load(path: &str) -> Result<Image, String> {
    let file = File::open(path).map_err(|e| format!("{path}: {e}"))?;
    let mut decoder = png::Decoder::new(std::io::BufReader::new(file));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().map_err(|e| format!("{path}: {e}"))?;
    let size = reader
        .output_buffer_size()
        .ok_or_else(|| format!("{path}: image too large"))?;
    let mut buf = vec![0; size];
    let info = reader
        .next_frame(&mut buf)
        .map_err(|e| format!("{path}: {e}"))?;
    let (width, height) = (info.width as usize, info.height as usize);
    let channels = info.color_type.samples();
    let mut pixels = Vec::with_capacity(width * height);
    for y in 0..height {
        let row = &buf[y * info.line_size..][..width * channels];
        for px in row.chunks_exact(channels) {
            let (rgb, alpha) = match channels {
                1 => ([px[0]; 3], 255),
                2 => ([px[0]; 3], px[1]),
                3 => ([px[0], px[1], px[2]], 255),
                4 => ([px[0], px[1], px[2]], px[3]),
                _ => return Err(format!("{path}: unsupported colour type")),
            };
            // Over white, in case the image has straight alpha.
            let a = u32::from(alpha);
            let flat = rgb.map(|c| ((u32::from(c) * a + 255 * (255 - a) + 127) / 255) as u8);
            pixels.push(flat);
        }
    }
    Ok(Image {
        width,
        height,
        pixels,
    })
}

/// The image shrunk by `scale` in each direction, each pixel the mean of the `scale` x
/// `scale` block it covers, rounded.
fn box_downsample(img: &Image, scale: usize) -> Image {
    let (width, height) = (img.width / scale, img.height / scale);
    let n = (scale * scale) as u32;
    let mut pixels = Vec::with_capacity(width * height);
    for y in 0..height {
        for x in 0..width {
            let mut sum = [0u32; 3];
            for sy in 0..scale {
                for sx in 0..scale {
                    let p = img.at(x * scale + sx, y * scale + sy);
                    for k in 0..3 {
                        sum[k] += u32::from(p[k]);
                    }
                }
            }
            pixels.push(sum.map(|s| ((s + n / 2) / n) as u8));
        }
    }
    Image {
        width,
        height,
        pixels,
    }
}

/// The lowest and highest value of each channel within one device pixel of (x, y).
fn neighbourhood(img: &Image, x: usize, y: usize) -> ([u8; 3], [u8; 3]) {
    let mut lo = [u8::MAX; 3];
    let mut hi = [u8::MIN; 3];
    for ny in y.saturating_sub(1)..=(y + 1).min(img.height - 1) {
        for nx in x.saturating_sub(1)..=(x + 1).min(img.width - 1) {
            let q = img.at(nx, ny);
            for k in 0..3 {
                lo[k] = lo[k].min(q[k]);
                hi[k] = hi[k].max(q[k]);
            }
        }
    }
    (lo, hi)
}

/// Whether the reference is flat around each pixel.
fn flat_mask(reference: &Image) -> Vec<bool> {
    let mut out = Vec::with_capacity(reference.pixels.len());
    for y in 0..reference.height {
        for x in 0..reference.width {
            let (lo, hi) = neighbourhood(reference, x, y);
            out.push((0..3).all(|k| hi[k] - lo[k] <= FLAT_RANGE));
        }
    }
    out
}

/// For each pixel of `reference`, its largest excess over the range of `candidate`'s
/// values within one device pixel.
fn range_excess(reference: &Image, candidate: &Image) -> Vec<u8> {
    let (w, h) = (reference.width, reference.height);
    let mut out = vec![0; w * h];
    for y in 0..h {
        for x in 0..w {
            let (lo, hi) = neighbourhood(candidate, x, y);
            let p = reference.at(x, y);
            out[y * w + x] = (0..3)
                .map(|k| lo[k].saturating_sub(p[k]).max(p[k].saturating_sub(hi[k])))
                .max()
                .unwrap_or(0);
        }
    }
    out
}

/// The most marked pixels in any `WINDOW` x `WINDOW` window, and that window's corner.
fn window_max(bad: &[bool], width: usize, height: usize) -> (u32, usize, usize) {
    let stride = width + 1;
    let mut sums = vec![0u32; stride * (height + 1)];
    for y in 0..height {
        for x in 0..width {
            sums[(y + 1) * stride + x + 1] = u32::from(bad[y * width + x])
                + sums[y * stride + x + 1]
                + sums[(y + 1) * stride + x]
                - sums[y * stride + x];
        }
    }
    let (wx, wy) = (WINDOW.min(width), WINDOW.min(height));
    let mut best = (0, 0, 0);
    for y in 0..=height - wy {
        for x in 0..=width - wx {
            let s = sums[(y + wy) * stride + x + wx] + sums[y * stride + x]
                - sums[y * stride + x + wx]
                - sums[(y + wy) * stride + x];
            if s > best.0 {
                best = (s, x, y);
            }
        }
    }
    best
}

struct RangeResult {
    bad: Vec<bool>,
    count: usize,
    fraction: f64,
    window: (u32, usize, usize),
}

impl RangeResult {
    /// Marks pixels whose excess is more than `flat` where the reference is flat and more
    /// than `edge` elsewhere.
    fn new(
        excess: &[u8],
        is_flat: &[bool],
        flat: u8,
        edge: u8,
        width: usize,
        height: usize,
    ) -> Self {
        let bad: Vec<bool> = excess
            .iter()
            .zip(is_flat)
            .map(|(&e, &f)| e > if f { flat } else { edge })
            .collect();
        let count = bad.iter().filter(|&&b| b).count();
        let window = window_max(&bad, width, height);
        RangeResult {
            fraction: count as f64 / (width * height) as f64,
            bad,
            count,
            window,
        }
    }

    fn passes(&self) -> bool {
        self.fraction <= MAX_BAD_FRACTION && self.window.0 < MAX_BAD_IN_WINDOW
    }
}

/// One channel blurred with the tent filter, edges extended.
fn blur(img: &Image, k: usize) -> Vec<f64> {
    let (w, h) = (img.width, img.height);
    let total: f64 = TENT.iter().sum();
    let clamp = |v: usize, d: usize, n: usize| (v + d).saturating_sub(2).min(n - 1);
    let mut tmp = vec![0.0; w * h];
    for y in 0..h {
        for x in 0..w {
            let s: f64 = (0..5)
                .map(|i| TENT[i] * f64::from(img.at(clamp(x, i, w), y)[k]))
                .sum();
            tmp[y * w + x] = s / total;
        }
    }
    let mut out = vec![0.0; w * h];
    for y in 0..h {
        for x in 0..w {
            let s: f64 = (0..5).map(|i| TENT[i] * tmp[clamp(y, i, h) * w + x]).sum();
            out[y * w + x] = s / total;
        }
    }
    out
}

/// For channel `k`, the spread (highest minus lowest value) over each pixel's 5x5
/// neighbourhood, the tent filter's support, in both images together.
fn local_spread(reference: &Image, candidate: &Image, k: usize) -> Vec<u8> {
    let (w, h) = (reference.width, reference.height);
    let mut out = Vec::with_capacity(w * h);
    for y in 0..h {
        for x in 0..w {
            let (mut lo, mut hi) = (u8::MAX, u8::MIN);
            for ny in y.saturating_sub(2)..=(y + 2).min(h - 1) {
                for nx in x.saturating_sub(2)..=(x + 2).min(w - 1) {
                    for img in [reference, candidate] {
                        let v = img.at(nx, ny)[k];
                        lo = lo.min(v);
                        hi = hi.max(v);
                    }
                }
            }
            out.push(hi - lo);
        }
    }
    out
}

/// For channel `k`, the largest difference of the images summed over a `LINE_LENGTH` x
/// `LINE_WIDTH` window, lying either way, divided by `LINE_LENGTH`, and that window's corner.
fn line_ink(reference: &Image, candidate: &Image, k: usize) -> (f64, usize, usize) {
    let (w, h) = (reference.width, reference.height);
    let stride = w + 1;
    let mut sums = vec![0i64; stride * (h + 1)];
    for y in 0..h {
        for x in 0..w {
            let d = i64::from(reference.at(x, y)[k]) - i64::from(candidate.at(x, y)[k]);
            sums[(y + 1) * stride + x + 1] =
                d + sums[y * stride + x + 1] + sums[(y + 1) * stride + x] - sums[y * stride + x];
        }
    }
    let mut best = (0.0f64, 0, 0);
    for (ww, wh) in [(LINE_LENGTH, LINE_WIDTH), (LINE_WIDTH, LINE_LENGTH)] {
        let (ww, wh) = (ww.min(w), wh.min(h));
        for y in 0..=h - wh {
            for x in 0..=w - ww {
                let s = sums[(y + wh) * stride + x + ww] + sums[y * stride + x]
                    - sums[y * stride + x + ww]
                    - sums[(y + wh) * stride + x];
                let v = s.unsigned_abs() as f64 / LINE_LENGTH as f64;
                if v > best.0 {
                    best = (v, x, y);
                }
            }
        }
    }
    best
}

fn write_diff(path: &str, reference: &Image, bad: &[bool]) -> Result<(), String> {
    let file = File::create(path).map_err(|e| format!("{path}: {e}"))?;
    let mut encoder = png::Encoder::new(
        BufWriter::new(file),
        reference.width as u32,
        reference.height as u32,
    );
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
    let mut data = Vec::with_capacity(reference.pixels.len() * 3);
    for (p, &b) in reference.pixels.iter().zip(bad) {
        if b {
            data.extend_from_slice(&[255, 0, 255]);
        } else {
            // The reference, faded, for context.
            data.extend(p.iter().map(|&c| 191 + c / 4));
        }
    }
    writer.write_image_data(&data).map_err(|e| e.to_string())
}

fn run() -> Result<bool, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (paths, diff) = match args.as_slice() {
        [r, c] => ([r, c], None),
        [r, c, flag, d] if flag == "--diff" => ([r, c], Some(d)),
        _ => {
            return Err(
                "usage: svg-ref-compare <reference.png> <candidate.png> [--diff <out.png>]".into(),
            );
        }
    };
    let reference = load(paths[0])?;
    let mut candidate = load(paths[1])?;
    let scale = candidate.width / reference.width.max(1);
    if scale > 1
        && (candidate.width, candidate.height)
            == (reference.width * scale, reference.height * scale)
    {
        candidate = box_downsample(&candidate, scale);
    }
    if (reference.width, reference.height) != (candidate.width, candidate.height) {
        return Err(format!(
            "sizes differ: reference {}x{}, candidate {}x{}",
            reference.width, reference.height, candidate.width, candidate.height
        ));
    }
    let (w, h) = (reference.width, reference.height);
    if w == 0 || h == 0 {
        return Err("empty image".into());
    }

    let excess = range_excess(&reference, &candidate);
    let is_flat = flat_mask(&reference);
    let range = RangeResult::new(&excess, &is_flat, FLAT_THRESHOLD, EDGE_THRESHOLD, w, h);
    let smallest = |make: &dyn Fn(u8) -> RangeResult| {
        (0..=u8::MAX)
            .find(|&t| make(t).passes())
            .map_or("none".to_string(), |t| t.to_string())
    };
    let t_flat = smallest(&|t| RangeResult::new(&excess, &is_flat, t, u8::MAX, w, h));
    let t_edge = smallest(&|t| RangeResult::new(&excess, &is_flat, u8::MAX, t, w, h));

    let mut ink = (0.0f64, 0, 0);
    let mut ratio = (0.0f64, 0, 0);
    let mut line = (0.0f64, 0, 0);
    for k in 0..3 {
        let l = line_ink(&reference, &candidate, k);
        if l.0 > line.0 {
            line = l;
        }
        let (br, bc) = (blur(&reference, k), blur(&candidate, k));
        let spread = local_spread(&reference, &candidate, k);
        for (i, (r, c)) in br.iter().zip(&bc).enumerate() {
            let d = (r - c).abs();
            if d > ink.0 {
                ink = (d, i % w, i / w);
            }
            if spread[i] >= MIN_SPREAD {
                let q = d / f64::from(spread[i]);
                if q > ratio.0 {
                    ratio = (q, i % w, i / w);
                }
            }
        }
    }

    if let Some(d) = diff {
        write_diff(d, &reference, &range.bad)?;
    }

    let pass_fraction = range.fraction <= MAX_BAD_FRACTION;
    let pass_window = range.window.0 < MAX_BAD_IN_WINDOW;
    let pass_ink = ratio.0 <= MAX_INK_RATIO;
    let pass_line = line.0 <= MAX_LINE_INK;
    let pass = pass_fraction && pass_window && pass_ink && pass_line;
    let fails: Vec<&str> = [
        (pass_fraction, "fraction"),
        (pass_window, "window"),
        (pass_ink, "ink"),
        (pass_line, "line"),
    ]
    .iter()
    .filter(|(ok, _)| !ok)
    .map(|&(_, name)| name)
    .collect();
    println!(
        "{} bad={} bad_frac={:.5} win8_max={} at=({},{}) t_flat={} t_edge={} ink_max={:.1} at=({},{}) ink_ratio={:.3} at=({},{}) line_ink={:.1} at=({},{}) fails=[{}]",
        if pass { "PASS" } else { "FAIL" },
        range.count,
        range.fraction,
        range.window.0,
        range.window.1,
        range.window.2,
        t_flat,
        t_edge,
        ink.0,
        ink.1,
        ink.2,
        ratio.0,
        ratio.1,
        ratio.2,
        line.0,
        line.1,
        line.2,
        fails.join(" "),
    );
    Ok(pass)
}

fn main() -> ExitCode {
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            eprintln!("svg-ref-compare: {e}");
            ExitCode::from(2)
        }
    }
}
