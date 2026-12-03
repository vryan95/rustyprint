# SVG picture comparison

Test tooling that compares the engine's rendering of an SVG with the rendering of the same SVG
by an independent renderer. None of it is a dependency of the engine.

## Reference renderer

`rsvg-convert` from librsvg 2.62.4, built from the release source archive (SHA-256
`c982b8157a054b803493bf994d31e50105eb948dd8da6b4ab9734e8d392712a3`) on
`debian:trixie-slim` pinned by digest; see `Dockerfile`. Its only fonts are the repository's
`fonts/` directory. `render.sh <in.svg> <out.png> <w> <h>` runs it without a network and draws
on white at exactly w×h pixels.

    docker build -f tests/svg-ref/Dockerfile -t rustyprint-svg-ref:2.62.4 .

What it can and cannot be a reference for is probed by `capability/` (`capability/run.sh`).
It does not honour `@font-face` with a `data:` source; it does follow `direction="rtl"` for
`text-anchor`.

## Candidate

`candidate.sh <in.svg> <out.png> <w_css> <h_css>` puts the SVG in an `<img>` on a page of
exactly its CSS size with no margin, renders the PDF with the engine's CLI and rasterises it with
`pdftoppm` at 768 dpi (`SUPERSAMPLE=4`). Each 4×4 block is averaged back to one pixel by the
comparison tool, giving 192 dpi: 2 device pixels per CSS pixel, the reference's grid. Poppler
snaps strokes to whole pixels and widens thinner ones to one pixel (both backends); its Splash
backend, used by `pdftoppm`, also snaps rectangle fill edges and misplaces scaled images.
Rasterising at 192 dpi directly moves strokes by up to half a device pixel, which hides the
removal of one of two adjacent 1-device-pixel strokes. At 768 dpi the snapping is at most an
eighth of a device pixel, and only strokes under a quarter of a device pixel are widened.

## Metric and tolerance

`compare/` (`svg-ref-compare <reference.png> <candidate.png> [--diff out.png]`) compares in
8-bit sRGB per channel. It fails if any check fails:

1. **Neighbourhood range.** A reference pixel's excess is how far its value lies outside the
   minimum–maximum range of the candidate's 3×3 neighbourhood (one device pixel), in its worst
   channel. It is bad above **10/255** where the reference is flat (each channel within 4 over
   the pixel's 3×3 neighbourhood) and above **48/255** elsewhere. Fails if bad pixels exceed
   **0.1 %** of the image or any **8×8** window holds **4** or more.
2. **Local ink ratio.** Both images are blurred per channel with a 5×5 tent filter (1 2 3 2 1).
   Where the channel's spread over the 5×5 support in both images is at least 32, the blurred
   difference divided by that spread must not exceed **0.20**. Removing a 1-device-pixel stroke
   gives 1/3 whatever its contrast, but only when the removed stroke itself sets the local
   spread and that spread is at least 32. Beside a stronger feature, such as a gray stroke next
   to a black one, the neighbour sets the spread and the ratio drops to a third of the
   removed stroke's contrast divided by that spread (0.131 for a contrast-100 stroke beside
   black). An isolated stroke of
   contrast under 32 is not measured at all.
3. **Line ink.** Per channel, the difference of the images is summed over every window
   **32** device pixels long and **4** across, lying horizontally or vertically, and divided by
   32. It must not exceed **80/255**. Ink moved across the window, as anti-aliasing and
   sub-pixel placement move it, cancels; removed or added ink does not. A removed horizontal or
   vertical 1-device-pixel stroke at least 32 device pixels long gives its contrast when the
   difference of the two images holds the stroke's full contrast per unit of length and nothing
   offsets it. That is the case for the pixel-aligned probes below. It is not the case when
   the removed stroke shares a raster row with a neighbour: the images then differ by the net
   change of the composited row, which is less. A shorter stroke gives proportionally less,
   and so does a diagonal one, because the window holds less of it.

Detection limits, measured with scratch variants of `calibration/base/strokes.svg` (each
healthy variant passes). They hold for strokes aligned to the device-pixel grid as those
probes are, and not for other placements:

- An isolated, pixel-aligned 1-device-pixel stroke on white is caught from contrast **32**,
  by check 2. Contrasts 28, 30 and 31 pass. For this probe `t_edge` equals the contrast, so
  check 1 alone would catch it only above 48.
- A pixel-aligned 1-device-pixel stroke beside a black one is caught above contrast **80**,
  by check 3. Contrast 81 fails; 64, 72 and 80 pass. Check 2 would need a contrast above 153
  (0.20 × 3 × 255).
- Moved by half a device pixel (0.25 CSS px), the same deletions pass: the isolated
  contrast-32 stroke splits over two rows (`t_edge` 16, below the spread floor of check 2),
  and the stroke beside black measures line ink 63 at contrast 81 and 77 at contrast 100.

A contrast floor alone is therefore not a rule for fixtures. Whether the comparison detects
the removal of a given thin stroke depends on where the stroke lies, and is established by
rendering that fixture with the stroke removed.

The line-ink limit cannot go much lower. Where two thin strokes meet inside one device pixel,
the reference renderer anti-aliases each separately and leaves a seam: the shared pixel is
47–63 instead of 0, while the supersampled candidate covers it fully. A healthy pair of
adjacent black strokes therefore differs by up to 62 per device pixel of length (`phases`),
which is more than an isolated contrast-30 stroke, so no limit on summed ink can catch that
stroke's removal without failing healthy pairs. `calibration/limits/` keeps that case.

## Calibration

`calibrate.sh <out_dir>` renders each SVG in `calibration/base` with both renderers (each must
pass). It renders each SVG in `calibration/mutations`, named `<base>--<mutation>.svg`, with the
engine and compares it with its base's reference (each must fail). The SVGs in
`calibration/limits`, named the same way, are mutations below the stated detection limits,
reported as `known miss` while they pass. The script prints the table. `t_flat` and `t_edge`
are the smallest thresholds at which check 1 would pass on the flat or edge pixels alone.
`fails` names the checks that fail: `fraction` and `window` for check 1, `ink` for check 2 and
`line` for check 3.

Measured on librsvg 2.62.4 and Poppler 26.04 (`pdftoppm`, 4× supersampling):

| case | expected | result | t_flat | t_edge | ink_ratio | line_ink | fails |
|---|---|---|---|---|---|---|---|
| curves | pass | PASS | 0 | 2 | 0.031 | 12.0 |  |
| fills | pass | PASS | 0 | 0 | 0.023 | 6.9 |  |
| phases | pass | PASS | 0 | 1 | 0.081 | 62.0 |  |
| strokes-light | pass | PASS | 0 | 1 | 0.013 | 4.4 |  |
| strokes-mixed | pass | PASS | 0 | 1 | 0.013 | 4.4 |  |
| strokes | pass | PASS | 0 | 1 | 0.013 | 4.4 |  |
| text | pass | PASS | 0 | 10 | 0.111 | 42.5 |  |
| curves--a-thin-circle | fail | FAIL | 0 | 232 | 0.458 | 258.1 | fraction window ink line |
| fills--c-fill-green-plus-20 | fail | FAIL | 20 | 20 | 0.187 | 80.0 | fraction window |
| fills--c-fill-red-plus-20 | fail | FAIL | 20 | 20 | 0.093 | 80.0 | fraction window |
| fills--d-mirrored-group | fail | FAIL | 223 | 223 | 1.000 | 892.0 | fraction window ink line |
| phases--b-adjacent-phase1 | fail | FAIL | 0 | 17 | 0.300 | 209.0 | ink line |
| phases--b-adjacent-phase2 | fail | FAIL | 0 | 65 | 0.298 | 194.0 | window ink line |
| phases--b-adjacent-phase3 | fail | FAIL | 0 | 17 | 0.326 | 209.0 | ink line |
| strokes--a-isolated-stroke | fail | FAIL | 0 | 255 | 0.333 | 255.0 | fraction window ink line |
| strokes--b-adjacent-low-contrast | fail | FAIL | 0 | 1 | 0.333 | 100.0 | ink line |
| strokes--b-adjacent-stroke | fail | FAIL | 0 | 1 | 0.333 | 255.0 | ink line |
| strokes--b-adjacent-vertical | fail | FAIL | 0 | 1 | 0.333 | 255.0 | ink line |
| strokes-mixed--b-adjacent-gray-beside-black | fail | FAIL | 0 | 1 | 0.131 | 100.0 | line |
| text--e-label-moved-x | fail | FAIL | 0 | 182 | 0.426 | 158.9 | window ink line |
| text--e-label-moved-y | fail | FAIL | 0 | 222 | 0.446 | 210.7 | window ink line |
| strokes-light--a-isolated-light-stroke | limit | PASS | 0 | 30 | 0.013 | 30.0 |  |

Margins: flat threshold 10 against healthy ≤ 1 and a 20-level fill shift. Edge threshold 48
against healthy ≤ 16 (≤ 10 in the calibration set) and ≥ 182 for a missing stroke, mirrored
group or moved label. Ink ratio 0.20 against healthy ≤ 0.111 and ≥ 0.298 for a removed stroke
that sets its own spread. Line ink 80 against healthy ≤ 62.0 (the seam in `phases`; ≤ 48.8 on
the capability probes) and 100 for the gray stroke removed beside black.
Two exceptions have no ink-check margin: filtered content, where the two renderers' blurs differ
(ink ratio 0.194 on `capability/filter-blend.svg`), and strokes under a quarter of a device pixel
wide, which Poppler widens (0.194 for a 0.125-device-pixel stroke).
