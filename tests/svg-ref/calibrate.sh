#!/usr/bin/env bash
# Rerun the picture-comparison calibration and print its table.
#
# Usage: tests/svg-ref/calibrate.sh <out_dir>
#
# For each SVG in calibration/base, renders the reference (render.sh, 400x300 device px)
# and the candidate (candidate.sh, 200x150 CSS px at 192 dpi) and compares them: each must
# pass. For each SVG in calibration/mutations, named <base>--<mutation>.svg, renders the
# mutated SVG with the engine and compares it with the unmutated base's reference: each
# must fail. Each SVG in calibration/limits is a mutation named the same way that the
# comparison is known not to catch (below its stated detection limit); it is rendered and
# reported, marked "known miss" while it passes, and does not count as wrong. PNGs and
# difference maps go to out_dir. Exits 1 if any base or mutation comes out the wrong way.
#
# Needs: the reference image (docker build -f tests/svg-ref/Dockerfile -t
# rustyprint-svg-ref:2.62.4 .), the engine CLI (cargo build --release -p rustyprint-cli),
# the comparison tool (cargo build --release --manifest-path
# tests/svg-ref/compare/Cargo.toml), both under CARGO_TARGET_DIR or target/, and Poppler.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
repo="$(cd "$here/../.." && pwd)"
out="${1:?usage: $0 <out_dir>}"
mkdir -p "$out"
compare="${SVG_REF_COMPARE:-${CARGO_TARGET_DIR:-$repo/target}/release/svg-ref-compare}"
wrong=0

field() { sed -n "s/.* $1=\([^ ]*\).*/\1/p" <<<"$2"; }
row() { # case expected line
  local result="${3%% *}" verdict=ok
  if [ "$2" = limit ]; then
    [ "$result" = PASS ] && verdict="known miss"
  elif { [ "$2" = pass ] && [ "$result" != PASS ]; } || { [ "$2" = fail ] && [ "$result" != FAIL ]; }; then
    verdict=WRONG
    wrong=1
  fi
  printf '| %s | %s | %s | %s | %s | %s | %s | %s | %s | %s | %s | %s |\n' "$1" "$2" "$result" \
    "$(field bad_frac "$3")" "$(field win8_max "$3")" "$(field t_flat "$3")" \
    "$(field t_edge "$3")" "$(field ink_max "$3")" "$(field ink_ratio "$3")" \
    "$(field line_ink "$3")" "$(sed -n 's/.* fails=\[\(.*\)\]$/\1/p' <<<"$3")" "$verdict"
}

echo "| case | expected | result | bad_frac | win8_max | t_flat | t_edge | ink_max | ink_ratio | line_ink | fails | verdict |"
echo "|---|---|---|---|---|---|---|---|---|---|---|---|"
for svg in "$here"/calibration/base/*.svg; do
  name="$(basename "$svg" .svg)"
  "$here/render.sh" "$svg" "$out/$name.ref.png" 400 300
  "$here/candidate.sh" "$svg" "$out/$name.cand.png" 200 150
  line="$("$compare" "$out/$name.ref.png" "$out/$name.cand.png" --diff "$out/$name.diff.png" || true)"
  row "$name" pass "$line"
done
for set in mutations:fail limits:limit; do
  for svg in "$here/calibration/${set%%:*}"/*.svg; do
    [ -e "$svg" ] || continue
    name="$(basename "$svg" .svg)"
    base="${name%%--*}"
    "$here/candidate.sh" "$svg" "$out/$name.cand.png" 200 150
    line="$("$compare" "$out/$base.ref.png" "$out/$name.cand.png" --diff "$out/$name.diff.png" || true)"
    row "$name" "${set#*:}" "$line"
  done
done
exit "$wrong"
