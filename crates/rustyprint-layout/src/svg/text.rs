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

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use resvg::usvg::{self, roxmltree};
use rustyprint_css::properties::types::{
    Direction, Display, FamilyName, FontSize, FontStyle, FontSynthesisStyle, FontWeight,
    GenericFamily, SpecifiedLengthPercentage, Synthesis, UnicodeBidi,
};
use rustyprint_css::properties::{
    ComputedValues, CssWideKeyword, LonghandId, PropertyDeclaration, SpecifiedValue,
    parse_declaration,
};
use unicode_bidi::{BidiClass, BidiInfo, Level, bidi_class};
use unicode_segmentation::UnicodeSegmentation;

use crate::Font;
use crate::display::{ActualTextMark, Color, Point, TextRun};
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
#[derive(Debug, Clone, Copy)]
pub(crate) struct BidiEdge {
    pub pos: usize,
    pub start: bool,
    pub direction: Direction,
    pub unicode_bidi: UnicodeBidi,
}

/// Resolved bidirectional and positioning metadata for one `<text>` element in document
/// order (including instances expanded through `<use>`).
#[derive(Debug, Clone)]
pub(crate) struct TextMeta {
    /// Element `id` matching `usvg::Text::id()` (empty when unnamed or cloned through `<use>`).
    pub elem_id: String,
    /// Concatenated SVG-normalized text of the `<text>` element.
    pub text: String,
    /// First chunk `x` coordinate in user units when explicitly specified on `<text>` with a
    /// unitless/px length and not overridden by a child `<tspan>`.
    pub first_x: Option<f32>,
    /// First chunk `y` coordinate in user units when explicitly specified on `<text>` with a
    /// unitless/px length and not overridden by a child `<tspan>`.
    pub first_y: Option<f32>,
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

impl DocumentTextMeta {
    /// Binds every `usvg::Node::Text` in `tree.root()` (in pre-order, including inside
    /// zero-opacity groups) to its source [`TextMeta`] by identity. Any text node whose
    /// match is not certain is marked [`BoundMeta::Uncertain`] and never receives another
    /// element's metadata.
    pub(crate) fn bind_tree(&mut self, tree: &usvg::Tree) {
        let mut texts: Vec<&usvg::Text> = Vec::new();
        collect_tree_texts(tree.root(), &mut texts);
        let full_texts: Vec<String> = texts
            .iter()
            .map(|t| t.chunks().iter().map(usvg::TextChunk::text).collect())
            .collect();

        if texts.is_empty() {
            self.bound.clear();
            return;
        }

        // Fast path: exact 1-to-1 structural correspondence in document pre-order.
        if self.entries.len() == texts.len()
            && texts
                .iter()
                .zip(full_texts.iter())
                .zip(self.entries.iter())
                .all(|((text, full), entry)| meta_compatible(entry, text, full))
        {
            self.bound = self
                .entries
                .iter()
                .cloned()
                .map(BoundMeta::Matched)
                .collect();
            return;
        }

        // General path: bind only when a source entry matches uniquely and monotonically.
        // Never borrow another element's metadata when the match is ambiguous.
        let mut bound = vec![BoundMeta::Uncertain; texts.len()];
        let mut entry_claim_count = vec![0usize; self.entries.len()];
        let mut candidates: Vec<Vec<usize>> = Vec::with_capacity(texts.len());
        for (text, full) in texts.iter().zip(full_texts.iter()) {
            let mut matching = Vec::new();
            for (j, entry) in self.entries.iter().enumerate() {
                if meta_compatible(entry, text, full) {
                    matching.push(j);
                    if let Some(count) = entry_claim_count.get_mut(j) {
                        *count += 1;
                    }
                }
            }
            candidates.push(matching);
        }

        let mut last_entry: Option<usize> = None;
        for (i, matching) in candidates.into_iter().enumerate() {
            if let [only_j] = matching.as_slice()
                && entry_claim_count.get(*only_j).copied() == Some(1)
                && last_entry.is_none_or(|prev| *only_j > prev)
                && let Some(entry) = self.entries.get(*only_j)
                && let Some(slot) = bound.get_mut(i)
            {
                *slot = BoundMeta::Matched(entry.clone());
                last_entry = Some(*only_j);
            }
        }
        self.bound = bound;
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

fn meta_compatible(entry: &TextMeta, text: &usvg::Text, full_text: &str) -> bool {
    if entry.text != full_text || entry.elem_id != text.id() {
        return false;
    }
    if let Some(ex) = entry.first_x
        && !text
            .chunks()
            .first()
            .and_then(usvg::TextChunk::x)
            .is_some_and(|tx| (tx - ex).abs() <= 0.1)
    {
        return false;
    }
    if let Some(ey) = entry.first_y
        && !text
            .chunks()
            .first()
            .and_then(usvg::TextChunk::y)
            .is_some_and(|ty| (ty - ey).abs() <= 0.1)
    {
        return false;
    }
    true
}

/// Pre-conversion check that expanded `<text>` character count (including `<use>` repeats)
/// cannot enormously exceed `remaining_glyphs` before `usvg` lays out text.
///
/// Allows 4× headroom plus 256 characters so legitimate ligature compression (e.g. `ffi` -> 1
/// glyph) is never falsely rejected while enormous text bombs stop before shaping.
pub(crate) fn precheck_text_chars(
    xml: &roxmltree::Document,
    remaining_glyphs: u64,
    configured_glyphs: u64,
) -> Result<(), SvgError> {
    let cap = remaining_glyphs.saturating_mul(4).saturating_add(256);
    let mut by_id: HashMap<&str, roxmltree::Node<'_, '_>> = HashMap::new();
    for node in xml.descendants() {
        if node.is_element()
            && let Some(id) = node.attribute("id")
        {
            by_id.entry(id).or_insert(node);
        }
    }
    let mut memo: HashMap<(roxmltree::NodeId, bool), u64> = HashMap::new();
    let mut open: Vec<roxmltree::NodeId> = Vec::new();
    let mut steps = 0usize;

    /// Counts characters in `t`, collapsing consecutive ASCII whitespace when `preserve` is
    /// false so pretty-printed indentation inside `<text>` does not trigger false rejections.
    fn count_text_chars(t: &str, preserve: bool) -> u64 {
        if preserve {
            return u64::try_from(t.chars().count()).unwrap_or(u64::MAX);
        }
        let mut count = 0u64;
        let mut in_ws = false;
        for c in t.chars() {
            match c {
                '\n' | '\r' => {}
                ' ' | '\t' => {
                    if !in_ws {
                        count = count.saturating_add(1);
                        in_ws = true;
                    }
                }
                _ => {
                    count = count.saturating_add(1);
                    in_ws = false;
                }
            }
        }
        count
    }

    fn has_inline_display_none(node: roxmltree::Node) -> bool {
        let mut display: Option<&str> = refs::usvg_attr(node, "display").map(|a| a.value().trim());
        if let Some(style_attr) = refs::usvg_attr(node, "style") {
            for decl in simplecss::DeclarationTokenizer::from(style_attr.value()) {
                if decl.name == "display" {
                    display = Some(decl.value.trim());
                }
            }
        }
        display.is_some_and(|v| v.eq_ignore_ascii_case("none"))
    }

    #[allow(clippy::too_many_arguments)]
    fn count_node<'a, 'input>(
        node: roxmltree::Node<'a, 'input>,
        by_id: &HashMap<&'a str, roxmltree::Node<'a, 'input>>,
        memo: &mut HashMap<(roxmltree::NodeId, bool), u64>,
        open: &mut Vec<roxmltree::NodeId>,
        steps: &mut usize,
        in_text: bool,
        preserve_space: bool,
        cap: u64,
    ) -> Option<u64> {
        *steps = steps.saturating_add(1);
        if (*steps).is_multiple_of(DEADLINE_STRIDE) {
            rustyprint_dom::budget::check_deadline();
        }
        if !in_text && let Some(&cached) = memo.get(&(node.id(), preserve_space)) {
            return (cached <= cap).then_some(cached);
        }
        if open.contains(&node.id()) || open.len() > MAX_META_DEPTH {
            return Some(0);
        }
        open.push(node.id());
        let mut total = 0u64;
        if node.is_text() {
            if in_text {
                let chars = node
                    .text()
                    .map_or(0u64, |t| count_text_chars(t, preserve_space));
                total = total.saturating_add(chars);
            }
        } else if node.is_element() {
            if has_inline_display_none(node) {
                open.pop();
                return Some(0);
            }
            let tag = node.tag_name().name();
            let now_preserve = match node.attribute((XML_NS, "space")).map(str::trim) {
                Some("preserve") => true,
                Some(_) => false,
                None => preserve_space,
            };
            let now_in_text = in_text || tag == "text";
            if tag == "use"
                && let Some(href_id) =
                    refs::usvg_attr(node, "href").and_then(|a| refs::href_id(a.value()))
                && let Some(&target) = by_id.get(href_id)
            {
                let sub = count_node(target, by_id, memo, open, steps, false, now_preserve, cap)?;
                total = total.saturating_add(sub);
            } else if in_text
                && tag == "tref"
                && let Some(href_id) =
                    refs::usvg_attr(node, "href").and_then(|a| refs::href_id(a.value()))
                && let Some(&target) = by_id.get(href_id)
            {
                let sub = count_node(target, by_id, memo, open, steps, true, now_preserve, cap)?;
                total = total.saturating_add(sub);
            }
            if total > cap {
                open.pop();
                return None;
            }
            if !TEMPLATE_TAGS.contains(&tag) || !open.is_empty() && open.len() == 1 {
                for child in node.children() {
                    if !in_text
                        && child.is_element()
                        && TEMPLATE_TAGS.contains(&child.tag_name().name())
                    {
                        continue;
                    }
                    let sub = count_node(
                        child,
                        by_id,
                        memo,
                        open,
                        steps,
                        now_in_text,
                        now_preserve,
                        cap,
                    )?;
                    total = total.saturating_add(sub);
                    if total > cap {
                        open.pop();
                        return None;
                    }
                }
            }
        }
        open.pop();
        if !in_text {
            memo.insert((node.id(), preserve_space), total);
        }
        Some(total)
    }

    if count_node(
        xml.root_element(),
        &by_id,
        &mut memo,
        &mut open,
        &mut steps,
        false,
        false,
        cap,
    )
    .is_none()
    {
        return Err(SvgError::LimitExceeded {
            limit: SvgLimit::Glyphs,
            max: configured_glyphs,
        });
    }
    Ok(())
}

/// Maximum Unicode scalar values per single shaping call during pre-conversion glyph
/// metering for SVGs declaring local `@font-face` rules.
///
/// HarfRust caps a single shaping call's output at `max(input_len * 256, 65_536)` glyphs.
/// At 2,000 characters per window, a worst-case 256× expanding font produces at most
/// 512,000 glyphs (~20–60 MiB) in one call, immediately exceeding the default 500,000-glyph
/// budget on the first window before `usvg` conversion runs.
const PRECHECK_WINDOW_CHARS: usize = 2_000;

/// Pre-conversion windowed glyph metering for SVGs declaring local `@font-face` rules.
///
/// Walks every drawn `<text>` (including `<use>` expansions, `<tref>` references, and
/// `<text>` inside referenced `<clipPath>`, `<mask>`, `<pattern>`, and `<marker>` templates),
/// selects fonts via the exact same [`select_guarded`] and [`crate::fonts::script_fallback`]
/// chain used by the drawing routes, shapes in bounded windows of at most
/// [`PRECHECK_WINDOW_CHARS`] characters with 5-character pre/post context via
/// [`count_shaped_glyphs`], and stops immediately with [`SvgLimit::Glyphs`] as soon as the
/// produced glyph count exceeds `remaining_glyphs` or HarfRust reports truncation.
pub(crate) fn precheck_local_font_glyphs(
    xml: &roxmltree::Document,
    sheets: &[String],
    text_style: &SvgTextStyle,
    fonts: &Fonts,
    remaining_glyphs: u64,
    configured_glyphs: u64,
) -> Result<(), SvgError> {
    let sheet = refs::resolve_css(sheets);
    let mut by_id: HashMap<&str, roxmltree::Node<'_, '_>> = HashMap::new();
    for node in xml.descendants() {
        if node.is_element()
            && let Some(id) = node.attribute("id")
        {
            by_id.entry(id).or_insert(node);
        }
    }
    let root_state = PrecheckFontState::from_computed(&text_style.style);
    let mut meter = LocalFontGlyphMeter {
        sheet: &sheet,
        by_id,
        text_style,
        fonts,
        root_state: root_state.clone(),
        remaining_glyphs,
        configured_glyphs,
        charged: 0,
        steps: 0,
        open: Vec::new(),
        font_cache: HashMap::new(),
        family_parse_cache: HashMap::new(),
        memo: HashMap::new(),
    };
    meter.walk_element(xml.root_element(), &root_state, XmlSpace::Default, 0)?;
    Ok(())
}

#[derive(Clone)]
struct PrecheckFontState {
    families: Arc<[FamilyName]>,
    weight: f32,
    width: f32,
    style: FontStyle,
    direction: Direction,
    override_rtl: Option<bool>,
    font_size_zero: bool,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct FontCacheKey {
    families: Arc<[FamilyName]>,
    weight_bits: u32,
    width_bits: u32,
    style_tag: u8,
    oblique_bits: u32,
}

impl PrecheckFontState {
    fn from_computed(style: &ComputedValues) -> Self {
        Self {
            families: style.font_family.clone(),
            weight: style.font_weight,
            width: style.font_width,
            style: style.font_style,
            direction: style.direction,
            override_rtl: None,
            font_size_zero: !(style.font_size > 0.0 && style.font_size.is_finite()),
        }
    }

    fn cache_key(&self) -> FontCacheKey {
        let (style_tag, oblique_bits) = match self.style {
            FontStyle::Normal => (0, 0),
            FontStyle::Italic => (1, 0),
            FontStyle::Oblique(angle) => (2, angle.to_bits()),
        };
        FontCacheKey {
            families: self.families.clone(),
            weight_bits: self.weight.to_bits(),
            width_bits: self.width.to_bits(),
            style_tag,
            oblique_bits,
        }
    }

    fn to_computed(&self, base: &ComputedValues) -> ComputedValues {
        let mut wanted = base.clone();
        wanted.font_family = self.families.clone();
        wanted.font_weight = self.weight;
        wanted.font_width = self.width;
        wanted.font_style = self.style;
        wanted.direction = self.direction;
        wanted
    }
}

#[derive(Default)]
struct CollectedTextSpans {
    text: String,
    spans: Vec<(Range<usize>, PrecheckFontState, bool)>,
    in_ws: bool,
}

#[derive(Default)]
struct PrecheckElemProps {
    font_family: Option<(Cascaded<Arc<[FamilyName]>>, bool)>,
    font_weight: Option<(Cascaded<FontWeight>, bool)>,
    font_width: Option<(Cascaded<f32>, bool)>,
    font_style: Option<(Cascaded<FontStyle>, bool)>,
    direction: Option<(Cascaded<Direction>, bool)>,
    unicode_bidi: Option<(Cascaded<UnicodeBidi>, bool)>,
    display_none: Option<(Cascaded<bool>, bool)>,
    font_size_zero: Option<(Cascaded<bool>, bool)>,
    url_refs: Vec<String>,
}

const URL_REF_PROPS: &[&str] = &[
    "clip-path",
    "mask",
    "fill",
    "stroke",
    "marker",
    "marker-start",
    "marker-mid",
    "marker-end",
];

const REFERENCED_TEMPLATE_TAGS: &[&str] = &["clipPath", "mask", "pattern", "marker"];

#[derive(Clone, PartialEq, Eq, Hash)]
struct MemoKey {
    node: roxmltree::NodeId,
    font: FontCacheKey,
    rtl: bool,
    override_rtl: Option<bool>,
    font_size_zero: bool,
    preserve: bool,
}

struct LocalFontGlyphMeter<'a, 'input> {
    sheet: &'a simplecss::StyleSheet<'a>,
    by_id: HashMap<&'a str, roxmltree::Node<'a, 'input>>,
    text_style: &'a SvgTextStyle,
    fonts: &'a Fonts,
    root_state: PrecheckFontState,
    remaining_glyphs: u64,
    configured_glyphs: u64,
    charged: u64,
    steps: usize,
    open: Vec<roxmltree::NodeId>,
    font_cache: HashMap<FontCacheKey, (ComputedValues, FontChoice)>,
    family_parse_cache: HashMap<String, Option<Cascaded<Arc<[FamilyName]>>>>,
    memo: HashMap<MemoKey, u64>,
}

impl<'a, 'input> LocalFontGlyphMeter<'a, 'input> {
    fn limit_err(&self) -> SvgError {
        SvgError::LimitExceeded {
            limit: SvgLimit::Glyphs,
            max: self.configured_glyphs,
        }
    }

    fn charge(&mut self, glyphs: u64) -> Result<(), SvgError> {
        self.charged = self.charged.saturating_add(glyphs);
        if self.charged > self.remaining_glyphs {
            return Err(self.limit_err());
        }
        Ok(())
    }

    fn select_for_state(&mut self, state: &PrecheckFontState) -> (ComputedValues, FontChoice) {
        let key = state.cache_key();
        if let Some(cached) = self.font_cache.get(&key) {
            return cached.clone();
        }
        let wanted = state.to_computed(&self.text_style.style);
        let (choice, _) = select_guarded(self.text_style, wanted.clone(), self.fonts);
        self.font_cache
            .insert(key, (wanted.clone(), choice.clone()));
        (wanted, choice)
    }

    fn parse_family_cached(&mut self, value: &str) -> Option<Cascaded<Arc<[FamilyName]>>> {
        if let Some(cached) = self.family_parse_cache.get(value) {
            return cached.clone();
        }
        let parsed = parse_declaration("font-family", value)
            .ok()
            .and_then(|decls| decls.into_iter().next())
            .and_then(|decl| match decl {
                PropertyDeclaration::Value(SpecifiedValue::FontFamily(f)) => {
                    Some(Cascaded::Value(f))
                }
                PropertyDeclaration::CssWide(_, kw) => Some(Cascaded::CssWide(kw)),
                PropertyDeclaration::Value(_)
                | PropertyDeclaration::Unparsed { .. }
                | PropertyDeclaration::Custom { .. } => None,
            });
        self.family_parse_cache
            .insert(value.to_owned(), parsed.clone());
        parsed
    }

    fn apply_decl(
        &mut self,
        name: &str,
        value: &str,
        important: bool,
        props: &mut PrecheckElemProps,
    ) {
        if URL_REF_PROPS.contains(&name) {
            if let Some(id) = refs::func_iri_id(value)
                && !props.url_refs.iter().any(|existing| existing == id)
            {
                props.url_refs.push(id.to_owned());
            }
            return;
        }
        if name == "font-size" {
            let parsed = parse_font_size_is_zero(value)
                .map(Cascaded::Value)
                .or_else(|| {
                    parse_declaration("font-size", value)
                        .ok()
                        .and_then(|decls| decls.into_iter().next())
                        .and_then(|decl| match decl {
                            PropertyDeclaration::Value(SpecifiedValue::FontSize(fs)) => {
                                Some(Cascaded::Value(font_size_value_is_zero(&fs)))
                            }
                            PropertyDeclaration::CssWide(_, kw) => Some(Cascaded::CssWide(kw)),
                            PropertyDeclaration::Value(_)
                            | PropertyDeclaration::Unparsed { .. }
                            | PropertyDeclaration::Custom { .. } => None,
                        })
                });
            set_typed_prop(&mut props.font_size_zero, parsed, important, true);
            return;
        }
        if name == "font-family" {
            let parsed = self.parse_family_cached(value);
            set_typed_prop(&mut props.font_family, parsed, important, true);
            return;
        }
        if !matches!(
            name,
            "font"
                | "font-weight"
                | "font-stretch"
                | "font-width"
                | "font-style"
                | "direction"
                | "unicode-bidi"
                | "display"
        ) {
            return;
        }
        let Ok(decls) = parse_declaration(name, value) else {
            return;
        };
        for decl in decls {
            match decl {
                PropertyDeclaration::Value(val) => {
                    if let SpecifiedValue::FontFamily(f) = val {
                        set_typed_prop(
                            &mut props.font_family,
                            Some(Cascaded::Value(f)),
                            important,
                            true,
                        );
                    } else if let SpecifiedValue::FontWeight(w) = val {
                        set_typed_prop(
                            &mut props.font_weight,
                            Some(Cascaded::Value(w)),
                            important,
                            true,
                        );
                    } else if let SpecifiedValue::FontWidth(w) = val {
                        set_typed_prop(
                            &mut props.font_width,
                            Some(Cascaded::Value(w)),
                            important,
                            true,
                        );
                    } else if let SpecifiedValue::FontStyle(s) = val {
                        set_typed_prop(
                            &mut props.font_style,
                            Some(Cascaded::Value(s)),
                            important,
                            true,
                        );
                    } else if let SpecifiedValue::FontSize(fs) = val {
                        set_typed_prop(
                            &mut props.font_size_zero,
                            Some(Cascaded::Value(font_size_value_is_zero(&fs))),
                            important,
                            true,
                        );
                    } else if let SpecifiedValue::Direction(d) = val {
                        set_typed_prop(
                            &mut props.direction,
                            Some(Cascaded::Value(d)),
                            important,
                            true,
                        );
                    } else if let SpecifiedValue::UnicodeBidi(b) = val {
                        set_typed_prop(
                            &mut props.unicode_bidi,
                            Some(Cascaded::Value(b)),
                            important,
                            true,
                        );
                    } else if let SpecifiedValue::Display(d) = val {
                        set_typed_prop(
                            &mut props.display_none,
                            Some(Cascaded::Value(d == Display::None)),
                            important,
                            true,
                        );
                    }
                }
                PropertyDeclaration::CssWide(id, kw) => {
                    if id == LonghandId::FontFamily {
                        set_typed_prop(
                            &mut props.font_family,
                            Some(Cascaded::CssWide(kw)),
                            important,
                            true,
                        );
                    } else if id == LonghandId::FontWeight {
                        set_typed_prop(
                            &mut props.font_weight,
                            Some(Cascaded::CssWide(kw)),
                            important,
                            true,
                        );
                    } else if id == LonghandId::FontWidth {
                        set_typed_prop(
                            &mut props.font_width,
                            Some(Cascaded::CssWide(kw)),
                            important,
                            true,
                        );
                    } else if id == LonghandId::FontStyle {
                        set_typed_prop(
                            &mut props.font_style,
                            Some(Cascaded::CssWide(kw)),
                            important,
                            true,
                        );
                    } else if id == LonghandId::FontSize {
                        set_typed_prop(
                            &mut props.font_size_zero,
                            Some(Cascaded::CssWide(kw)),
                            important,
                            true,
                        );
                    } else if id == LonghandId::Direction {
                        set_typed_prop(
                            &mut props.direction,
                            Some(Cascaded::CssWide(kw)),
                            important,
                            true,
                        );
                    } else if id == LonghandId::UnicodeBidi {
                        set_typed_prop(
                            &mut props.unicode_bidi,
                            Some(Cascaded::CssWide(kw)),
                            important,
                            true,
                        );
                    } else if id == LonghandId::Display {
                        set_typed_prop(
                            &mut props.display_none,
                            Some(Cascaded::CssWide(kw)),
                            important,
                            true,
                        );
                    }
                }
                PropertyDeclaration::Unparsed { .. } | PropertyDeclaration::Custom { .. } => {}
            }
        }
    }

    fn element_props(&mut self, node: roxmltree::Node<'a, 'input>) -> PrecheckElemProps {
        let mut props = PrecheckElemProps::default();
        for attr in node.attributes() {
            if !refs::is_usvg_attr_ns(attr.namespace()) {
                continue;
            }
            let name = attr.name();
            if name != "style" && name != "font" {
                self.apply_decl(name, attr.value(), false, &mut props);
            }
        }
        for rule in &self.sheet.rules {
            if refs::selector_matches(node, &rule.selector) == MatchResult::Matched {
                for decl in &rule.declarations {
                    self.apply_decl(decl.name, decl.value, decl.important, &mut props);
                }
            }
        }
        if let Some(style_attr) = refs::usvg_attr(node, "style") {
            for decl in simplecss::DeclarationTokenizer::from(style_attr.value()) {
                self.apply_decl(decl.name, decl.value, decl.important, &mut props);
            }
        }
        props
    }

    fn resolve_state(
        &self,
        parent: &PrecheckFontState,
        props: &PrecheckElemProps,
    ) -> PrecheckFontState {
        let families = match props.font_family.as_ref().map(|(v, _)| v) {
            Some(Cascaded::Value(f)) => f.clone(),
            Some(Cascaded::CssWide(CssWideKeyword::Initial)) => {
                Arc::from([FamilyName::Generic(GenericFamily::Serif)])
            }
            Some(Cascaded::CssWide(
                CssWideKeyword::Inherit
                | CssWideKeyword::Unset
                | CssWideKeyword::Revert
                | CssWideKeyword::RevertLayer,
            ))
            | None => parent.families.clone(),
        };
        let weight = match props.font_weight.as_ref().map(|(v, _)| v) {
            Some(Cascaded::Value(FontWeight::Absolute(w))) => *w,
            Some(Cascaded::Value(FontWeight::Bolder)) => {
                if parent.weight < 350.0 {
                    400.0
                } else if parent.weight < 550.0 {
                    700.0
                } else {
                    parent.weight.max(900.0)
                }
            }
            Some(Cascaded::Value(FontWeight::Lighter)) => {
                if parent.weight < 100.0 {
                    parent.weight
                } else if parent.weight < 550.0 {
                    100.0
                } else if parent.weight < 750.0 {
                    400.0
                } else {
                    700.0
                }
            }
            Some(Cascaded::CssWide(CssWideKeyword::Initial)) => 400.0,
            Some(Cascaded::CssWide(
                CssWideKeyword::Inherit
                | CssWideKeyword::Unset
                | CssWideKeyword::Revert
                | CssWideKeyword::RevertLayer,
            ))
            | None => parent.weight,
        };
        let width = match props.font_width.as_ref().map(|(v, _)| v) {
            Some(Cascaded::Value(w)) => *w,
            Some(Cascaded::CssWide(CssWideKeyword::Initial)) => 100.0,
            Some(Cascaded::CssWide(
                CssWideKeyword::Inherit
                | CssWideKeyword::Unset
                | CssWideKeyword::Revert
                | CssWideKeyword::RevertLayer,
            ))
            | None => parent.width,
        };
        let style = match props.font_style.as_ref().map(|(v, _)| v) {
            Some(Cascaded::Value(s)) => *s,
            Some(Cascaded::CssWide(CssWideKeyword::Initial)) => FontStyle::Normal,
            Some(Cascaded::CssWide(
                CssWideKeyword::Inherit
                | CssWideKeyword::Unset
                | CssWideKeyword::Revert
                | CssWideKeyword::RevertLayer,
            ))
            | None => parent.style,
        };
        let direction = resolve_direction(props.direction.map(|(v, _)| v), parent.direction);
        let bidi = resolve_unicode_bidi(props.unicode_bidi.map(|(v, _)| v), UnicodeBidi::Normal);
        let override_rtl = match bidi {
            UnicodeBidi::BidiOverride | UnicodeBidi::IsolateOverride => {
                Some(direction == Direction::Rtl)
            }
            UnicodeBidi::Normal
            | UnicodeBidi::Embed
            | UnicodeBidi::Isolate
            | UnicodeBidi::Plaintext => parent.override_rtl,
        };
        let font_size_zero = match props.font_size_zero.map(|(v, _)| v) {
            Some(Cascaded::Value(is_zero)) => is_zero,
            Some(Cascaded::CssWide(CssWideKeyword::Initial)) => false,
            Some(Cascaded::CssWide(
                CssWideKeyword::Inherit
                | CssWideKeyword::Unset
                | CssWideKeyword::Revert
                | CssWideKeyword::RevertLayer,
            ))
            | None => parent.font_size_zero,
        };
        PrecheckFontState {
            families,
            weight,
            width,
            style,
            direction,
            override_rtl,
            font_size_zero,
        }
    }

    fn ancestor_state_and_space(
        &mut self,
        node: roxmltree::Node<'a, 'input>,
    ) -> (PrecheckFontState, XmlSpace) {
        let mut chain: Vec<roxmltree::Node<'a, 'input>> = node
            .ancestors()
            .skip(1)
            .filter(|n| n.is_element() && in_svg_ns(*n))
            .collect();
        chain.reverse();
        let mut state = self.root_state.clone();
        let mut space = XmlSpace::Default;
        for anc in chain {
            let props = self.element_props(anc);
            state = self.resolve_state(&state, &props);
            space = resolve_xml_space(anc, space);
        }
        (state, space)
    }

    fn walk_referenced_template(
        &mut self,
        target: roxmltree::Node<'a, 'input>,
        depth: usize,
    ) -> Result<(), SvgError> {
        self.steps = self.steps.saturating_add(1);
        if self.steps.is_multiple_of(DEADLINE_STRIDE) {
            rustyprint_dom::budget::check_deadline();
        }
        if depth > MAX_META_DEPTH || self.open.contains(&target.id()) {
            return Ok(());
        }
        let (anc_state, anc_space) = self.ancestor_state_and_space(target);
        let memo_key = MemoKey {
            node: target.id(),
            font: anc_state.cache_key(),
            rtl: anc_state.direction == Direction::Rtl,
            override_rtl: anc_state.override_rtl,
            font_size_zero: anc_state.font_size_zero,
            preserve: anc_space == XmlSpace::Preserve,
        };
        if let Some(&cached) = self.memo.get(&memo_key) {
            return self.charge(cached);
        }
        let before = self.charged;
        self.open.push(target.id());
        let props = self.element_props(target);
        let display_none = matches!(props.display_none, Some((Cascaded::Value(true), _)));
        let res = if !display_none && condition_passes(target) && has_valid_transform(target) {
            let state = self.resolve_state(&anc_state, &props);
            let space = resolve_xml_space(target, anc_space);
            let mut inner = Ok(());
            for ref_id in &props.url_refs {
                if let Some(&chained) = self.by_id.get(ref_id.as_str())
                    && REFERENCED_TEMPLATE_TAGS.contains(&chained.tag_name().name())
                {
                    inner = self.walk_referenced_template(chained, depth + 1);
                    if inner.is_err() {
                        break;
                    }
                }
            }
            if inner.is_ok() {
                for child in target.children() {
                    if child.is_element() {
                        inner = self.walk_element(child, &state, space, depth + 1);
                        if inner.is_err() {
                            break;
                        }
                    }
                }
            }
            inner
        } else {
            Ok(())
        };
        self.open.pop();
        res?;
        let produced = self.charged.saturating_sub(before);
        self.memo.insert(memo_key, produced);
        Ok(())
    }

    fn walk_element(
        &mut self,
        node: roxmltree::Node<'a, 'input>,
        parent_state: &PrecheckFontState,
        parent_space: XmlSpace,
        depth: usize,
    ) -> Result<(), SvgError> {
        self.steps = self.steps.saturating_add(1);
        if self.steps.is_multiple_of(DEADLINE_STRIDE) {
            rustyprint_dom::budget::check_deadline();
        }
        if depth > MAX_META_DEPTH || !node.is_element() || !in_svg_ns(node) {
            return Ok(());
        }
        let tag = node.tag_name().name();
        if TEMPLATE_TAGS.contains(&tag) && depth > 0 {
            return Ok(());
        }
        let props = self.element_props(node);
        let display_none = matches!(props.display_none, Some((Cascaded::Value(true), _)));
        if display_none || !condition_passes(node) || !has_valid_transform(node) {
            return Ok(());
        }
        let state = self.resolve_state(parent_state, &props);
        let space = resolve_xml_space(node, parent_space);

        // Follow `url(#id)` references to templates (`clipPath`, `mask`, `pattern`, `marker`)
        // that may contain `<text>` shaped by `usvg` during conversion.
        for ref_id in &props.url_refs {
            if let Some(&target) = self.by_id.get(ref_id.as_str())
                && REFERENCED_TEMPLATE_TAGS.contains(&target.tag_name().name())
            {
                self.walk_referenced_template(target, depth + 1)?;
            }
        }

        match tag {
            "text" => {
                self.meter_text_element(node, &state, space)?;
            }
            "use" => {
                if let Some(href_id) =
                    refs::usvg_attr(node, "href").and_then(|a| refs::href_id(a.value()))
                    && let Some(&target) = self.by_id.get(href_id)
                    && !self.open.contains(&target.id())
                {
                    let target_tag = target.tag_name().name();
                    if target_tag == "symbol" || !TEMPLATE_TAGS.contains(&target_tag) {
                        let memo_key = MemoKey {
                            node: target.id(),
                            font: state.cache_key(),
                            rtl: state.direction == Direction::Rtl,
                            override_rtl: state.override_rtl,
                            font_size_zero: state.font_size_zero,
                            preserve: space == XmlSpace::Preserve,
                        };
                        if let Some(&cached) = self.memo.get(&memo_key) {
                            self.charge(cached)?;
                        } else {
                            let before = self.charged;
                            self.open.push(target.id());
                            let res = if target_tag == "symbol" {
                                let t_props = self.element_props(target);
                                let t_none = matches!(
                                    t_props.display_none,
                                    Some((Cascaded::Value(true), _))
                                );
                                if !t_none
                                    && condition_passes(target)
                                    && has_valid_transform(target)
                                {
                                    let t_state = self.resolve_state(&state, &t_props);
                                    let t_space = resolve_xml_space(target, space);
                                    let mut inner = Ok(());
                                    for child in target.children() {
                                        if child.is_element() {
                                            inner = self.walk_element(
                                                child,
                                                &t_state,
                                                t_space,
                                                depth + 1,
                                            );
                                            if inner.is_err() {
                                                break;
                                            }
                                        }
                                    }
                                    inner
                                } else {
                                    Ok(())
                                }
                            } else {
                                self.walk_element(target, &state, space, depth + 1)
                            };
                            self.open.pop();
                            res?;
                            let produced = self.charged.saturating_sub(before);
                            self.memo.insert(memo_key, produced);
                        }
                    }
                }
            }
            "switch" => {
                for child in node.children() {
                    if child.is_element() && in_svg_ns(child) && condition_passes(child) {
                        self.walk_element(child, &state, space, depth + 1)?;
                        break;
                    }
                }
            }
            _ => {
                for child in node.children() {
                    if child.is_element() {
                        self.walk_element(child, &state, space, depth + 1)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn collect_text_spans(
        &mut self,
        node: roxmltree::Node<'a, 'input>,
        state: &PrecheckFontState,
        space: XmlSpace,
        out: &mut CollectedTextSpans,
        depth: usize,
    ) {
        if depth > MAX_META_DEPTH {
            return;
        }
        for child in node.children() {
            if child.is_text() {
                if !state.font_size_zero
                    && let Some(raw) = child.text()
                {
                    let start = out.text.len();
                    append_normalized_text(raw, space, &mut out.text, &mut out.in_ws);
                    let end = out.text.len();
                    let preserve = space == XmlSpace::Preserve;
                    if end > start {
                        if let Some((last_range, last_state, last_preserve)) = out.spans.last_mut()
                            && last_range.end == start
                            && *last_preserve == preserve
                            && last_state.cache_key() == state.cache_key()
                            && last_state.direction == state.direction
                            && last_state.override_rtl == state.override_rtl
                        {
                            last_range.end = end;
                        } else {
                            out.spans.push((start..end, state.clone(), preserve));
                        }
                    }
                }
            } else if child.is_element() && in_svg_ns(child) {
                let tag = child.tag_name().name();
                if matches!(tag, "tspan" | "a" | "textPath" | "tref") {
                    let c_props = self.element_props(child);
                    let display_none =
                        matches!(c_props.display_none, Some((Cascaded::Value(true), _)));
                    if display_none || !condition_passes(child) {
                        continue;
                    }
                    let c_state = self.resolve_state(state, &c_props);
                    let c_space = resolve_xml_space(child, space);
                    if tag == "tref" {
                        if let Some(href_id) =
                            refs::usvg_attr(child, "href").and_then(|a| refs::href_id(a.value()))
                            && let Some(&target) = self.by_id.get(href_id)
                            && !self.open.contains(&target.id())
                        {
                            self.open.push(target.id());
                            self.collect_text_spans(target, &c_state, c_space, out, depth + 1);
                            self.open.pop();
                        }
                    } else {
                        self.collect_text_spans(child, &c_state, c_space, out, depth + 1);
                    }
                }
            }
        }
    }

    fn meter_text_element(
        &mut self,
        node: roxmltree::Node<'a, 'input>,
        state: &PrecheckFontState,
        space: XmlSpace,
    ) -> Result<(), SvgError> {
        let mut collected = CollectedTextSpans::default();
        self.collect_text_spans(node, state, space, &mut collected, 0);
        let CollectedTextSpans { text, spans, .. } = collected;
        if text.is_empty() {
            return Ok(());
        }

        // Mirror `usvg`'s outer whitespace trimming for `xml:space="default"`, without
        // stripping spaces inside spans that explicitly set `xml:space="preserve"`.
        let mut trim_start = 0usize;
        for (range, _, preserve) in &spans {
            if *preserve {
                break;
            }
            if let Some(slice) = text.get(range.clone()) {
                let trimmed = slice.trim_start_matches(' ');
                trim_start = range.start + (slice.len() - trimmed.len());
                if !trimmed.is_empty() {
                    break;
                }
            }
        }
        let mut trim_end = text.len();
        for (range, _, preserve) in spans.iter().rev() {
            if *preserve {
                break;
            }
            if let Some(slice) = text.get(range.clone()) {
                let trimmed = slice.trim_end_matches(' ');
                trim_end = range.start + trimmed.len();
                if !trimmed.is_empty() {
                    break;
                }
            }
        }
        if trim_start >= trim_end {
            return Ok(());
        }

        let base_level = if state.direction == Direction::Rtl {
            Level::rtl()
        } else {
            Level::ltr()
        };
        let bidi = BidiInfo::new(&text, Some(base_level));

        for (raw_range, span_state, _) in spans {
            let start = raw_range.start.max(trim_start);
            let end = raw_range.end.min(trim_end);
            if start >= end {
                continue;
            }
            let (wanted, choice) = self.select_for_state(&span_state);
            let Some(span_slice) = text.get(start..end) else {
                continue;
            };

            // Itemize into contiguous (range, font, is_rtl) pieces using the exact same
            // primary -> fallbacks -> script_fallback -> primary (.notdef) chain.
            let mut pieces: Vec<(Range<usize>, Font, bool)> = Vec::new();
            let mut script_cache: Vec<Font> = Vec::new();
            for (rel_idx, grapheme) in span_slice.grapheme_indices(true) {
                let abs_start = start + rel_idx;
                let abs_end = abs_start + grapheme.len();
                let Some(first) = grapheme.chars().next() else {
                    continue;
                };
                let is_rtl = span_state.override_rtl.unwrap_or_else(|| {
                    bidi.levels
                        .get(abs_start)
                        .is_some_and(|lvl| lvl.number() % 2 == 1)
                });
                let chosen = if first.is_whitespace() || first.is_control() {
                    if let Some((_, last_font, last_rtl)) = pieces.last()
                        && *last_rtl == is_rtl
                        && last_font.covers(first)
                    {
                        last_font.clone()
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
                } else if let Some(f) = script_cache.iter().find(|f| f.covers(first)) {
                    f.clone()
                } else if let Some(f) = crate::fonts::script_fallback(&wanted, first)
                    .into_iter()
                    .find(|f| f.covers(first))
                {
                    script_cache.push(f.clone());
                    f
                } else {
                    choice.font.clone()
                };

                if let Some((last_range, last_font, last_rtl)) = pieces.last_mut()
                    && last_range.end == abs_start
                    && *last_font == chosen
                    && *last_rtl == is_rtl
                {
                    last_range.end = abs_end;
                } else {
                    pieces.push((abs_start..abs_end, chosen, is_rtl));
                }
            }

            // Shape each piece in bounded windows of at most `PRECHECK_WINDOW_CHARS` scalar
            // values, split at whitespace (preferred) or grapheme-cluster boundaries, passing
            // 5 chars of pre/post context from `text`.
            for (piece_range, font, is_rtl) in pieces {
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
                let mut cursor = piece_range.start;
                while cursor < piece_range.end {
                    rustyprint_dom::budget::check_deadline();
                    let Some(rem) = text.get(cursor..piece_range.end) else {
                        break;
                    };
                    let win_len = next_precheck_window_len(rem);
                    let win_end = cursor + win_len;
                    let Some(glyphs) =
                        count_shaped_glyphs(&font, &text, cursor..win_end, &shape_opts)
                    else {
                        return Err(self.limit_err());
                    };
                    self.charge(u64::try_from(glyphs).unwrap_or(u64::MAX))?;
                    cursor = win_end;
                }
            }
        }
        Ok(())
    }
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

fn append_normalized_text(raw: &str, space: XmlSpace, out: &mut String, in_ws: &mut bool) {
    match space {
        XmlSpace::Preserve => {
            for c in raw.chars() {
                match c {
                    '\n' | '\r' | '\t' => out.push(' '),
                    other => out.push(other),
                }
            }
            *in_ws = false;
        }
        XmlSpace::Default => {
            for c in raw.chars() {
                match c {
                    '\n' | '\r' => {}
                    ' ' | '\t' => {
                        if !*in_ws {
                            out.push(' ');
                            *in_ws = true;
                        }
                    }
                    other => {
                        out.push(other);
                        *in_ws = false;
                    }
                }
            }
        }
    }
}

fn resolve_xml_space(node: roxmltree::Node, inherited: XmlSpace) -> XmlSpace {
    match node.attribute((XML_NS, "space")).map(str::trim) {
        Some("preserve") => XmlSpace::Preserve,
        Some(_) => XmlSpace::Default,
        None => inherited,
    }
}

fn font_size_value_is_zero(fs: &FontSize) -> bool {
    match fs {
        FontSize::Absolute(factor) => !(*factor > 0.0 && factor.is_finite()),
        FontSize::Larger | FontSize::Smaller => false,
        FontSize::Value(SpecifiedLengthPercentage::Length(len)) => {
            !(len.value > 0.0 && len.value.is_finite())
        }
        FontSize::Value(SpecifiedLengthPercentage::Percentage(pct)) => {
            !(*pct > 0.0 && pct.is_finite())
        }
        FontSize::Value(SpecifiedLengthPercentage::Calc(_)) => false,
    }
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
    for node in xml.descendants() {
        if node.is_element()
            && let Some(id) = node.attribute("id")
        {
            by_id.entry(id).or_insert(node);
        }
    }
    let mut extractor = MetaExtractor {
        sheet: &sheet,
        by_id,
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
        let font_zero = props.font_size_zero.unwrap_or(inherited_font_zero);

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
                            let target_font_zero = target_props.font_size_zero.unwrap_or(font_zero);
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
            parent_skipped: bool,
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
                        let opens = if parent_skipped {
                            Vec::new()
                        } else {
                            std::mem::take(pending_opens)
                        };
                        pieces.push(RawPiece {
                            text: trimmed,
                            space: parent_space,
                            depth,
                            direction: parent_dir,
                            skipped: parent_skipped,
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
                let child_font_zero = props.font_size_zero.unwrap_or(parent_font_zero);
                let child_skipped = parent_skipped || child_font_zero || !condition_passes(child);
                let child_bidi = resolve_unicode_bidi(props.unicode_bidi, parent_bidi);

                let before_opens = pending_opens.len();
                let before_pieces = pieces.len();
                if !child_skipped && child_bidi != UnicodeBidi::Normal {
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
                            let opens = if child_skipped {
                                Vec::new()
                            } else {
                                std::mem::take(pending_opens)
                            };
                            pieces.push(RawPiece {
                                text: trimmed,
                                space: child_space,
                                depth: depth + 1,
                                direction: child_dir,
                                skipped: child_skipped,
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
                        child_skipped,
                        depth + 1,
                        pieces,
                        pending_opens,
                        has_multi_shift,
                        child_sets_x,
                        child_sets_y,
                    );
                }

                if !child_skipped && child_bidi != UnicodeBidi::Normal {
                    if pieces.len() > before_pieces {
                        if let Some(last) = pieces.last_mut() {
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
            root_font_zero,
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
        for piece in pieces {
            if piece.skipped {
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
        let first_x = if child_sets_x {
            None
        } else {
            first_user_unit_coord(text_node, "x")
        };
        let first_y = if child_sets_y {
            None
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
        let mut font_size_val: Option<(String, bool)> = None;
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
                    "font-size" => set_prop(&mut font_size_val, attr.value(), false, false),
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
                    "font-size" => set_prop(&mut font_size_val, decl.value, decl.important, true),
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
                    "font-size" => set_prop(&mut font_size_val, decl.value, decl.important, true),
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
        let font_size_zero = font_size_val
            .as_ref()
            .and_then(|(v, _)| parse_font_size_is_zero(v));

        ElemProps {
            direction: dir_val.map(|(v, _)| v),
            unicode_bidi: bidi_val.map(|(v, _)| v),
            display_none,
            font_size_zero,
            xml_space,
        }
    }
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
    font_size_zero: Option<bool>,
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

fn parse_font_size_is_zero(value: &str) -> Option<bool> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(len) = trimmed.parse::<svgtypes::Length>() {
        let n = len.number as f32;
        return Some(!(n > 0.0 && n.is_finite()));
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "xx-small" | "x-small" | "small" | "medium" | "large" | "x-large" | "xx-large"
        | "smaller" | "larger" => Some(false),
        _ => None,
    }
}

fn first_user_unit_coord(node: roxmltree::Node, attr_name: &str) -> Option<f32> {
    let attr = refs::usvg_attr(node, attr_name)?;
    let first = svgtypes::LengthListParser::from(attr.value())
        .next()?
        .ok()?;
    match first.unit {
        svgtypes::LengthUnit::None | svgtypes::LengthUnit::Px => Some(first.number as f32),
        svgtypes::LengthUnit::Em
        | svgtypes::LengthUnit::Ex
        | svgtypes::LengthUnit::In
        | svgtypes::LengthUnit::Cm
        | svgtypes::LengthUnit::Mm
        | svgtypes::LengthUnit::Pt
        | svgtypes::LengthUnit::Pc
        | svgtypes::LengthUnit::Percent => None,
    }
}

fn set_prop(slot: &mut Option<(String, bool)>, value: &str, important: bool, replace: bool) {
    match slot {
        Some((_, true)) if !important => {}
        Some(_) if !replace => {}
        _ => *slot = Some((value.to_owned(), important)),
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
    font_cache: &mut HashMap<usvg::Font, FontChoice>,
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
            let wanted = font_style(&style.style, span.font());
            if !font_cache.contains_key(span.font()) {
                let (choice, was_ignored) = select_guarded(style, wanted.clone(), doc_fonts);
                if was_ignored {
                    warn(SvgWarning::FontFaceIgnored);
                }
                font_cache.insert(span.font().clone(), choice);
            }
            let Some(choice) = font_cache.get(span.font()).cloned() else {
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

    fn run_precheck(svg: &str, max_glyphs: u64) -> Result<(), SvgError> {
        let xml = roxmltree::Document::parse(svg).expect("valid xml");
        let sheets = refs::style_texts(&xml);
        let style = SvgTextStyle::plain(Arc::new(ComputedValues::initial()));
        let fonts = Fonts::default();
        precheck_local_font_glyphs(&xml, &sheets, &style, &fonts, max_glyphs, max_glyphs)
    }

    #[test]
    fn precheck_catches_nonzero_tspan_inside_zero_font_size_text() {
        let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='40'>\
            <text x='5' y='20' font-size='0'><tspan font-size='16'>AAAAAAAAAAAAAAAAAAAA</tspan></text>\
            </svg>";
        assert!(
            matches!(
                run_precheck(svg, 10),
                Err(SvgError::LimitExceeded {
                    limit: SvgLimit::Glyphs,
                    ..
                })
            ),
            "non-zero <tspan> inside font-size=0 <text> must be metered before usvg"
        );

        let shorthand_svg = "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='40'>\
            <text x='5' y='20' font-size='0' style='font: 16px serif'>AAAAAAAAAAAAAAAAAAAA</text>\
            </svg>";
        assert!(
            matches!(
                run_precheck(shorthand_svg, 10),
                Err(SvgError::LimitExceeded {
                    limit: SvgLimit::Glyphs,
                    ..
                })
            ),
            "font shorthand overriding font-size=0 must be metered before usvg"
        );
    }

    #[test]
    fn precheck_preserves_spaces_inside_xml_space_preserve_tspan() {
        let spaces = " ".repeat(20);
        let svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='40'>\
             <text x='5' y='20'><tspan xml:space='preserve'>{spaces}</tspan></text>\
             </svg>"
        );
        assert!(
            matches!(
                run_precheck(&svg, 10),
                Err(SvgError::LimitExceeded {
                    limit: SvgLimit::Glyphs,
                    ..
                })
            ),
            "preserved spaces inside <tspan xml:space='preserve'> must not be trimmed away"
        );
    }

    #[test]
    fn precheck_follows_chained_clip_path_template_refs() {
        let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='40'>\
            <defs>\
              <clipPath id='c2'><text x='5' y='20'>AAAAAAAAAAAAAAAAAAAA</text></clipPath>\
              <clipPath id='c1' clip-path='url(#c2)'/>\
            </defs>\
            <rect width='100' height='40' clip-path='url(#c1)'/>\
            </svg>";
        assert!(
            matches!(
                run_precheck(svg, 10),
                Err(SvgError::LimitExceeded {
                    limit: SvgLimit::Glyphs,
                    ..
                })
            ),
            "chained clip-path template references must be metered before usvg"
        );
    }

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
            let res = precheck_text_chars(&xml, 10, 10);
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
            let res_local = run_precheck(svg, 10);
            assert!(
                matches!(
                    res_local,
                    Err(SvgError::LimitExceeded {
                        limit: SvgLimit::Glyphs,
                        ..
                    })
                ),
                "{label}: local-font precheck must refuse 500 drawn chars with max_svg_glyphs=10, got {res_local:?}"
            );
        }
    }
}
