#!/usr/bin/env bash
# Render an SVG with the engine and rasterise the PDF page at 2 device px per CSS px.
#
# Usage: tests/svg-ref/candidate.sh <in.svg> <out.png> <width_css_px> <height_css_px>
#
# The SVG is shown in an <img> at its CSS size on a page of exactly that size with no
# margin. The page is then rasterised on white by pdftoppm (Poppler's Splash backend), or
# by pdftocairo (Poppler's Cairo backend) when PDF_RASTERISER=pdftocairo, at 192*n dpi
# with n = SUPERSAMPLE, default 4. The comparison tool averages each n x n block back to
# one pixel at 192 dpi, 2 device px per CSS px. Both Poppler backends snap strokes and
# (Splash) rectangle edges and image bounds to whole pixels, which at 192 dpi itself moves
# them by up to half a device pixel; at 768 dpi that is an eighth. SUPERSAMPLE=1
# rasterises directly at 192 dpi.
# RUSTYPRINT_CLI names the engine's command-line binary (default: target/release/rustyprint
# under CARGO_TARGET_DIR or the repository).
set -euo pipefail

if [ "$#" -ne 4 ]; then
  echo "usage: $0 <in.svg> <out.png> <width_css_px> <height_css_px>" >&2
  exit 2
fi
in_svg="$1" out_png="$2" w="$3" h="$4"
repo="$(cd "$(dirname "$0")/../.." && pwd)"
cli="${RUSTYPRINT_CLI:-${CARGO_TARGET_DIR:-$repo/target}/release/rustyprint}"

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
cp "$in_svg" "$work/picture.svg"
cat > "$work/page.html" <<HTML
<!doctype html>
<html><head><style>
html, body { margin: 0; padding: 0; }
img { display: block; width: ${w}px; height: ${h}px; }
</style></head>
<body><img src="picture.svg" alt=""></body></html>
HTML
cat > "$work/options.json" <<JSON
{ "page_size": { "width": "${w}px", "height": "${h}px" }, "margin": "0" }
JSON
"$cli" "$work/page.html" --options "$work/options.json" --fail-on-warnings -o "$work/page.pdf"
dpi=$((192 * ${SUPERSAMPLE:-4}))
case "${PDF_RASTERISER:-pdftoppm}" in
  pdftoppm) pdftoppm -r "$dpi" -png -singlefile "$work/page.pdf" "$work/page" ;;
  pdftocairo) pdftocairo -r "$dpi" -png -singlefile "$work/page.pdf" "$work/page" ;;
  *) echo "PDF_RASTERISER must be pdftoppm or pdftocairo" >&2; exit 2 ;;
esac
mv "$work/page.png" "$out_png"
