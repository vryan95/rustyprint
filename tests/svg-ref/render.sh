#!/usr/bin/env bash
# Render an SVG to PNG with the pinned reference renderer (rsvg-convert, see Dockerfile).
#
# Usage: tests/svg-ref/render.sh <in.svg> <out.png> <width_px> <height_px>
#
# The container runs without a network and sees only the input file, its output directory
# and the repository's fonts/ directory (baked into the image). The picture is drawn on
# opaque white at exactly width_px x height_px. SVG_REF_IMAGE overrides the image tag.
set -euo pipefail

if [ "$#" -ne 4 ]; then
  echo "usage: $0 <in.svg> <out.png> <width_px> <height_px>" >&2
  exit 2
fi
in_svg="$1" out_png="$2" w="$3" h="$4"
image="${SVG_REF_IMAGE:-rustyprint-svg-ref:2.62.4}"

[ -f "$in_svg" ] || { echo "no such file: $in_svg" >&2; exit 1; }
in_dir="$(cd "$(dirname "$in_svg")" && pwd)"
out_dir="$(mkdir -p "$(dirname "$out_png")" && cd "$(dirname "$out_png")" && pwd)"

docker run --rm --network=none --read-only --tmpfs /tmp \
  -v "$in_dir/$(basename "$in_svg"):/in/picture.svg:ro" \
  -v "$out_dir:/out" \
  "$image" \
  rsvg-convert --width "$w" --height "$h" --background-color white \
    --format png --output "/out/$(basename "$out_png")" /in/picture.svg
