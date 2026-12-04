//! What the SVG library leaves out of an SVG it converts, found on the XML it is handed so
//! that each class of it is warned of once (requirement B1).
//!
//! The SVG library drops what it does not draw without saying so: elements it does not know,
//! with what they hold; references it cannot follow; values it cannot read. Each check here
//! follows what the library itself does, using the parsers it uses (`svgtypes`, `simplecss`)
//! and the same style cascade, and the engine's CSS parser only to tell a value that the
//! library rejects but a browser reads from one that no renderer reads. Nothing is warned of
//! where SVG's own rules say not to draw it (`display: none`, a definition never used, a
//! branch of `<switch>` not taken), nor for what the engine draws to pixels instead.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::str::FromStr;

use resvg::usvg::roxmltree::{self, Node, NodeId};
use rustyprint_css::svg_urls::{
    CssText, PrintMedia, SvgValueKind, css_reads, features, print_media_inline_of, print_media_of,
    scan_value, skips_rule_for_print, skips_rule_for_print_inline, top_level_rules,
};

use super::element::is_carried;
use super::error::SvgWarning;
use super::refs::{self, MatchResult};

/// The elements the SVG library reads (its `EId`, `svgtree/names.rs`). Any other in the SVG
/// namespace is left out with what it holds.
const KNOWN: &[&str] = &[
    "a",
    "circle",
    "clipPath",
    "defs",
    "ellipse",
    "feBlend",
    "feColorMatrix",
    "feComponentTransfer",
    "feComposite",
    "feConvolveMatrix",
    "feDiffuseLighting",
    "feDisplacementMap",
    "feDistantLight",
    "feDropShadow",
    "feFlood",
    "feFuncA",
    "feFuncB",
    "feFuncG",
    "feFuncR",
    "feGaussianBlur",
    "feImage",
    "feMerge",
    "feMergeNode",
    "feMorphology",
    "feOffset",
    "fePointLight",
    "feSpecularLighting",
    "feSpotLight",
    "feTile",
    "feTurbulence",
    "filter",
    "g",
    "image",
    "line",
    "linearGradient",
    "marker",
    "mask",
    "path",
    "pattern",
    "polygon",
    "polyline",
    "radialGradient",
    "rect",
    "stop",
    "style",
    "svg",
    "switch",
    "symbol",
    "text",
    "textPath",
    "tref",
    "tspan",
    "use",
];

/// SVG elements that no renderer draws: descriptions, metadata, views, cursors and colour
/// profiles, and those warned of before conversion (`<script>`, `<foreignObject>`).
const NOT_DRAWN: &[&str] = &[
    "title",
    "desc",
    "metadata",
    "view",
    "cursor",
    "color-profile",
    "script",
    "foreignObject",
];

/// SMIL animation elements, and `<mpath>`, which only an animation uses.
const ANIMATION: &[&str] = &[
    "animate",
    "set",
    "animateTransform",
    "animateMotion",
    "animateColor",
    "discard",
    "mpath",
];

/// The elements of SVG fonts.
const SVG_FONTS: &[&str] = &[
    "font",
    "glyph",
    "missing-glyph",
    "hkern",
    "vkern",
    "font-face",
    "font-face-src",
    "font-face-uri",
    "font-face-format",
    "font-face-name",
    "altGlyph",
    "altGlyphDef",
    "altGlyphItem",
    "glyphRef",
];

/// Elements drawn only where something refers to them.
const TEMPLATES: &[&str] = &[
    "defs",
    "clipPath",
    "mask",
    "pattern",
    "marker",
    "filter",
    "linearGradient",
    "radialGradient",
    "symbol",
];

const SHAPES: &[&str] = &[
    "rect", "circle", "ellipse", "line", "polyline", "polygon", "path",
];

/// The elements whose text is drawn, which take a fill and a stroke as shapes do.
const TEXT_CONTENT: &[&str] = &["text", "tspan", "textPath", "tref"];

/// The elements a clip path, mask or filter applies to.
const GRAPHICS: &[&str] = &[
    "a", "g", "svg", "use", "image", "switch", "text", "rect", "circle", "ellipse", "line",
    "polyline", "polygon", "path",
];

/// Filter inputs the SVG library replaces with `SourceGraphic` (`filter.rs`, `parse_in`).
const INPUTS_NOT_DRAWN: &[&str] = &[
    "BackgroundImage",
    "BackgroundAlpha",
    "FillPaint",
    "StrokePaint",
];

/// The properties read here, from presentation attributes, style sheets and `style`
/// attributes, as the SVG library reads them.
const PROPERTIES: &[&str] = &[
    "fill",
    "stroke",
    "clip-path",
    "mask",
    "filter",
    "marker-start",
    "marker-mid",
    "marker-end",
    "display",
    "visibility",
    "opacity",
    "stop-color",
    "flood-color",
    "lighting-color",
    "x",
    "y",
    "width",
    "height",
    "rx",
    "ry",
    "cx",
    "cy",
    "r",
    "x1",
    "y1",
    "x2",
    "y2",
];

/// The geometry each shape and placed element reads as one length.
fn geometry(tag: &str) -> &'static [&'static str] {
    match tag {
        "rect" => &["x", "y", "width", "height", "rx", "ry"],
        "circle" => &["cx", "cy", "r"],
        "ellipse" => &["cx", "cy", "rx", "ry"],
        "line" => &["x1", "y1", "x2", "y2"],
        "use" | "image" => &["x", "y", "width", "height"],
        _ => &[],
    }
}

/// What the SVG `xml` leaves out when the SVG library converts it, once for each class.
/// When `inline` is true, the SVG's `<style>` rules have already participated in the host CSS
/// cascade for every carried property, so rules applied by that cascade do not warn.
pub(crate) fn scan(xml: &roxmltree::Document, inline: bool) -> Vec<SvgWarning> {
    let texts = refs::style_texts(xml);
    let sheet = refs::resolve_css(&texts);
    let mut scan = Scan {
        sheet,
        inline,
        links: HashMap::new(),
        id_map: HashMap::new(),
        values: HashMap::new(),
        inherited: HashMap::new(),
        pending: Vec::new(),
        reached: HashSet::new(),
        in_place: HashSet::new(),
        walked: HashSet::new(),
        warnings: Vec::new(),
        steps: 0,
    };
    scan.style_sheets(&texts);
    if !texts.is_empty() {
        scan.style_media(xml);
    }
    scan.index(xml);
    scan.walk(xml);
    scan.warnings
}

/// The values of [`PROPERTIES`] an element has of its own, with whether each is
/// `!important`, as the SVG library sets them; and, apart, the geometry its style sheets and
/// `style` attribute give it, which the SVG library does not read but browsers do.
#[derive(Clone, Default)]
struct Values {
    read: Vec<(&'static str, String, bool)>,
    css_geometry: Vec<(&'static str, String, bool)>,
}

/// Sets `name` in `values` to `value`, replacing a value that is not `!important` when
/// `replace` is set (`svgtree/parse.rs`, `insert_attribute`), and keeping the first otherwise.
fn set(
    values: &mut Vec<(&'static str, String, bool)>,
    name: &str,
    value: &str,
    important: bool,
    replace: bool,
) {
    let Some(property) = PROPERTIES.iter().find(|p| **p == name) else {
        return;
    };
    match values.iter_mut().find(|(known, _, _)| known == property) {
        Some(known) if replace && !known.2 => {
            *known = (property, value.to_owned(), important);
        }
        Some(_) => {}
        None => values.push((property, value.to_owned(), important)),
    }
}

/// The first value of the attribute `property` of `node` in a namespace the SVG library reads
/// it from, which it keeps over any later one (`svgtree/parse.rs`, `insert_attribute`).
fn attribute<'n>(node: Node<'n, '_>, property: &str) -> Option<&'n str> {
    node.attributes()
        .find(|a| a.name() == property && refs::is_usvg_attr_ns(a.namespace()))
        .map(|a| a.value())
}

/// Whether the SVG library takes `property` from CSS: only presentation properties
/// (`svgtree/mod.rs`, `is_presentation`). Geometry it takes from attributes alone.
fn from_css(property: &str) -> bool {
    !is_geometry(property)
}

fn is_geometry(property: &str) -> bool {
    matches!(
        property,
        "x" | "y"
            | "width"
            | "height"
            | "rx"
            | "ry"
            | "cx"
            | "cy"
            | "r"
            | "x1"
            | "y1"
            | "x2"
            | "y2"
    )
}

/// A value an element inherits: `Err` where it is not known.
type Known = Result<Option<Rc<str>>, ()>;

/// What an element inherits that decides what is checked, as the SVG library resolves it:
/// the paints and markers it draws with, and whether it is visible.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Context {
    fill: Known,
    stroke: Known,
    marker_start: Known,
    marker_mid: Known,
    marker_end: Known,
    visible: bool,
}

impl Default for Context {
    /// What the root element inherits: nothing set, and visible.
    fn default() -> Self {
        Self {
            fill: Ok(None),
            stroke: Ok(None),
            marker_start: Ok(None),
            marker_mid: Ok(None),
            marker_end: Ok(None),
            visible: true,
        }
    }
}

impl Context {
    /// What an element inherits whose own values are not known: nothing is known, and it is
    /// not taken as visible, so nothing of it is warned of.
    fn unknown() -> Self {
        Self {
            fill: Err(()),
            stroke: Err(()),
            marker_start: Err(()),
            marker_mid: Err(()),
            marker_end: Err(()),
            visible: false,
        }
    }
}

struct Scan<'s, 'a, 'input> {
    sheet: simplecss::StyleSheet<'s>,
    /// Whether this SVG came from an inline `<svg>` element whose `<style>` sheets ran
    /// through the host CSS cascade.
    inline: bool,
    /// The element each `id` names for a paint, clip path, mask, filter or marker: the last
    /// element the SVG library reads with it (`svgtree/parse.rs`, `doc.links`).
    links: HashMap<&'a str, Node<'a, 'input>>,
    /// The element each `id` names for `<use>` and `<tref>`: the first element with it, in
    /// any namespace (`svgtree/parse.rs`, `id_map`).
    id_map: HashMap<&'a str, Node<'a, 'input>>,
    /// Each element's own values, or `None` where a style sheet's selector could not be
    /// matched within its budget, so they are not known.
    values: HashMap<NodeId, Option<Rc<Values>>>,
    /// Each element's value of an inherited property, as [`Scan::inherited`] finds it.
    inherited: HashMap<(NodeId, &'static str), Result<Option<String>, ()>>,
    /// Definitions that what is drawn refers to, each with what it inherits where it is drawn,
    /// not yet walked.
    pending: Vec<(Node<'a, 'input>, Rc<Context>)>,
    /// Every definition walked or to be walked, with what it inherits there: each is walked
    /// once for each context it is drawn in.
    reached: HashSet<(NodeId, Rc<Context>)>,
    /// Every definition reached where it is written.
    in_place: HashSet<NodeId>,
    /// Every element inside a definition walked so far, with what it inherits and whether it
    /// is inside text: a definition can hold another, or the same content be reached from two
    /// definitions, and what is walked alike is walked once.
    walked: HashSet<(NodeId, Rc<Context>, bool)>,
    warnings: Vec<SvgWarning>,
    steps: usize,
}

impl<'s, 'a, 'input> Scan<'s, 'a, 'input> {
    fn warn(&mut self, warning: SvgWarning) {
        if !self.warnings.contains(&warning) {
            self.warnings.push(warning);
        }
    }

    fn step(&mut self) {
        self.steps = self.steps.saturating_add(1);
        if self.steps.is_multiple_of(4096) {
            rustyprint_dom::budget::check_deadline();
        }
    }

    /// Animations, transitions, `@keyframes`, and skipped style rules in the style sheets the
    /// SVG library reads.
    fn style_sheets(&mut self, texts: &[String]) {
        for text in texts {
            let found = features(text, CssText::Sheet);
            if found.at_rules.iter().any(|rule| is_keyframes(rule))
                || found.properties.iter().any(|p| is_animation(p))
            {
                self.warn(SvgWarning::AnimationIgnored);
            }
            // The SVG library's CSS reader skips every at-rule (`simplecss`,
            // `consume_at_rule`), and the style rules inside it, and does not apply a rule
            // nested in a style rule. For inline `<svg>`, the host CSS cascade evaluates those
            // rules for carried properties, so only unevaluable conditions or non-carried
            // properties remain unapplied.
            let skipped = if self.inline {
                skips_rule_for_print_inline(text, &is_carried)
            } else {
                skips_rule_for_print(text)
            };
            if skipped {
                self.warn(SvgWarning::StyleRuleIgnored);
            }
            // It also skips a rule's selector it cannot read, and every selector after it in
            // the list (`simplecss` `lib.rs`, `consume_rule_set`, with `Selector::parse`). A
            // selector it reads with `:lang()` or `:link` it never matches (usvg
            // `svgtree/parse.rs`, `pseudo_class_matches`), and the rest of the list stays read.
            for rule in top_level_rules(text) {
                let mut read = true;
                let unapplied_effect = if self.inline {
                    rule.has_effect_outside(&is_carried)
                } else {
                    rule.has_effect
                };
                for selector in &rule.selectors {
                    read = read && simplecss::Selector::parse(&selector.text).is_some();
                    let applied = read && !selector.language_or_link;
                    if !applied && !selector.dynamic && unapplied_effect {
                        self.warn(SvgWarning::StyleRuleIgnored);
                    }
                }
            }
        }
    }

    /// Style sheets whose `media` is on a size, or holds a condition the media reader cannot
    /// evaluate: the SVG library applies them whatever it is, and whether print output
    /// matches cannot be told here. Those print excludes were left
    /// out before the SVG library reads the XML (`refs.rs`, `scan_pass1`).
    fn style_media(&mut self, xml: &'a roxmltree::Document<'input>) {
        for node in xml.descendants() {
            self.step();
            if !refs::is_style_sheet(node) {
                continue;
            }
            let Some(media) = node.attribute("media") else {
                continue;
            };
            if print_media_of(media) != PrintMedia::CannotTell {
                continue;
            }
            let uncertain_inline =
                !self.inline || print_media_inline_of(media) == PrintMedia::CannotTell;
            let text: String = node
                .children()
                .filter(Node::is_text)
                .filter_map(|c| c.text())
                .collect();
            let applies = top_level_rules(&text).iter().any(|rule| {
                let effect = if uncertain_inline {
                    rule.has_effect
                } else {
                    rule.has_effect_outside(&is_carried)
                };
                effect && rule.selectors.iter().any(|selector| !selector.dynamic)
            });
            if applies {
                self.warn(SvgWarning::StyleRuleIgnored);
            }
        }
    }

    /// Finds what each `id` names.
    fn index(&mut self, xml: &'a roxmltree::Document<'input>) {
        for node in xml.descendants().filter(Node::is_element) {
            self.step();
            if let Some(id) = node.attribute("id") {
                self.id_map.entry(id).or_insert(node);
            }
        }
        self.index_links(xml.root_element());
    }

    /// The elements the SVG library reads, by `id`, as it reads them: from `node` down, past
    /// elements it does not know and the content of text it does not read.
    fn index_links(&mut self, root: Node<'a, 'input>) {
        let mut stack = vec![(root, false)];
        while let Some((node, in_text)) = stack.pop() {
            self.step();
            if !node.is_element() || !in_svg(node) {
                continue;
            }
            let tag = node.tag_name().name();
            if !KNOWN.contains(&tag) || tag == "style" {
                continue;
            }
            if in_text && !matches!(tag, "tspan" | "tref" | "textPath" | "a") {
                continue;
            }
            if let Some(id) = refs::usvg_attr(node, "id").map(|a| a.value())
                && !id.is_empty()
            {
                self.links.insert(id, node);
            }
            // A `<tref>`'s content is the text it names, not its own.
            if tag == "tref" {
                continue;
            }
            let in_text = in_text || tag == "text";
            let children: Vec<_> = node.children().filter(Node::is_element).collect();
            stack.extend(children.into_iter().rev().map(|child| (child, in_text)));
        }
    }

    /// The values `node` has of its own, as the SVG library sets them: presentation
    /// attributes, then the rules of the style sheets that match it in order of specificity,
    /// then its `style` attribute, each replacing what came before unless that is
    /// `!important` (`svgtree/parse.rs`, `parse_svg_element`).
    fn own(&mut self, node: Node<'a, 'input>) -> Option<&Option<Rc<Values>>> {
        if !self.values.contains_key(&node.id()) {
            let values = self.cascade(node).map(Rc::new);
            self.values.insert(node.id(), values);
        }
        self.values.get(&node.id())
    }

    fn cascade(&mut self, node: Node<'a, 'input>) -> Option<Values> {
        let declare = |values: &mut Values, name: &str, value: &str, important: bool| {
            if name == "marker" {
                for marker in ["marker-start", "marker-mid", "marker-end"] {
                    set(&mut values.read, marker, value, important, true);
                }
            } else if from_css(name) {
                set(&mut values.read, name, value, important, true);
            } else {
                set(&mut values.css_geometry, name, value, important, true);
            }
        };
        let mut values = Values::default();
        for attr in node.attributes() {
            if refs::is_usvg_attr_ns(attr.namespace()) {
                set(&mut values.read, attr.name(), attr.value(), false, false);
            }
        }
        for rule in &self.sheet.rules {
            self.steps = self.steps.saturating_add(1);
            if self.steps.is_multiple_of(4096) {
                rustyprint_dom::budget::check_deadline();
            }
            match refs::selector_matches(node, &rule.selector) {
                MatchResult::Matched => {
                    for declaration in &rule.declarations {
                        declare(
                            &mut values,
                            declaration.name,
                            declaration.value,
                            declaration.important,
                        );
                    }
                }
                MatchResult::NotMatched => {}
                MatchResult::Exhausted => return None,
            }
        }
        if let Some(style) = node.attribute_node("style") {
            for declaration in simplecss::DeclarationTokenizer::from(style.value()) {
                declare(
                    &mut values,
                    declaration.name,
                    declaration.value,
                    declaration.important,
                );
            }
        }
        Some(values)
    }

    /// Whether `node`'s own values are its presentation attributes alone: there is no style
    /// sheet and it has no `style` attribute. They are then read from it as they are needed,
    /// and not kept.
    fn plain(&self, node: Node<'a, 'input>) -> bool {
        self.sheet.rules.is_empty() && node.attribute("style").is_none()
    }

    /// `node`'s own values. `Err` where they are not known.
    fn own_values(&mut self, node: Node<'a, 'input>) -> Result<Rc<Values>, ()> {
        match self.own(node) {
            Some(Some(values)) => Ok(values.clone()),
            Some(None) | None => Err(()),
        }
    }

    /// `node`'s own value of `property`. `Err` where it is not known.
    fn value(&mut self, node: Node<'a, 'input>, property: &str) -> Result<Option<String>, ()> {
        if self.plain(node) {
            return Ok(attribute(node, property).map(str::to_owned));
        }
        match self.own(node) {
            Some(Some(values)) => Ok(values
                .read
                .iter()
                .find(|(name, _, _)| *name == property)
                .map(|(_, value, _)| value.clone())),
            Some(None) | None => Err(()),
        }
    }

    /// The value of `property` that `node` has or inherits from the nearest element that sets
    /// it, as the SVG library finds an inherited value: an explicit `inherit` takes the value
    /// of the nearest ancestor that sets one (`svgtree/parse.rs`, `resolve_inherit`). `Err`
    /// where it is not known.
    ///
    /// What each element on the way inherits is kept, so that each element is looked at once
    /// for each property however deep the SVG is.
    fn inherited(
        &mut self,
        node: Node<'a, 'input>,
        property: &'static str,
    ) -> Result<Option<String>, ()> {
        let mut passed = Vec::new();
        let mut found = Ok(None);
        for element in node.ancestors().filter(Node::is_element) {
            self.step();
            if let Some(known) = self.inherited.get(&(element.id(), property)) {
                found = known.clone();
                break;
            }
            match self.value(element, property) {
                Ok(Some(value)) if value.trim() != "inherit" => {
                    found = Ok(Some(value));
                    passed.push(element.id());
                    break;
                }
                Ok(Some(_) | None) => passed.push(element.id()),
                Err(()) => {
                    found = Err(());
                    passed.push(element.id());
                    break;
                }
            }
        }
        for id in passed {
            self.inherited.insert((id, property), found.clone());
        }
        found
    }

    /// Walks the SVG, warning of what is left out of what is drawn: the document's own
    /// content, then each definition that what is drawn refers to, in the context it is drawn
    /// in, until no new one is reached.
    ///
    /// Each definition is walked once for each distinct context it inherits where it is
    /// drawn. A `<use>` reaches its target once for each context the SVG library draws it in,
    /// which the `<use>` expansion limit already bounds, as it bounds the library's own
    /// expansion; any other definition is walked in the context of where it is written, once.
    fn walk(&mut self, xml: &'a roxmltree::Document<'input>) {
        let mut animations: Vec<Node<'a, 'input>> = Vec::new();
        let root = xml.root_element();
        self.walk_from(root, Rc::new(Context::default()), true, &mut animations);
        while let Some((node, context)) = self.pending.pop() {
            self.walk_from(node, context, false, &mut animations);
        }
        self.hidden_unless_animated(&animations);
    }

    /// Walks from `start`, which inherits `context`. The document's own walk (`document`)
    /// finds what warns wherever it appears and passes over definitions; a walk of a
    /// definition, from where something drawn refers to it, checks only what it draws.
    fn walk_from(
        &mut self,
        start: Node<'a, 'input>,
        context: Rc<Context>,
        document: bool,
        animations: &mut Vec<Node<'a, 'input>>,
    ) {
        // Each element with what it inherits, whether it is drawn where it is, and whether it
        // is inside text.
        let mut stack = vec![(start, context, true, false)];
        while let Some((node, inherited, live, in_text)) = stack.pop() {
            self.step();
            if !node.is_element() || !in_svg(node) {
                continue;
            }
            let tag = node.tag_name().name();
            // What a definition draws is drawn only where it is referred to.
            let definition = node == start && !document;
            let live = live && (definition || !TEMPLATES.contains(&tag));
            if !live && !document {
                continue;
            }
            if !document
                && !definition
                && !self.walked.insert((node.id(), inherited.clone(), in_text))
            {
                continue;
            }
            let context = if live {
                self.context(node, &inherited)
            } else {
                inherited
            };
            if NOT_DRAWN.contains(&tag) {
                continue;
            }
            if ANIMATION.contains(&tag) {
                if document {
                    self.warn(SvgWarning::AnimationIgnored);
                    animations.push(node);
                }
                continue;
            }
            if SVG_FONTS.contains(&tag) {
                if document {
                    self.warn(SvgWarning::SvgFontIgnored);
                }
                continue;
            }
            if !KNOWN.contains(&tag) {
                if live && context.visible && self.drawn(node) {
                    self.warn(SvgWarning::UnknownElement);
                }
                continue;
            }
            if document && let Some(style) = node.attribute_node("style") {
                let found = features(style.value(), CssText::Declarations);
                if found.properties.iter().any(|p| is_animation(p)) {
                    self.warn(SvgWarning::AnimationIgnored);
                }
            }
            // Other SVG elements in text are not drawn, by SVG's rules.
            if in_text && !matches!(tag, "tspan" | "tref" | "textPath" | "a") {
                continue;
            }
            // A definition is drawn where it is referred to, whatever its own `display`.
            let shown = live && ((definition && TEMPLATES.contains(&tag)) || self.drawn(node));
            // What is not visible is not drawn, so nothing of it is lost; a group may still
            // hold what is.
            if shown && context.visible {
                self.check(node, tag, &context);
            }
            // A `<tref>` draws the text it names, not its own content.
            if tag == "tref" || (!shown && !document) {
                continue;
            }
            let children: Vec<Node<'a, 'input>> =
                node.children().filter(Node::is_element).collect();
            let chosen = (tag == "switch")
                .then(|| switch_branch(&children))
                .flatten();
            let in_text = in_text || tag == "text";
            for child in children.into_iter().rev() {
                let child_live = match tag {
                    // What is inside `<defs>` is drawn only where it is referred to.
                    "defs" => false,
                    "switch" => shown && chosen.is_some_and(|branch| branch == child),
                    _ => shown,
                };
                stack.push((child, context.clone(), child_live, in_text));
            }
        }
    }

    /// What `node` inherits for its descendants, given what it inherits itself: its own
    /// values over `inherited`, an explicit `inherit` keeping what is inherited.
    fn context(&mut self, node: Node<'a, 'input>, inherited: &Rc<Context>) -> Rc<Context> {
        const INHERITED: [&str; 6] = [
            "fill",
            "stroke",
            "marker-start",
            "marker-mid",
            "marker-end",
            "visibility",
        ];
        if self.plain(node) && INHERITED.iter().all(|p| attribute(node, p).is_none()) {
            return inherited.clone();
        }
        let Ok(values) = self.own_values(node) else {
            return Rc::new(Context::unknown());
        };
        if values.read.is_empty() {
            return inherited.clone();
        }
        let own = |property: &str| {
            values
                .read
                .iter()
                .find(|(name, _, _)| *name == property)
                .map(|(_, value, _)| value.trim())
                .filter(|value| *value != "inherit")
        };
        let pick = |property: &str, parent: &Known| match own(property) {
            Some(value) => Ok(Some(Rc::from(value))),
            None => parent.clone(),
        };
        let visible = match own("visibility") {
            Some("hidden" | "collapse") => false,
            Some("visible") => true,
            Some(_) | None => inherited.visible,
        };
        let context = Context {
            fill: pick("fill", &inherited.fill),
            stroke: pick("stroke", &inherited.stroke),
            marker_start: pick("marker-start", &inherited.marker_start),
            marker_mid: pick("marker-mid", &inherited.marker_mid),
            marker_end: pick("marker-end", &inherited.marker_end),
            visible,
        };
        if context == **inherited {
            inherited.clone()
        } else {
            Rc::new(context)
        }
    }

    /// What `node` inherits where it is written, from its ancestors in the XML.
    fn context_in_place(&mut self, node: Node<'a, 'input>) -> Rc<Context> {
        let Some(parent) = node.parent_element() else {
            return Rc::new(Context::default());
        };
        let mut known = |property: &'static str| -> Known {
            self.inherited(parent, property).map(|v| v.map(Rc::from))
        };
        let fill = known("fill");
        let stroke = known("stroke");
        let marker_start = known("marker-start");
        let marker_mid = known("marker-mid");
        let marker_end = known("marker-end");
        let visible = match self.inherited(parent, "visibility") {
            Ok(Some(value)) => !matches!(value.trim(), "hidden" | "collapse"),
            Ok(None) => true,
            Err(()) => false,
        };
        Rc::new(Context {
            fill,
            stroke,
            marker_start,
            marker_mid,
            marker_end,
            visible,
        })
    }

    /// Notes that what is drawn refers to the definition `node`, drawn where it is written:
    /// once, however often it is referred to.
    fn reach(&mut self, node: Node<'a, 'input>) {
        if self.in_place.insert(node.id()) {
            let context = self.context_in_place(node);
            self.reach_in(node, context);
        }
    }

    /// Notes that `node` is drawn inheriting `context`, as a `<use>` draws what it names.
    fn reach_in(&mut self, node: Node<'a, 'input>, context: Rc<Context>) {
        if self.reached.insert((node.id(), context.clone())) {
            self.pending.push((node, context));
        }
    }

    /// Whether `node` and what it holds are drawn as far as its own values say: not with
    /// `display: none`, nor with a zero `opacity`, which draws nothing (`draw.rs`). Not where
    /// its values are not known.
    fn drawn(&mut self, node: Node<'a, 'input>) -> bool {
        let shown = self
            .value(node, "display")
            .is_ok_and(|display| display.as_deref().map(str::trim) != Some("none"));
        let opaque = self
            .value(node, "opacity")
            .is_ok_and(|opacity| !opacity.as_deref().is_some_and(transparent));
        shown && opaque
    }

    /// Warns where an animation is all that would show an element hidden as the file stands.
    fn hidden_unless_animated(&mut self, animations: &[Node<'a, 'input>]) {
        for animation in animations {
            if !matches!(
                animation.tag_name().name(),
                "animate" | "set" | "animateColor"
            ) {
                continue;
            }
            let target = match refs::usvg_attr(*animation, "href") {
                Some(href) => {
                    refs::href_id(href.value()).and_then(|id| self.id_map.get(id).copied())
                }
                None => animation.parent_element(),
            };
            let (Some(target), Some(property)) = (target, animation.attribute("attributeName"))
            else {
                continue;
            };
            let property = property.trim();
            if !matches!(property, "display" | "visibility" | "opacity") {
                continue;
            }
            // `visibility` is inherited; `display` and `opacity` are the element's own.
            let value = match property {
                "visibility" => self.inherited(target, "visibility"),
                _ => self.value(target, property),
            };
            let Ok(Some(value)) = value else {
                continue;
            };
            let value = value.trim();
            let hidden = match property {
                "display" => value == "none",
                "visibility" => matches!(value, "hidden" | "collapse"),
                _ => transparent(value),
            };
            if hidden {
                self.warn(SvgWarning::HiddenUnlessAnimated);
            }
        }
    }

    /// Checks the references and values of `node`, a `tag` element that is drawn, which
    /// inherits, with its own values, `context`. What it refers to is drawn, and is checked in
    /// turn.
    fn check(&mut self, node: Node<'a, 'input>, tag: &str, context: &Rc<Context>) {
        if SHAPES.contains(&tag) || TEXT_CONTENT.contains(&tag) {
            for value in [&context.fill, &context.stroke]
                .into_iter()
                .flatten()
                .flatten()
            {
                self.check_paint(value);
            }
        }
        if matches!(tag, "path" | "line" | "polyline" | "polygon") {
            let markers = [
                &context.marker_start,
                &context.marker_mid,
                &context.marker_end,
            ];
            for value in markers.into_iter().flatten().flatten() {
                self.check_link(value, &["marker"], None);
            }
        }
        if GRAPHICS.contains(&tag) {
            if let Ok(Some(value)) = self.value(node, "clip-path") {
                self.check_link(&value, &["clipPath"], Some(SvgValueKind::ClipPath));
            }
            if let Ok(Some(value)) = self.value(node, "mask") {
                self.check_link(&value, &["mask"], None);
            }
            if let Ok(Some(value)) = self.value(node, "filter")
                && !node
                    .ancestors()
                    .skip(1)
                    .any(|a| a.is_element() && in_svg(a) && a.tag_name().name() == "clipPath")
            {
                self.check_filter(&value);
            }
        }
        for property in geometry(tag) {
            let attribute = self.value(node, property);
            if let Ok(Some(value)) = &attribute
                && svgtypes::Length::from_str(value).is_err()
                && css_reads(SvgValueKind::Length, value)
            {
                self.warn(SvgWarning::UnreadableValue);
            }
            // Geometry given in CSS, which the SVG library does not read: a loss where a
            // browser reads it and it differs from the attribute the library draws with.
            let css = match (!self.plain(node)).then(|| self.own(node)).flatten() {
                Some(Some(values)) => values
                    .css_geometry
                    .iter()
                    .find(|(name, _, _)| name == property)
                    .map(|(_, value, _)| value.clone()),
                Some(None) | None => None,
            };
            if let (Some(css), Ok(attribute)) = (css, attribute) {
                let same = attribute.is_some_and(|attribute| same_length(&attribute, &css));
                if !same && css_reads(SvgValueKind::Length, &css) {
                    self.warn(SvgWarning::UnreadableValue);
                }
            }
        }
        for property in ["stop-color", "flood-color", "lighting-color"] {
            if let Ok(Some(value)) = self.value(node, property)
                && svgtypes::Paint::from_str(&value).is_err()
                && css_reads(SvgValueKind::Color, &value)
            {
                self.warn(SvgWarning::UnreadableValue);
            }
        }
        for attr_name in ["transform", "gradientTransform", "patternTransform"] {
            if let Some(raw) = refs::usvg_attr(node, attr_name).map(|a| a.value()) {
                self.check_transform(raw);
            }
        }
        if matches!(tag, "image" | "feImage")
            && refs::usvg_attr(node, "href").is_some_and(|href| undecodable(href.value()))
        {
            self.warn(SvgWarning::DataUriNotDecoded);
        }
        if tag.starts_with("fe") {
            for input in ["in", "in2"] {
                if refs::usvg_attr(node, input)
                    .is_some_and(|value| INPUTS_NOT_DRAWN.contains(&value.value()))
                {
                    self.warn(SvgWarning::FilterInputNotDrawn);
                }
            }
        }
        if tag == "filter" {
            self.check_filter_element(node);
        }
        self.check_href(node, tag, context);
    }

    /// Checks a reached `<filter>` element for renderer failures that `usvg` drops or
    /// substitutes silently: no primitive children (across its `href` template chain), a zero or
    /// negative region (`width`/`height <= 0`), a primitive with a zero or negative subregion,
    /// or an `in`/`in2`/`<feMergeNode in>` naming a `result` not defined by an earlier primitive.
    fn check_filter_element(&mut self, node: Node<'a, 'input>) {
        const BUILTIN_INPUTS: &[&str] = &[
            "SourceGraphic",
            "SourceAlpha",
            "BackgroundImage",
            "BackgroundAlpha",
            "FillPaint",
            "StrokePaint",
        ];
        const FILTER_PRIMITIVES: &[&str] = &[
            "feBlend",
            "feColorMatrix",
            "feComponentTransfer",
            "feComposite",
            "feConvolveMatrix",
            "feDiffuseLighting",
            "feDisplacementMap",
            "feDropShadow",
            "feFlood",
            "feGaussianBlur",
            "feImage",
            "feMerge",
            "feMorphology",
            "feOffset",
            "feSpecularLighting",
            "feTile",
            "feTurbulence",
        ];
        let is_non_positive = |el: Node<'_, '_>, attr: &str| {
            refs::usvg_attr(el, attr)
                .and_then(|a| svgtypes::Length::from_str(a.value().trim()).ok())
                .is_some_and(|len| !len.number.is_finite() || len.number <= 0.0)
        };
        if is_non_positive(node, "width") || is_non_positive(node, "height") {
            self.warn(SvgWarning::FilterNotDrawn {
                reason: "has an empty region",
            });
        }
        // Follow `href` template chain to locate the `<filter>` holding primitive children
        // (matching `usvg/src/parser/filter.rs:267-285`).
        let mut holder = node;
        let mut seen = HashSet::new();
        seen.insert(holder.id());
        while !holder.children().any(|c| {
            c.is_element() && in_svg(c) && FILTER_PRIMITIVES.contains(&c.tag_name().name())
        }) {
            let next = refs::usvg_attr(holder, "href")
                .and_then(|a| refs::href_id(a.value()))
                .and_then(|id| self.links.get(id).copied())
                .filter(|link| link.tag_name().name() == "filter");
            match next {
                Some(target) if seen.insert(target.id()) && seen.len() <= 16 => holder = target,
                Some(_) | None => break,
            }
        }
        let mut defined_results: HashSet<&str> = HashSet::new();
        let mut primitive_count = 0usize;
        for child in holder.children().filter(Node::is_element) {
            if !in_svg(child) {
                continue;
            }
            let name = child.tag_name().name();
            if !FILTER_PRIMITIVES.contains(&name) {
                continue;
            }
            primitive_count += 1;
            if is_non_positive(child, "width") || is_non_positive(child, "height") {
                self.warn(SvgWarning::FilterNotDrawn {
                    reason: "has a primitive with an empty subregion",
                });
            }
            for input_attr in ["in", "in2"] {
                if let Some(val) = refs::usvg_attr(child, input_attr).map(|a| a.value())
                    && !BUILTIN_INPUTS.contains(&val)
                    && !defined_results.contains(val)
                {
                    self.warn(SvgWarning::BrokenReference);
                }
            }
            if name == "feMerge" {
                for merge_node in child.children().filter(Node::is_element) {
                    if in_svg(merge_node)
                        && merge_node.tag_name().name() == "feMergeNode"
                        && let Some(val) = refs::usvg_attr(merge_node, "in").map(|a| a.value())
                        && !BUILTIN_INPUTS.contains(&val)
                        && !defined_results.contains(val)
                    {
                        self.warn(SvgWarning::BrokenReference);
                    }
                }
            }
            if let Some(res) = refs::usvg_attr(child, "result").map(|a| a.value()) {
                defined_results.insert(res);
            }
        }
        if primitive_count == 0 {
            self.warn(SvgWarning::FilterNotDrawn {
                reason: "has no primitives",
            });
        }
    }

    /// Checks a `transform`, `gradientTransform` or `patternTransform` attribute using
    /// `svgtypes::TransformListParser` (the parser `usvg` uses): syntax errors or non-finite
    /// tokens warn [`SvgWarning::UnreadableValue`], and matrices whose entries overflow the
    /// drawable coordinate range warn [`SvgWarning::CoordinateLeftOut`]. Singular transforms
    /// such as `scale(0)` and negative scales (reflections) are valid SVG and emit no warning.
    fn check_transform(&mut self, raw: &str) {
        let mut matrix = [1.0_f64, 0.0, 0.0, 1.0, 0.0, 0.0];
        for token in svgtypes::TransformListParser::from(raw) {
            let Ok(token) = token else {
                self.warn(SvgWarning::UnreadableValue);
                return;
            };
            let op = match token {
                svgtypes::TransformListToken::Matrix { a, b, c, d, e, f } => [a, b, c, d, e, f],
                svgtypes::TransformListToken::Translate { tx, ty } => [1.0, 0.0, 0.0, 1.0, tx, ty],
                svgtypes::TransformListToken::Scale { sx, sy } => [sx, 0.0, 0.0, sy, 0.0, 0.0],
                svgtypes::TransformListToken::Rotate { angle } => {
                    let rad = angle.to_radians();
                    let (s, c) = rad.sin_cos();
                    [c, s, -s, c, 0.0, 0.0]
                }
                svgtypes::TransformListToken::SkewX { angle } => {
                    [1.0, 0.0, angle.to_radians().tan(), 1.0, 0.0, 0.0]
                }
                svgtypes::TransformListToken::SkewY { angle } => {
                    [1.0, angle.to_radians().tan(), 0.0, 1.0, 0.0, 0.0]
                }
            };
            let [a1, b1, c1, d1, e1, f1] = matrix;
            let [a2, b2, c2, d2, e2, f2] = op;
            matrix = [
                a1 * a2 + c1 * b2,
                b1 * a2 + d1 * b2,
                a1 * c2 + c1 * d2,
                b1 * c2 + d1 * d2,
                a1 * e2 + c1 * f2 + e1,
                b1 * e2 + d1 * f2 + f1,
            ];
            if matrix.iter().any(|&v| {
                let f = v as f32;
                !v.is_finite() || !f.is_finite() || f.abs() > crate::display::MAX_COORDINATE
            }) {
                self.warn(SvgWarning::CoordinateLeftOut);
                return;
            }
        }
    }

    /// A `fill` or `stroke`: a `url()` must name a paint server, unless it gives a fallback,
    /// and a value the SVG library cannot read is one CSS cannot read either.
    fn check_paint(&mut self, value: &str) {
        match svgtypes::Paint::from_str(value) {
            Ok(svgtypes::Paint::FuncIRI(id, fallback)) => {
                let server = self.links.get(id).copied().filter(|link| {
                    matches!(
                        link.tag_name().name(),
                        "linearGradient" | "radialGradient" | "pattern"
                    )
                });
                match server {
                    Some(server) => self.reach(server),
                    None if fallback.is_none() => self.warn(SvgWarning::BrokenReference),
                    None => {}
                }
            }
            Ok(
                svgtypes::Paint::None
                | svgtypes::Paint::Inherit
                | svgtypes::Paint::CurrentColor
                | svgtypes::Paint::Color(_)
                | svgtypes::Paint::ContextFill
                | svgtypes::Paint::ContextStroke,
            ) => {}
            Err(_) => self.unreadable(value, SvgValueKind::Paint),
        }
    }

    /// A clip path, mask or marker: a `url()` that names an element of one of `tags`. Any
    /// other value that CSS reads as `css` is not read.
    fn check_link(&mut self, value: &str, tags: &[&str], css: Option<SvgValueKind>) {
        if value.trim() == "none" {
            return;
        }
        match refs::func_iri_id(value) {
            Some(id) => {
                let found = self
                    .links
                    .get(id)
                    .copied()
                    .filter(|link| tags.contains(&link.tag_name().name()));
                match found {
                    Some(found) => self.reach(found),
                    None => self.warn(SvgWarning::BrokenReference),
                }
            }
            None if !scan_value(value).is_empty() => self.warn(SvgWarning::BrokenReference),
            None => {
                if let Some(kind) = css {
                    self.unreadable(value, kind);
                }
            }
        }
    }

    /// A `filter` list: the SVG library drops all of it at the first value it cannot read
    /// (`filter.rs`, `convert`), and each `url()` must name a `<filter>`.
    fn check_filter(&mut self, value: &str) {
        if value.trim() == "none" {
            return;
        }
        for filter in svgtypes::FilterValueListParser::from(value) {
            match filter {
                Ok(svgtypes::FilterValue::Url(id)) => {
                    let found = self
                        .links
                        .get(id)
                        .copied()
                        .filter(|link| link.tag_name().name() == "filter");
                    match found {
                        Some(found) => self.reach(found),
                        None => self.warn(SvgWarning::BrokenReference),
                    }
                }
                Ok(
                    svgtypes::FilterValue::Blur(_)
                    | svgtypes::FilterValue::DropShadow { .. }
                    | svgtypes::FilterValue::Brightness(_)
                    | svgtypes::FilterValue::Contrast(_)
                    | svgtypes::FilterValue::Grayscale(_)
                    | svgtypes::FilterValue::HueRotate(_)
                    | svgtypes::FilterValue::Invert(_)
                    | svgtypes::FilterValue::Opacity(_)
                    | svgtypes::FilterValue::Saturate(_)
                    | svgtypes::FilterValue::Sepia(_),
                ) => {}
                Err(_) => {
                    if scan_value(value).is_empty() {
                        self.warn(SvgWarning::UnreadableValue);
                    } else {
                        self.warn(SvgWarning::BrokenReference);
                    }
                    return;
                }
            }
        }
    }

    /// A value the SVG library could not read: a reference if it holds a `url()`, and
    /// otherwise a loss only where CSS reads it as `kind`.
    fn unreadable(&mut self, value: &str, kind: SvgValueKind) {
        if !scan_value(value).is_empty() {
            self.warn(SvgWarning::BrokenReference);
        } else if css_reads(kind, value) {
            self.warn(SvgWarning::UnreadableValue);
        }
    }

    /// The `href` of `<use>`, `<textPath>`, `<tref>`, `<feImage>` and the templates of
    /// gradients, patterns and filters must name an element of the SVG, written so that the
    /// SVG library reads it. One to a file or URL is warned of before conversion. What a
    /// `<use>` names is drawn in the `<use>`'s `context`; what an `<feImage>` names, and a
    /// template, where it is written.
    fn check_href(&mut self, node: Node<'a, 'input>, tag: &str, context: &Rc<Context>) {
        if tag == "textPath" {
            self.check_text_path_offset(node);
        }
        let wanted: Option<&[&str]> = match tag {
            "use" | "tref" | "feImage" => Some(&[]),
            "textPath" if refs::usvg_attr(node, "path").is_none() => Some(SHAPES),
            "linearGradient" | "radialGradient" => Some(&["linearGradient", "radialGradient"]),
            "pattern" => Some(&["pattern"]),
            "filter" => Some(&["filter"]),
            _ => None,
        };
        let Some(wanted) = wanted else {
            return;
        };
        let link = match tag {
            // `resolve_tref_text`: the XLink `href` first.
            "tref" => node
                .attributes()
                .find(|a| a.name() == "href" && a.namespace() == Some(XLINK_NS))
                .or_else(|| refs::usvg_attr(node, "href")),
            _ => refs::usvg_attr(node, "href"),
        };
        let Some(link) = link else {
            // An `href` in a namespace the SVG library does not read it from, as `svg:href`,
            // where nothing else gives the element its content.
            let unread = node.attributes().any(|a| a.name() == "href");
            if unread && matches!(tag, "use" | "tref" | "textPath" | "feImage") {
                self.warn(SvgWarning::BrokenReference);
            }
            return;
        };
        let written = link.value().trim();
        if !written.starts_with('#') {
            // A `data:` URI or an external reference, checked elsewhere.
            return;
        }
        let target = refs::href_id(link.value()).and_then(|id| match tag {
            "use" | "tref" => self.id_map.get(id).copied(),
            _ => self.links.get(id).copied(),
        });
        let found =
            target.filter(|target| wanted.is_empty() || wanted.contains(&target.tag_name().name()));
        match (found, tag) {
            (None, _) => self.warn(SvgWarning::BrokenReference),
            // A `<use>` of a definition other than a `<symbol>` draws nothing
            // (`use_node.rs`, `convert`, which converts only what is drawn).
            (Some(target), "use") => {
                let name = target.tag_name().name();
                if name == "symbol" || !TEMPLATES.contains(&name) {
                    self.reach_in(target, context.clone());
                }
            }
            // A `<textPath>` takes only the shape's geometry, and a `<tref>` only its text.
            (Some(_), "textPath" | "tref") => {}
            (Some(target), _) => self.reach(target),
        }
    }

    /// Warns when a drawn `<textPath>` has a negative `startOffset` on a closed path (which
    /// SVG 2 wraps around the closed path, whereas the SVG library omits glyphs at negative
    /// offsets).
    fn check_text_path_offset(&mut self, node: Node<'a, 'input>) {
        let Some(offset_attr) = refs::usvg_attr(node, "startOffset") else {
            return;
        };
        let Ok(length) = svgtypes::Length::from_str(offset_attr.value().trim()) else {
            return;
        };
        if length.number.is_nan() || length.number >= 0.0 {
            return;
        }
        let has_content = node.descendants().any(|d| {
            (d.is_text() && d.text().is_some_and(|t| !t.trim().is_empty()))
                || (d.is_element() && in_svg(d) && d.tag_name().name() == "tref")
        });
        if !has_content {
            return;
        }
        let closed = if let Some(path_data) = refs::usvg_attr(node, "path") {
            path_data_is_closed(path_data.value())
        } else if let Some(target) = refs::usvg_attr(node, "href")
            .and_then(|link| refs::href_id(link.value()))
            .and_then(|id| self.links.get(id).copied())
        {
            match target.tag_name().name() {
                "circle" | "ellipse" | "rect" | "polygon" => true,
                "path" => {
                    refs::usvg_attr(target, "d").is_some_and(|d| path_data_is_closed(d.value()))
                }
                _ => false,
            }
        } else {
            false
        };
        if closed {
            self.warn(SvgWarning::TextPathNegativeOffset);
        }
    }
}

fn path_data_is_closed(data: &str) -> bool {
    svgtypes::PathParser::from(data)
        .any(|seg| matches!(seg, Ok(svgtypes::PathSegment::ClosePath { .. })))
}

const XLINK_NS: &str = "http://www.w3.org/1999/xlink";

/// Whether `node` is in the SVG namespace, or none, where the SVG library reads elements.
fn in_svg(node: Node) -> bool {
    matches!(node.tag_name().namespace(), None | Some(refs::SVG_NS))
}

/// The feature strings the SVG library supports in `requiredFeatures` (`switch.rs`,
/// `FEATURES`).
const FEATURES: &[&str] = &[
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

/// The languages `systemLanguage` is tested against: the SVG library's default
/// (`Options::languages`), which the engine does not change.
const LANGUAGES: &[&str] = &["en"];

/// The child of a `<switch>` the SVG library draws: the first element it reads whose tests
/// pass (`switch.rs`, `convert`).
fn switch_branch<'a, 'input>(children: &[Node<'a, 'input>]) -> Option<Node<'a, 'input>> {
    children
        .iter()
        .copied()
        .filter(|node| in_svg(*node) && KNOWN.contains(&node.tag_name().name()))
        .find(|node| condition_passed(*node))
}

/// Whether the tests of `node` pass as the SVG library takes them (`switch.rs`,
/// `is_condition_passed` and `is_valid_sys_lang`): no `requiredExtensions`, every feature of
/// `requiredFeatures` supported, and a language of `systemLanguage` that is, or begins up to
/// a `-` with, one of [`LANGUAGES`].
fn condition_passed(node: Node) -> bool {
    if refs::usvg_attr(node, "requiredExtensions").is_some() {
        return false;
    }
    if let Some(features) = refs::usvg_attr(node, "requiredFeatures")
        && features
            .value()
            .split(' ')
            .any(|feature| !FEATURES.contains(&feature))
    {
        return false;
    }
    match refs::usvg_attr(node, "systemLanguage") {
        Some(languages) => languages.value().split(',').any(|language| {
            let language = language.trim();
            LANGUAGES.contains(&language)
                || language
                    .split_once('-')
                    .is_some_and(|(prefix, _)| LANGUAGES.contains(&prefix))
        }),
        None => true,
    }
}

/// The resolution the SVG library converts absolute units at: its default `Options::dpi`,
/// which the engine does not change, and CSS's.
const DPI: f32 = 96.0;

/// Whether two lengths are the same as SVG reads them: a number in user units is one in
/// pixels, and an absolute unit is converted to pixels as the SVG library converts it
/// (`units.rs`, `convert_length`), in its precision. Relative units are the same only as
/// written.
fn same_length(a: &str, b: &str) -> bool {
    let px = |length: svgtypes::Length| -> Result<f32, svgtypes::Length> {
        let n = length.number as f32;
        match length.unit {
            svgtypes::LengthUnit::None | svgtypes::LengthUnit::Px => Ok(n),
            svgtypes::LengthUnit::In => Ok(n * DPI),
            svgtypes::LengthUnit::Cm => Ok(n * DPI / 2.54),
            svgtypes::LengthUnit::Mm => Ok(n * DPI / 25.4),
            svgtypes::LengthUnit::Pt => Ok(n * DPI / 72.0),
            svgtypes::LengthUnit::Pc => Ok(n * DPI / 6.0),
            svgtypes::LengthUnit::Em | svgtypes::LengthUnit::Ex | svgtypes::LengthUnit::Percent => {
                Err(length)
            }
        }
    };
    match (svgtypes::Length::from_str(a), svgtypes::Length::from_str(b)) {
        (Ok(a), Ok(b)) => match (px(a), px(b)) {
            // The same length written in two units may differ in the last bits of the
            // library's single precision; no drawing shows that.
            (Ok(a), Ok(b)) => (a - b).abs() <= f32::EPSILON * 16.0 * a.abs().max(b.abs()).max(1.0),
            (Err(a), Err(b)) => a == b,
            (Ok(_), Err(_)) | (Err(_), Ok(_)) => false,
        },
        (Ok(_), Err(_)) | (Err(_), Ok(_)) | (Err(_), Err(_)) => false,
    }
}

/// Whether an `opacity` is zero as the SVG library reads it (`svgtree/mod.rs`, `Opacity`): a
/// number, or a percentage of one, clamped to 0..1. One it cannot read is the default, 1.
fn transparent(opacity: &str) -> bool {
    match svgtypes::Length::from_str(opacity) {
        Ok(length) => match length.unit {
            svgtypes::LengthUnit::None | svgtypes::LengthUnit::Percent => length.number <= 0.0,
            svgtypes::LengthUnit::Px
            | svgtypes::LengthUnit::Em
            | svgtypes::LengthUnit::Ex
            | svgtypes::LengthUnit::In
            | svgtypes::LengthUnit::Cm
            | svgtypes::LengthUnit::Mm
            | svgtypes::LengthUnit::Pt
            | svgtypes::LengthUnit::Pc => false,
        },
        Err(_) => false,
    }
}

/// Whether `href` is a base64 `data:` URI that cannot be decoded, which the SVG library leaves
/// out without a word (`image.rs`, `get_href_data`): read as the engine reads its own `data:`
/// URLs, up to a `#`, after which the library reads none of it. A `data:` URI not in base64
/// is always decoded, by either.
fn undecodable(href: &str) -> bool {
    let href = href.trim();
    let Some(data) = href
        .get(..5)
        .filter(|scheme| scheme.eq_ignore_ascii_case("data:"))
        .and_then(|_| href.get(5..))
    else {
        return false;
    };
    let data = data.split('#').next().unwrap_or(data);
    let Some((header, _)) = data.split_once(',') else {
        return false;
    };
    let base64 = header
        .rsplit(';')
        .next()
        .is_some_and(|last| last.trim().eq_ignore_ascii_case("base64"));
    base64 && crate::data_url::data_url(data).is_none()
}

fn is_keyframes(rule: &str) -> bool {
    matches!(rule, "keyframes" | "-webkit-keyframes" | "-moz-keyframes")
}

fn is_animation(property: &str) -> bool {
    property.starts_with("animation") || property.starts_with("transition")
}
