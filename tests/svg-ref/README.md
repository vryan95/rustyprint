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
8-bit sRGB per channel. It fails if either check fails:

1. **Neighbourhood range.** A reference pixel's excess is how far its value lies outside the
   minimum–maximum range of the candidate's 3×3 neighbourhood (one device pixel), in its worst
   channel. It is bad above **10/255** where the reference is flat (each channel within 4 over
   the pixel's 3×3 neighbourhood) and above **48/255** elsewhere. Fails if bad pixels exceed
   **0.1 %** of the image or any **8×8** window holds **4** or more.
2. **Local ink ratio.** Both images are blurred per channel with a 5×5 tent filter (1 2 3 2 1).
   Where the channel's spread over the 5×5 support in both images is at least 32, the blurred
   difference divided by that spread must not exceed **0.20**. Removing a 1-device-pixel stroke
   gives 1/3, whatever its contrast.

## Calibration

`calibrate.sh <out_dir>` renders each SVG in `calibration/base` with both renderers (each must
pass), and each SVG in `calibration/mutations`, named `<base>--<mutation>.svg`, with the engine
against its base's reference (each must fail), and prints the table. `t_flat` and `t_edge` are
the smallest thresholds at which check 1 would pass on the flat or edge pixels alone.

Measured on librsvg 2.62.4 and Poppler 26.04 (`pdftoppm`, 4× supersampling):

| case | expected | result | t_flat | t_edge | ink_ratio |
|---|---|---|---|---|---|
| curves | pass | PASS | 0 | 2 | 0.031 |
| fills | pass | PASS | 0 | 0 | 0.023 |
| phases | pass | PASS | 0 | 1 | 0.081 |
| strokes | pass | PASS | 0 | 1 | 0.013 |
| text | pass | PASS | 0 | 10 | 0.111 |
| curves--a-thin-circle | fail | FAIL | 0 | 232 | 0.458 |
| fills--c-fill-green-plus-20 | fail | FAIL | 20 | 20 | 0.187 |
| fills--c-fill-red-plus-20 | fail | FAIL | 20 | 20 | 0.093 |
| fills--d-mirrored-group | fail | FAIL | 223 | 223 | 1.000 |
| phases--b-adjacent-phase1 | fail | FAIL | 0 | 17 | 0.300 |
| phases--b-adjacent-phase2 | fail | FAIL | 0 | 65 | 0.298 |
| phases--b-adjacent-phase3 | fail | FAIL | 0 | 17 | 0.326 |
| strokes--a-isolated-stroke | fail | FAIL | 0 | 255 | 0.333 |
| strokes--b-adjacent-low-contrast | fail | FAIL | 0 | 1 | 0.333 |
| strokes--b-adjacent-stroke | fail | FAIL | 0 | 1 | 0.333 |
| strokes--b-adjacent-vertical | fail | FAIL | 0 | 1 | 0.333 |
| text--e-label-moved-x | fail | FAIL | 0 | 182 | 0.426 |
| text--e-label-moved-y | fail | FAIL | 0 | 222 | 0.446 |

Margins: flat threshold 10 against healthy ≤ 1 and a 20-level fill shift; edge threshold 48
against healthy ≤ 16 (≤ 10 in the calibration set) and ≥ 182 for a missing stroke, mirrored group
or moved label; ink ratio 0.20 against healthy ≤ 0.111 and ≥ 0.298 for a removed stroke.
Two exceptions have no ink-check margin: filtered content, where the two renderers' blurs differ
(ink ratio 0.194 on `capability/filter-blend.svg`), and strokes under a quarter of a device pixel
wide, which Poppler widens (0.194 for a 0.125-device-pixel stroke).
