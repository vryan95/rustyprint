#!/usr/bin/env bash
# Render each capability probe with the reference renderer and with the engine, and compare.
#
# Usage: tests/svg-ref/capability/run.sh <out_dir>
#
# Writes <name>.ref.png, <name>.cand.png and <name>.diff.png per probe into out_dir and
# prints one comparison line per probe. Needs the reference image (see ../Dockerfile), the
# engine CLI (see ../candidate.sh) and the comparison tool built under CARGO_TARGET_DIR or
# target/ (cargo build --release --manifest-path tests/svg-ref/compare/Cargo.toml).
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
repo="$(cd "$here/../../.." && pwd)"
out="${1:?usage: $0 <out_dir>}"
mkdir -p "$out"
compare="${SVG_REF_COMPARE:-${CARGO_TARGET_DIR:-$repo/target}/release/svg-ref-compare}"
for svg in "$here"/*.svg; do
  name="$(basename "$svg" .svg)"
  "$here/../render.sh" "$svg" "$out/$name.ref.png" 400 300
  "$here/../candidate.sh" "$svg" "$out/$name.cand.png" 200 150
  printf '%-16s ' "$name"
  "$compare" "$out/$name.ref.png" "$out/$name.cand.png" --diff "$out/$name.diff.png" || true
done
