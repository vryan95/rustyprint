//! Real, searchable PDF text layout for SVG `<text>` and `<tspan>` elements.
//!
//! Reuses the engine's font selection (`fonts::select` via `svg::fonts::select_guarded` and
//! `fonts::script_fallback`), bidirectional level resolution (`unicode_bidi::BidiInfo`),
//! grapheme segmentation (`unicode_segmentation`), and HarfBuzz shaping (`text::shape_range`).
//!
//! Because `usvg` discards `direction` and `unicode-bidi`, this module extracts expanded
//! per-`<text>` and per-`<tspan>` bidi metadata directly from the checked `roxmltree::Document`
//! (including `<use>` expansions without mutating XML `id` attributes), computes visual glyph
//! positions with direction-dependent `text-anchor` and exhaustive 7-value `dominant-baseline`,
//! meters shaped glyphs against `max_svg_glyphs` as they are produced, and emits `TextRun`s
//! in logical reading order at their computed visual coordinates.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use resvg::usvg::{self, roxmltree};
use rustyprint_css::font_rules::FontSource;
use rustyprint_css::properties::types::{
    Direction, Display, FontSize, FontStyle, FontSynthesisStyle, SpecifiedLengthPercentage,
    Synthesis, UnicodeBidi,
};
use rustyprint_css::properties::{
    CssWideKeyword, LonghandId, PropertyDeclaration, SpecifiedValue, parse_declaration,
};
use rustyprint_css::values::LengthUnit as CssLengthUnit;
use unicode_bidi::{BidiClass, BidiInfo, Level, bidi_class};
use unicode_segmentation::UnicodeSegmentation;

use crate::Font;
use crate::display::{ActualTextMark, Color, Point, TextRun};
use crate::font::Instance;
use crate::fonts::FontChoice;
use crate::text::{Feature, ShapeOptions, count_shaped_glyphs, shape_range_checked};

use super::error::{SvgError, SvgWarning};
use super::fonts::{Fonts, SvgTextStyle, font_style, select_guarded};
use super::limits::SvgLimit;
use super::refs::{self, MatchResult};

/// Maximum `<use>` / element recursion depth when extracting text metadata.
const MAX_META_DEPTH: usize = 256;

/// Maximum element-walk steps during pre-conversion metadata extraction.
const MAX_META_STEPS: usize = 500_000;

/// How many XML elements / steps between render deadline checks.
const DEADLINE_STRIDE: usize = 4096;

/// SVG elements whose subtrees are templates, drawn only when referenced.
const TEMPLATE_TAGS: &[&str] = &[
    "defs",
    "clipPath",
    "mask",
    "pattern",
    "marker",
    "filter",
    "linearGradient",
    "radialGradient",
    "symbol",
    "style",
    "title",
    "desc",
    "metadata",
    "script",
    "foreignObject",
];

/// An open or close boundary of a `<tspan>` or `<a>` element inside a `<text>` element,
/// at a UTF-8 byte offset within the `<text>` element's normalized text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BidiEdge {
    pub pos: usize,
    pub start: bool,
    pub direction: Direction,
    pub unicode_bidi: UnicodeBidi,
}

/// First chunk coordinate extracted from `<text>` for identity matching against `usvg::Text`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum FirstCoord {
    /// Coordinate attribute is absent on `<text>` and its descendants (matches `None`).
    Absent,
    /// Explicit unitless/px first coordinate (matches `Some(v)` within 0.1 user units).
    Px(f32),
    /// Non-px unit, overridden by a child `<tspan>`, or shifted past a skipped leading span.
    Any,
}

/// Resolved bidirectional and positioning metadata for one `<text>` element in document
/// order (including instances expanded through `<use>`).
#[derive(Debug, Clone)]
pub(crate) struct TextMeta {
    /// Element `id` matching `usvg::Text::id()` (empty when unnamed or cloned through `<use>`).
    pub elem_id: String,
    /// Concatenated SVG-normalized text of the `<text>` element.
    pub text: String,
    /// First chunk `x` coordinate constraint for identity matching.
    pub first_x: FirstCoord,
    /// First chunk `y` coordinate constraint for identity matching.
    pub first_y: FirstCoord,
    /// Effective `direction` of the `<text>` element.
    pub direction: Direction,
    /// Effective `unicode-bidi` of the `<text>` element.
    pub unicode_bidi: UnicodeBidi,
    /// Start/end bidi edges for descendant `<tspan>`/`<a>` elements in tree order.
    pub edges: Vec<BidiEdge>,
    /// Effective `direction` of each text piece, keyed by normalized byte range.
    pub span_directions: Vec<(Range<usize>, Direction)>,
    /// Whether any element inside this `<text>` specified more than one value in `x`, `y`, `dx`, or `dy`.
    pub has_multi_shift: bool,
}

/// Result of binding a `usvg::Text` node in tree pre-order to its source [`TextMeta`].
#[derive(Debug, Clone)]
pub(crate) enum BoundMeta {
    /// Certain identity match to the source `<text>` element's metadata.
    Matched(TextMeta),
    /// Match could not be established with certainty; no other element's metadata may be used.
    Uncertain,
}

/// All `<text>` metadata extracted from one SVG document, bound to converted `usvg::Text`
/// nodes in tree pre-order.
#[derive(Debug, Clone, Default)]
pub(crate) struct DocumentTextMeta {
    pub entries: Vec<TextMeta>,
    pub bound: Vec<BoundMeta>,
}

/// Maximum distinct coordinate groups inspected for a single text node before treating
/// it as uncertain (bounds worst-case work even under adversarial sub-pixel collisions).
const MAX_COMPAT_GROUPS: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum CoordCell {
    Absent,
    Cell(i64),
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum CoordKey {
    Absent,
    Px(u32),
    Any,
}

fn coord_key(coord: FirstCoord) -> CoordKey {
    match coord {
        FirstCoord::Absent => CoordKey::Absent,
        FirstCoord::Px(v) => CoordKey::Px((v + 0.0).to_bits()),
        FirstCoord::Any => CoordKey::Any,
    }
}

fn px_cell(v: f32) -> Option<i64> {
    let scaled = (f64::from(v) * 10.0).floor();
    if scaled.is_finite() && (-1.0e15..=1.0e15).contains(&scaled) {
        Some(scaled as i64)
    } else {
        None
    }
}

fn coord_cell(coord: FirstCoord) -> Option<CoordCell> {
    match coord {
        FirstCoord::Absent => Some(CoordCell::Absent),
        FirstCoord::Px(v) => px_cell(v).map(CoordCell::Cell),
        FirstCoord::Any => None,
    }
}

fn actual_cells(actual: Option<f32>) -> ([Option<CoordCell>; 3], usize) {
    match actual {
        None => ([Some(CoordCell::Absent), None, None], 1),
        Some(v) => match px_cell(v) {
            Some(c) => (
                [
                    Some(CoordCell::Cell(c.saturating_sub(1))),
                    Some(CoordCell::Cell(c)),
                    Some(CoordCell::Cell(c.saturating_add(1))),
                ],
                3,
            ),
            None => ([None, None, None], 0),
        },
    }
}

struct EntryGroup {
    first_x: FirstCoord,
    first_y: FirstCoord,
    /// Sorted indices into `DocumentTextMeta::entries` sharing exact `(text, elem_id, first_x, first_y)`.
    indices: Vec<usize>,
    /// Prefix count of adjacent metadata transitions under `meta_data_equal`.
    /// All entries in `indices[l..r]` share identical metadata iff `diff_prefix[r - 1] == diff_prefix[l]`.
    diff_prefix: Vec<usize>,
    /// Number of rendered `usvg::Text` nodes globally compatible with this group.
    total_claims: usize,
}

#[derive(Default)]
struct TextBucket {
    by_exact: HashMap<(CoordKey, CoordKey), usize>,
    both_exact: HashMap<(CoordCell, CoordCell), Vec<usize>>,
    x_any_y_exact: HashMap<CoordCell, Vec<usize>>,
    x_exact_y_any: HashMap<CoordCell, Vec<usize>>,
    both_any: Vec<usize>,
}

fn collect_compat_groups(
    bucket: &TextBucket,
    groups: &[EntryGroup],
    actual_x: Option<f32>,
    actual_y: Option<f32>,
    out: &mut Vec<usize>,
    work: &mut usize,
) -> bool {
    out.clear();
    let (x_cells, x_len) = actual_cells(actual_x);
    let (y_cells, y_len) = actual_cells(actual_y);

    let visit = |list: &[usize], out: &mut Vec<usize>, work: &mut usize| -> bool {
        for &gid in list {
            *work = work.saturating_add(1);
            if let Some(group) = groups.get(gid)
                && coord_compatible(group.first_x, actual_x)
                && coord_compatible(group.first_y, actual_y)
            {
                if out.len() >= MAX_COMPAT_GROUPS {
                    return false;
                }
                out.push(gid);
            }
        }
        true
    };

    for cx in x_cells.iter().take(x_len).flatten() {
        for cy in y_cells.iter().take(y_len).flatten() {
            if let Some(list) = bucket.both_exact.get(&(*cx, *cy))
                && !visit(list, out, work)
            {
                return false;
            }
        }
    }
    for cy in y_cells.iter().take(y_len).flatten() {
        if let Some(list) = bucket.x_any_y_exact.get(cy)
            && !visit(list, out, work)
        {
            return false;
        }
    }
    for cx in x_cells.iter().take(x_len).flatten() {
        if let Some(list) = bucket.x_exact_y_any.get(cx)
            && !visit(list, out, work)
        {
            return false;
        }
    }
    visit(&bucket.both_any, out, work)
}

impl DocumentTextMeta {
    /// Binds every `usvg::Node::Text` in `tree.root()` (in pre-order, including inside
    /// zero-opacity groups) to its source [`TextMeta`] by identity. Any text node whose
    /// match is not certain is marked [`BoundMeta::Uncertain`] and never receives another
    /// element's metadata.
    pub(crate) fn bind_tree(&mut self, tree: &usvg::Tree) {
        let _ = self.bind_tree_with_work(tree);
    }

    fn bind_tree_with_work(&mut self, tree: &usvg::Tree) -> usize {
        let mut texts: Vec<&usvg::Text> = Vec::new();
        collect_tree_texts(tree.root(), &mut texts);
        let full_texts: Vec<String> = texts
            .iter()
            .map(|t| t.chunks().iter().map(usvg::TextChunk::text).collect())
            .collect();

        if texts.is_empty() {
            self.bound.clear();
            return 0;
        }

        let mut work = 0usize;

        // Fast path: exact 1-to-1 structural correspondence in document pre-order.
        if self.entries.len() == texts.len() {
            let mut all_match = true;
            for (i, ((text, full), entry)) in texts
                .iter()
                .zip(full_texts.iter())
                .zip(self.entries.iter())
                .enumerate()
            {
                if i.is_multiple_of(DEADLINE_STRIDE) {
                    rustyprint_dom::budget::check_deadline();
                }
                work = work.saturating_add(1);
                if !meta_compatible(entry, text, full) {
                    all_match = false;
                    break;
                }
            }
            if all_match {
                self.bound = self
                    .entries
                    .iter()
                    .cloned()
                    .map(BoundMeta::Matched)
                    .collect();
                return work;
            }
        }

        // General path: index entries by `(text, elem_id)` and coordinate cells so matching,
        // anchor monotonicity, and per-bracket tolerant binding run in linear/near-linear
        // time and linear memory without materialising an N×N candidate table.
        let mut buckets: HashMap<(&str, &str), TextBucket> = HashMap::new();
        let mut groups: Vec<EntryGroup> = Vec::new();
        for (j, entry) in self.entries.iter().enumerate() {
            if j.is_multiple_of(DEADLINE_STRIDE) {
                rustyprint_dom::budget::check_deadline();
            }
            work = work.saturating_add(1);
            let bucket = buckets
                .entry((entry.text.as_str(), entry.elem_id.as_str()))
                .or_default();
            let exact_key = (coord_key(entry.first_x), coord_key(entry.first_y));
            if let Some(&gid) = bucket.by_exact.get(&exact_key) {
                if let Some(group) = groups.get_mut(gid) {
                    let prev_same = group
                        .indices
                        .last()
                        .and_then(|&prev_j| self.entries.get(prev_j))
                        .is_some_and(|prev| meta_data_equal(prev, entry));
                    let next_diff = group
                        .diff_prefix
                        .last()
                        .copied()
                        .unwrap_or(0)
                        .saturating_add(usize::from(!prev_same));
                    group.indices.push(j);
                    group.diff_prefix.push(next_diff);
                }
            } else {
                let gid = groups.len();
                groups.push(EntryGroup {
                    first_x: entry.first_x,
                    first_y: entry.first_y,
                    indices: vec![j],
                    diff_prefix: vec![0],
                    total_claims: 0,
                });
                bucket.by_exact.insert(exact_key, gid);
                match (coord_cell(entry.first_x), coord_cell(entry.first_y)) {
                    (Some(cx), Some(cy)) => {
                        bucket.both_exact.entry((cx, cy)).or_default().push(gid)
                    }
                    (None, Some(cy)) => bucket.x_any_y_exact.entry(cy).or_default().push(gid),
                    (Some(cx), None) => bucket.x_exact_y_any.entry(cx).or_default().push(gid),
                    (None, None) => bucket.both_any.push(gid),
                }
            }
        }

        // Pass 1: locate unique 1-to-1 anchors globally, then keep only those whose entry
        // indices are strictly monotonic with every other raw unique via a forward prefix-max
        // pass and a backward suffix-min pass.
        let mut raw_candidates: Vec<Option<(usize, usize)>> = vec![None; texts.len()];
        let mut compat_buf: Vec<usize> = Vec::new();
        for (i, (text, full)) in texts.iter().zip(full_texts.iter()).enumerate() {
            if i.is_multiple_of(DEADLINE_STRIDE) {
                rustyprint_dom::budget::check_deadline();
            }
            let Some(bucket) = buckets.get(&(full.as_str(), text.id())) else {
                continue;
            };
            let first_chunk = text.chunks().first();
            let actual_x = first_chunk.and_then(usvg::TextChunk::x);
            let actual_y = first_chunk.and_then(usvg::TextChunk::y);
            let within_cap = collect_compat_groups(
                bucket,
                &groups,
                actual_x,
                actual_y,
                &mut compat_buf,
                &mut work,
            );
            let mut total_entries = 0usize;
            let mut sole_pair: Option<(usize, usize)> = None;
            for &gid in &compat_buf {
                if let Some(group) = groups.get_mut(gid) {
                    group.total_claims = group.total_claims.saturating_add(1);
                    total_entries = total_entries.saturating_add(group.indices.len());
                    if total_entries == 1
                        && let Some(&j) = group.indices.first()
                    {
                        sole_pair = Some((j, gid));
                    }
                }
            }
            if within_cap
                && total_entries == 1
                && let Some(slot) = raw_candidates.get_mut(i)
            {
                *slot = sole_pair;
            }
        }

        let raw_uniques: Vec<Option<usize>> = raw_candidates
            .into_iter()
            .map(|opt| {
                let (j, gid) = opt?;
                (groups.get(gid).map(|g| g.total_claims) == Some(1)).then_some(j)
            })
            .collect();

        let mut ok_before = vec![false; texts.len()];
        let mut prefix_max: Option<usize> = None;
        for (i, &opt_j) in raw_uniques.iter().enumerate() {
            if i.is_multiple_of(DEADLINE_STRIDE) {
                rustyprint_dom::budget::check_deadline();
            }
            work = work.saturating_add(1);
            if let Some(j) = opt_j {
                if let Some(slot) = ok_before.get_mut(i) {
                    *slot = prefix_max.is_none_or(|m| m < j);
                }
                prefix_max = Some(prefix_max.map_or(j, |m| m.max(j)));
            }
        }

        let mut anchors: Vec<Option<usize>> = vec![None; texts.len()];
        let mut suffix_min: Option<usize> = None;
        for (i, &opt_j) in raw_uniques.iter().enumerate().rev() {
            if i.is_multiple_of(DEADLINE_STRIDE) {
                rustyprint_dom::budget::check_deadline();
            }
            work = work.saturating_add(1);
            if let Some(j) = opt_j {
                if ok_before.get(i).copied().unwrap_or(false)
                    && suffix_min.is_none_or(|m| j < m)
                    && let Some(slot) = anchors.get_mut(i)
                {
                    *slot = Some(j);
                }
                suffix_min = Some(suffix_min.map_or(j, |m| m.min(j)));
            }
        }

        // Pass 2: process each anchor-delimited bracket `(lo, hi)` independently. Distinct
        // brackets have disjoint entry ranges `(lo, hi)`, so per-group claim counts inside
        // the bracket equal exact per-entry claim counts without materialising all pairs.
        let mut bound = vec![BoundMeta::Uncertain; texts.len()];
        let mut bracket_slices: Vec<(usize, usize, usize)> = Vec::new();
        let mut text_slice_ranges: Vec<(usize, usize)> = Vec::new();
        let mut bracket_claims: HashMap<usize, usize> = HashMap::new();
        let mut group_cursors: HashMap<usize, usize> = HashMap::new();

        let mut pos = 0usize;
        while pos < texts.len() {
            if let Some(anchor_j) = anchors.get(pos).copied().flatten() {
                if let Some(entry) = self.entries.get(anchor_j)
                    && let Some(slot) = bound.get_mut(pos)
                {
                    *slot = BoundMeta::Matched(entry.clone());
                }
                pos += 1;
                continue;
            }

            let mut bracket_end = pos;
            while bracket_end < texts.len() && anchors.get(bracket_end).copied().flatten().is_none()
            {
                bracket_end += 1;
            }
            let lo = pos
                .checked_sub(1)
                .and_then(|p| anchors.get(p).copied().flatten());
            let hi = anchors.get(bracket_end).copied().flatten();

            bracket_slices.clear();
            text_slice_ranges.clear();
            bracket_claims.clear();
            group_cursors.clear();

            for i in pos..bracket_end {
                if i.is_multiple_of(DEADLINE_STRIDE) {
                    rustyprint_dom::budget::check_deadline();
                }
                let start = bracket_slices.len();
                if let (Some(text), Some(full)) = (texts.get(i), full_texts.get(i))
                    && let Some(bucket) = buckets.get(&(full.as_str(), text.id()))
                {
                    let first_chunk = text.chunks().first();
                    let actual_x = first_chunk.and_then(usvg::TextChunk::x);
                    let actual_y = first_chunk.and_then(usvg::TextChunk::y);
                    let within_cap = collect_compat_groups(
                        bucket,
                        &groups,
                        actual_x,
                        actual_y,
                        &mut compat_buf,
                        &mut work,
                    );
                    if within_cap {
                        for &gid in &compat_buf {
                            if let Some(group) = groups.get(gid) {
                                let l =
                                    lo.map_or(0, |p| group.indices.partition_point(|&j| j <= p));
                                let r = hi.map_or(group.indices.len(), |n| {
                                    group.indices.partition_point(|&j| j < n)
                                });
                                work = work.saturating_add(1);
                                if l < r {
                                    bracket_slices.push((gid, l, r));
                                    *bracket_claims.entry(gid).or_insert(0) += 1;
                                }
                            }
                        }
                    }
                }
                let end = bracket_slices.len();
                text_slice_ranges.push((start, end));
            }

            let mut last_entry: Option<usize> = lo;
            for (rel_i, &(s_start, s_end)) in text_slice_ranges.iter().enumerate() {
                let i = pos + rel_i;
                if i.is_multiple_of(DEADLINE_STRIDE) {
                    rustyprint_dom::budget::check_deadline();
                }
                let Some(slices) = bracket_slices.get(s_start..s_end) else {
                    continue;
                };
                let Some(&(first_gid, first_l, _)) = slices.first() else {
                    continue;
                };
                let Some(first_entry) = groups
                    .get(first_gid)
                    .and_then(|g| g.indices.get(first_l))
                    .and_then(|&j| self.entries.get(j))
                else {
                    continue;
                };

                let mut total_matching = 0usize;
                let mut all_identical = true;
                for &(gid, l, r) in slices {
                    work = work.saturating_add(1);
                    let Some(group) = groups.get(gid) else {
                        all_identical = false;
                        break;
                    };
                    let slice_same = group.diff_prefix.get(r.saturating_sub(1))
                        == group.diff_prefix.get(l)
                        && group
                            .indices
                            .get(l)
                            .and_then(|&j| self.entries.get(j))
                            .is_some_and(|e| meta_data_equal(first_entry, e));
                    if !slice_same {
                        all_identical = false;
                        break;
                    }
                    total_matching = total_matching.saturating_add(r.saturating_sub(l));
                }
                if !all_identical {
                    continue;
                }

                let claims_fit = slices.iter().all(|&(gid, _, _)| {
                    bracket_claims.get(&gid).copied().unwrap_or(usize::MAX) <= total_matching
                });
                if !claims_fit {
                    continue;
                }

                let mut best: Option<(usize, usize)> = None;
                for &(gid, l, r) in slices {
                    let Some(group) = groups.get(gid) else {
                        continue;
                    };
                    let cursor = group_cursors.entry(gid).or_insert(l);
                    if *cursor < l {
                        *cursor = l;
                    }
                    while *cursor < r {
                        let Some(&j) = group.indices.get(*cursor) else {
                            break;
                        };
                        if last_entry.is_none_or(|prev| j > prev) {
                            if best.is_none_or(|(best_j, _)| j < best_j) {
                                best = Some((j, gid));
                            }
                            break;
                        }
                        work = work.saturating_add(1);
                        *cursor += 1;
                    }
                }

                if let Some((j, best_gid)) = best
                    && let Some(entry) = self.entries.get(j)
                    && let Some(slot) = bound.get_mut(i)
                {
                    *slot = BoundMeta::Matched(entry.clone());
                    if let Some(cursor) = group_cursors.get_mut(&best_gid) {
                        *cursor = cursor.saturating_add(1);
                    }
                    last_entry = Some(j);
                }
            }

            pos = bracket_end;
        }

        self.bound = bound;
        work
    }

    pub(crate) fn bound_at(&self, index: usize) -> Option<&BoundMeta> {
        self.bound.get(index)
    }
}

/// Counts `usvg::Node::Text` descendants of `group` in tree pre-order (used to keep the
/// painter's text-node index aligned when an `opacity == 0` group is skipped).
pub(crate) fn count_group_text_nodes(group: &usvg::Group) -> usize {
    let mut count = 0usize;
    for child in group.children() {
        match child {
            usvg::Node::Group(inner) => count = count.saturating_add(count_group_text_nodes(inner)),
            usvg::Node::Text(_) => count = count.saturating_add(1),
            usvg::Node::Path(_) | usvg::Node::Image(_) => {}
        }
    }
    count
}

fn collect_tree_texts<'a>(group: &'a usvg::Group, out: &mut Vec<&'a usvg::Text>) {
    for child in group.children() {
        match child {
            usvg::Node::Group(inner) => collect_tree_texts(inner, out),
            usvg::Node::Text(text) => out.push(text),
            usvg::Node::Path(_) | usvg::Node::Image(_) => {}
        }
    }
}

fn meta_data_equal(a: &TextMeta, b: &TextMeta) -> bool {
    a.direction == b.direction
        && a.unicode_bidi == b.unicode_bidi
        && a.edges == b.edges
        && a.span_directions == b.span_directions
        && a.has_multi_shift == b.has_multi_shift
}

fn coord_compatible(expected: FirstCoord, actual: Option<f32>) -> bool {
    match expected {
        FirstCoord::Absent => actual.is_none(),
        FirstCoord::Px(ex) => actual.is_some_and(|tx| (tx - ex).abs() <= 0.1),
        FirstCoord::Any => true,
    }
}

fn meta_compatible(entry: &TextMeta, text: &usvg::Text, full_text: &str) -> bool {
    if entry.text != full_text || entry.elem_id != text.id() {
        return false;
    }
    let first_chunk = text.chunks().first();
    coord_compatible(entry.first_x, first_chunk.and_then(usvg::TextChunk::x))
        && coord_compatible(entry.first_y, first_chunk.and_then(usvg::TextChunk::y))
}

/// Maximum Unicode scalar values per single shaping call when measuring declared-font
/// expansion before `usvg` conversion.
///
/// HarfRust caps a single shaping call's output at `max(input_len * 256, 65_536)` glyphs.
/// At 2,000 characters per window, a worst-case 256× expanding font produces at most
/// 512,000 glyphs (~20–45 MiB) in one call and stops immediately on the first window once
/// `expanded_chars * expansion_factor > remaining_glyphs`.
const PRECHECK_WINDOW_CHARS: usize = 2_000;

/// Maximum normalized characters allowed in a single `<text>` chunk before conversion is
/// refused with `max_svg_glyphs`. `usvg`'s horizontal text layout is quadratic in chunk
/// length; at 40,000 characters a single chunk converts in under one second with bundled
/// fonts, while ordinary documents are far below it.
const MAX_TEXT_CHUNK_CHARS: u64 = 40_000;

/// Pre-conversion check of SVG text glyphs against `remaining_glyphs`, using the expanded
/// character count computed by [`refs::check`] (which follows every reference kind).
///
/// - Refuses any single text chunk longer than [`MAX_TEXT_CHUNK_CHARS`] before `usvg` runs.
/// - For SVGs using only bundled fonts (no `FontSource::Data` faces in `text_style`), checks
///   `expanded_chars` against `remaining_glyphs * 4 + 256` with zero extra shaping.
/// - For SVGs that declare local `@font-face` rules (or inline `<svg>` inheriting host
///   `@font-face` rules), shapes every `<text>` element in `xml` (in bounded windows of at
///   most [`PRECHECK_WINDOW_CHARS`] characters, with no reference walk) against every
///   declared non-bundled face under every shaping condition SVG text routes can pass (both
///   text directions, `@font-face` `font-feature-settings`, `smcp` when `small-caps` is
///   present and supported, and variation settings when the face is variable). Multiplies
///   the worst-case rounded-up expansion factor (`ceil(glyphs / chars)`, at least 1) into
///   `expanded_chars` and stops immediately as soon as the product exceeds `remaining_glyphs`
///   or HarfRust reports truncation (`!allocation_successful()`).
pub(crate) fn precheck_text_glyphs(
    xml: &roxmltree::Document,
    text_style: &SvgTextStyle,
    expanded_chars: u64,
    max_text_chunk_chars: u64,
    remaining_glyphs: u64,
    configured_glyphs: u64,
) -> Result<(), SvgError> {
    let limit_err = || SvgError::LimitExceeded {
        limit: SvgLimit::Glyphs,
        max: configured_glyphs,
    };

    if max_text_chunk_chars > MAX_TEXT_CHUNK_CHARS {
        return Err(limit_err());
    }

    let declared_faces = collect_declared_font_conditions(xml, text_style);
    if declared_faces.is_empty() {
        let cap = remaining_glyphs.saturating_mul(4).saturating_add(256);
        if expanded_chars > cap {
            return Err(limit_err());
        }
        return Ok(());
    }

    if expanded_chars == 0 {
        return Ok(());
    }
    if expanded_chars > remaining_glyphs {
        return Err(limit_err());
    }

    let unique_texts = collect_all_document_texts(xml);
    let mut max_factor = 1u64;
    for text in &unique_texts {
        for (font, features) in &declared_faces {
            for rtl in [false, true] {
                let shape_opts = ShapeOptions {
                    rtl,
                    language: None,
                    features,
                };
                let mut cursor = 0usize;
                while cursor < text.len() {
                    rustyprint_dom::budget::check_deadline();
                    let Some(rem) = text.get(cursor..) else {
                        break;
                    };
                    let win_len = next_precheck_window_len(rem);
                    let win_end = cursor + win_len;
                    let Some(win_slice) = text.get(cursor..win_end) else {
                        break;
                    };
                    let Some(glyphs) =
                        count_shaped_glyphs(font, text, cursor..win_end, &shape_opts)
                    else {
                        return Err(limit_err());
                    };
                    let win_chars = u64::try_from(win_slice.chars().count()).unwrap_or(1).max(1);
                    let ratio = u64::try_from(glyphs)
                        .unwrap_or(u64::MAX)
                        .div_ceil(win_chars)
                        .max(1);
                    max_factor = max_factor.max(ratio);
                    if expanded_chars.saturating_mul(max_factor) > remaining_glyphs {
                        return Err(limit_err());
                    }
                    cursor = win_end;
                }
            }
        }
    }
    Ok(())
}

/// Collects deduplicated normalized character data from every `<text>` element anywhere in
/// `xml` (whether or not anything refers to it, without following references other than
/// `<tref>`'s own text content).
fn collect_all_document_texts(xml: &roxmltree::Document) -> Vec<String> {
    let mut has_tref = false;
    let mut has_preserve_on_use = false;
    let mut text_nodes = Vec::new();
    for node in xml.descendants() {
        if node.is_element() && in_svg_ns(node) {
            match node.tag_name().name() {
                "text" => text_nodes.push(node),
                "tref" => has_tref = true,
                "use"
                    if !has_preserve_on_use
                        && node
                            .ancestors()
                            .find_map(|a| a.attribute((XML_NS, "space")))
                            .is_some_and(|v| v.trim() == "preserve") =>
                {
                    has_preserve_on_use = true;
                }
                _ => {}
            }
        }
    }
    if text_nodes.is_empty() {
        return Vec::new();
    }
    let mut by_id: HashMap<&str, roxmltree::Node<'_, '_>> = HashMap::new();
    if has_tref {
        for node in xml.descendants() {
            if node.is_element()
                && let Some(id) = node.attribute("id")
            {
                by_id.entry(id).or_insert(node);
            }
        }
    }
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for node in text_nodes {
        rustyprint_dom::budget::check_deadline();
        let s = refs::collect_text_element_string(node, &by_id, false);
        if !s.is_empty() && seen.insert(s.clone()) {
            out.push(s);
        }
        if has_preserve_on_use {
            let preserved = refs::collect_text_element_string(node, &by_id, true);
            if !preserved.is_empty() && seen.insert(preserved.clone()) {
                out.push(preserved);
            }
        }
    }
    out
}

type VariationSet = Vec<([u8; 4], f32)>;

/// Collects each non-bundled declared font face in `text_style` paired with each OpenType
/// feature list and variation instance that the SVG text routes (real-text and `usvg`
/// outline) can pass to HarfRust.
fn collect_declared_font_conditions(
    xml: &roxmltree::Document,
    text_style: &SvgTextStyle,
) -> Vec<(Font, Vec<Feature>)> {
    let faces = &text_style.style.font_rules.faces;
    if faces.is_empty() {
        return Vec::new();
    }

    let mut has_small_caps: Option<bool> = None;
    let mut doc_variations: Option<Vec<VariationSet>> = None;
    let mut loaded_by_bytes: Vec<(Arc<[u8]>, Font)> = Vec::new();
    let mut out: Vec<(Font, Vec<Feature>)> = Vec::new();

    for face in faces {
        rustyprint_dom::budget::check_deadline();
        let Some(data) = face.sources.iter().find_map(|src| match src {
            FontSource::Data(bytes) => Some(bytes),
            FontSource::Local(_) => None,
        }) else {
            continue;
        };
        let base_font = if let Some((_, cached)) = loaded_by_bytes
            .iter()
            .find(|(bytes, _)| Arc::ptr_eq(bytes, data) || bytes.as_ref() == data.as_ref())
        {
            cached.clone()
        } else {
            let Ok(parsed) = Font::from_file(data, 0) else {
                continue;
            };
            loaded_by_bytes.push((data.clone(), parsed.clone()));
            parsed
        };

        // Variation instances: non-variable fonts have no axes, so only the base instance exists.
        let mut font_instances: Vec<Font> = vec![base_font.clone()];
        if !base_font.axes().is_empty() {
            let mut push_vars = |vars: Vec<([u8; 4], f32)>| {
                if vars.is_empty() {
                    return;
                }
                let inst = base_font.with_instance(Instance {
                    variations: vars,
                    ..Instance::default()
                });
                if !font_instances.contains(&inst) {
                    font_instances.push(inst);
                }
            };

            let mut face_vars: Vec<([u8; 4], f32)> = face.variation_settings.to_vec();
            for &(tag, val) in text_style.style.font_variation_settings.iter() {
                face_vars.retain(|(t, _)| *t != tag);
                face_vars.push((tag, val));
            }
            push_vars(face_vars);

            // Standard CSS-mapped axes passed by both `fonts.rs::instance` (real-text) and
            // `usvg::convert_font`/`with_optical_sizing` (outline): host style, axis extremes,
            // and explicit SVG `font-weight` values.
            const CSS_MAPPED_AXES: &[[u8; 4]] = &[*b"wght", *b"wdth", *b"ital", *b"slnt", *b"opsz"];
            let mut host_mapped = Vec::new();
            let mut all_min = Vec::new();
            let mut all_max = Vec::new();
            let mut bold_slanted = Vec::new();
            for axis in base_font.axes() {
                if !CSS_MAPPED_AXES.contains(&axis.tag) {
                    continue;
                }
                push_vars(vec![(axis.tag, axis.min)]);
                push_vars(vec![(axis.tag, axis.max)]);
                all_min.push((axis.tag, axis.min));
                all_max.push((axis.tag, axis.max));
                match &axis.tag {
                    b"wght" => {
                        host_mapped.push((*b"wght", text_style.style.font_weight));
                        bold_slanted.push((*b"wght", axis.max));
                    }
                    b"wdth" => host_mapped.push((*b"wdth", text_style.style.font_width)),
                    b"ital" => {
                        if text_style.style.font_style
                            != rustyprint_css::properties::types::FontStyle::Normal
                        {
                            host_mapped.push((*b"ital", 1.0));
                        }
                        bold_slanted.push((*b"ital", axis.max));
                    }
                    b"slnt" => {
                        match text_style.style.font_style {
                            rustyprint_css::properties::types::FontStyle::Italic => {
                                host_mapped.push((*b"slnt", -14.0));
                            }
                            rustyprint_css::properties::types::FontStyle::Oblique(angle) => {
                                host_mapped.push((*b"slnt", -angle));
                            }
                            rustyprint_css::properties::types::FontStyle::Normal => {}
                        }
                        bold_slanted.push((*b"slnt", axis.min));
                    }
                    b"opsz" => host_mapped.push((*b"opsz", text_style.style.font_size)),
                    _ => {}
                }
            }
            push_vars(host_mapped);
            push_vars(all_min);
            push_vars(all_max);
            push_vars(bold_slanted);

            if base_font.axes().iter().any(|a| a.tag == *b"wght") {
                for w in collect_svg_font_weights(xml) {
                    push_vars(vec![(*b"wght", w)]);
                }
            }

            let extra_vars =
                doc_variations.get_or_insert_with(|| collect_svg_variation_settings(xml));
            for vars in extra_vars {
                push_vars(vars.clone());
            }
        }

        // Feature sets passed by the SVG text routes:
        // - `&[]`: `usvg` outline route default (and real-text default when face has no features).
        // - `face.feature_settings`: real-text route (`svg/text.rs::layout_real_text`).
        // - `[smcp=1]`: `usvg` outline route when `font-variant="small-caps"` is present and the
        //   font defines an `smcp` feature. (`kern=0` is GPOS-only and cannot change glyph count.)
        let mut feature_sets: Vec<Vec<Feature>> = vec![Vec::new()];
        if !face.feature_settings.is_empty() {
            let face_feats: Vec<Feature> = face
                .feature_settings
                .iter()
                .map(|s| Feature::new(&s.tag, s.value))
                .collect();
            if !feature_sets.contains(&face_feats) {
                feature_sets.push(face_feats);
            }
        }
        if base_font.has_feature(b"smcp")
            && *has_small_caps.get_or_insert_with(|| svg_mentions_small_caps(xml))
        {
            let smcp = vec![Feature::new(b"smcp", 1)];
            if !feature_sets.contains(&smcp) {
                feature_sets.push(smcp);
            }
        }

        for font in font_instances {
            for features in &feature_sets {
                if !out.iter().any(|(existing_font, existing_feats)| {
                    existing_font == &font && existing_feats == features
                }) {
                    out.push((font.clone(), features.clone()));
                }
            }
        }
    }

    out
}

fn contains_ascii_ignore_case(haystack: &str, needle: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || h.len() < n.len() {
        return false;
    }
    h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

fn svg_mentions_small_caps(xml: &roxmltree::Document) -> bool {
    for node in xml.descendants() {
        if !node.is_element() {
            continue;
        }
        if refs::is_style_sheet(node) {
            for child in node.children().filter(roxmltree::Node::is_text) {
                if child
                    .text()
                    .is_some_and(|t| contains_ascii_ignore_case(t, "small-caps"))
                {
                    return true;
                }
            }
            continue;
        }
        for attr in node.attributes() {
            if matches!(attr.name(), "font-variant" | "font" | "style")
                && contains_ascii_ignore_case(attr.value(), "small-caps")
            {
                return true;
            }
        }
    }
    false
}

fn collect_svg_variation_settings(xml: &roxmltree::Document) -> Vec<VariationSet> {
    let mut out: Vec<VariationSet> = Vec::new();
    let mut push_decl = |value: &str| {
        if let Ok(decls) = parse_declaration("font-variation-settings", value) {
            for decl in decls {
                if let PropertyDeclaration::Value(SpecifiedValue::FontVariationSettings(vars)) =
                    decl
                    && !vars.is_empty()
                {
                    let vec: Vec<([u8; 4], f32)> = vars.iter().copied().collect();
                    if !out.contains(&vec) {
                        out.push(vec);
                    }
                }
            }
        }
    };
    for node in xml.descendants() {
        if !node.is_element() {
            continue;
        }
        if refs::is_style_sheet(node) {
            let css: String = node
                .children()
                .filter(roxmltree::Node::is_text)
                .filter_map(|c| c.text())
                .collect();
            if contains_ascii_ignore_case(&css, "font-variation-settings") {
                let sheet = simplecss::StyleSheet::parse(&css);
                for rule in &sheet.rules {
                    for decl in &rule.declarations {
                        if decl.name == "font-variation-settings" {
                            push_decl(decl.value);
                        }
                    }
                }
            }
            continue;
        }
        if let Some(attr) = refs::usvg_attr(node, "font-variation-settings") {
            push_decl(attr.value());
        }
        if let Some(style_attr) = refs::usvg_attr(node, "style")
            && contains_ascii_ignore_case(style_attr.value(), "font-variation-settings")
        {
            for decl in simplecss::DeclarationTokenizer::from(style_attr.value()) {
                if decl.name == "font-variation-settings" {
                    push_decl(decl.value);
                }
            }
        }
    }
    out
}

fn collect_svg_font_weights(xml: &roxmltree::Document) -> Vec<f32> {
    let mut out: Vec<f32> = Vec::new();
    let mut push_decl = |prop: &str, value: &str| {
        if let Ok(decls) = parse_declaration(prop, value) {
            for decl in decls {
                if let PropertyDeclaration::Value(SpecifiedValue::FontWeight(w)) = decl {
                    let num = match w {
                        rustyprint_css::properties::types::FontWeight::Absolute(n) => n,
                        rustyprint_css::properties::types::FontWeight::Bolder => 700.0,
                        rustyprint_css::properties::types::FontWeight::Lighter => 100.0,
                    };
                    if num.is_finite() && !out.iter().any(|&x| (x - num).abs() < 0.5) {
                        out.push(num);
                    }
                }
            }
        }
    };
    for node in xml.descendants() {
        if !node.is_element() {
            continue;
        }
        if refs::is_style_sheet(node) {
            let css: String = node
                .children()
                .filter(roxmltree::Node::is_text)
                .filter_map(|c| c.text())
                .collect();
            if contains_ascii_ignore_case(&css, "font") {
                let sheet = simplecss::StyleSheet::parse(&css);
                for rule in &sheet.rules {
                    for decl in &rule.declarations {
                        if matches!(decl.name, "font-weight" | "font") {
                            push_decl(decl.name, decl.value);
                        }
                    }
                }
            }
            continue;
        }
        if let Some(attr) = refs::usvg_attr(node, "font-weight") {
            push_decl("font-weight", attr.value());
        }
        if let Some(style_attr) = refs::usvg_attr(node, "style")
            && contains_ascii_ignore_case(style_attr.value(), "font")
        {
            for decl in simplecss::DeclarationTokenizer::from(style_attr.value()) {
                if matches!(decl.name, "font-weight" | "font") {
                    push_decl(decl.name, decl.value);
                }
            }
        }
    }
    out
}

/// Returns the byte length of the next shaping window in `slice` (non-empty), bounded to at
/// most [`PRECHECK_WINDOW_CHARS`] Unicode scalar values.
///
/// Prefers splitting at a whitespace boundary in the upper half of the window, falling back
/// to the last grapheme cluster boundary that fits (or the `PRECHECK_WINDOW_CHARS`-th scalar
/// value if a single pathological grapheme cluster itself exceeds the cap).
fn next_precheck_window_len(slice: &str) -> usize {
    let mut chars = 0usize;
    let mut last_grapheme_end = 0usize;
    let mut last_ws_end: Option<usize> = None;
    let half = PRECHECK_WINDOW_CHARS / 2;
    for (idx, grapheme) in slice.grapheme_indices(true) {
        let g_chars = grapheme.chars().count();
        if chars.saturating_add(g_chars) > PRECHECK_WINDOW_CHARS {
            if let Some(ws_end) = last_ws_end {
                return ws_end;
            }
            if last_grapheme_end > 0 {
                return last_grapheme_end;
            }
            return slice
                .char_indices()
                .nth(PRECHECK_WINDOW_CHARS)
                .map_or(slice.len(), |(i, _)| i);
        }
        chars += g_chars;
        let end = idx + grapheme.len();
        last_grapheme_end = end;
        if chars >= half && grapheme.chars().any(char::is_whitespace) {
            last_ws_end = Some(end);
        }
    }
    slice.len()
}

/// Extracts expanded `<text>` bidirectional and positioning metadata from `xml` without
/// mutating any XML attributes or `id` values.
pub(crate) fn extract_metadata(
    xml: &roxmltree::Document,
    initial_direction: Direction,
) -> DocumentTextMeta {
    let texts = refs::style_texts(xml);
    let sheet = refs::resolve_css(&texts);
    let mut by_id: HashMap<&str, roxmltree::Node<'_, '_>> = HashMap::new();
    let mut by_id_last: HashMap<&str, roxmltree::Node<'_, '_>> = HashMap::new();
    for node in xml.descendants() {
        if node.is_element() {
            if let Some(id) = node.attribute("id") {
                by_id.entry(id).or_insert(node);
            }
            if in_svg_ns(node)
                && node.tag_name().name() != "style"
                && let Some(id) = refs::usvg_attr(node, "id").map(|a| a.value())
                && !id.is_empty()
            {
                by_id_last.insert(id, node);
            }
        }
    }
    let mut extractor = MetaExtractor {
        sheet: &sheet,
        by_id,
        by_id_last,
        entries: Vec::new(),
        open_uses: Vec::new(),
        steps: 0,
    };
    extractor.walk_element(
        xml.root_element(),
        initial_direction,
        UnicodeBidi::Normal,
        XmlSpace::Default,
        false,
        0,
    );
    DocumentTextMeta {
        entries: extractor.entries,
        bound: Vec::new(),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum XmlSpace {
    Default,
    Preserve,
}

struct MetaExtractor<'a, 'input> {
    sheet: &'a simplecss::StyleSheet<'a>,
    by_id: HashMap<&'a str, roxmltree::Node<'a, 'input>>,
    by_id_last: HashMap<&'a str, roxmltree::Node<'a, 'input>>,
    entries: Vec<TextMeta>,
    open_uses: Vec<roxmltree::NodeId>,
    steps: usize,
}

impl<'a, 'input> MetaExtractor<'a, 'input> {
    fn step(&mut self) {
        self.steps = self.steps.saturating_add(1);
        if self.steps.is_multiple_of(DEADLINE_STRIDE) {
            rustyprint_dom::budget::check_deadline();
        }
    }

    /// Mirrors `usvg`'s `resolve_text_flow_path` and `parser::shapes::convert`: a `<textPath>`
    /// draws only when its inline `path` attribute parses to a non-empty path or its `href`
    /// resolves (last-wins) to a path/basic shape with positive geometry and a valid transform.
    fn text_path_resolves(&self, node: roxmltree::Node<'a, 'input>) -> bool {
        if let Some(path_data) = refs::usvg_attr(node, "path")
            && svgtypes::SimplifyingPathParser::from(path_data.value()).any(|seg| seg.is_ok())
        {
            return true;
        }
        let Some(href_id) = refs::usvg_attr(node, "href").and_then(|a| refs::href_id(a.value()))
        else {
            return false;
        };
        let Some(&target) = self.by_id_last.get(href_id) else {
            return false;
        };
        if !in_svg_ns(target) || !has_valid_transform(target) {
            return false;
        }
        match target.tag_name().name() {
            "path" => refs::usvg_attr(target, "d").is_some_and(|d| {
                svgtypes::SimplifyingPathParser::from(d.value()).any(|seg| seg.is_ok())
            }),
            "rect" => {
                has_positive_svg_length(target, "width")
                    && has_positive_svg_length(target, "height")
            }
            "circle" => has_positive_svg_length(target, "r"),
            "ellipse" => has_positive_ellipse_radii(target),
            "line" => true,
            "polyline" | "polygon" => refs::usvg_attr(target, "points")
                .is_some_and(|p| svgtypes::PointsParser::from(p.value()).take(2).count() >= 2),
            _ => false,
        }
    }

    fn walk_element(
        &mut self,
        node: roxmltree::Node<'a, 'input>,
        inherited_dir: Direction,
        inherited_bidi: UnicodeBidi,
        inherited_space: XmlSpace,
        inherited_font_zero: bool,
        depth: usize,
    ) {
        self.step();
        if self.steps > MAX_META_STEPS
            || depth > MAX_META_DEPTH
            || !node.is_element()
            || !in_svg_ns(node)
        {
            return;
        }
        let tag = node.tag_name().name();
        if TEMPLATE_TAGS.contains(&tag) && depth > 0 {
            return;
        }
        let props = self.element_props(node);
        if props.display_none || !condition_passes(node) || !has_valid_transform(node) {
            return;
        }
        let dir = resolve_direction(props.direction, inherited_dir);
        let bidi = resolve_unicode_bidi(props.unicode_bidi, inherited_bidi);
        let space = props.xml_space.unwrap_or(inherited_space);
        let font_zero = resolve_font_size_zero(props.font_size_zero, inherited_font_zero);

        if tag == "text" {
            let meta = self.collect_text(node, dir, bidi, space, font_zero);
            if !meta.text.is_empty() {
                self.entries.push(meta);
            }
            return;
        }
        if tag == "switch" {
            if let Some(chosen) = node
                .children()
                .find(|c| c.is_element() && in_svg_ns(*c) && condition_passes(*c))
            {
                self.walk_element(chosen, dir, bidi, space, font_zero, depth + 1);
            }
            return;
        }
        if tag == "use" {
            if let Some(href_id) =
                refs::usvg_attr(node, "href").and_then(|a| refs::href_id(a.value()))
                && let Some(&target) = self.by_id.get(href_id)
                && !self.open_uses.contains(&target.id())
            {
                let target_tag = target.tag_name().name();
                if target_tag == "symbol" || !TEMPLATE_TAGS.contains(&target_tag) {
                    self.open_uses.push(target.id());
                    if target_tag == "symbol" {
                        let target_props = self.element_props(target);
                        if !target_props.display_none
                            && condition_passes(target)
                            && has_valid_transform(target)
                        {
                            let target_dir = resolve_direction(target_props.direction, dir);
                            let target_bidi = resolve_unicode_bidi(target_props.unicode_bidi, bidi);
                            let target_space = target_props.xml_space.unwrap_or(space);
                            let target_font_zero =
                                resolve_font_size_zero(target_props.font_size_zero, font_zero);
                            for child in target.children() {
                                self.walk_element(
                                    child,
                                    target_dir,
                                    target_bidi,
                                    target_space,
                                    target_font_zero,
                                    depth + 1,
                                );
                            }
                        }
                    } else {
                        self.walk_element(target, dir, bidi, space, font_zero, depth + 1);
                    }
                    self.open_uses.pop();
                }
            }
            return;
        }

        for child in node.children() {
            self.walk_element(child, dir, bidi, space, font_zero, depth + 1);
        }
    }

    fn collect_text(
        &mut self,
        text_node: roxmltree::Node<'a, 'input>,
        root_dir: Direction,
        root_bidi: UnicodeBidi,
        root_space: XmlSpace,
        root_font_zero: bool,
    ) -> TextMeta {
        struct RawPiece {
            text: String,
            space: XmlSpace,
            depth: usize,
            direction: Direction,
            /// Whether this piece is skipped by `usvg` due to `font-size: 0` or failed condition.
            skipped: bool,
            /// Ancestor span entries opened before this piece (not yet emitted) and closed after.
            open_spans: Vec<(Direction, UnicodeBidi)>,
            close_spans: Vec<(Direction, UnicodeBidi)>,
        }

        let mut pieces: Vec<RawPiece> = Vec::new();
        let mut pending_opens: Vec<(Direction, UnicodeBidi)> = Vec::new();
        let mut has_multi_shift = element_has_multi_shift(text_node);
        let mut child_sets_x = false;
        let mut child_sets_y = false;

        #[allow(clippy::too_many_arguments)]
        fn gather<'a, 'input>(
            extractor: &mut MetaExtractor<'a, 'input>,
            parent: roxmltree::Node<'a, 'input>,
            parent_dir: Direction,
            parent_bidi: UnicodeBidi,
            parent_space: XmlSpace,
            parent_font_zero: bool,
            parent_cond_skipped: bool,
            depth: usize,
            pieces: &mut Vec<RawPiece>,
            pending_opens: &mut Vec<(Direction, UnicodeBidi)>,
            has_multi_shift: &mut bool,
            child_sets_x: &mut bool,
            child_sets_y: &mut bool,
        ) {
            extractor.step();
            if depth > MAX_META_DEPTH {
                return;
            }
            for child in parent.children() {
                if child.is_text() {
                    if let Some(raw) = child.text() {
                        let trimmed = trim_svg_text(raw, parent_space);
                        let piece_skipped = parent_cond_skipped || parent_font_zero;
                        let opens = if piece_skipped {
                            Vec::new()
                        } else {
                            std::mem::take(pending_opens)
                        };
                        pieces.push(RawPiece {
                            text: trimmed,
                            space: parent_space,
                            depth,
                            direction: parent_dir,
                            skipped: piece_skipped,
                            open_spans: opens,
                            close_spans: Vec::new(),
                        });
                    }
                    continue;
                }
                if !child.is_element() || !in_svg_ns(child) {
                    continue;
                }
                let tag = child.tag_name().name();
                if !matches!(tag, "tspan" | "a" | "tref" | "textPath") {
                    continue;
                }
                if tag == "textPath" && parent.tag_name().name() != "text" {
                    continue;
                }
                let props = extractor.element_props(child);
                if props.display_none {
                    continue;
                }
                if refs::usvg_attr(child, "x").is_some() {
                    *child_sets_x = true;
                }
                if refs::usvg_attr(child, "y").is_some() {
                    *child_sets_y = true;
                }
                if element_has_multi_shift(child) {
                    *has_multi_shift = true;
                }
                let child_dir = resolve_direction(props.direction, parent_dir);
                let child_space = props.xml_space.unwrap_or(parent_space);
                let child_font_zero =
                    resolve_font_size_zero(props.font_size_zero, parent_font_zero);
                let invalid_text_path = tag == "textPath" && !extractor.text_path_resolves(child);
                let child_cond_skipped =
                    parent_cond_skipped || !condition_passes(child) || invalid_text_path;
                let child_bidi = resolve_unicode_bidi(props.unicode_bidi, parent_bidi);

                let before_opens = pending_opens.len();
                let before_non_skipped = pieces.iter().filter(|p| !p.skipped).count();
                if !child_cond_skipped && child_bidi != UnicodeBidi::Normal {
                    pending_opens.push((child_dir, child_bidi));
                }

                if tag == "tref" {
                    let href = refs::usvg_attr(child, "href").map(|a| a.value());
                    if let Some(id) = href.and_then(refs::href_id)
                        && let Some(&target) = extractor.by_id.get(id)
                    {
                        let raw: String = target
                            .descendants()
                            .filter(roxmltree::Node::is_text)
                            .filter_map(|n| n.text())
                            .collect();
                        if !raw.is_empty() {
                            let trimmed = trim_svg_text(&raw, child_space);
                            let tref_skipped = child_cond_skipped || child_font_zero;
                            let opens = if tref_skipped {
                                Vec::new()
                            } else {
                                std::mem::take(pending_opens)
                            };
                            pieces.push(RawPiece {
                                text: trimmed,
                                space: child_space,
                                depth: depth + 1,
                                direction: child_dir,
                                skipped: tref_skipped,
                                open_spans: opens,
                                close_spans: Vec::new(),
                            });
                        }
                    }
                } else {
                    gather(
                        extractor,
                        child,
                        child_dir,
                        child_bidi,
                        child_space,
                        child_font_zero,
                        child_cond_skipped,
                        depth + 1,
                        pieces,
                        pending_opens,
                        has_multi_shift,
                        child_sets_x,
                        child_sets_y,
                    );
                }

                if !child_cond_skipped && child_bidi != UnicodeBidi::Normal {
                    let after_non_skipped = pieces.iter().filter(|p| !p.skipped).count();
                    if after_non_skipped > before_non_skipped {
                        if let Some(last) = pieces.iter_mut().rev().find(|p| !p.skipped) {
                            last.close_spans.push((child_dir, child_bidi));
                        }
                    } else if pending_opens.len() > before_opens {
                        pending_opens.pop();
                    }
                }
            }
        }

        gather(
            self,
            text_node,
            root_dir,
            root_bidi,
            root_space,
            root_font_zero,
            false,
            0,
            &mut pieces,
            &mut pending_opens,
            &mut has_multi_shift,
            &mut child_sets_x,
            &mut child_sets_y,
        );

        // Mirror `usvg/src/parser/svgtree/text.rs::trim_text_nodes` whitespace collapsing across pieces.
        if pieces.len() == 1 {
            if let Some(first) = pieces.first_mut()
                && root_space == XmlSpace::Default
            {
                if first.text == " " {
                    first.text.clear();
                } else {
                    if first.text.starts_with(' ') {
                        first.text.drain(0..1);
                    }
                    if first.text.ends_with(' ') {
                        first.text.pop();
                    }
                }
            }
        } else if pieces.len() > 1 {
            let mut last_non_empty: Option<usize> = None;
            let len = pieces.len();
            for i in 0..len.saturating_sub(1) {
                let idx1 = if pieces.get(i).is_some_and(|p| p.text.is_empty()) {
                    last_non_empty.unwrap_or(i)
                } else {
                    i
                };
                let idx2 = i + 1;
                let (space1, depth1, c1, c2) = match pieces.get(idx1) {
                    Some(p) => (
                        p.space,
                        p.depth,
                        p.text.as_bytes().first().copied(),
                        p.text.as_bytes().last().copied(),
                    ),
                    None => continue,
                };
                let (space2, depth2, c3, c4) = match pieces.get(idx2) {
                    Some(p) => (
                        p.space,
                        p.depth,
                        p.text.as_bytes().first().copied(),
                        p.text.as_bytes().last().copied(),
                    ),
                    None => continue,
                };

                if i == 0
                    && space1 == XmlSpace::Default
                    && c1 == Some(b' ')
                    && let Some(p) = pieces.get_mut(idx1)
                {
                    p.text.drain(0..1);
                }
                if i + 1 == len - 1
                    && space2 == XmlSpace::Default
                    && c4 == Some(b' ')
                    && let Some(p) = pieces.get_mut(idx2)
                {
                    p.text.pop();
                }

                // Re-read trailing/leading bytes after potential outer trim.
                let c2_now = pieces
                    .get(idx1)
                    .and_then(|p| p.text.as_bytes().last().copied());
                let c3_now = pieces
                    .get(idx2)
                    .and_then(|p| p.text.as_bytes().first().copied());
                if c2_now == Some(b' ') && c3_now == Some(b' ') {
                    if space1 == XmlSpace::Default && space2 == XmlSpace::Default {
                        if depth1 <= depth2 {
                            if let Some(p) = pieces.get_mut(idx2) {
                                p.text.drain(0..1);
                            }
                        } else if let Some(p) = pieces.get_mut(idx1) {
                            p.text.pop();
                        }
                    } else if space1 == XmlSpace::Default {
                        if let Some(p) = pieces.get_mut(idx1) {
                            p.text.pop();
                        }
                    } else if space2 == XmlSpace::Default
                        && let Some(p) = pieces.get_mut(idx2)
                    {
                        p.text.drain(0..1);
                    }
                }
                let _ = (c1, c2, c3, c4);
                if pieces.get(idx1).is_some_and(|p| !p.text.is_empty()) {
                    last_non_empty = Some(idx1);
                }
            }
            // Also trim trailing space on the last non-empty piece if `root_space == Default`
            // and trailing pieces became empty.
            if root_space == XmlSpace::Default
                && let Some(last) = pieces.iter_mut().rev().find(|p| !p.text.is_empty())
                && last.space == XmlSpace::Default
                && last.text.ends_with(' ')
            {
                last.text.pop();
            }
            if root_space == XmlSpace::Default
                && let Some(first) = pieces.iter_mut().find(|p| !p.text.is_empty())
                && first.space == XmlSpace::Default
                && first.text.starts_with(' ')
            {
                first.text.drain(0..1);
            }
        }

        let mut text = String::new();
        let mut edges = Vec::new();
        let mut span_directions = Vec::new();
        let mut leading_skipped = false;
        for piece in pieces {
            if piece.skipped {
                if text.is_empty() && !piece.text.is_empty() {
                    leading_skipped = true;
                }
                continue;
            }
            let start = text.len();
            for (direction, unicode_bidi) in piece.open_spans {
                edges.push(BidiEdge {
                    pos: start,
                    start: true,
                    direction,
                    unicode_bidi,
                });
            }
            text.push_str(&piece.text);
            let end = text.len();
            if end > start {
                span_directions.push((start..end, piece.direction));
            }
            for (direction, unicode_bidi) in piece.close_spans {
                edges.push(BidiEdge {
                    pos: end,
                    start: false,
                    direction,
                    unicode_bidi,
                });
            }
        }

        let elem_id = if self.open_uses.is_empty() {
            text_node.attribute("id").unwrap_or("").to_owned()
        } else {
            String::new()
        };
        let first_x = if child_sets_x || leading_skipped {
            FirstCoord::Any
        } else {
            first_user_unit_coord(text_node, "x")
        };
        let first_y = if child_sets_y || leading_skipped {
            FirstCoord::Any
        } else {
            first_user_unit_coord(text_node, "y")
        };

        TextMeta {
            elem_id,
            text,
            first_x,
            first_y,
            direction: root_dir,
            unicode_bidi: root_bidi,
            edges,
            span_directions,
            has_multi_shift,
        }
    }

    fn element_props(&self, node: roxmltree::Node<'a, 'input>) -> ElemProps {
        let mut dir_val: Option<(Cascaded<Direction>, bool)> = None;
        let mut bidi_val: Option<(Cascaded<UnicodeBidi>, bool)> = None;
        let mut display_val: Option<(Cascaded<bool>, bool)> = None;
        let mut font_size_val: Option<(Cascaded<FontSizeZero>, bool)> = None;
        let mut xml_space: Option<XmlSpace> = None;

        // 1. Presentation attributes (lowest precedence; invalid values discarded).
        for attr in node.attributes() {
            match attr.namespace() {
                None | Some(refs::SVG_NS) => match attr.name() {
                    "direction" => set_typed_prop(
                        &mut dir_val,
                        parse_direction_decl(attr.value()),
                        false,
                        false,
                    ),
                    "unicode-bidi" => set_typed_prop(
                        &mut bidi_val,
                        parse_unicode_bidi_decl(attr.value()),
                        false,
                        false,
                    ),
                    "display" => set_typed_prop(
                        &mut display_val,
                        parse_display_none_decl(attr.value()),
                        false,
                        false,
                    ),
                    "font-size" => set_typed_prop(
                        &mut font_size_val,
                        parse_font_size_zero_decl(attr.value()),
                        false,
                        false,
                    ),
                    _ => {}
                },
                Some(XML_NS) if attr.name() == "space" => {
                    xml_space = Some(match attr.value().trim() {
                        "preserve" => XmlSpace::Preserve,
                        _ => XmlSpace::Default,
                    });
                }
                _ => {}
            }
        }

        // 2. Stylesheet rules matching this element (in specificity + source order).
        let mut matched: Vec<(&simplecss::Rule, usize)> = Vec::new();
        for (idx, rule) in self.sheet.rules.iter().enumerate() {
            if let MatchResult::Matched = refs::selector_matches(node, &rule.selector) {
                matched.push((rule, idx));
            }
        }
        matched.sort_by_key(|(rule, idx)| (rule.selector.specificity(), *idx));
        for (rule, _) in matched {
            for decl in &rule.declarations {
                match decl.name {
                    "direction" => set_typed_prop(
                        &mut dir_val,
                        parse_direction_decl(decl.value),
                        decl.important,
                        true,
                    ),
                    "unicode-bidi" => set_typed_prop(
                        &mut bidi_val,
                        parse_unicode_bidi_decl(decl.value),
                        decl.important,
                        true,
                    ),
                    "display" => set_typed_prop(
                        &mut display_val,
                        parse_display_none_decl(decl.value),
                        decl.important,
                        true,
                    ),
                    "font-size" => set_typed_prop(
                        &mut font_size_val,
                        parse_font_size_zero_decl(decl.value),
                        decl.important,
                        true,
                    ),
                    "font" => set_typed_prop(
                        &mut font_size_val,
                        parse_font_shorthand_size_zero_decl(decl.value),
                        decl.important,
                        true,
                    ),
                    _ => {}
                }
            }
        }

        // 3. Inline `style="..."` attribute (highest precedence).
        if let Some(style_attr) = refs::usvg_attr(node, "style") {
            for decl in simplecss::DeclarationTokenizer::from(style_attr.value()) {
                match decl.name {
                    "direction" => set_typed_prop(
                        &mut dir_val,
                        parse_direction_decl(decl.value),
                        decl.important,
                        true,
                    ),
                    "unicode-bidi" => set_typed_prop(
                        &mut bidi_val,
                        parse_unicode_bidi_decl(decl.value),
                        decl.important,
                        true,
                    ),
                    "display" => set_typed_prop(
                        &mut display_val,
                        parse_display_none_decl(decl.value),
                        decl.important,
                        true,
                    ),
                    "font-size" => set_typed_prop(
                        &mut font_size_val,
                        parse_font_size_zero_decl(decl.value),
                        decl.important,
                        true,
                    ),
                    "font" => set_typed_prop(
                        &mut font_size_val,
                        parse_font_shorthand_size_zero_decl(decl.value),
                        decl.important,
                        true,
                    ),
                    _ => {}
                }
            }
        }

        let display_none = match display_val.map(|(v, _)| v) {
            Some(Cascaded::Value(is_none)) => is_none,
            Some(Cascaded::CssWide(
                CssWideKeyword::Initial
                | CssWideKeyword::Inherit
                | CssWideKeyword::Unset
                | CssWideKeyword::Revert
                | CssWideKeyword::RevertLayer,
            ))
            | None => false,
        };

        ElemProps {
            direction: dir_val.map(|(v, _)| v),
            unicode_bidi: bidi_val.map(|(v, _)| v),
            display_none,
            font_size_zero: font_size_val.map(|(v, _)| v),
            xml_space,
        }
    }
}

#[derive(Clone, Copy)]
enum FontSizeZero {
    /// Absolute size or absolute keyword: `true` if `<= 0` or non-finite.
    Absolute(bool),
    /// Parent-relative size (`em`, `ex`, `%`, `larger`, `smaller`): `true` if the factor
    /// itself is `<= 0` or non-finite; otherwise stays zero iff the inherited size is zero.
    Relative(bool),
}

#[derive(Clone, Copy)]
enum Cascaded<T> {
    Value(T),
    CssWide(CssWideKeyword),
}

struct ElemProps {
    direction: Option<Cascaded<Direction>>,
    unicode_bidi: Option<Cascaded<UnicodeBidi>>,
    display_none: bool,
    font_size_zero: Option<Cascaded<FontSizeZero>>,
    xml_space: Option<XmlSpace>,
}

const XML_NS: &str = "http://www.w3.org/XML/1998/namespace";

/// SVG 1.1 feature strings supported by `usvg`'s conditional processing (`switch.rs`).
const USVG_SUPPORTED_FEATURES: &[&str] = &[
    "http://www.w3.org/TR/SVG11/feature#SVGDOM-static",
    "http://www.w3.org/TR/SVG11/feature#SVG-static",
    "http://www.w3.org/TR/SVG11/feature#CoreAttribute",
    "http://www.w3.org/TR/SVG11/feature#Structure",
    "http://www.w3.org/TR/SVG11/feature#BasicStructure",
    "http://www.w3.org/TR/SVG11/feature#ContainerAttribute",
    "http://www.w3.org/TR/SVG11/feature#ConditionalProcessing",
    "http://www.w3.org/TR/SVG11/feature#Image",
    "http://www.w3.org/TR/SVG11/feature#Style",
    "http://www.w3.org/TR/SVG11/feature#Shape",
    "http://www.w3.org/TR/SVG11/feature#Text",
    "http://www.w3.org/TR/SVG11/feature#BasicText",
    "http://www.w3.org/TR/SVG11/feature#PaintAttribute",
    "http://www.w3.org/TR/SVG11/feature#BasicPaintAttribute",
    "http://www.w3.org/TR/SVG11/feature#OpacityAttribute",
    "http://www.w3.org/TR/SVG11/feature#GraphicsAttribute",
    "http://www.w3.org/TR/SVG11/feature#BasicGraphicsAttribute",
    "http://www.w3.org/TR/SVG11/feature#Marker",
    "http://www.w3.org/TR/SVG11/feature#Gradient",
    "http://www.w3.org/TR/SVG11/feature#Pattern",
    "http://www.w3.org/TR/SVG11/feature#Clip",
    "http://www.w3.org/TR/SVG11/feature#BasicClip",
    "http://www.w3.org/TR/SVG11/feature#Mask",
    "http://www.w3.org/TR/SVG11/feature#Filter",
    "http://www.w3.org/TR/SVG11/feature#BasicFilter",
    "http://www.w3.org/TR/SVG11/feature#XlinkAttribute",
];

fn in_svg_ns(node: roxmltree::Node) -> bool {
    matches!(node.tag_name().namespace(), None | Some(refs::SVG_NS))
}

fn parse_non_negative_svg_length(node: roxmltree::Node, attr: &str) -> Option<f64> {
    let raw = refs::usvg_attr(node, attr)?.value().trim();
    let len = raw.parse::<svgtypes::Length>().ok()?;
    (len.number.is_finite() && !len.number.is_sign_negative()).then_some(len.number)
}

fn has_positive_svg_length(node: roxmltree::Node, attr: &str) -> bool {
    parse_non_negative_svg_length(node, attr).is_some_and(|n| n > 0.0)
}

/// Mirrors `usvg::parser::shapes::resolve_rx_ry` + `convert_ellipse`: negative values are
/// ignored as absent; if only one radius is present the other inherits it; both resolved
/// radii must be strictly positive.
fn has_positive_ellipse_radii(node: roxmltree::Node) -> bool {
    match (
        parse_non_negative_svg_length(node, "rx"),
        parse_non_negative_svg_length(node, "ry"),
    ) {
        (None, None) => false,
        (Some(rx), None) => rx > 0.0,
        (None, Some(ry)) => ry > 0.0,
        (Some(rx), Some(ry)) => rx > 0.0 && ry > 0.0,
    }
}

fn condition_passes(node: roxmltree::Node) -> bool {
    if refs::usvg_attr(node, "requiredExtensions").is_some() {
        return false;
    }
    if let Some(features) = refs::usvg_attr(node, "requiredFeatures") {
        for feature in features.value().split(' ') {
            if !USVG_SUPPORTED_FEATURES.contains(&feature) {
                return false;
            }
        }
    }
    if let Some(lang) = refs::usvg_attr(node, "systemLanguage") {
        let matches_en = lang.value().split(',').any(|part| {
            let trimmed = part.trim();
            trimmed == "en"
                || trimmed
                    .split('-')
                    .next()
                    .is_some_and(|prefix| prefix == "en")
        });
        if !matches_en {
            return false;
        }
    }
    true
}

fn has_valid_transform(node: roxmltree::Node) -> bool {
    let Some(attr) = refs::usvg_attr(node, "transform") else {
        return true;
    };
    let Ok(ts) = attr.value().parse::<svgtypes::Transform>() else {
        return true;
    };
    usvg::Transform::from_row(
        ts.a as f32,
        ts.b as f32,
        ts.c as f32,
        ts.d as f32,
        ts.e as f32,
        ts.f as f32,
    )
    .is_valid()
}

fn classify_css_font_size(fs: &FontSize) -> FontSizeZero {
    match fs {
        FontSize::Absolute(factor) => {
            FontSizeZero::Absolute(!(*factor > 0.0 && factor.is_finite()))
        }
        FontSize::Larger | FontSize::Smaller => FontSizeZero::Relative(false),
        FontSize::Value(SpecifiedLengthPercentage::Length(len)) => {
            let is_zero = !(len.value > 0.0 && len.value.is_finite());
            match len.unit {
                CssLengthUnit::Em
                | CssLengthUnit::Ex
                | CssLengthUnit::Ch
                | CssLengthUnit::Cap
                | CssLengthUnit::Ic
                | CssLengthUnit::Lh => FontSizeZero::Relative(is_zero),
                CssLengthUnit::Px
                | CssLengthUnit::Cm
                | CssLengthUnit::Mm
                | CssLengthUnit::Q
                | CssLengthUnit::In
                | CssLengthUnit::Pc
                | CssLengthUnit::Pt
                | CssLengthUnit::Rem
                | CssLengthUnit::Rex
                | CssLengthUnit::Rch
                | CssLengthUnit::Rcap
                | CssLengthUnit::Ric
                | CssLengthUnit::Rlh
                | CssLengthUnit::Vw
                | CssLengthUnit::Vh
                | CssLengthUnit::Vi
                | CssLengthUnit::Vb
                | CssLengthUnit::Vmin
                | CssLengthUnit::Vmax
                | CssLengthUnit::Cqw
                | CssLengthUnit::Cqh
                | CssLengthUnit::Cqi
                | CssLengthUnit::Cqb
                | CssLengthUnit::Cqmin
                | CssLengthUnit::Cqmax => FontSizeZero::Absolute(is_zero),
            }
        }
        FontSize::Value(SpecifiedLengthPercentage::Percentage(pct)) => {
            FontSizeZero::Relative(!(*pct > 0.0 && pct.is_finite()))
        }
        FontSize::Value(SpecifiedLengthPercentage::Calc(_)) => FontSizeZero::Absolute(false),
    }
}

fn parse_font_size_zero_decl(value: &str) -> Option<Cascaded<FontSizeZero>> {
    if let Ok(decls) = parse_declaration("font-size", value)
        && let Some(decl) = decls.into_iter().next()
    {
        return match decl {
            PropertyDeclaration::Value(SpecifiedValue::FontSize(fs)) => {
                Some(Cascaded::Value(classify_css_font_size(&fs)))
            }
            PropertyDeclaration::CssWide(_, kw) => Some(Cascaded::CssWide(kw)),
            PropertyDeclaration::Value(_)
            | PropertyDeclaration::Unparsed { .. }
            | PropertyDeclaration::Custom { .. } => None,
        };
    }
    // SVG presentation attributes allow unitless lengths (e.g. `font-size="16"`), parsed via
    // `svgtypes::Length` as `usvg` does.
    let len = value.trim().parse::<svgtypes::Length>().ok()?;
    let n = len.number as f32;
    let is_zero = !(n > 0.0 && n.is_finite());
    Some(Cascaded::Value(match len.unit {
        svgtypes::LengthUnit::Em | svgtypes::LengthUnit::Ex | svgtypes::LengthUnit::Percent => {
            FontSizeZero::Relative(is_zero)
        }
        svgtypes::LengthUnit::None
        | svgtypes::LengthUnit::Px
        | svgtypes::LengthUnit::In
        | svgtypes::LengthUnit::Cm
        | svgtypes::LengthUnit::Mm
        | svgtypes::LengthUnit::Pt
        | svgtypes::LengthUnit::Pc => FontSizeZero::Absolute(is_zero),
    }))
}

fn parse_font_shorthand_size_zero_decl(value: &str) -> Option<Cascaded<FontSizeZero>> {
    let decls = parse_declaration("font", value).ok()?;
    for decl in decls {
        match decl {
            PropertyDeclaration::Value(SpecifiedValue::FontSize(fs)) => {
                return Some(Cascaded::Value(classify_css_font_size(&fs)));
            }
            PropertyDeclaration::CssWide(LonghandId::FontSize, kw) => {
                return Some(Cascaded::CssWide(kw));
            }
            PropertyDeclaration::Value(_)
            | PropertyDeclaration::CssWide(_, _)
            | PropertyDeclaration::Unparsed { .. }
            | PropertyDeclaration::Custom { .. } => {}
        }
    }
    None
}

fn resolve_font_size_zero(decl: Option<Cascaded<FontSizeZero>>, inherited: bool) -> bool {
    match decl {
        Some(Cascaded::Value(FontSizeZero::Absolute(is_zero))) => is_zero,
        Some(Cascaded::Value(FontSizeZero::Relative(factor_zero))) => factor_zero || inherited,
        Some(Cascaded::CssWide(CssWideKeyword::Initial)) => false,
        Some(Cascaded::CssWide(
            CssWideKeyword::Inherit
            | CssWideKeyword::Unset
            | CssWideKeyword::Revert
            | CssWideKeyword::RevertLayer,
        ))
        | None => inherited,
    }
}

fn first_user_unit_coord(node: roxmltree::Node, attr_name: &str) -> FirstCoord {
    let Some(attr) = refs::usvg_attr(node, attr_name) else {
        return FirstCoord::Absent;
    };
    let Some(Ok(first)) = svgtypes::LengthListParser::from(attr.value()).next() else {
        return FirstCoord::Absent;
    };
    match first.unit {
        svgtypes::LengthUnit::None | svgtypes::LengthUnit::Px => {
            FirstCoord::Px(first.number as f32)
        }
        svgtypes::LengthUnit::Em
        | svgtypes::LengthUnit::Ex
        | svgtypes::LengthUnit::In
        | svgtypes::LengthUnit::Cm
        | svgtypes::LengthUnit::Mm
        | svgtypes::LengthUnit::Pt
        | svgtypes::LengthUnit::Pc
        | svgtypes::LengthUnit::Percent => FirstCoord::Any,
    }
}

fn set_typed_prop<T>(
    slot: &mut Option<(Cascaded<T>, bool)>,
    parsed: Option<Cascaded<T>>,
    important: bool,
    replace: bool,
) {
    let Some(value) = parsed else {
        return;
    };
    match slot {
        Some((_, true)) if !important => {}
        Some(_) if !replace => {}
        _ => *slot = Some((value, important)),
    }
}

fn parse_direction_decl(value: &str) -> Option<Cascaded<Direction>> {
    let decls = parse_declaration("direction", value).ok()?;
    match decls.into_iter().next()? {
        PropertyDeclaration::Value(val) => {
            if let SpecifiedValue::Direction(dir) = val {
                Some(Cascaded::Value(dir))
            } else {
                None
            }
        }
        PropertyDeclaration::CssWide(_, kw) => Some(Cascaded::CssWide(kw)),
        PropertyDeclaration::Unparsed { .. } | PropertyDeclaration::Custom { .. } => None,
    }
}

fn parse_unicode_bidi_decl(value: &str) -> Option<Cascaded<UnicodeBidi>> {
    let decls = parse_declaration("unicode-bidi", value).ok()?;
    match decls.into_iter().next()? {
        PropertyDeclaration::Value(val) => {
            if let SpecifiedValue::UnicodeBidi(bidi) = val {
                Some(Cascaded::Value(bidi))
            } else {
                None
            }
        }
        PropertyDeclaration::CssWide(_, kw) => Some(Cascaded::CssWide(kw)),
        PropertyDeclaration::Unparsed { .. } | PropertyDeclaration::Custom { .. } => None,
    }
}

fn parse_display_none_decl(value: &str) -> Option<Cascaded<bool>> {
    let decls = parse_declaration("display", value).ok()?;
    match decls.into_iter().next()? {
        PropertyDeclaration::Value(val) => {
            if let SpecifiedValue::Display(display) = val {
                Some(Cascaded::Value(display == Display::None))
            } else {
                None
            }
        }
        PropertyDeclaration::CssWide(_, kw) => Some(Cascaded::CssWide(kw)),
        PropertyDeclaration::Unparsed { .. } | PropertyDeclaration::Custom { .. } => None,
    }
}

fn resolve_direction(decl: Option<Cascaded<Direction>>, inherited: Direction) -> Direction {
    match decl {
        Some(Cascaded::Value(dir)) => dir,
        Some(Cascaded::CssWide(CssWideKeyword::Initial)) => Direction::Ltr,
        Some(Cascaded::CssWide(
            CssWideKeyword::Inherit
            | CssWideKeyword::Unset
            | CssWideKeyword::Revert
            | CssWideKeyword::RevertLayer,
        ))
        | None => inherited,
    }
}

fn resolve_unicode_bidi(
    decl: Option<Cascaded<UnicodeBidi>>,
    inherited: UnicodeBidi,
) -> UnicodeBidi {
    match decl {
        Some(Cascaded::Value(bidi)) => bidi,
        Some(Cascaded::CssWide(CssWideKeyword::Inherit)) => inherited,
        Some(Cascaded::CssWide(
            CssWideKeyword::Initial
            | CssWideKeyword::Unset
            | CssWideKeyword::Revert
            | CssWideKeyword::RevertLayer,
        ))
        | None => UnicodeBidi::Normal,
    }
}

/// Checks whether `node` specifies more than one coordinate value in `x`, `y`, `dx`, or `dy`,
/// using `svgtypes::LengthListParser` (the SVG library's own coordinate-list parser).
fn element_has_multi_shift(node: roxmltree::Node) -> bool {
    for attr_name in ["x", "y", "dx", "dy"] {
        if let Some(attr) = refs::usvg_attr(node, attr_name) {
            let mut count = 0usize;
            for item in svgtypes::LengthListParser::from(attr.value()) {
                if item.is_ok() {
                    count += 1;
                    if count > 1 {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Mirrors `usvg/src/parser/svgtree/text.rs::trim_text` for SVG 1.1 whitespace handling.
fn trim_svg_text(text: &str, space: XmlSpace) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_space = false;
    for c in text.chars() {
        match space {
            XmlSpace::Default => match c {
                '\n' | '\r' => {}
                '\t' | ' ' => {
                    if !prev_space {
                        out.push(' ');
                        prev_space = true;
                    }
                }
                other => {
                    out.push(other);
                    prev_space = false;
                }
            },
            XmlSpace::Preserve => match c {
                '\n' | '\r' | '\t' => out.push(' '),
                other => out.push(other),
            },
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Bidirectional level computation (reusing `inline/paragraph.rs` algorithm)
// ---------------------------------------------------------------------------

fn compute_bidi_levels(
    text: &str,
    root_dir: Direction,
    root_bidi: UnicodeBidi,
    edges: &[BidiEdge],
) -> Vec<u8> {
    let base = match root_dir {
        Direction::Rtl => Level::rtl(),
        Direction::Ltr => Level::ltr(),
    };
    let has_controls = edges.iter().any(|e| e.unicode_bidi != UnicodeBidi::Normal);
    let root_override = match root_bidi {
        UnicodeBidi::BidiOverride | UnicodeBidi::IsolateOverride => true,
        UnicodeBidi::Normal
        | UnicodeBidi::Embed
        | UnicodeBidi::Isolate
        | UnicodeBidi::Plaintext => false,
    };
    let strong_rtl = text.chars().any(is_rtl_trigger);
    if !strong_rtl
        && !has_controls
        && !root_override
        && !base.is_rtl()
        && root_bidi != UnicodeBidi::Plaintext
    {
        return vec![0; text.len()];
    }

    let mut controlled = String::with_capacity(text.len() + 16);
    let mut map = vec![0usize; text.len()];
    if root_override {
        controlled.push(match root_dir {
            Direction::Rtl => '\u{202E}',
            Direction::Ltr => '\u{202D}',
        });
    }
    let mut edge_idx = 0usize;
    let emit_edges = |pos: usize, controlled: &mut String, edge_idx: &mut usize| {
        while let Some(&e) = edges.get(*edge_idx) {
            if e.pos != pos {
                break;
            }
            let rtl = e.direction == Direction::Rtl;
            if e.start {
                match e.unicode_bidi {
                    UnicodeBidi::Normal => {}
                    UnicodeBidi::Embed => {
                        controlled.push(if rtl { '\u{202B}' } else { '\u{202A}' });
                    }
                    UnicodeBidi::Isolate => {
                        controlled.push(if rtl { '\u{2067}' } else { '\u{2066}' });
                    }
                    UnicodeBidi::BidiOverride => {
                        controlled.push(if rtl { '\u{202E}' } else { '\u{202D}' });
                    }
                    UnicodeBidi::IsolateOverride => {
                        controlled.push(if rtl { '\u{2067}' } else { '\u{2066}' });
                        controlled.push(if rtl { '\u{202E}' } else { '\u{202D}' });
                    }
                    UnicodeBidi::Plaintext => controlled.push('\u{2068}'),
                }
            } else {
                match e.unicode_bidi {
                    UnicodeBidi::Normal => {}
                    UnicodeBidi::Embed | UnicodeBidi::BidiOverride => controlled.push('\u{202C}'),
                    UnicodeBidi::Isolate | UnicodeBidi::Plaintext => controlled.push('\u{2069}'),
                    UnicodeBidi::IsolateOverride => {
                        controlled.push('\u{202C}');
                        controlled.push('\u{2069}');
                    }
                }
            }
            *edge_idx += 1;
        }
    };

    for (i, c) in text.char_indices() {
        emit_edges(i, &mut controlled, &mut edge_idx);
        let at = controlled.len();
        controlled.push(c);
        for b in 0..c.len_utf8() {
            if let Some(slot) = map.get_mut(i + b) {
                *slot = at + b;
            }
        }
    }
    emit_edges(text.len(), &mut controlled, &mut edge_idx);

    let level = match root_bidi {
        UnicodeBidi::Plaintext => None,
        UnicodeBidi::Normal
        | UnicodeBidi::Embed
        | UnicodeBidi::Isolate
        | UnicodeBidi::BidiOverride
        | UnicodeBidi::IsolateOverride => Some(base),
    };
    let info = BidiInfo::new(&controlled, level);
    map.iter()
        .map(|&idx| info.levels.get(idx).map_or(0, |lvl| lvl.number()))
        .collect()
}

fn is_rtl_trigger(c: char) -> bool {
    match bidi_class(c) {
        BidiClass::R
        | BidiClass::AL
        | BidiClass::AN
        | BidiClass::RLE
        | BidiClass::RLO
        | BidiClass::RLI
        | BidiClass::LRE
        | BidiClass::LRO
        | BidiClass::LRI
        | BidiClass::FSI => true,
        BidiClass::B
        | BidiClass::BN
        | BidiClass::CS
        | BidiClass::EN
        | BidiClass::ES
        | BidiClass::ET
        | BidiClass::L
        | BidiClass::NSM
        | BidiClass::ON
        | BidiClass::PDF
        | BidiClass::PDI
        | BidiClass::S
        | BidiClass::WS => false,
    }
}

// ---------------------------------------------------------------------------
// Real-text layout, metered shaping, and logical-order TextRun emission
// ---------------------------------------------------------------------------

/// Outcomes from attempting to emit `usvg::Text` as real PDF text.
pub(crate) enum RealTextOutcome {
    /// Emitted as real PDF text runs in logical reading order (already metered against limits).
    Runs(Vec<TextRun>),
    /// Uses a MAY-list feature that stays on the outline route (nothing charged yet).
    /// `anchor_shift_x` translates horizontal RTL outlines so `start`/`end` match SVG rules.
    Outline { anchor_shift_x: f32 },
    /// Shaping was cut short by the shaping library's internal buffer or operation limit.
    ShapingTruncated,
}

/// Cache key for a resolved `usvg::TextSpan`'s font selection: font properties, font size
/// bits (for variable-font `opsz`), and optical sizing mode.
pub(crate) type SpanFontKey = (usvg::Font, u32, bool);

fn span_font_key(span: &usvg::TextSpan) -> SpanFontKey {
    (
        span.font().clone(),
        span.font_size().get().to_bits(),
        span.font_optical_sizing() == usvg::FontOpticalSizing::Auto,
    )
}

/// Attempts to lay out `text` as real PDF text runs in logical reading order at visual
/// coordinates, charging produced glyphs as they are shaped via `charge_glyphs`.
///
/// Returns `Ok(RealTextOutcome::Outline)` if `text` uses any MAY-list feature (stroked text,
/// per-glyph `rotate`, multi-valued `dx`/`dy`, `letter-spacing`, `word-spacing`,
/// `text-decoration`, `textLength`, `<textPath>`, vertical writing modes, non-solid fills,
/// `baseline-shift`, `small-caps`, or `font-kerning: none`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn layout_real_text<E>(
    text: &usvg::Text,
    meta_doc: &DocumentTextMeta,
    meta_cursor: &mut usize,
    style: &SvgTextStyle,
    doc_fonts: &Fonts,
    font_cache: &mut HashMap<SpanFontKey, FontChoice>,
    warn: &mut dyn FnMut(SvgWarning),
    charge_glyphs: &mut dyn FnMut(usize) -> Result<(), E>,
) -> Result<RealTextOutcome, E> {
    // Look up this `usvg::Text` node's identity-bound metadata. Never fall back to
    // another element's metadata: if the match is uncertain, use the outline route.
    let node_index = *meta_cursor;
    *meta_cursor = node_index.saturating_add(1);
    let matched_meta = match meta_doc.bound_at(node_index) {
        Some(BoundMeta::Matched(meta)) => Some(meta),
        Some(BoundMeta::Uncertain) | None => {
            return Ok(RealTextOutcome::Outline {
                anchor_shift_x: 0.0,
            });
        }
    };

    if !is_eligible_for_real_text(text, matched_meta) {
        return Ok(RealTextOutcome::Outline {
            anchor_shift_x: outline_rtl_anchor_shift(text, matched_meta),
        });
    }

    let root_dir = matched_meta.map_or(Direction::Ltr, |m| m.direction);
    let root_bidi = matched_meta.map_or(UnicodeBidi::Normal, |m| m.unicode_bidi);

    let mut runs = Vec::new();
    let (mut last_x, mut last_y, mut char_before, mut byte_before) =
        (0.0f32, 0.0f32, 0usize, 0usize);

    for chunk in text.chunks() {
        let chunk_text = chunk.text();
        let chunk_char_count = chunk_text.chars().count();
        let chunk_byte_len = chunk_text.len();
        let chunk_byte_end = byte_before.saturating_add(chunk_byte_len);

        // Determine the chunk's base direction (inherited from `<text>`, or overridden on the
        // `<tspan>` that started this chunk).
        let chunk_dir = matched_meta
            .and_then(|m| {
                m.span_directions
                    .iter()
                    .find(|(r, _)| r.start <= byte_before && byte_before < r.end)
                    .map(|(_, d)| *d)
            })
            .unwrap_or(root_dir);

        // Slice bidi edges that lie inside this chunk and shift offsets to chunk-local bytes.
        let chunk_edges: Vec<BidiEdge> = matched_meta
            .map(|m| {
                m.edges
                    .iter()
                    .filter(|e| e.pos >= byte_before && e.pos <= chunk_byte_end)
                    .map(|e| BidiEdge {
                        pos: e.pos - byte_before,
                        start: e.start,
                        direction: e.direction,
                        unicode_bidi: e.unicode_bidi,
                    })
                    .collect()
            })
            .unwrap_or_default();

        // Compute per-span cumulative (shift_x, shift_y) in logical order.
        let span_shifts = compute_span_shifts(text, chunk, char_before);

        let levels = compute_bidi_levels(chunk_text, chunk_dir, root_bidi, &chunk_edges);

        // Itemize all spans in this chunk into homogeneous (range, font, level, span) pieces.
        struct ShapedPiece<'s> {
            span: &'s usvg::TextSpan,
            range: Range<usize>,
            font: Font,
            primary_font: Font,
            size: f32,
            color: Color,
            level: u8,
            oblique: f32,
            embolden: f32,
            shift_x: f32,
            shift_y: f32,
            glyphs: Vec<crate::Glyph>,
            width: f32,
            x_pos: f32,
            y_pos: f32,
        }

        let mut pieces: Vec<ShapedPiece<'_>> = Vec::new();
        for (span_idx, span) in chunk.spans().iter().enumerate() {
            let Some(part) = chunk_text.get(span.start()..span.end()) else {
                continue;
            };
            if part.is_empty() {
                continue;
            }
            let Some(fill_color) = solid_fill_color(span) else {
                return Ok(RealTextOutcome::Outline {
                    anchor_shift_x: outline_rtl_anchor_shift(text, matched_meta),
                });
            };
            let wanted = font_style(
                &style.style,
                span.font(),
                Some(span.font_size().get()),
                Some(span.font_optical_sizing()),
            );
            let cache_key = span_font_key(span);
            if !font_cache.contains_key(&cache_key) {
                let (choice, was_ignored) = select_guarded(style, wanted.clone(), doc_fonts);
                if was_ignored {
                    warn(SvgWarning::FontFaceIgnored);
                }
                font_cache.insert(cache_key.clone(), choice);
            }
            let Some(choice) = font_cache.get(&cache_key).cloned() else {
                continue;
            };
            let (shift_x, shift_y) = span_shifts.get(span_idx).copied().unwrap_or((0.0, 0.0));
            let size = span.font_size().get();

            // Cache script fallback fonts per span.
            let mut script_fonts: Vec<Font> = Vec::new();
            let mut pick_script = |c: char| -> Option<Font> {
                if let Some(found) = script_fonts.iter().find(|f| f.covers(c)) {
                    return Some(found.clone());
                }
                let loaded = crate::fonts::script_fallback(&wanted, c)?;
                script_fonts.push(loaded.clone());
                Some(loaded)
            };

            let mut span_pieces: Vec<(Range<usize>, Font, u8, bool)> = Vec::new();
            let mut pending_ws_start: Option<usize> = None;
            let mut pending_ws_level: u8 = 0;

            for (rel_off, grapheme) in part.grapheme_indices(true) {
                let abs_start = span.start() + rel_off;
                let abs_end = abs_start + grapheme.len();
                let Some(first) = grapheme.chars().next() else {
                    continue;
                };
                let level = levels.get(abs_start).copied().unwrap_or(0);
                let is_rtl = level % 2 == 1;
                let is_ws = first.is_whitespace();

                let chosen_font = if is_ws || first.is_control() {
                    if let Some(last) = span_pieces.last()
                        && last.2 == level
                        && last.1.covers(first)
                    {
                        last.1.clone()
                    } else if let Some(f) = std::iter::once(&choice.font)
                        .chain(&choice.fallbacks)
                        .find(|f| f.covers(first))
                    {
                        f.clone()
                    } else {
                        choice.font.clone()
                    }
                } else if let Some(f) = std::iter::once(&choice.font)
                    .chain(&choice.fallbacks)
                    .find(|f| f.covers(first))
                {
                    f.clone()
                } else {
                    pick_script(first).unwrap_or_else(|| choice.font.clone())
                };

                // Keep leading whitespace with the first non-whitespace font if that font
                // covers it, or split on whitespace transitions in RTL runs so each RTL word
                // is emitted in logical order at its visual X coordinate.
                if is_ws && !is_rtl && span_pieces.is_empty() && !chosen_font.covers(first) {
                    if pending_ws_start.is_none() {
                        pending_ws_start = Some(abs_start);
                        pending_ws_level = level;
                    }
                    continue;
                }

                let start = if let Some(ws_start) = pending_ws_start.take() {
                    if pending_ws_level == level {
                        ws_start
                    } else {
                        span_pieces.push((
                            ws_start..abs_start,
                            choice.font.clone(),
                            pending_ws_level,
                            true,
                        ));
                        abs_start
                    }
                } else {
                    abs_start
                };

                let can_merge = span_pieces.last().is_some_and(|last| {
                    last.0.end == start
                        && last.1 == chosen_font
                        && last.2 == level
                        && (!is_rtl || last.3 == is_ws)
                });
                if can_merge {
                    if let Some(last) = span_pieces.last_mut() {
                        last.0.end = abs_end;
                    }
                } else {
                    span_pieces.push((start..abs_end, chosen_font, level, is_ws));
                }
            }
            if let Some(ws_start) = pending_ws_start.take() {
                span_pieces.push((
                    ws_start..span.end(),
                    choice.font.clone(),
                    pending_ws_level,
                    true,
                ));
            }

            for (range, font, level, _) in span_pieces {
                rustyprint_dom::budget::check_deadline();
                let is_rtl = level % 2 == 1;
                let features: Vec<Feature> = font
                    .instance()
                    .features
                    .iter()
                    .map(|&(tag, value)| Feature::new(&tag, value))
                    .collect();
                let shape_opts = ShapeOptions {
                    rtl: is_rtl,
                    language: None,
                    features: &features,
                };
                let Some(mut glyphs) =
                    shape_range_checked(&font, size, chunk_text, range.clone(), &shape_opts)
                else {
                    return Ok(RealTextOutcome::ShapingTruncated);
                };
                // Charge glyphs as they are shaped (stopping immediately at `max_svg_glyphs`),
                // matching `count_text_glyphs` so `fill="none"` or transparent text cannot
                // bypass the shaping budget.
                if span.is_visible() {
                    charge_glyphs(glyphs.len())?;
                }
                // Rebase glyph byte ranges to be relative to the piece's own substring.
                for g in &mut glyphs {
                    g.text = g.text.start.saturating_sub(range.start)
                        ..g.text.end.saturating_sub(range.start);
                }
                let width: f32 = glyphs.iter().map(|g| g.x_advance).sum();
                let (oblique, embolden) = synthetic_style(&choice, &wanted, &font, size);
                pieces.push(ShapedPiece {
                    span,
                    range,
                    font,
                    primary_font: choice.font.clone(),
                    size,
                    color: fill_color,
                    level,
                    oblique,
                    embolden,
                    shift_x,
                    shift_y,
                    glyphs,
                    width,
                    x_pos: 0.0,
                    y_pos: 0.0,
                });
            }
        }

        let (x, y) = (chunk.x().unwrap_or(last_x), chunk.y().unwrap_or(last_y));

        if !pieces.is_empty() {
            // Reorder pieces visually according to Unicode Bidi Rule L2.
            let piece_levels: Vec<Level> = pieces
                .iter()
                .map(|p| Level::new(p.level).unwrap_or(Level::ltr()))
                .collect();
            let visual_order = BidiInfo::reorder_visual(&piece_levels);

            let mut left = f32::INFINITY;
            let mut right = f32::NEG_INFINITY;
            let mut visual_advance = 0.0f32;
            for &logical_idx in &visual_order {
                if let Some(p) = pieces.get(logical_idx) {
                    let start = visual_advance + p.shift_x;
                    let end = start + p.width;
                    left = left.min(start).min(end);
                    right = right.max(start).max(end);
                    visual_advance += p.width;
                }
            }
            let chunk_width = if left.is_finite() && right.is_finite() {
                (right - left).max(0.0)
            } else {
                0.0
            };
            let first_shift_x = pieces.first().map_or(0.0, |p| p.shift_x);
            let anchor_offset = match (chunk_dir, chunk.anchor()) {
                (Direction::Ltr, usvg::TextAnchor::Start) => 0.0,
                (Direction::Ltr, usvg::TextAnchor::Middle) => -chunk_width / 2.0,
                (Direction::Ltr, usvg::TextAnchor::End) => -chunk_width,
                (Direction::Rtl, usvg::TextAnchor::Start) => -chunk_width,
                (Direction::Rtl, usvg::TextAnchor::Middle) => -chunk_width / 2.0,
                (Direction::Rtl, usvg::TextAnchor::End) => 0.0,
            };
            let base_x = x + first_shift_x - left + anchor_offset;

            let mut cursor_x = 0.0f32;
            for &logical_idx in &visual_order {
                if let Some(p) = pieces.get_mut(logical_idx) {
                    p.x_pos = base_x + cursor_x + p.shift_x;
                    p.y_pos = y + p.shift_y + baseline(p.span, &p.primary_font, p.size);
                    cursor_x += p.width;
                }
            }

            let last_shift = pieces.last().map_or((0.0, 0.0), |p| (p.shift_x, p.shift_y));
            last_x = base_x + cursor_x + last_shift.0;
            last_y = y + last_shift.1;

            // Emit visible runs in LOGICAL reading order at their computed visual coordinates.
            let mut chunk_runs: Vec<TextRun> = Vec::new();
            let mut visible_text = String::new();
            for p in pieces {
                if !p.span.is_visible() || p.span.fill().is_none() || p.color.is_transparent() {
                    continue;
                }
                let Some(slice) = chunk_text.get(p.range) else {
                    continue;
                };
                visible_text.push_str(slice);
                chunk_runs.push(TextRun {
                    origin: Point::new(p.x_pos, p.y_pos),
                    font: p.font,
                    size: p.size,
                    color: p.color,
                    glyphs: p.glyphs,
                    text: Arc::from(slice),
                    oblique: p.oblique,
                    embolden: p.embolden,
                    stroke: None,
                    fill: true,
                    stroke_first: false,
                    upright: None,
                    actual_text: None,
                });
            }
            if !chunk_runs.is_empty() && !visible_text.is_empty() {
                let has_strong_rtl = visible_text
                    .chars()
                    .any(|c| matches!(bidi_class(c), BidiClass::R | BidiClass::AL));
                if has_strong_rtl {
                    for run in &mut chunk_runs {
                        run.actual_text = Some(ActualTextMark::IsolateMarks);
                    }
                } else {
                    let logical: Arc<str> = Arc::from(visible_text);
                    if chunk_runs.len() == 1 {
                        if let Some(only) = chunk_runs.first_mut() {
                            only.actual_text = Some(ActualTextMark::Span(logical));
                        }
                    } else {
                        let last_idx = chunk_runs.len().saturating_sub(1);
                        for (idx, run) in chunk_runs.iter_mut().enumerate() {
                            run.actual_text = Some(if idx == 0 {
                                ActualTextMark::Begin(logical.clone())
                            } else if idx == last_idx {
                                ActualTextMark::End
                            } else {
                                ActualTextMark::Continue
                            });
                        }
                    }
                }
            }
            runs.extend(chunk_runs);
        } else {
            last_x = x;
            last_y = y;
        }

        char_before = char_before.saturating_add(chunk_char_count);
        byte_before = chunk_byte_end;
    }

    Ok(RealTextOutcome::Runs(runs))
}

/// Horizontal translation needed to align `usvg`'s LTR-anchored flattened outlines to the
/// resolved RTL `text-anchor` (`start` -> right edge, `end` -> left edge, `middle` unchanged).
fn outline_rtl_anchor_shift(text: &usvg::Text, meta: Option<&TextMeta>) -> f32 {
    let Some(meta) = meta else {
        return 0.0;
    };
    if text.writing_mode() != usvg::WritingMode::LeftToRight || meta.direction != Direction::Rtl {
        return 0.0;
    }
    if text
        .chunks()
        .iter()
        .any(|c| matches!(c.text_flow(), usvg::TextFlow::Path(_)))
    {
        return 0.0;
    }
    let Some(first) = text.chunks().first() else {
        return 0.0;
    };
    let anchor = first.anchor();
    if text.chunks().iter().any(|c| c.anchor() != anchor) {
        return 0.0;
    }
    let width = text.bounding_box().width();
    if !width.is_finite() || width <= 0.0 {
        return 0.0;
    }
    match anchor {
        usvg::TextAnchor::Start => -width,
        usvg::TextAnchor::Middle => 0.0,
        usvg::TextAnchor::End => width,
    }
}

/// Checks whether every chunk and span in `text` stays within the Section 5.4 MUST list.
fn is_eligible_for_real_text(text: &usvg::Text, meta: Option<&TextMeta>) -> bool {
    if text.writing_mode() != usvg::WritingMode::LeftToRight
        || text.rotate().iter().any(|&angle| angle != 0.0)
    {
        return false;
    }
    if meta.is_some_and(|m| m.has_multi_shift) {
        return false;
    }

    let mut char_before = 0usize;
    for chunk in text.chunks() {
        match chunk.text_flow() {
            usvg::TextFlow::Linear => {}
            usvg::TextFlow::Path(_) => return false,
        }
        let chunk_text = chunk.text();
        let chunk_chars = chunk_text.chars().count();
        // Verify that any non-zero `dx`/`dy` falls only on a span boundary (single-valued
        // `<text>` or `<tspan>` shift), never on an interior character of a span.
        let mut span_start_chars: Vec<usize> = Vec::with_capacity(chunk.spans().len());
        for span in chunk.spans() {
            if let Some(prefix) = chunk_text.get(..span.start()) {
                span_start_chars.push(char_before + prefix.chars().count());
            }
            if !is_span_eligible(span) {
                return false;
            }
        }
        for i in char_before..char_before.saturating_add(chunk_chars) {
            let dx = text.dx().get(i).copied().unwrap_or(0.0);
            let dy = text.dy().get(i).copied().unwrap_or(0.0);
            if (dx != 0.0 || dy != 0.0) && !span_start_chars.contains(&i) {
                return false;
            }
        }
        char_before = char_before.saturating_add(chunk_chars);
    }
    true
}

fn is_span_eligible(span: &usvg::TextSpan) -> bool {
    let decorated = span.decoration().underline().is_some()
        || span.decoration().overline().is_some()
        || span.decoration().line_through().is_some();
    let shifted = span.baseline_shift().iter().any(|shift| match shift {
        usvg::BaselineShift::Baseline => false,
        usvg::BaselineShift::Subscript
        | usvg::BaselineShift::Superscript
        | usvg::BaselineShift::Number(_) => true,
    });
    if span.stroke().is_some()
        || decorated
        || shifted
        || span.letter_spacing() != 0.0
        || span.word_spacing() != 0.0
        || span.text_length().is_some()
        || span.small_caps()
        || !span.apply_kerning()
    {
        return false;
    }
    solid_fill_color(span).is_some()
}

fn solid_fill_color(span: &usvg::TextSpan) -> Option<Color> {
    match span.fill().map(|fill| (fill.paint(), fill.opacity().get())) {
        Some((usvg::Paint::Color(c), opacity)) => {
            let a = (opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
            Some(Color::rgba(c.red, c.green, c.blue, a))
        }
        Some((
            usvg::Paint::LinearGradient(_)
            | usvg::Paint::RadialGradient(_)
            | usvg::Paint::Pattern(_),
            _,
        )) => None,
        None => Some(Color::rgba(0, 0, 0, 0)),
    }
}

/// Computes cumulative `(shift_x, shift_y)` for each span in `chunk`, accumulating `dx`/`dy`
/// in logical order (mirroring `usvg/src/text/layout.rs::resolve_relative_shifts`).
fn compute_span_shifts(
    text: &usvg::Text,
    chunk: &usvg::TextChunk,
    char_before: usize,
) -> Vec<(f32, f32)> {
    let chunk_text = chunk.text();
    let mut shifts = Vec::with_capacity(chunk.spans().len());
    let (mut sx, mut sy) = (0.0f32, 0.0f32);
    for span in chunk.spans() {
        let cp_start = chunk_text
            .get(..span.start())
            .map_or(0, |p| p.chars().count());
        let cp_end = chunk_text
            .get(..span.end())
            .map_or(cp_start, |p| p.chars().count());
        for cp in cp_start..cp_end {
            let idx = char_before + cp;
            sx += text.dx().get(idx).copied().unwrap_or(0.0);
            sy += text.dy().get(idx).copied().unwrap_or(0.0);
        }
        shifts.push((sx, sy));
    }
    shifts
}

fn synthetic_style(
    choice: &FontChoice,
    wanted: &rustyprint_css::ComputedValues,
    font: &Font,
    size: f32,
) -> (f32, f32) {
    if *font == choice.font {
        let embolden = if choice.synthetic_bold {
            size / 24.0
        } else {
            0.0
        };
        return (choice.synthetic_oblique, embolden);
    }
    let synthetic_bold = wanted.font_weight >= 600.0
        && font.weight() < 600
        && wanted.font_synthesis_weight == Synthesis::Auto;
    let embolden = if synthetic_bold { size / 24.0 } else { 0.0 };
    let (wants_italic, angle) = match wanted.font_style {
        FontStyle::Normal => (false, 0.0),
        FontStyle::Italic => (true, 14.0),
        FontStyle::Oblique(deg) => (deg > 0.0, deg),
    };
    let allowed = match wanted.font_synthesis_style {
        FontSynthesisStyle::Auto => true,
        FontSynthesisStyle::None => false,
        FontSynthesisStyle::ObliqueOnly => matches!(wanted.font_style, FontStyle::Oblique(_)),
    };
    let oblique = if wants_italic && !font.is_italic() && allowed {
        angle
    } else {
        0.0
    };
    (oblique, embolden)
}

/// How far below the line's position a span's alphabetic baseline sits, matching the SVG
/// library's baseline alignment metrics across all seven required `dominant-baseline` values
/// (`auto`, `alphabetic`, `middle`, `central`, `hanging`, `text-before-edge`, `text-after-edge`).
pub(crate) fn baseline(span: &usvg::TextSpan, font: &Font, size: f32) -> f32 {
    use usvg::AlignmentBaseline as Alignment;
    use usvg::DominantBaseline as Dominant;
    let metrics = font.metrics();
    let ascent = font.scale(metrics.ascender, size);
    let descent = font.scale(metrics.descender, size);
    let alignment = match span.alignment_baseline() {
        Alignment::Auto | Alignment::Baseline => match span.dominant_baseline() {
            Dominant::Ideographic => Alignment::Ideographic,
            Dominant::Hanging => Alignment::Hanging,
            Dominant::Mathematical => Alignment::Mathematical,
            Dominant::Central => Alignment::Central,
            Dominant::Middle => Alignment::Middle,
            Dominant::TextAfterEdge => Alignment::TextAfterEdge,
            Dominant::TextBeforeEdge => Alignment::TextBeforeEdge,
            Dominant::Auto
            | Dominant::UseScript
            | Dominant::NoChange
            | Dominant::ResetSize
            | Dominant::Alphabetic => Alignment::Alphabetic,
        },
        set @ (Alignment::BeforeEdge
        | Alignment::TextBeforeEdge
        | Alignment::Middle
        | Alignment::Central
        | Alignment::AfterEdge
        | Alignment::TextAfterEdge
        | Alignment::Ideographic
        | Alignment::Alphabetic
        | Alignment::Hanging
        | Alignment::Mathematical) => set,
    };
    match alignment {
        Alignment::Auto | Alignment::Baseline | Alignment::Alphabetic => 0.0,
        Alignment::BeforeEdge | Alignment::TextBeforeEdge => ascent,
        Alignment::Middle => font.scale(metrics.x_height, size) * 0.5,
        Alignment::Central => ascent - (ascent - descent) * 0.5,
        Alignment::AfterEdge | Alignment::TextAfterEdge | Alignment::Ideographic => descent,
        Alignment::Hanging => ascent * 0.8,
        Alignment::Mathematical => ascent * 0.5,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn precheck_text_chars_counts_text_through_all_reference_kinds() {
        let chars_500 = "A".repeat(500);
        let cases: &[(&str, String)] = &[
            (
                "feImage",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='40'>\
                     <defs>\
                       <text id='t' x='5' y='20'>{chars_500}</text>\
                       <filter id='f'><feImage href='#t'/></filter>\
                     </defs>\
                     <rect width='100' height='40' filter='url(#f)'/>\
                     </svg>"
                ),
            ),
            (
                "pattern-href",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='40'>\
                     <defs>\
                       <pattern id='p1' width='20' height='20' patternUnits='userSpaceOnUse'>\
                         <text x='5' y='15'>{chars_500}</text>\
                       </pattern>\
                       <pattern id='p2' href='#p1'/>\
                     </defs>\
                     <rect width='100' height='40' fill='url(#p2)'/>\
                     </svg>"
                ),
            ),
            (
                "dup-id-pattern",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='40'>\
                     <defs>\
                       <pattern id='p' width='20' height='20' patternUnits='userSpaceOnUse'/>\
                       <pattern id='p' width='20' height='20' patternUnits='userSpaceOnUse'>\
                         <text x='5' y='15'>{chars_500}</text>\
                       </pattern>\
                     </defs>\
                     <rect width='100' height='40' fill='url(#p)'/>\
                     </svg>"
                ),
            ),
            (
                "mask",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='40'>\
                     <defs><mask id='m'><text x='5' y='20'>{chars_500}</text></mask></defs>\
                     <rect width='100' height='40' mask='url(#m)'/>\
                     </svg>"
                ),
            ),
            (
                "clipPath",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='40'>\
                     <defs><clipPath id='c'><text x='5' y='20'>{chars_500}</text></clipPath></defs>\
                     <rect width='100' height='40' clip-path='url(#c)'/>\
                     </svg>"
                ),
            ),
            (
                "marker",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='40'>\
                     <defs><marker id='mk' markerWidth='10' markerHeight='10'><text x='5' y='10'>{chars_500}</text></marker></defs>\
                     <path d='M0 0 L10 10' marker-start='url(#mk)'/>\
                     </svg>"
                ),
            ),
            (
                "use",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='40'>\
                     <defs><text id='t' x='5' y='20'>{chars_500}</text></defs>\
                     <use href='#t'/>\
                     </svg>"
                ),
            ),
            (
                "tref",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='40'>\
                     <defs><g id='src'>{chars_500}</g></defs>\
                     <text x='5' y='20'><tref href='#src'/></text>\
                     </svg>"
                ),
            ),
        ];

        for (label, svg) in cases {
            let xml = roxmltree::Document::parse(svg).expect("valid xml");
            let bounds = super::super::segments::Bounds::of(&xml);
            let report = refs::check(&xml, &bounds, &super::super::limits::SvgLimits::DEFAULT)
                .expect("refs check");
            assert!(
                report.expanded_text_chars >= 500,
                "{label}: expanded_text_chars = {}, expected >= 500",
                report.expanded_text_chars
            );
            let res = precheck_text_glyphs(
                &xml,
                &SvgTextStyle::plain(Arc::new(rustyprint_css::ComputedValues::initial())),
                report.expanded_text_chars,
                report.max_text_chunk_chars,
                10,
                10,
            );
            assert!(
                matches!(
                    res,
                    Err(SvgError::LimitExceeded {
                        limit: SvgLimit::Glyphs,
                        ..
                    })
                ),
                "{label}: 500 drawn chars with max_svg_glyphs=10 must be refused pre-conversion, got {res:?}"
            );
        }
    }

    #[test]
    fn bind_tree_tolerates_indistinguishable_identical_candidates_and_rejects_differing_ones() {
        let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='120'>\
            <text x='10' y='20'>First</text>\
            <g transform='translate(0, 20)'><text x='10' y='20'>0</text></g>\
            <g transform='translate(0, 40)'><text x='10' y='20'>0</text></g>\
            <text x='10' y='80'>Last</text>\
            </svg>";
        let xml = roxmltree::Document::parse(svg).expect("valid xml");
        let mut opts = usvg::Options {
            font_family: "Noto Sans".into(),
            ..usvg::Options::default()
        };
        let font = crate::Font::bundled();
        opts.fontdb_mut().load_font_data(font.data().to_vec());
        let tree = usvg::Tree::from_xmltree(&xml, &opts).expect("tree");

        // Case 1: Extra spurious entry in `entries` forces general path, while both `"0"`
        // entries carry identical metadata -> every drawn node must bind as `Matched`.
        let mut meta = extract_metadata(&xml, Direction::Ltr);
        meta.entries.insert(
            0,
            TextMeta {
                elem_id: String::new(),
                text: "Ghost".to_owned(),
                first_x: FirstCoord::Absent,
                first_y: FirstCoord::Absent,
                direction: Direction::Ltr,
                unicode_bidi: UnicodeBidi::Normal,
                edges: Vec::new(),
                span_directions: Vec::new(),
                has_multi_shift: false,
            },
        );
        meta.bind_tree(&tree);
        assert_eq!(meta.bound.len(), 4);
        assert!(
            meta.bound
                .iter()
                .all(|b| matches!(b, BoundMeta::Matched(_))),
            "unrelated extra entry must not demote unique or identical repeated labels: {:?}",
            meta.bound
        );

        // Case 2: The two `"0"` candidates DIFFER in direction (LTR vs RTL) and cannot be told
        // apart when an extra entry breaks the 1-to-1 fast path -> both `"0"`s must stay
        // `Uncertain`, while `"First"` and `"Last"` remain `Matched`.
        let mut meta_diff = extract_metadata(&xml, Direction::Ltr);
        meta_diff.entries[2].direction = Direction::Rtl;
        meta_diff.entries.insert(
            0,
            TextMeta {
                elem_id: String::new(),
                text: "Ghost".to_owned(),
                first_x: FirstCoord::Absent,
                first_y: FirstCoord::Absent,
                direction: Direction::Ltr,
                unicode_bidi: UnicodeBidi::Normal,
                edges: Vec::new(),
                span_directions: Vec::new(),
                has_multi_shift: false,
            },
        );
        meta_diff.bind_tree(&tree);
        assert_eq!(meta_diff.bound.len(), 4);
        assert!(matches!(meta_diff.bound[0], BoundMeta::Matched(_)));
        assert!(matches!(meta_diff.bound[1], BoundMeta::Uncertain));
        assert!(matches!(meta_diff.bound[2], BoundMeta::Uncertain));
        assert!(matches!(meta_diff.bound[3], BoundMeta::Matched(_)));

        // Case 3: Fewer source entries than rendered texts (extractor missed one `"0"`) ->
        // both `"0"`s stay `Uncertain` while `"First"` and `"Last"` remain `Matched`.
        let mut meta_short = extract_metadata(&xml, Direction::Ltr);
        meta_short.entries.remove(1);
        meta_short.bind_tree(&tree);
        assert_eq!(meta_short.bound.len(), 4);
        assert!(matches!(meta_short.bound[0], BoundMeta::Matched(_)));
        assert!(matches!(meta_short.bound[1], BoundMeta::Uncertain));
        assert!(matches!(meta_short.bound[2], BoundMeta::Uncertain));
        assert!(matches!(meta_short.bound[3], BoundMeta::Matched(_)));
    }

    #[test]
    fn precheck_preserves_use_xml_space_and_collects_variable_font_axis_conditions() {
        // 1. `<use xml:space="preserve">` referencing a whitespace-only `<text>` inside `<defs>`:
        //    `collect_all_document_texts` must keep the preserved spaces so a space-expanding
        //    declared font is still measured.
        let svg_spaces = "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='40'>\
            <defs><text id='t'>      </text></defs>\
            <use href='#t' xml:space='preserve'/>\
            </svg>";
        let xml_spaces = roxmltree::Document::parse(svg_spaces).expect("valid xml");
        let collected = collect_all_document_texts(&xml_spaces);
        assert!(
            collected.iter().any(|s| s == "      "),
            "must retain preserved spaces for `<use xml:space='preserve'>`: got {collected:?}"
        );

        // 2. Variable font with `wght` axis declared via `@font-face` and `<text font-weight='700'>`:
        //    `collect_declared_font_conditions` must include non-default axis coordinates that
        //    the real-text and `usvg` outline routes pass to HarfRust.
        let var_bytes: Arc<[u8]> = Arc::from(
            include_bytes!("../../../../tests/fixtures/css-at-rules/assets/var.ttf").as_slice(),
        );
        let mut style = rustyprint_css::ComputedValues::initial();
        let mut face = rustyprint_css::font_rules::FaceDescriptors::default().face;
        face.family = Arc::from("VarFace");
        face.sources.push(FontSource::Data(var_bytes));
        let mut rules = rustyprint_css::font_rules::FontRules::default();
        rules.faces.push(face);
        style.font_rules = rustyprint_css::font_rules::FontRulesRef(Arc::new(rules));
        let text_style = SvgTextStyle::plain(Arc::new(style));
        let svg_var = "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='40'>\
            <text font-family='VarFace' font-weight='700'>A</text>\
            </svg>";
        let xml_var = roxmltree::Document::parse(svg_var).expect("valid xml");
        let conds = collect_declared_font_conditions(&xml_var, &text_style);
        assert!(
            conds.iter().any(|(font, _)| {
                font.instance()
                    .variations
                    .iter()
                    .any(|&(tag, val)| tag == *b"wght" && val >= 700.0)
            }),
            "variable font conditions must include non-default wght >= 700, got: {:?}",
            conds
                .iter()
                .map(|(f, _)| f.instance().variations.clone())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn metadata_ignores_font_presentation_attr_and_binds_distinguished_and_anchored_texts() {
        let mut opts = usvg::Options {
            font_family: "Noto Sans".into(),
            ..usvg::Options::default()
        };
        let font = crate::Font::bundled();
        opts.fontdb_mut().load_font_data(font.data().to_vec());

        // 1. `font="..."` as an XML presentation attribute is ignored by `usvg`, so `MetaExtractor`
        //    must not treat `font="0px sans-serif"` as hiding the text.
        let svg_attr = "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='60'>\
            <text x='10' y='30' font='0px sans-serif'>Hello</text>\
            </svg>";
        let xml_attr = roxmltree::Document::parse(svg_attr).expect("valid xml");
        let tree_attr = usvg::Tree::from_xmltree(&xml_attr, &opts).expect("tree");
        let mut meta_attr = extract_metadata(&xml_attr, Direction::Ltr);
        assert_eq!(
            meta_attr.entries.len(),
            1,
            "presentation attribute `font` must not skip `<text>`"
        );
        meta_attr.bind_tree(&tree_attr);
        assert!(matches!(
            meta_attr.bound.first(),
            Some(BoundMeta::Matched(_))
        ));

        // 2. `<text x="10" direction="rtl">0</text>` alongside two `<text>0</text>` without `x`:
        //    absent `x` must not collide with explicit `x="10"` when an unrelated extra entry
        //    triggers the general path.
        let svg_coord = "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='120'>\
            <text x='10' y='20' direction='rtl'>0</text>\
            <g transform='translate(0, 40)'><text>0</text></g>\
            <g transform='translate(0, 60)'><text>0</text></g>\
            </svg>";
        let xml_coord = roxmltree::Document::parse(svg_coord).expect("valid xml");
        let tree_coord = usvg::Tree::from_xmltree(&xml_coord, &opts).expect("tree");
        let mut meta_coord = extract_metadata(&xml_coord, Direction::Ltr);
        meta_coord.entries.insert(
            0,
            TextMeta {
                elem_id: String::new(),
                text: "Ghost".to_owned(),
                first_x: FirstCoord::Absent,
                first_y: FirstCoord::Absent,
                direction: Direction::Ltr,
                unicode_bidi: UnicodeBidi::Normal,
                edges: Vec::new(),
                span_directions: Vec::new(),
                has_multi_shift: false,
            },
        );
        meta_coord.bind_tree(&tree_coord);
        assert_eq!(meta_coord.bound.len(), 3);
        assert!(
            matches!(
                meta_coord.bound[0],
                BoundMeta::Matched(ref m) if m.direction == Direction::Rtl
            ),
            "first `0` (x=10) must bind RTL: {:?}",
            meta_coord.bound
        );
        assert!(
            matches!(
                meta_coord.bound[1],
                BoundMeta::Matched(ref m) if m.direction == Direction::Ltr
            ),
            "second `0` (absent x) must bind LTR: {:?}",
            meta_coord.bound
        );
        assert!(
            matches!(
                meta_coord.bound[2],
                BoundMeta::Matched(ref m) if m.direction == Direction::Ltr
            ),
            "third `0` (absent x) must bind LTR: {:?}",
            meta_coord.bound
        );

        // 3. Two differing `"0"` texts (RTL before unique `"Anchor"`, LTR after `"Anchor"`) with
        //    an unrelated extra entry: unique anchor isolates both brackets so all three bind.
        let svg_anchor = "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='120'>\
            <g transform='translate(0, 20)'><text direction='rtl'>0</text></g>\
            <text x='10' y='50'>Anchor</text>\
            <g transform='translate(0, 80)'><text direction='ltr'>0</text></g>\
            </svg>";
        let xml_anchor = roxmltree::Document::parse(svg_anchor).expect("valid xml");
        let tree_anchor = usvg::Tree::from_xmltree(&xml_anchor, &opts).expect("tree");
        let mut meta_anchor = extract_metadata(&xml_anchor, Direction::Ltr);
        meta_anchor.entries.insert(
            0,
            TextMeta {
                elem_id: String::new(),
                text: "Ghost".to_owned(),
                first_x: FirstCoord::Absent,
                first_y: FirstCoord::Absent,
                direction: Direction::Ltr,
                unicode_bidi: UnicodeBidi::Normal,
                edges: Vec::new(),
                span_directions: Vec::new(),
                has_multi_shift: false,
            },
        );
        meta_anchor.bind_tree(&tree_anchor);
        assert_eq!(meta_anchor.bound.len(), 3);
        assert!(
            matches!(
                meta_anchor.bound[0],
                BoundMeta::Matched(ref m) if m.direction == Direction::Rtl
            ),
            "pre-anchor `0` must bind RTL: {:?}",
            meta_anchor.bound
        );
        assert!(matches!(meta_anchor.bound[1], BoundMeta::Matched(_)));
        assert!(
            matches!(
                meta_anchor.bound[2],
                BoundMeta::Matched(ref m) if m.direction == Direction::Ltr
            ),
            "post-anchor `0` must bind LTR: {:?}",
            meta_anchor.bound
        );
    }

    #[test]
    fn zero_sized_basic_shape_textpath_does_not_misalign_metadata() {
        let mut opts = usvg::Options {
            font_family: "Noto Sans".into(),
            ..usvg::Options::default()
        };
        let font = crate::Font::bundled();
        opts.fontdb_mut().load_font_data(font.data().to_vec());

        let cases: &[(&str, &str)] = &[
            ("rect-0x0", "<rect id='s' width='0' height='0'/>"),
            ("rect-10x0", "<rect id='s' width='10' height='0'/>"),
            ("rect-missing", "<rect id='s' x='10' y='10'/>"),
            ("circle-0", "<circle id='s' cx='10' cy='10' r='0'/>"),
            ("circle-neg", "<circle id='s' cx='10' cy='10' r='-5'/>"),
            (
                "ellipse-0",
                "<ellipse id='s' cx='10' cy='10' rx='0' ry='10'/>",
            ),
            ("ellipse-missing", "<ellipse id='s' cx='10' cy='10'/>"),
            ("polyline-1pt", "<polyline id='s' points='10,10'/>"),
            ("polygon-empty", "<polygon id='s' points=''/>"),
        ];

        for (label, shape_def) in cases {
            let svg = format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='300' height='120' font-size='20'>\
                   <defs>{shape_def}</defs>\
                   <text><textPath href='#s'>Ghost</textPath></text>\
                   <g transform='translate(0, 0)'><text x='150' y='40' direction='rtl'>Hello</text></g>\
                   <g transform='translate(0, 40)'><text x='150' y='40' direction='ltr'>Hello</text></g>\
                 </svg>"
            );
            let xml = roxmltree::Document::parse(&svg).expect("valid xml");
            let tree = usvg::Tree::from_xmltree(&xml, &opts).expect("tree");
            let mut meta = extract_metadata(&xml, Direction::Ltr);
            assert_eq!(
                meta.entries.len(),
                2,
                "{label}: zero-sized textPath target must be dropped like usvg; got {} entries",
                meta.entries.len()
            );
            meta.bind_tree(&tree);
            assert_eq!(meta.bound.len(), 2, "{label}: bound count");
            assert!(
                matches!(meta.bound[0], BoundMeta::Matched(ref m) if m.direction == Direction::Rtl),
                "{label}: first Hello must bind RTL, got {:?}",
                meta.bound[0]
            );
            assert!(
                matches!(meta.bound[1], BoundMeta::Matched(ref m) if m.direction == Direction::Ltr),
                "{label}: second Hello must bind LTR, got {:?}",
                meta.bound[1]
            );
        }
    }

    #[test]
    fn bind_tree_general_path_work_scales_linearly_with_many_identical_labels() {
        let mut opts = usvg::Options {
            font_family: "Noto Sans".into(),
            ..usvg::Options::default()
        };
        let font = crate::Font::bundled();
        opts.fontdb_mut().load_font_data(font.data().to_vec());

        // Test 2,000 and 10,000 identical `"0"` labels with an extra mismatching entry forcing
        // the general path: work must stay strictly linear (`<= 32 * n`) and every label must bind.
        for n in [2_000usize, 10_000usize] {
            let mut svg = String::with_capacity(n * 64 + 128);
            svg.push_str("<svg xmlns='http://www.w3.org/2000/svg' width='200' height='200'>");
            for i in 0..n {
                svg.push_str(&format!(
                    "<g transform='translate(0,{})'><text x='10' y='20'>0</text></g>",
                    i % 200
                ));
            }
            svg.push_str("</svg>");
            let xml = roxmltree::Document::parse(&svg).expect("valid xml");
            let tree = usvg::Tree::from_xmltree(&xml, &opts).expect("tree");
            let mut meta = extract_metadata(&xml, Direction::Ltr);
            meta.entries.insert(
                0,
                TextMeta {
                    elem_id: String::new(),
                    text: "Ghost".to_owned(),
                    first_x: FirstCoord::Absent,
                    first_y: FirstCoord::Absent,
                    direction: Direction::Ltr,
                    unicode_bidi: UnicodeBidi::Normal,
                    edges: Vec::new(),
                    span_directions: Vec::new(),
                    has_multi_shift: false,
                },
            );
            let work = meta.bind_tree_with_work(&tree);
            assert_eq!(meta.bound.len(), n);
            assert!(
                meta.bound
                    .iter()
                    .all(|b| matches!(b, BoundMeta::Matched(_))),
                "n={n}: every identical label must bind"
            );
            assert!(
                work <= n * 32,
                "n={n}: bind_tree work={work} exceeded linear bound {}",
                n * 32
            );
        }
    }

    #[test]
    fn precheck_text_glyphs_multiplies_expansion_factor_into_expanded_chars() {
        let simple_ttf =
            include_bytes!("../../../../tests/fixtures/css-at-rules/assets/simple.ttf");
        // Build a 4x expanding GSUB font (2 chained 2x MultipleSubst lookups on 'A', gid 2).
        let lookups = 2usize;
        let num_tables = u16::from_be_bytes([simple_ttf[4], simple_ttf[5]]) as usize;
        let mut tables: Vec<([u8; 4], Vec<u8>)> = Vec::with_capacity(num_tables + 1);
        for i in 0..num_tables {
            let rec = 12 + i * 16;
            let tag = [
                simple_ttf[rec],
                simple_ttf[rec + 1],
                simple_ttf[rec + 2],
                simple_ttf[rec + 3],
            ];
            let offset = u32::from_be_bytes([
                simple_ttf[rec + 8],
                simple_ttf[rec + 9],
                simple_ttf[rec + 10],
                simple_ttf[rec + 11],
            ]) as usize;
            let length = u32::from_be_bytes([
                simple_ttf[rec + 12],
                simple_ttf[rec + 13],
                simple_ttf[rec + 14],
                simple_ttf[rec + 15],
            ]) as usize;
            let mut data = simple_ttf[offset..offset + length].to_vec();
            if &tag == b"head" && data.len() >= 12 {
                data[8..12].copy_from_slice(&[0, 0, 0, 0]);
            }
            tables.push((tag, data));
        }

        let mut gsub = Vec::new();
        let push_u16 = |buf: &mut Vec<u8>, v: u16| buf.extend_from_slice(&v.to_be_bytes());
        push_u16(&mut gsub, 1);
        push_u16(&mut gsub, 0);
        let script_off_pos = gsub.len();
        push_u16(&mut gsub, 0);
        let feat_off_pos = gsub.len();
        push_u16(&mut gsub, 0);
        let lookup_off_pos = gsub.len();
        push_u16(&mut gsub, 0);

        let script_off = gsub.len() as u16;
        push_u16(&mut gsub, 1);
        gsub.extend_from_slice(b"DFLT");
        for v in [8u16, 4, 0, 0, 0xFFFF, 1, 0] {
            push_u16(&mut gsub, v);
        }

        let feat_off = gsub.len() as u16;
        push_u16(&mut gsub, 1);
        gsub.extend_from_slice(b"ccmp");
        push_u16(&mut gsub, 8);
        push_u16(&mut gsub, 0);
        push_u16(&mut gsub, lookups as u16);
        for idx in 0..lookups {
            push_u16(&mut gsub, idx as u16);
        }

        let lookup_off = gsub.len() as u16;
        push_u16(&mut gsub, lookups as u16);
        let lk_table_off = (2 + lookups * 2) as u16;
        for _ in 0..lookups {
            push_u16(&mut gsub, lk_table_off);
        }
        // MultipleSubst lookup (type 2) expanding gid 2 ('A') -> [2, 2].
        for v in [2u16, 0, 1, 8, 1, 8, 1, 14, 1, 1, 2, 2, 2, 2] {
            push_u16(&mut gsub, v);
        }
        gsub[script_off_pos..script_off_pos + 2].copy_from_slice(&script_off.to_be_bytes());
        gsub[feat_off_pos..feat_off_pos + 2].copy_from_slice(&feat_off.to_be_bytes());
        gsub[lookup_off_pos..lookup_off_pos + 2].copy_from_slice(&lookup_off.to_be_bytes());

        tables.push((*b"GSUB", gsub));
        tables.sort_by_key(|(tag, _)| *tag);

        let count = tables.len() as u16;
        let es = count.ilog2() as u16;
        let sr = 16u16 << es;
        let rs = count * 16 - sr;
        let checksum = |bytes: &[u8]| -> u32 {
            let mut sum = 0u32;
            for chunk in bytes.chunks(4) {
                let mut b = [0u8; 4];
                b[..chunk.len()].copy_from_slice(chunk);
                sum = sum.wrapping_add(u32::from_be_bytes(b));
            }
            sum
        };
        let dir_size = 12 + tables.len() * 16;
        let mut font_bytes = Vec::new();
        font_bytes.extend_from_slice(&simple_ttf[0..4]);
        font_bytes.extend_from_slice(&count.to_be_bytes());
        font_bytes.extend_from_slice(&sr.to_be_bytes());
        font_bytes.extend_from_slice(&es.to_be_bytes());
        font_bytes.extend_from_slice(&rs.to_be_bytes());
        let mut offset = dir_size;
        let mut head_off = None;
        for (tag, data) in &tables {
            if tag == b"head" {
                head_off = Some(offset);
            }
            font_bytes.extend_from_slice(tag);
            font_bytes.extend_from_slice(&checksum(data).to_be_bytes());
            font_bytes.extend_from_slice(&(offset as u32).to_be_bytes());
            font_bytes.extend_from_slice(&(data.len() as u32).to_be_bytes());
            offset += (data.len() + 3) & !3;
        }
        for (_, data) in &tables {
            font_bytes.extend_from_slice(data);
            while !font_bytes.len().is_multiple_of(4) {
                font_bytes.push(0);
            }
        }
        if let Some(ho) = head_off {
            let adj = 0xB1B0_AFBAu32.wrapping_sub(checksum(&font_bytes));
            font_bytes[ho + 8..ho + 12].copy_from_slice(&adj.to_be_bytes());
        }

        let mut face = rustyprint_css::font_rules::FaceDescriptors::default().face;
        face.family = Arc::from("Exp4");
        face.sources.push(FontSource::Data(Arc::from(font_bytes)));
        let mut rules = rustyprint_css::font_rules::FontRules::default();
        rules.faces.push(face);
        let mut cv = rustyprint_css::ComputedValues::initial();
        cv.font_rules = rustyprint_css::font_rules::FontRulesRef(Arc::new(rules));
        let style = SvgTextStyle::plain(Arc::new(cv));

        let svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='40'>\
             <text x='5' y='20' font-family='Exp4'>{}</text></svg>",
            "A".repeat(100)
        );
        let xml = roxmltree::Document::parse(&svg).expect("valid xml");

        // expanded_chars (100) <= remaining_glyphs (200, 399) < expanded_chars * 4 (400):
        // must be refused pre-conversion. Fails immediately if `* max_factor` is removed.
        for limit in [200u64, 399u64] {
            let res = precheck_text_glyphs(&xml, &style, 100, 100, limit, limit);
            assert!(
                matches!(
                    res,
                    Err(SvgError::LimitExceeded {
                        limit: SvgLimit::Glyphs,
                        max,
                    }) if max == limit
                ),
                "100 chars * 4x = 400 must be refused at limit {limit}, got {res:?}"
            );
        }

        // At limit 400 (== 100 * 4), precheck must accept.
        assert!(
            precheck_text_glyphs(&xml, &style, 100, 100, 400, 400).is_ok(),
            "100 chars * 4x = 400 must fit at limit 400"
        );
    }
}
