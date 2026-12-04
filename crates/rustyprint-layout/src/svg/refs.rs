//! Reference, script, event-handler, `<foreignObject>`, cycle, and `<use>` / `<marker>` /
//! `<pattern>` expansion checks on a parsed SVG document, run before `usvg` converts it.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};

use resvg::usvg::roxmltree;
use rustyprint_css::svg_urls::{CssRefKind, scan_declarations, scan_stylesheet, scan_value};

use super::element::is_event_handler;
use super::error::{CyclicRefKind, ExternalRefKind, SvgError, SvgWarning};
use super::limits::{MAX_EFFECT_CHAIN_DEPTH, SvgLimit, SvgLimits};
use super::segments;

/// Result of checking references, scripts, `<foreignObject>`, cycles, and expansion bounds.
pub(crate) struct RefReport {
    pub warnings: Vec<SvgWarning>,
    pub use_elements: u64,
    pub expanded_segments: u64,
    pub effective_depth: usize,
    /// Sanitized XML with `<foreignObject>`, `<script>`, external `<a>`, cycle-closing `<use>`,
    /// and `on*` event handlers removed, when any were present.
    pub stripped_xml: Option<String>,
}

struct Pass1Data<'a, 'input> {
    stripped_nodes: HashSet<roxmltree::NodeId>,
    strip_event_handlers: bool,
    /// First-wins `id -> node` map (mirrors `usvg`'s `id_map` used by `<use href="#id">`).
    id_map: HashMap<&'a str, roxmltree::Node<'a, 'input>>,
    /// Last-wins `id -> node` map for SVG-namespace non-`<style>` elements (mirrors `usvg`'s
    /// `doc.links` used by `<feImage href="#id">`).
    link_id_map: HashMap<&'a str, roxmltree::Node<'a, 'input>>,
    /// Last-wins `(id, tag) -> node` map for recognized resource elements (`pattern`, `mask`,
    /// `clipPath`, `filter`, `marker`), mirroring `usvg`'s `doc.links` without allowing unknown
    /// elements to shadow a resource.
    resource_map: HashMap<(&'a str, &'a str), roxmltree::Node<'a, 'input>>,
    node_refs: HashMap<roxmltree::NodeId, ElementRefs>,
    has_resources: bool,
}

fn scan_pass1<'a, 'input>(
    xml: &'a roxmltree::Document<'input>,
    warnings: &mut WarningSet,
) -> Pass1Data<'a, 'input> {
    let mut stripped_nodes = HashSet::new();
    let mut strip_event_handlers = false;
    let mut id_map: HashMap<&'a str, roxmltree::Node<'a, 'input>> = HashMap::new();
    let mut link_id_map: HashMap<&'a str, roxmltree::Node<'a, 'input>> = HashMap::new();
    let mut resource_map: HashMap<(&'a str, &'a str), roxmltree::Node<'a, 'input>> = HashMap::new();
    let mut node_refs: HashMap<roxmltree::NodeId, ElementRefs> = HashMap::new();
    let mut has_resources = false;

    // Pass 1: inspect PIs, elements, attributes, inline styles, and `<style>` blocks.
    let mut skip_above_depth: Option<usize> = None;
    for (visited, (node, depth)) in segments::walk(xml).enumerate() {
        if visited.is_multiple_of(4096) {
            rustyprint_dom::budget::check_deadline();
        }
        if let Some(skip_depth) = skip_above_depth {
            if depth > skip_depth {
                continue;
            }
            skip_above_depth = None;
        }
        if node.is_pi() {
            if let Some(pi) = node.pi()
                && pi.target.eq_ignore_ascii_case("xml-stylesheet")
            {
                warnings.push(SvgWarning::ExternalReference {
                    kind: ExternalRefKind::StylesheetPi,
                    target: pi.value.unwrap_or("").trim().to_owned(),
                });
            }
            continue;
        }
        if !node.is_element() {
            continue;
        }
        let tag = node.tag_name().name();
        if tag == "foreignObject" {
            warnings.push(SvgWarning::ForeignObjectIgnored);
            stripped_nodes.insert(node.id());
            skip_above_depth = Some(depth);
            continue;
        }
        if tag == "script" {
            warnings.push(SvgWarning::ScriptIgnored);
            stripped_nodes.insert(node.id());
            skip_above_depth = Some(depth);
            continue;
        }

        let mut refs = ElementRefs::default();
        let mut href_unprefixed = false;
        let mut style_attr_refs: Vec<(String, String)> = Vec::new();
        let mut strip_this = false;
        for attr in node.attributes() {
            let name = attr.name();
            if is_event_handler(name) {
                warnings.push(SvgWarning::EventHandlerIgnored {
                    attribute: name.to_owned(),
                });
                strip_event_handlers = true;
                continue;
            }
            if name == "href" {
                let val = attr.value().trim();
                let is_unprefixed = attr.namespace().is_none();
                let is_xlink = attr.namespace() == Some(XLINK_NS);
                if !val.is_empty() {
                    if let Some(fragment) = val.strip_prefix('#') {
                        // Mirror `usvg`: only unprefixed `href` and `xlink:href` resolve, and
                        // unprefixed `href` takes precedence regardless of attribute order.
                        if !fragment.is_empty() && (is_unprefixed || (is_xlink && !href_unprefixed))
                        {
                            refs.href = Some(fragment.to_owned());
                            if is_unprefixed {
                                href_unprefixed = true;
                            }
                        }
                    } else if matches!(tag, "image" | "feImage") && is_data_uri(val) {
                        // Allowed `data:` image URI; bounded by `held_image`.
                    } else {
                        let kind = match tag {
                            "image" => ExternalRefKind::ImageHref,
                            "feImage" => ExternalRefKind::FeImageHref,
                            "use" => ExternalRefKind::UseHref,
                            "a" => {
                                strip_this = true;
                                ExternalRefKind::LinkHref
                            }
                            _ => ExternalRefKind::ElementHref,
                        };
                        warnings.push(SvgWarning::ExternalReference {
                            kind,
                            target: val.to_owned(),
                        });
                    }
                }
            } else if name == "style" {
                let svg_ns = is_usvg_attr_ns(attr.namespace());
                for css_ref in scan_declarations(attr.value()) {
                    if css_ref.url.is_empty() {
                        continue;
                    }
                    if let Some(fragment) = css_ref.url.strip_prefix('#') {
                        if svg_ns && !fragment.is_empty() {
                            style_attr_refs
                                .push((css_ref.property.unwrap_or_default(), fragment.to_owned()));
                        }
                    } else {
                        warnings.push(SvgWarning::ExternalReference {
                            kind: ExternalRefKind::StyleUrl,
                            target: css_ref.url,
                        });
                    }
                }
            } else if is_url_presentation_attr(name) {
                let svg_ns = is_usvg_attr_ns(attr.namespace());
                for url in scan_value(attr.value()) {
                    if url.is_empty() {
                        continue;
                    }
                    if let Some(fragment) = url.strip_prefix('#') {
                        if svg_ns && !fragment.is_empty() {
                            refs.record_property(name, fragment);
                        }
                    } else {
                        warnings.push(SvgWarning::ExternalReference {
                            kind: ExternalRefKind::PresentationUrl,
                            target: url,
                        });
                    }
                }
            }
        }
        // Inline `style="..."` overrides presentation attributes in `usvg` regardless of order.
        for (prop, fragment) in style_attr_refs {
            refs.record_property(&prop, &fragment);
        }

        if strip_this {
            stripped_nodes.insert(node.id());
            skip_above_depth = Some(depth);
            continue;
        }

        if let Some(id) = node.attribute("id")
            && !id.is_empty()
        {
            id_map.entry(id).or_insert(node);
        }
        if matches!(node.tag_name().namespace(), None | Some(SVG_NS))
            && tag != "style"
            && let Some(id) = node
                .attributes()
                .find(|a| a.name() == "id" && is_usvg_attr_ns(a.namespace()))
                .map(|a| a.value())
            && !id.is_empty()
        {
            link_id_map.insert(id, node);
            if resource_kind(tag).is_some() {
                resource_map.insert((id, tag), node);
            }
        }
        if resource_kind(tag).is_some() {
            has_resources = true;
        }

        if tag == "style" {
            let css: String = node
                .children()
                .filter(roxmltree::Node::is_text)
                .filter_map(|c| c.text())
                .collect();
            for css_ref in scan_stylesheet(&css) {
                match css_ref.kind {
                    CssRefKind::Import => {
                        warnings.push(SvgWarning::ExternalReference {
                            kind: ExternalRefKind::StyleImport,
                            target: css_ref.url,
                        });
                    }
                    CssRefKind::FontFace => {
                        if !css_ref.url.is_empty() && !is_data_uri(&css_ref.url) {
                            warnings.push(SvgWarning::ExternalReference {
                                kind: ExternalRefKind::FontFaceSource,
                                target: css_ref.url,
                            });
                        }
                    }
                    CssRefKind::Url => {
                        if css_ref.url.is_empty() {
                            continue;
                        }
                        if css_ref.url.strip_prefix('#').is_none() {
                            warnings.push(SvgWarning::ExternalReference {
                                kind: ExternalRefKind::StyleUrl,
                                target: css_ref.url,
                            });
                        }
                    }
                }
            }
        }

        if !refs.is_empty() {
            node_refs.insert(node.id(), refs);
        }
    }

    Pass1Data {
        stripped_nodes,
        strip_event_handlers,
        id_map,
        link_id_map,
        resource_map,
        node_refs,
        has_resources,
    }
}

/// Checks all references, scripts, event handlers, `<foreignObject>` elements, cycles,
/// `<use>` expansion, linked effect chain depth, and multiplied path segments.
///
/// When stripping is required, the resource-cycle and path-segment estimates are computed on the
/// exact rewritten XML handed to `usvg`, so selector matching and ID resolution agree with the
/// converted tree.
pub(crate) fn check(
    xml: &roxmltree::Document,
    bounds: &segments::Bounds,
    limits: &SvgLimits,
) -> Result<RefReport, SvgError> {
    let mut warnings = WarningSet::default();
    let mut pass1 = scan_pass1(xml, &mut warnings);

    // Pass 2: `<use>` cycles, effective depth, and `max_svg_use_elements`.
    let use_result = check_uses(
        xml,
        &pass1.id_map,
        &pass1.node_refs,
        &mut pass1.stripped_nodes,
        limits,
        &mut warnings,
    )?;

    if !pass1.stripped_nodes.is_empty() || pass1.strip_event_handlers {
        let nodes_limit = u32::try_from(limits.nodes()).unwrap_or(u32::MAX);
        let mut clean = strip_xml(xml, &pass1.stripped_nodes, pass1.strip_event_handlers);
        loop {
            rustyprint_dom::budget::check_deadline();
            let next_clean = {
                let parse_opts = roxmltree::ParsingOptions {
                    allow_dtd: false,
                    nodes_limit,
                    entity_resolver: None,
                };
                let clean_xml = roxmltree::Document::parse_with_options(&clean, parse_opts)?;
                let mut clean_pass1 = scan_pass1(&clean_xml, &mut warnings);
                let clean_use = check_uses(
                    &clean_xml,
                    &clean_pass1.id_map,
                    &clean_pass1.node_refs,
                    &mut clean_pass1.stripped_nodes,
                    limits,
                    &mut warnings,
                )?;
                if !clean_pass1.stripped_nodes.is_empty() || clean_pass1.strip_event_handlers {
                    Some(strip_xml(
                        &clean_xml,
                        &clean_pass1.stripped_nodes,
                        clean_pass1.strip_event_handlers,
                    ))
                } else {
                    let clean_bounds = segments::Bounds::of(&clean_xml);
                    let broken_resource_edges = check_resource_cycles(
                        &clean_xml,
                        &clean_pass1.id_map,
                        &clean_pass1.link_id_map,
                        &clean_pass1.resource_map,
                        &clean_pass1.node_refs,
                        &clean_pass1.stripped_nodes,
                        &mut warnings,
                    )?;
                    let expanded_segments = check_expanded_segments(
                        &clean_xml,
                        &clean_bounds,
                        &clean_pass1.id_map,
                        &clean_pass1.link_id_map,
                        &clean_pass1.resource_map,
                        &clean_pass1.node_refs,
                        clean_pass1.has_resources,
                        &clean_pass1.stripped_nodes,
                        &broken_resource_edges,
                        limits,
                    )?;
                    drop(clean_pass1);
                    drop(clean_xml);
                    return Ok(RefReport {
                        warnings: warnings.into_vec(),
                        use_elements: clean_use.use_created,
                        expanded_segments,
                        effective_depth: clean_use.effective_depth,
                        stripped_xml: Some(clean),
                    });
                }
            };
            if let Some(next) = next_clean {
                clean = next;
            }
        }
    }

    // Pass 3: resource cycles (`pattern`, `mask`, `clipPath`, `filter`, gradients, `marker`)
    // and linked effect chain depth.
    let broken_resource_edges = check_resource_cycles(
        xml,
        &pass1.id_map,
        &pass1.link_id_map,
        &pass1.resource_map,
        &pass1.node_refs,
        &pass1.stripped_nodes,
        &mut warnings,
    )?;

    // Pass 4: expanded path-segment bound accounting for `<use>`, `<marker>`, and `<pattern>`.
    let expanded_segments = check_expanded_segments(
        xml,
        bounds,
        &pass1.id_map,
        &pass1.link_id_map,
        &pass1.resource_map,
        &pass1.node_refs,
        pass1.has_resources,
        &pass1.stripped_nodes,
        &broken_resource_edges,
        limits,
    )?;

    Ok(RefReport {
        warnings: warnings.into_vec(),
        use_elements: use_result.use_created,
        expanded_segments,
        effective_depth: use_result.effective_depth,
        stripped_xml: None,
    })
}

/// Serializes `xml` back into clean XML while omitting every element subtree in
/// `stripped_nodes` and every `on*` event-handler attribute when `strip_event_handlers` is set.
fn strip_xml(
    xml: &roxmltree::Document,
    stripped_nodes: &HashSet<roxmltree::NodeId>,
    strip_event_handlers: bool,
) -> String {
    enum Step<'a, 'input> {
        Enter(roxmltree::Node<'a, 'input>),
        Close(String),
    }

    let mut out = String::new();
    let mut stack = vec![Step::Enter(xml.root_element())];
    let mut steps = 0usize;

    while let Some(step) = stack.pop() {
        steps = steps.saturating_add(1);
        if steps.is_multiple_of(4096) {
            rustyprint_dom::budget::check_deadline();
        }
        match step {
            Step::Close(qname) => {
                out.push_str("</");
                out.push_str(&qname);
                out.push('>');
            }
            Step::Enter(node) => {
                if node.is_text() {
                    if let Some(text) = node.text() {
                        escape_xml_text(&mut out, text);
                    }
                    continue;
                }
                if !node.is_element() || stripped_nodes.contains(&node.id()) {
                    continue;
                }
                let qname = element_qname(node);
                out.push('<');
                out.push_str(&qname);

                // Emit active namespace bindings newly introduced or shadowed on this element.
                let mut active_ns: Vec<(Option<&str>, &str)> = Vec::new();
                for ns in node.namespaces() {
                    if ns.name() == Some("xml") {
                        continue;
                    }
                    if let Some(existing) = active_ns.iter_mut().find(|(p, _)| *p == ns.name()) {
                        existing.1 = ns.uri();
                    } else {
                        active_ns.push((ns.name(), ns.uri()));
                    }
                }
                let parent = node.parent_element();
                for &(prefix, uri) in &active_ns {
                    let inherited = parent
                        .as_ref()
                        .and_then(|p| p.lookup_namespace_uri(prefix))
                        .is_some_and(|parent_uri| parent_uri == uri);
                    if inherited {
                        continue;
                    }
                    match prefix {
                        Some(prefix) => {
                            out.push_str(" xmlns:");
                            out.push_str(prefix);
                        }
                        None => out.push_str(" xmlns"),
                    }
                    out.push_str("=\"");
                    escape_xml_attr(&mut out, uri);
                    out.push('"');
                }

                // Emit attributes, dropping `on*` event handlers.
                for attr in node.attributes() {
                    if strip_event_handlers && is_event_handler(attr.name()) {
                        continue;
                    }
                    out.push(' ');
                    if let Some(ns_uri) = attr.namespace() {
                        if ns_uri == XML_NS {
                            out.push_str("xml:");
                        } else if let Some(prefix) = active_ns
                            .iter()
                            .rev()
                            .find(|(p, uri)| p.is_some() && *uri == ns_uri)
                            .and_then(|(p, _)| *p)
                        {
                            out.push_str(prefix);
                            out.push(':');
                        }
                    }
                    out.push_str(attr.name());
                    out.push_str("=\"");
                    escape_xml_attr(&mut out, attr.value());
                    out.push('"');
                }

                if node.first_child().is_none() {
                    out.push_str("/>");
                } else {
                    out.push('>');
                    stack.push(Step::Close(qname));
                    let children: Vec<_> = node.children().collect();
                    for child in children.into_iter().rev() {
                        stack.push(Step::Enter(child));
                    }
                }
            }
        }
    }
    out
}

fn element_qname(node: roxmltree::Node) -> String {
    let local = node.tag_name().name();
    if let Some(ns_uri) = node.tag_name().namespace() {
        let namespaces: Vec<_> = node.namespaces().collect();
        // If this namespace is the active default namespace on `node`, emit unprefixed.
        let is_default = namespaces
            .iter()
            .rev()
            .find(|ns| ns.name().is_none())
            .is_some_and(|ns| ns.uri() == ns_uri);
        if !is_default
            && let Some(prefix) = namespaces
                .iter()
                .rev()
                .find(|ns| ns.uri() == ns_uri && ns.name().is_some())
                .and_then(|ns| ns.name())
        {
            return format!("{prefix}:{local}");
        }
    }
    local.to_owned()
}

/// Escapes XML text content, preserving literal `\r` via character reference so XML 1.0
/// end-of-line normalization does not alter it across a re-parse.
fn escape_xml_text(out: &mut String, text: &str) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\r' => out.push_str("&#13;"),
            c => out.push(c),
        }
    }
}

/// Escapes XML attribute values, preserving tabs, newlines, and carriage returns as XML
/// character references so XML 1.0 attribute-value normalization does not turn them into spaces.
fn escape_xml_attr(out: &mut String, text: &str) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\t' => out.push_str("&#9;"),
            '\n' => out.push_str("&#10;"),
            '\r' => out.push_str("&#13;"),
            c => out.push(c),
        }
    }
}

/// Deduplicated warning collector, preserving first-seen order.
#[derive(Default)]
struct WarningSet {
    list: Vec<SvgWarning>,
    seen: HashSet<SvgWarning>,
}

impl WarningSet {
    fn push(&mut self, warning: SvgWarning) {
        if self.seen.insert(warning.clone()) {
            self.list.push(warning);
        }
    }

    fn into_vec(self) -> Vec<SvgWarning> {
        self.list
    }
}

/// Same-document `#id` references on a single element.
#[derive(Default)]
struct ElementRefs {
    href: Option<String>,
    fill: Option<String>,
    stroke: Option<String>,
    clip_path: Option<String>,
    mask: Option<String>,
    filter: Option<String>,
    marker: Option<String>,
    marker_start: Option<String>,
    marker_mid: Option<String>,
    marker_end: Option<String>,
}

impl ElementRefs {
    fn is_empty(&self) -> bool {
        self.href.is_none()
            && self.fill.is_none()
            && self.stroke.is_none()
            && self.clip_path.is_none()
            && self.mask.is_none()
            && self.filter.is_none()
            && self.marker.is_none()
            && self.marker_start.is_none()
            && self.marker_mid.is_none()
            && self.marker_end.is_none()
    }

    fn record_property(&mut self, property: &str, id: &str) {
        match property {
            "fill" => self.fill = Some(id.to_owned()),
            "stroke" => self.stroke = Some(id.to_owned()),
            "clip-path" => self.clip_path = Some(id.to_owned()),
            "mask" => self.mask = Some(id.to_owned()),
            "filter" => self.filter = Some(id.to_owned()),
            "marker" => self.marker = Some(id.to_owned()),
            "marker-start" => self.marker_start = Some(id.to_owned()),
            "marker-mid" => self.marker_mid = Some(id.to_owned()),
            "marker-end" => self.marker_end = Some(id.to_owned()),
            _ => {}
        }
    }
}

/// Per-match step cap on combinator / sibling traversals inside `simplecss::Selector::matches`.
const SELECTOR_MATCH_STEP_CAP: usize = 256;

/// Mirrors `usvg`'s `style_texts` (`src/parser/svgtree/parse.rs`): collects the child text
/// content of every `<style>` element with no `type`, empty `type`, or `text/css`.
fn style_texts(xml: &roxmltree::Document) -> Vec<String> {
    xml.descendants()
        .filter(|n| n.has_tag_name("style"))
        .filter(|n| {
            n.attribute("type")
                .is_none_or(|t| t.is_empty() || t.eq_ignore_ascii_case("text/css"))
        })
        .map(|n| {
            n.children()
                .filter(roxmltree::Node::is_text)
                .filter_map(|c| c.text())
                .collect()
        })
        .collect()
}

/// Mirrors `usvg`'s `resolve_css` (`src/parser/svgtree/parse.rs`).
fn resolve_css<'a>(texts: &'a [String]) -> simplecss::StyleSheet<'a> {
    let mut sheet = simplecss::StyleSheet::new();
    for text in texts {
        sheet.parse_more(text);
    }
    sheet
}

/// Wrapper around `roxmltree::Node` implementing `simplecss::Element` identically to `usvg`'s
/// `XmlNode` (`src/parser/svgtree/parse.rs`), bounded by a per-match traversal step cap.
struct BudgetedXmlNode<'a, 'input: 'a, 'b> {
    node: roxmltree::Node<'a, 'input>,
    budget: &'b Cell<usize>,
    exhausted: &'b Cell<bool>,
}

impl<'a, 'input: 'a, 'b> BudgetedXmlNode<'a, 'input, 'b> {
    fn consume_step(&self) -> bool {
        let left = self.budget.get();
        if left == 0 {
            self.exhausted.set(true);
            return false;
        }
        self.budget.set(left - 1);
        true
    }

    fn wrap(&self, node: roxmltree::Node<'a, 'input>) -> Self {
        Self {
            node,
            budget: self.budget,
            exhausted: self.exhausted,
        }
    }
}

impl simplecss::Element for BudgetedXmlNode<'_, '_, '_> {
    fn parent_element(&self) -> Option<Self> {
        if !self.consume_step() {
            return None;
        }
        self.node.parent_element().map(|n| self.wrap(n))
    }

    fn prev_sibling_element(&self) -> Option<Self> {
        if !self.consume_step() {
            return None;
        }
        self.node.prev_sibling_element().map(|n| self.wrap(n))
    }

    fn has_local_name(&self, local_name: &str) -> bool {
        self.node.tag_name().name() == local_name
    }

    fn attribute_matches(&self, local_name: &str, operator: simplecss::AttributeOperator) -> bool {
        match self.node.attribute(local_name) {
            Some(value) => operator.matches(value),
            None => false,
        }
    }

    fn pseudo_class_matches(&self, class: simplecss::PseudoClass) -> bool {
        match class {
            simplecss::PseudoClass::FirstChild => {
                if !self.consume_step() {
                    return false;
                }
                self.node.prev_sibling_element().is_none()
            }
            // Mirrors `usvg`: static SVG ignores interactive and `:lang` pseudo-classes.
            simplecss::PseudoClass::Link
            | simplecss::PseudoClass::Visited
            | simplecss::PseudoClass::Hover
            | simplecss::PseudoClass::Active
            | simplecss::PseudoClass::Focus
            | simplecss::PseudoClass::Lang(_) => false,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MatchResult {
    Matched,
    NotMatched,
    Exhausted,
}

fn selector_matches(
    node: roxmltree::Node<'_, '_>,
    selector: &simplecss::Selector<'_>,
) -> MatchResult {
    let budget = Cell::new(SELECTOR_MATCH_STEP_CAP);
    let exhausted = Cell::new(false);
    let elem = BudgetedXmlNode {
        node,
        budget: &budget,
        exhausted: &exhausted,
    };
    let matched = selector.matches(&elem);
    if exhausted.get() {
        MatchResult::Exhausted
    } else if matched {
        MatchResult::Matched
    } else {
        MatchResult::NotMatched
    }
}

fn is_relevant_css_prop(name: &str) -> bool {
    matches!(
        name,
        "fill"
            | "stroke"
            | "marker"
            | "marker-start"
            | "marker-mid"
            | "marker-end"
            | "clip-path"
            | "mask"
            | "filter"
    )
}

fn is_svg_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r')
}

/// Extracts a same-document `#id` from `url(#id)` / `url('#id')` / `url("#id")`, mirroring
/// `svgtypes::Stream::parse_func_iri` (with `allow_trailing = true` for `fill`/`stroke` fallback
/// paints, matching `svgtypes::Paint::from_str`, and `false` for `FuncIRI::from_str`).
fn extract_func_iri(text: &str, allow_trailing: bool) -> Option<&str> {
    let rest = text
        .trim()
        .strip_prefix("url(")?
        .trim_start_matches(is_svg_space);
    let quote = rest.chars().next().filter(|&c| matches!(c, '\'' | '"'));
    let (id, after_paren) = if let Some(q) = quote {
        let rest = rest
            .strip_prefix(q)?
            .trim_start_matches(is_svg_space)
            .strip_prefix('#')?;
        let (raw_id, after_q) = rest.split_once(q)?;
        let id = raw_id.trim_end();
        if id.is_empty() || id.contains('\'') || id.contains('"') {
            return None;
        }
        let after_paren = after_q.trim_start_matches(is_svg_space).strip_prefix(')')?;
        (id, after_paren)
    } else {
        let rest = rest.strip_prefix('#')?;
        let end = rest.find([' ', ')'])?;
        let id = rest.get(..end)?;
        if id.is_empty() || id.contains('\'') || id.contains('"') {
            return None;
        }
        let after_id = rest.get(end..)?;
        let after_paren = after_id
            .trim_start_matches(is_svg_space)
            .strip_prefix(')')?;
        (id, after_paren)
    };
    if !allow_trailing && !after_paren.trim_start_matches(is_svg_space).is_empty() {
        return None;
    }
    Some(id)
}

/// Extracts all same-document `#id` targets from a `filter` value list (such as
/// `blur(1px) url(#f1) url(#f2)`), mirroring `svgtypes::FilterValueListParser`.
fn extract_filter_iris(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find("url(") {
        let Some(slice) = rest.get(at..) else {
            break;
        };
        if let Some(id) = extract_func_iri(slice, true) {
            out.push(id);
        }
        let Some(next) = slice.get(4..) else {
            break;
        };
        rest = next;
    }
    out
}

const SVG_NS: &str = "http://www.w3.org/2000/svg";
const XLINK_NS: &str = "http://www.w3.org/1999/xlink";
const XML_NS: &str = "http://www.w3.org/XML/1998/namespace";

/// Whether `usvg` reads attributes in namespace `ns` (`svgtree/parse.rs`).
fn is_usvg_attr_ns(ns: Option<&str>) -> bool {
    matches!(ns, None | Some(SVG_NS) | Some(XLINK_NS) | Some(XML_NS))
}

fn is_data_uri(val: &str) -> bool {
    val.get(..5)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("data:"))
}

fn is_url_presentation_attr(name: &str) -> bool {
    matches!(
        name,
        "fill"
            | "stroke"
            | "clip-path"
            | "mask"
            | "filter"
            | "marker"
            | "marker-start"
            | "marker-mid"
            | "marker-end"
            | "cursor"
            | "color-profile"
            | "background"
            | "background-image"
            | "list-style"
            | "list-style-image"
            | "border-image"
            | "border-image-source"
            | "content"
            | "src"
            | "mask-image"
            | "offset-path"
    )
}

fn over(limit: SvgLimit, max: impl TryInto<u64>) -> SvgError {
    SvgError::LimitExceeded {
        limit,
        max: max.try_into().unwrap_or(u64::MAX),
    }
}

// ---------------------------------------------------------------------------
// Pass 2: `<use>` cycles, effective depth, and `max_svg_use_elements`
// ---------------------------------------------------------------------------

struct UseCheckResult {
    use_created: u64,
    effective_depth: usize,
}

#[derive(Clone, Copy)]
struct UseMetrics {
    /// Total elements in this node's expanded subtree (including itself).
    expanded_elements: u64,
    /// Total elements instantiated by `<use>` inside this subtree.
    use_created: u64,
    /// Maximum height of this expanded subtree (1 for a leaf element).
    height: usize,
}

fn check_uses<'a, 'input>(
    xml: &'a roxmltree::Document<'input>,
    id_map: &HashMap<&'a str, roxmltree::Node<'a, 'input>>,
    node_refs: &HashMap<roxmltree::NodeId, ElementRefs>,
    stripped_nodes: &mut HashSet<roxmltree::NodeId>,
    limits: &SvgLimits,
    warnings: &mut WarningSet,
) -> Result<UseCheckResult, SvgError> {
    struct Walker<'a, 'input, 'm> {
        id_map: &'m HashMap<&'a str, roxmltree::Node<'a, 'input>>,
        node_refs: &'m HashMap<roxmltree::NodeId, ElementRefs>,
        stripped_nodes: &'m mut HashSet<roxmltree::NodeId>,
        limits: &'m SvgLimits,
        warnings: &'m mut WarningSet,
        memo: HashMap<roxmltree::NodeId, UseMetrics>,
        open: Vec<roxmltree::NodeId>,
        steps: usize,
    }

    impl<'a, 'input> Walker<'a, 'input, '_> {
        /// Returns `(metrics, hit_ancestor_cycle)`.
        fn visit(
            &mut self,
            node: roxmltree::Node<'a, 'input>,
            depth: usize,
        ) -> Result<(UseMetrics, bool), SvgError> {
            self.steps = self.steps.saturating_add(1);
            if self.steps.is_multiple_of(4096) {
                rustyprint_dom::budget::check_deadline();
            }
            if depth > self.limits.depth {
                return Err(over(SvgLimit::Depth, self.limits.depth));
            }
            if self.stripped_nodes.contains(&node.id()) {
                return Ok((
                    UseMetrics {
                        expanded_elements: 0,
                        use_created: 0,
                        height: 0,
                    },
                    false,
                ));
            }
            if let Some(&cached) = self.memo.get(&node.id()) {
                if depth.saturating_sub(1).saturating_add(cached.height) > self.limits.depth {
                    return Err(over(SvgLimit::Depth, self.limits.depth));
                }
                return Ok((cached, false));
            }

            self.open.push(node.id());
            let mut expanded_elements = 1u64;
            let mut use_created = 0u64;
            let mut max_child_height = 0usize;
            let mut hit_cycle = false;

            if node.tag_name().name() == "use"
                && let Some(href_id) = self
                    .node_refs
                    .get(&node.id())
                    .and_then(|r| r.href.as_deref())
                && let Some(&target) = self.id_map.get(href_id)
                && !self.stripped_nodes.contains(&target.id())
            {
                if self.open.contains(&target.id()) {
                    self.warnings.push(SvgWarning::CyclicReference {
                        kind: CyclicRefKind::Use,
                        id: href_id.to_owned(),
                    });
                    // Strip the cycle-closing `<use>` so 3+ node cycles never spin `usvg`.
                    self.stripped_nodes.insert(node.id());
                    hit_cycle = true;
                } else {
                    let (target_m, target_cycle) = self.visit(target, depth + 1)?;
                    hit_cycle |= target_cycle;
                    expanded_elements =
                        expanded_elements.saturating_add(target_m.expanded_elements);
                    use_created = use_created.saturating_add(target_m.expanded_elements);
                    max_child_height = max_child_height.max(target_m.height);
                    if use_created > self.limits.use_elements {
                        self.open.pop();
                        return Err(over(SvgLimit::UseElements, self.limits.use_elements));
                    }
                }
            }

            for child in node.children().filter(roxmltree::Node::is_element) {
                let (child_m, child_cycle) = self.visit(child, depth + 1)?;
                hit_cycle |= child_cycle;
                expanded_elements = expanded_elements.saturating_add(child_m.expanded_elements);
                use_created = use_created.saturating_add(child_m.use_created);
                max_child_height = max_child_height.max(child_m.height);
                if use_created > self.limits.use_elements {
                    self.open.pop();
                    return Err(over(SvgLimit::UseElements, self.limits.use_elements));
                }
            }

            self.open.pop();
            let height = 1usize.saturating_add(max_child_height);
            if depth.saturating_sub(1).saturating_add(height) > self.limits.depth {
                return Err(over(SvgLimit::Depth, self.limits.depth));
            }
            let metrics = UseMetrics {
                expanded_elements,
                use_created,
                height,
            };
            if !hit_cycle {
                self.memo.insert(node.id(), metrics);
            }
            Ok((metrics, hit_cycle))
        }
    }

    let mut walker = Walker {
        id_map,
        node_refs,
        stripped_nodes,
        limits,
        warnings,
        memo: HashMap::new(),
        open: Vec::new(),
        steps: 0,
    };
    let (root_metrics, _) = walker.visit(xml.root_element(), 1)?;
    Ok(UseCheckResult {
        use_created: root_metrics.use_created,
        effective_depth: root_metrics.height,
    })
}

// ---------------------------------------------------------------------------
// Pass 3: Resource cycles and linked effect chain depth
// ---------------------------------------------------------------------------

fn resource_kind(tag: &str) -> Option<CyclicRefKind> {
    match tag {
        "pattern" => Some(CyclicRefKind::Pattern),
        "mask" => Some(CyclicRefKind::Mask),
        "clipPath" => Some(CyclicRefKind::ClipPath),
        "filter" => Some(CyclicRefKind::Filter),
        "marker" => Some(CyclicRefKind::Marker),
        _ => None,
    }
}

fn gradient_kind(tag: &str) -> Option<CyclicRefKind> {
    match tag {
        "linearGradient" => Some(CyclicRefKind::LinearGradient),
        "radialGradient" => Some(CyclicRefKind::RadialGradient),
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VisitState {
    InProgress,
    /// Finished visiting; holds the longest resource-chain length starting at this node.
    Done(usize),
}

/// Checks cycles across gradients and linked resources (`pattern`, `mask`, `clipPath`, `filter`,
/// `marker`), and checks non-cyclic linked effect chain depth against [`MAX_EFFECT_CHAIN_DEPTH`].
/// Returns the set of cyclic `(from, to)` resource edges so Pass 4 treats the graph as a DAG.
#[allow(clippy::too_many_arguments)]
fn check_resource_cycles<'a, 'input>(
    xml: &'a roxmltree::Document<'input>,
    id_map: &HashMap<&'a str, roxmltree::Node<'a, 'input>>,
    link_id_map: &HashMap<&'a str, roxmltree::Node<'a, 'input>>,
    resource_map: &HashMap<(&'a str, &'a str), roxmltree::Node<'a, 'input>>,
    node_refs: &HashMap<roxmltree::NodeId, ElementRefs>,
    stripped_nodes: &HashSet<roxmltree::NodeId>,
    warnings: &mut WarningSet,
) -> Result<HashSet<(roxmltree::NodeId, roxmltree::NodeId)>, SvgError> {
    // 1. Check gradient `href` inheritance chains.
    for (node, _) in segments::walk(xml) {
        if !node.is_element() || stripped_nodes.contains(&node.id()) {
            continue;
        }
        let Some(kind) = gradient_kind(node.tag_name().name()) else {
            continue;
        };
        let mut seen = HashSet::new();
        seen.insert(node.id());
        let mut current = node;
        while let Some(href_id) = node_refs.get(&current.id()).and_then(|r| r.href.as_deref()) {
            let Some(&next) = link_id_map.get(href_id).or_else(|| id_map.get(href_id)) else {
                break;
            };
            if gradient_kind(next.tag_name().name()).is_none() {
                break;
            }
            if !seen.insert(next.id()) {
                warnings.push(SvgWarning::CyclicReference {
                    kind,
                    id: href_id.to_owned(),
                });
                break;
            }
            current = next;
        }
    }

    // 2. Collect outgoing resource edges for each resource/graphic target.
    let mut resources = Vec::new();
    for (node, _) in segments::walk(xml) {
        if node.is_element()
            && !stripped_nodes.contains(&node.id())
            && resource_kind(node.tag_name().name()).is_some()
        {
            resources.push(node);
        }
    }

    let mut state: HashMap<roxmltree::NodeId, VisitState> = HashMap::new();
    let mut broken_edges: HashSet<(roxmltree::NodeId, roxmltree::NodeId)> = HashSet::new();

    for res in resources {
        if state.contains_key(&res.id()) {
            continue;
        }
        dfs_resource(
            res,
            id_map,
            link_id_map,
            resource_map,
            node_refs,
            stripped_nodes,
            &mut state,
            &mut broken_edges,
            warnings,
        )?;
    }

    Ok(broken_edges)
}

#[allow(clippy::too_many_arguments)]
fn dfs_resource<'a, 'input>(
    node: roxmltree::Node<'a, 'input>,
    id_map: &HashMap<&'a str, roxmltree::Node<'a, 'input>>,
    link_id_map: &HashMap<&'a str, roxmltree::Node<'a, 'input>>,
    resource_map: &HashMap<(&'a str, &'a str), roxmltree::Node<'a, 'input>>,
    node_refs: &HashMap<roxmltree::NodeId, ElementRefs>,
    stripped_nodes: &HashSet<roxmltree::NodeId>,
    state: &mut HashMap<roxmltree::NodeId, VisitState>,
    broken_edges: &mut HashSet<(roxmltree::NodeId, roxmltree::NodeId)>,
    warnings: &mut WarningSet,
) -> Result<usize, SvgError> {
    rustyprint_dom::budget::check_deadline();
    state.insert(node.id(), VisitState::InProgress);
    let own = usize::from(resource_kind(node.tag_name().name()).is_some());
    let mut max_below = 0usize;

    let edges = collect_resource_edges(
        node,
        id_map,
        link_id_map,
        resource_map,
        node_refs,
        stripped_nodes,
    );
    for (target_id, target_node) in edges {
        match state.get(&target_node.id()).copied() {
            Some(VisitState::InProgress) => {
                if let Some(kind) = resource_kind(target_node.tag_name().name())
                    .or_else(|| resource_kind(node.tag_name().name()))
                {
                    warnings.push(SvgWarning::CyclicReference {
                        kind,
                        id: target_id,
                    });
                }
                broken_edges.insert((node.id(), target_node.id()));
            }
            Some(VisitState::Done(child_depth)) => {
                max_below = max_below.max(child_depth);
            }
            None => {
                let child_depth = dfs_resource(
                    target_node,
                    id_map,
                    link_id_map,
                    resource_map,
                    node_refs,
                    stripped_nodes,
                    state,
                    broken_edges,
                    warnings,
                )?;
                max_below = max_below.max(child_depth);
            }
        }
        if own.saturating_add(max_below) > MAX_EFFECT_CHAIN_DEPTH {
            return Err(over(SvgLimit::EffectDepth, MAX_EFFECT_CHAIN_DEPTH));
        }
    }

    let total = own.saturating_add(max_below);
    state.insert(node.id(), VisitState::Done(total));
    Ok(total)
}

/// Collects direct outgoing resource/feImage targets of `root` (a resource definition or
/// `<feImage>` target).
fn collect_resource_edges<'a, 'input>(
    root: roxmltree::Node<'a, 'input>,
    id_map: &HashMap<&'a str, roxmltree::Node<'a, 'input>>,
    link_id_map: &HashMap<&'a str, roxmltree::Node<'a, 'input>>,
    resource_map: &HashMap<(&'a str, &'a str), roxmltree::Node<'a, 'input>>,
    node_refs: &HashMap<roxmltree::NodeId, ElementRefs>,
    stripped_nodes: &HashSet<roxmltree::NodeId>,
) -> Vec<(String, roxmltree::Node<'a, 'input>)> {
    let mut out = Vec::new();
    let tag = root.tag_name().name();

    let mut push_target = |id: Option<&str>, expected_tag: Option<&str>| {
        let Some(id) = id else {
            return;
        };
        let target = match expected_tag {
            Some(expected) => resource_map.get(&(id, expected)).copied(),
            None => link_id_map.get(id).or_else(|| id_map.get(id)).copied(),
        };
        if let Some(target) = target
            && !stripped_nodes.contains(&target.id())
        {
            out.push((id.to_owned(), target));
        }
    };

    if let Some(refs) = node_refs.get(&root.id()) {
        match tag {
            "pattern" => push_target(refs.href.as_deref(), Some("pattern")),
            "filter" => push_target(refs.href.as_deref(), Some("filter")),
            "mask" => push_target(refs.mask.as_deref(), Some("mask")),
            "clipPath" => push_target(refs.clip_path.as_deref(), Some("clipPath")),
            _ => {
                push_target(refs.fill.as_deref(), Some("pattern"));
                push_target(refs.stroke.as_deref(), Some("pattern"));
                push_target(refs.mask.as_deref(), Some("mask"));
                push_target(refs.clip_path.as_deref(), Some("clipPath"));
                push_target(refs.filter.as_deref(), Some("filter"));
                push_target(refs.marker.as_deref(), Some("marker"));
                push_target(refs.marker_start.as_deref(), Some("marker"));
                push_target(refs.marker_mid.as_deref(), Some("marker"));
                push_target(refs.marker_end.as_deref(), Some("marker"));
            }
        }
    }

    // Walk content descendants (skipping nested resource definitions and `<defs>`), following
    // `<use>` references inside the resource.
    let mut stack: Vec<roxmltree::Node<'a, 'input>> = root
        .children()
        .filter(roxmltree::Node::is_element)
        .collect();
    let mut visited_sub = HashSet::new();
    while let Some(desc) = stack.pop() {
        if stripped_nodes.contains(&desc.id()) || !visited_sub.insert(desc.id()) {
            continue;
        }
        let dtag = desc.tag_name().name();
        if dtag == "defs" || resource_kind(dtag).is_some() {
            continue;
        }
        if let Some(refs) = node_refs.get(&desc.id()) {
            match tag {
                "clipPath" => {
                    push_target(refs.clip_path.as_deref(), Some("clipPath"));
                }
                "filter" => {
                    if dtag == "feImage" {
                        push_target(refs.href.as_deref(), None);
                    }
                }
                _ => {
                    push_target(refs.fill.as_deref(), Some("pattern"));
                    push_target(refs.stroke.as_deref(), Some("pattern"));
                    push_target(refs.mask.as_deref(), Some("mask"));
                    push_target(refs.clip_path.as_deref(), Some("clipPath"));
                    push_target(refs.filter.as_deref(), Some("filter"));
                    push_target(refs.marker.as_deref(), Some("marker"));
                    push_target(refs.marker_start.as_deref(), Some("marker"));
                    push_target(refs.marker_mid.as_deref(), Some("marker"));
                    push_target(refs.marker_end.as_deref(), Some("marker"));
                }
            }
            if dtag == "use"
                && let Some(href_id) = refs.href.as_deref()
                && let Some(&target) = id_map.get(href_id)
            {
                stack.push(target);
            }
        }
        for child in desc.children().filter(roxmltree::Node::is_element) {
            stack.push(child);
        }
    }

    out
}

// ---------------------------------------------------------------------------
// Pass 4: Path segments after `<use>`, `<marker>`, and `<pattern>` repetition
// ---------------------------------------------------------------------------

/// A resolved property value on an element (or inherited from an ancestor), mirroring `usvg`'s
/// stored attribute + `important` flag so `inherit` and `!important` precedence agree exactly.
///
/// `outer` marks a value inherited from above the `<use>` target being costed: its resource cost
/// is not known while costing the target (and is left out of `cost`), so the shapes it reaches
/// are counted in [`OuterCounts`] and the `<use>` multiplies that count by its own cost.
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
struct PropSlot {
    cost: u64,
    important: bool,
    outer: bool,
}

impl PropSlot {
    /// The value a `<use>` target inherits, as seen while costing the target: a placeholder
    /// that keeps `important` (which decides whether a later `inherit` sticks) and drops the cost.
    /// An absent value behaves as a non-important value with no cost, so each property has two
    /// placeholder states and a target has at most 2^5 placeholder contexts.
    fn as_outer(slot: Option<Self>) -> Option<Self> {
        Some(Self {
            cost: 0,
            important: slot.is_some_and(|s| s.important),
            outer: true,
        })
    }

    fn is_outer_placeholder(slot: Option<Self>) -> bool {
        slot.is_none_or(|s| s.outer && s.cost == 0)
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
struct InheritedCosts {
    fill: Option<PropSlot>,
    stroke: Option<PropSlot>,
    marker_start: Option<PropSlot>,
    marker_mid: Option<PropSlot>,
    marker_end: Option<PropSlot>,
}

impl InheritedCosts {
    fn as_outer(&self) -> Self {
        Self {
            fill: PropSlot::as_outer(self.fill),
            stroke: PropSlot::as_outer(self.stroke),
            marker_start: PropSlot::as_outer(self.marker_start),
            marker_mid: PropSlot::as_outer(self.marker_mid),
            marker_end: PropSlot::as_outer(self.marker_end),
        }
    }

    /// Whether every value is absent or an outer placeholder, so that the costs computed under
    /// this context depend only on the context itself and can be cached by it.
    fn is_outer_placeholder(&self) -> bool {
        PropSlot::is_outer_placeholder(self.fill)
            && PropSlot::is_outer_placeholder(self.stroke)
            && PropSlot::is_outer_placeholder(self.marker_start)
            && PropSlot::is_outer_placeholder(self.marker_mid)
            && PropSlot::is_outer_placeholder(self.marker_end)
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct ParentEffects {
    clip_path: Option<PropSlot>,
    mask: Option<PropSlot>,
    filter: Option<PropSlot>,
}

fn merge_slot(
    own: Option<PropSlot>,
    inherited: Option<PropSlot>,
    uncertain: u64,
) -> Option<PropSlot> {
    let base = own.or(inherited);
    if uncertain == 0 {
        base
    } else {
        // An uncertain rule may or may not apply: keep the base (including an outer value, still
        // counted) and charge the uncertain cost on top as a floor.
        let (cost, important, outer) = match base {
            Some(s) => (s.cost.max(uncertain), s.important, s.outer),
            None => (uncertain, false, false),
        };
        Some(PropSlot {
            cost,
            important,
            outer,
        })
    }
}

/// How many shapes (fill, stroke), subpaths (marker-start, marker-end) and vertices
/// (marker-mid) of a `<use>` target take each value from above the target.
#[derive(Clone, Copy, Default)]
struct OuterCounts {
    fill: u64,
    stroke: u64,
    marker_start: u64,
    marker_mid: u64,
    marker_end: u64,
}

impl OuterCounts {
    fn add(&mut self, other: &Self) {
        self.fill = self.fill.saturating_add(other.fill);
        self.stroke = self.stroke.saturating_add(other.stroke);
        self.marker_start = self.marker_start.saturating_add(other.marker_start);
        self.marker_mid = self.marker_mid.saturating_add(other.marker_mid);
        self.marker_end = self.marker_end.saturating_add(other.marker_end);
    }

    /// Adds `inner` (counts below a nested `<use>`) for each value that the nested `<use>`
    /// itself takes from above the target being costed.
    fn add_passed_through(&mut self, inner: &Self, costs: &InheritedCosts) {
        let through = |slot: Option<PropSlot>, n: u64| {
            if slot.is_some_and(|s| s.outer) { n } else { 0 }
        };
        self.fill = self.fill.saturating_add(through(costs.fill, inner.fill));
        self.stroke = self
            .stroke
            .saturating_add(through(costs.stroke, inner.stroke));
        self.marker_start = self
            .marker_start
            .saturating_add(through(costs.marker_start, inner.marker_start));
        self.marker_mid = self
            .marker_mid
            .saturating_add(through(costs.marker_mid, inner.marker_mid));
        self.marker_end = self
            .marker_end
            .saturating_add(through(costs.marker_end, inner.marker_end));
    }

    /// The cost of these counts under the given values.
    fn cost_under(&self, costs: &InheritedCosts) -> u64 {
        let cost = |slot: Option<PropSlot>| slot.map_or(0, |s| s.cost);
        self.fill
            .saturating_mul(cost(costs.fill))
            .saturating_add(self.stroke.saturating_mul(cost(costs.stroke)))
            .saturating_add(self.marker_start.saturating_mul(cost(costs.marker_start)))
            .saturating_add(self.marker_mid.saturating_mul(cost(costs.marker_mid)))
            .saturating_add(self.marker_end.saturating_mul(cost(costs.marker_end)))
    }
}

#[derive(Clone, Copy, Default)]
struct SegMetrics {
    segments: u64,
    outer: OuterCounts,
}

#[allow(clippy::too_many_arguments)]
fn check_expanded_segments<'a, 'input>(
    xml: &'a roxmltree::Document<'input>,
    bounds: &segments::Bounds,
    id_map: &HashMap<&'a str, roxmltree::Node<'a, 'input>>,
    link_id_map: &HashMap<&'a str, roxmltree::Node<'a, 'input>>,
    resource_map: &HashMap<(&'a str, &'a str), roxmltree::Node<'a, 'input>>,
    node_refs: &'a HashMap<roxmltree::NodeId, ElementRefs>,
    has_resources: bool,
    stripped_nodes: &HashSet<roxmltree::NodeId>,
    broken_edges: &HashSet<(roxmltree::NodeId, roxmltree::NodeId)>,
    limits: &SvgLimits,
) -> Result<u64, SvgError> {
    let texts = if has_resources {
        style_texts(xml)
    } else {
        Vec::new()
    };
    let sheet = resolve_css(&texts);
    let relevant_rules: Vec<&simplecss::Rule<'_>> = sheet
        .rules
        .iter()
        .filter(|rule| {
            rule.declarations
                .iter()
                .any(|d| is_relevant_css_prop(d.name))
        })
        .collect();

    struct SegCounter<'a, 'input, 'm, 'css> {
        bounds: &'m segments::Bounds,
        id_map: &'m HashMap<&'a str, roxmltree::Node<'a, 'input>>,
        link_id_map: &'m HashMap<&'a str, roxmltree::Node<'a, 'input>>,
        resource_map: &'m HashMap<(&'a str, &'a str), roxmltree::Node<'a, 'input>>,
        node_refs: &'a HashMap<roxmltree::NodeId, ElementRefs>,
        has_resources: bool,
        relevant_rules: &'m [&'css simplecss::Rule<'css>],
        stripped_nodes: &'m HashSet<roxmltree::NodeId>,
        broken_edges: &'m HashSet<(roxmltree::NodeId, roxmltree::NodeId)>,
        limits: &'m SvgLimits,
        memo: HashMap<(roxmltree::NodeId, InheritedCosts), SegMetrics>,
        open: HashSet<roxmltree::NodeId>,
        steps: usize,
    }

    impl<'a, 'input> SegCounter<'a, 'input, '_, '_> {
        fn resource_segs(
            &mut self,
            from: roxmltree::NodeId,
            id: &str,
            expected_tag: &str,
        ) -> Result<u64, SvgError> {
            let Some(&target) = self.resource_map.get(&(id, expected_tag)) else {
                return Ok(0);
            };
            if self.stripped_nodes.contains(&target.id())
                || self.broken_edges.contains(&(from, target.id()))
                || self.open.contains(&target.id())
            {
                return Ok(0);
            }
            let metrics = self.visit(
                target,
                InheritedCosts::default(),
                ParentEffects::default(),
                false,
            )?;
            Ok(metrics.segments)
        }

        #[allow(clippy::too_many_arguments)]
        fn apply_slot(
            &mut self,
            from: roxmltree::NodeId,
            slot: &mut Option<PropSlot>,
            raw_val: &str,
            important: bool,
            expected_tag: &str,
            allow_trailing: bool,
            inherited_slot: Option<PropSlot>,
            is_pres_attr: bool,
        ) -> Result<(), SvgError> {
            if is_pres_attr {
                // `usvg` appends presentation attributes in source order; the first wins.
                if slot.is_some() {
                    return Ok(());
                }
            } else if slot.is_some_and(|existing| existing.important) {
                // Mirrors `usvg` `insert_attribute` (`src/parser/svgtree/parse.rs`): once an
                // attribute is marked `!important`, later declarations (even `!important`) do not
                // replace it.
                return Ok(());
            }

            if raw_val == "inherit" {
                *slot = Some(inherited_slot.unwrap_or_default());
                return Ok(());
            }

            let cost = match extract_func_iri(raw_val, allow_trailing) {
                Some(target_id) => self.resource_segs(from, target_id, expected_tag)?,
                None => 0,
            };
            *slot = Some(PropSlot {
                cost,
                important,
                outer: false,
            });
            Ok(())
        }

        #[allow(clippy::too_many_arguments)]
        fn apply_prop(
            &mut self,
            from: roxmltree::NodeId,
            name: &str,
            value: &str,
            important: bool,
            is_pres_attr: bool,
            inherited: &InheritedCosts,
            parent_effects: &ParentEffects,
            own_paint: &mut InheritedCosts,
            own_effects: &mut ParentEffects,
        ) -> Result<(), SvgError> {
            match name {
                "fill" => self.apply_slot(
                    from,
                    &mut own_paint.fill,
                    value,
                    important,
                    "pattern",
                    true,
                    inherited.fill,
                    is_pres_attr,
                ),
                "stroke" => self.apply_slot(
                    from,
                    &mut own_paint.stroke,
                    value,
                    important,
                    "pattern",
                    true,
                    inherited.stroke,
                    is_pres_attr,
                ),
                // `usvg` expands the `marker` shorthand only in CSS rules and inline `style`,
                // not as a presentation attribute.
                "marker" if !is_pres_attr => {
                    self.apply_slot(
                        from,
                        &mut own_paint.marker_start,
                        value,
                        important,
                        "marker",
                        false,
                        inherited.marker_start,
                        false,
                    )?;
                    self.apply_slot(
                        from,
                        &mut own_paint.marker_mid,
                        value,
                        important,
                        "marker",
                        false,
                        inherited.marker_mid,
                        false,
                    )?;
                    self.apply_slot(
                        from,
                        &mut own_paint.marker_end,
                        value,
                        important,
                        "marker",
                        false,
                        inherited.marker_end,
                        false,
                    )
                }
                "marker-start" => self.apply_slot(
                    from,
                    &mut own_paint.marker_start,
                    value,
                    important,
                    "marker",
                    false,
                    inherited.marker_start,
                    is_pres_attr,
                ),
                "marker-mid" => self.apply_slot(
                    from,
                    &mut own_paint.marker_mid,
                    value,
                    important,
                    "marker",
                    false,
                    inherited.marker_mid,
                    is_pres_attr,
                ),
                "marker-end" => self.apply_slot(
                    from,
                    &mut own_paint.marker_end,
                    value,
                    important,
                    "marker",
                    false,
                    inherited.marker_end,
                    is_pres_attr,
                ),
                "clip-path" => self.apply_slot(
                    from,
                    &mut own_effects.clip_path,
                    value,
                    important,
                    "clipPath",
                    false,
                    parent_effects.clip_path,
                    is_pres_attr,
                ),
                "mask" => self.apply_slot(
                    from,
                    &mut own_effects.mask,
                    value,
                    important,
                    "mask",
                    false,
                    parent_effects.mask,
                    is_pres_attr,
                ),
                "filter" => {
                    if is_pres_attr {
                        if own_effects.filter.is_some() {
                            return Ok(());
                        }
                    } else if own_effects
                        .filter
                        .is_some_and(|existing| existing.important)
                    {
                        return Ok(());
                    }
                    if value == "inherit" {
                        own_effects.filter = Some(parent_effects.filter.unwrap_or_default());
                        return Ok(());
                    }
                    let mut cost = 0u64;
                    for target_id in extract_filter_iris(value) {
                        cost = cost.saturating_add(self.resource_segs(from, target_id, "filter")?);
                    }
                    own_effects.filter = Some(PropSlot {
                        cost,
                        important,
                        outer: false,
                    });
                    Ok(())
                }
                _ => Ok(()),
            }
        }

        fn apply_uncertain_decl(
            &mut self,
            from: roxmltree::NodeId,
            name: &str,
            value: &str,
            uncertain_paint: &mut [u64; 5],
            uncertain_effects: &mut [u64; 3],
        ) -> Result<(), SvgError> {
            match name {
                "fill" => {
                    if let Some(target_id) = extract_func_iri(value, true) {
                        let c = self.resource_segs(from, target_id, "pattern")?;
                        uncertain_paint[0] = uncertain_paint[0].max(c);
                    }
                }
                "stroke" => {
                    if let Some(target_id) = extract_func_iri(value, true) {
                        let c = self.resource_segs(from, target_id, "pattern")?;
                        uncertain_paint[1] = uncertain_paint[1].max(c);
                    }
                }
                "marker" => {
                    if let Some(target_id) = extract_func_iri(value, false) {
                        let c = self.resource_segs(from, target_id, "marker")?;
                        uncertain_paint[2] = uncertain_paint[2].max(c);
                        uncertain_paint[3] = uncertain_paint[3].max(c);
                        uncertain_paint[4] = uncertain_paint[4].max(c);
                    }
                }
                "marker-start" => {
                    if let Some(target_id) = extract_func_iri(value, false) {
                        let c = self.resource_segs(from, target_id, "marker")?;
                        uncertain_paint[2] = uncertain_paint[2].max(c);
                    }
                }
                "marker-mid" => {
                    if let Some(target_id) = extract_func_iri(value, false) {
                        let c = self.resource_segs(from, target_id, "marker")?;
                        uncertain_paint[3] = uncertain_paint[3].max(c);
                    }
                }
                "marker-end" => {
                    if let Some(target_id) = extract_func_iri(value, false) {
                        let c = self.resource_segs(from, target_id, "marker")?;
                        uncertain_paint[4] = uncertain_paint[4].max(c);
                    }
                }
                "clip-path" => {
                    if let Some(target_id) = extract_func_iri(value, false) {
                        let c = self.resource_segs(from, target_id, "clipPath")?;
                        uncertain_effects[0] = uncertain_effects[0].max(c);
                    }
                }
                "mask" => {
                    if let Some(target_id) = extract_func_iri(value, false) {
                        let c = self.resource_segs(from, target_id, "mask")?;
                        uncertain_effects[1] = uncertain_effects[1].max(c);
                    }
                }
                "filter" => {
                    let mut c = 0u64;
                    for target_id in extract_filter_iris(value) {
                        c = c.saturating_add(self.resource_segs(from, target_id, "filter")?);
                    }
                    uncertain_effects[2] = uncertain_effects[2].max(c);
                }
                _ => {}
            }
            Ok(())
        }

        /// Resolves effective inheritable paint/marker costs and non-inheritable effect costs for
        /// `node`, mirroring `usvg`'s `parse_svg_element` order: presentation attributes, then
        /// specificity-sorted `simplecss` stylesheet rules, then inline `style="..."`.
        fn resolve_element_props(
            &mut self,
            node: roxmltree::Node<'a, 'input>,
            inherited: InheritedCosts,
            parent_effects: ParentEffects,
        ) -> Result<(InheritedCosts, ParentEffects), SvgError> {
            if !self.has_resources {
                return Ok((InheritedCosts::default(), ParentEffects::default()));
            }
            let id = node.id();
            let mut own_paint = InheritedCosts::default();
            let mut own_effects = ParentEffects::default();
            let mut uncertain_paint = [0u64; 5];
            let mut uncertain_effects = [0u64; 3];

            // 1. Presentation attributes in namespaces `usvg` reads.
            for attr in node.attributes() {
                if !is_usvg_attr_ns(attr.namespace()) {
                    continue;
                }
                self.apply_prop(
                    id,
                    attr.name(),
                    attr.value(),
                    false,
                    true,
                    &inherited,
                    &parent_effects,
                    &mut own_paint,
                    &mut own_effects,
                )?;
            }

            // 2. `<style>` rules in `simplecss`'s specificity/source order.
            for rule in self.relevant_rules {
                match selector_matches(node, &rule.selector) {
                    MatchResult::NotMatched => {}
                    MatchResult::Matched => {
                        for decl in &rule.declarations {
                            self.apply_prop(
                                id,
                                decl.name,
                                decl.value,
                                decl.important,
                                false,
                                &inherited,
                                &parent_effects,
                                &mut own_paint,
                                &mut own_effects,
                            )?;
                        }
                    }
                    MatchResult::Exhausted => {
                        // Step cap reached: keep any referenced resource cost conservatively
                        // without letting an uncertain declaration clear an earlier resource.
                        for decl in &rule.declarations {
                            self.apply_uncertain_decl(
                                id,
                                decl.name,
                                decl.value,
                                &mut uncertain_paint,
                                &mut uncertain_effects,
                            )?;
                        }
                    }
                }
            }

            // 3. Inline `style="..."` declarations parsed by `simplecss::DeclarationTokenizer`.
            if let Some(style_val) = node.attribute("style") {
                for decl in simplecss::DeclarationTokenizer::from(style_val) {
                    self.apply_prop(
                        id,
                        decl.name,
                        decl.value,
                        decl.important,
                        false,
                        &inherited,
                        &parent_effects,
                        &mut own_paint,
                        &mut own_effects,
                    )?;
                }
            }

            let effective_paint = InheritedCosts {
                fill: merge_slot(own_paint.fill, inherited.fill, uncertain_paint[0]),
                stroke: merge_slot(own_paint.stroke, inherited.stroke, uncertain_paint[1]),
                marker_start: merge_slot(
                    own_paint.marker_start,
                    inherited.marker_start,
                    uncertain_paint[2],
                ),
                marker_mid: merge_slot(
                    own_paint.marker_mid,
                    inherited.marker_mid,
                    uncertain_paint[3],
                ),
                marker_end: merge_slot(
                    own_paint.marker_end,
                    inherited.marker_end,
                    uncertain_paint[4],
                ),
            };
            let effective_effects = ParentEffects {
                clip_path: merge_slot(own_effects.clip_path, None, uncertain_effects[0]),
                mask: merge_slot(own_effects.mask, None, uncertain_effects[1]),
                filter: merge_slot(own_effects.filter, None, uncertain_effects[2]),
            };
            Ok((effective_paint, effective_effects))
        }

        /// Costs `node` and its subtree under the inherited values `inherited`.
        ///
        /// `via_use` is set when `node` is the target of a `<use>`: `usvg` places a copy of the
        /// target under the `<use>`, so even a `<symbol>` target inherits from it. A `<use>`
        /// costs its target under [`InheritedCosts::as_outer`] placeholders and charges each of
        /// its own values only to the shapes counted as inheriting it (see [`OuterCounts`]).
        fn visit(
            &mut self,
            node: roxmltree::Node<'a, 'input>,
            inherited: InheritedCosts,
            parent_effects: ParentEffects,
            via_use: bool,
        ) -> Result<SegMetrics, SvgError> {
            self.steps = self.steps.saturating_add(1);
            if self.steps.is_multiple_of(4096) {
                rustyprint_dom::budget::check_deadline();
            }
            if self.stripped_nodes.contains(&node.id()) || self.open.contains(&node.id()) {
                return Ok(SegMetrics::default());
            }
            let tag = node.tag_name().name();
            // Resource definitions and `<symbol>` do not inherit paint from their lexical parent,
            // though their own attributes and matching CSS rules do apply to their children.
            let resets = resource_kind(tag).is_some() || (tag == "symbol" && !via_use);
            let (inherited, parent_effects) = if resets {
                (InheritedCosts::default(), ParentEffects::default())
            } else {
                (inherited, parent_effects)
            };
            // Costs under placeholder contexts depend only on the node and the context, so they
            // are cached by both: a target is costed once per distinct context however many
            // `<use>` elements reference it.
            let cacheable =
                inherited.is_outer_placeholder() && parent_effects == ParentEffects::default();
            let key = (node.id(), inherited);
            if cacheable && let Some(&cached) = self.memo.get(&key) {
                return Ok(cached);
            }

            self.open.insert(node.id());
            let refs = self.node_refs.get(&node.id());
            let (costs, effects) = self.resolve_element_props(node, inherited, parent_effects)?;

            let slot_cost = |slot: Option<PropSlot>| slot.map_or(0, |s| s.cost);
            let is_outer = |slot: Option<PropSlot>| slot.is_some_and(|s| s.outer);

            let own = segments::of_element(node, self.bounds);
            let mut total = own;
            let mut outer = OuterCounts::default();
            let is_markable = matches!(
                tag,
                "path" | "polyline" | "polygon" | "line" | "rect" | "circle" | "ellipse"
            );
            let is_shape = is_markable || matches!(tag, "text" | "tspan" | "textPath");

            if is_markable && own > 0 {
                let subpaths = segments::subpaths_of_element(node);
                let vertices = own.max(2);
                total = total
                    .saturating_add(subpaths.saturating_mul(slot_cost(costs.marker_start)))
                    .saturating_add(subpaths.saturating_mul(slot_cost(costs.marker_end)))
                    .saturating_add(vertices.saturating_mul(slot_cost(costs.marker_mid)));
                if is_outer(costs.marker_start) {
                    outer.marker_start = subpaths;
                }
                if is_outer(costs.marker_end) {
                    outer.marker_end = subpaths;
                }
                if is_outer(costs.marker_mid) {
                    outer.marker_mid = vertices;
                }
            }

            if is_shape {
                total = total
                    .saturating_add(slot_cost(costs.fill))
                    .saturating_add(slot_cost(costs.stroke));
                outer.fill = u64::from(is_outer(costs.fill));
                outer.stroke = u64::from(is_outer(costs.stroke));
            }

            total = total
                .saturating_add(slot_cost(effects.mask))
                .saturating_add(slot_cost(effects.clip_path))
                .saturating_add(slot_cost(effects.filter));

            if let Some(refs) = refs {
                if tag == "feImage"
                    && let Some(href_id) = refs.href.as_deref()
                    && let Some(&target) = self
                        .link_id_map
                        .get(href_id)
                        .or_else(|| self.id_map.get(href_id))
                    && !self.broken_edges.contains(&(node.id(), target.id()))
                {
                    let tm = self.visit(
                        target,
                        InheritedCosts::default(),
                        ParentEffects::default(),
                        false,
                    )?;
                    total = total.saturating_add(tm.segments);
                }
                if matches!(tag, "pattern" | "filter")
                    && node.first_element_child().is_none()
                    && let Some(href_id) = refs.href.as_deref()
                {
                    total = total.saturating_add(self.resource_segs(node.id(), href_id, tag)?);
                }
                if tag == "use"
                    && let Some(href_id) = refs.href.as_deref()
                    && let Some(&target) = self.id_map.get(href_id)
                {
                    let tm =
                        self.visit(target, costs.as_outer(), ParentEffects::default(), true)?;
                    // Each value of this `<use>` reaches only the target shapes inheriting it.
                    total = total
                        .saturating_add(tm.segments)
                        .saturating_add(tm.outer.cost_under(&costs));
                    // Values this `<use>` itself inherits from above an enclosing target.
                    outer.add_passed_through(&tm.outer, &costs);
                }
            }

            if total > self.limits.path_segments {
                self.open.remove(&node.id());
                return Err(over(SvgLimit::PathSegments, self.limits.path_segments));
            }

            // Descend into children (`<defs>` never passes inherited paint to referenced targets).
            let (child_costs, child_effects) = if tag == "defs" {
                (InheritedCosts::default(), ParentEffects::default())
            } else {
                (costs, effects)
            };
            for child in node.children().filter(roxmltree::Node::is_element) {
                let cm = self.visit(child, child_costs, child_effects, false)?;
                total = total.saturating_add(cm.segments);
                if resource_kind(child.tag_name().name()).is_none()
                    && !matches!(child.tag_name().name(), "defs" | "symbol")
                {
                    outer.add(&cm.outer);
                }
                if total > self.limits.path_segments {
                    self.open.remove(&node.id());
                    return Err(over(SvgLimit::PathSegments, self.limits.path_segments));
                }
            }

            self.open.remove(&node.id());
            let metrics = SegMetrics {
                segments: total,
                outer,
            };
            if cacheable {
                self.memo.insert(key, metrics);
            }
            Ok(metrics)
        }
    }

    let mut counter = SegCounter {
        bounds,
        id_map,
        link_id_map,
        resource_map,
        node_refs,
        has_resources,
        relevant_rules: &relevant_rules,
        stripped_nodes,
        broken_edges,
        limits,
        memo: HashMap::new(),
        open: HashSet::new(),
        steps: 0,
    };

    let root = counter.visit(
        xml.root_element(),
        InheritedCosts::default(),
        ParentEffects::default(),
        false,
    )?;
    Ok(root.segments)
}

#[cfg(test)]
mod tests {
    use super::*;
    use resvg::usvg;

    fn usvg_segments(svg: &str) -> u64 {
        fn count(group: &usvg::Group) -> u64 {
            group
                .children()
                .iter()
                .map(|child| match child {
                    usvg::Node::Group(g) => count(g),
                    usvg::Node::Path(p) => p.data().segments().count() as u64,
                    usvg::Node::Image(_) | usvg::Node::Text(_) => 0,
                })
                .sum()
        }
        let tree = usvg::Tree::from_str(svg, &usvg::Options::default()).unwrap();
        count(tree.root())
    }

    /// Like [`usvg_segments`], but also counts each pattern tile once for every path it paints:
    /// the node tree alone never shows pattern content, which lives in the paint.
    fn usvg_segments_with_patterns(svg: &str) -> u64 {
        fn paint(paint: Option<&usvg::Paint>) -> u64 {
            match paint {
                Some(usvg::Paint::Pattern(pattern)) => count(pattern.root()),
                Some(
                    usvg::Paint::Color(_)
                    | usvg::Paint::LinearGradient(_)
                    | usvg::Paint::RadialGradient(_),
                )
                | None => 0,
            }
        }
        fn count(group: &usvg::Group) -> u64 {
            group
                .children()
                .iter()
                .map(|child| match child {
                    usvg::Node::Group(g) => count(g),
                    usvg::Node::Path(p) => (p.data().segments().count() as u64)
                        .saturating_add(paint(p.fill().map(usvg::Fill::paint)))
                        .saturating_add(paint(p.stroke().map(usvg::Stroke::paint))),
                    usvg::Node::Image(_) | usvg::Node::Text(_) => 0,
                })
                .sum()
        }
        let tree = usvg::Tree::from_str(svg, &usvg::Options::default()).unwrap();
        count(tree.root())
    }

    fn estimated_segments(svg: &str) -> u64 {
        let xml = roxmltree::Document::parse(svg).unwrap();
        let bounds = segments::Bounds::of(&xml);
        let limits = SvgLimits::default();
        check(&xml, &bounds, &limits).unwrap().expanded_segments
    }

    #[test]
    fn start_and_end_markers_inherited_through_use_never_undercount_usvg() {
        let marker_path = "L1 1".repeat(50);
        for (label, use_attrs) in [
            ("marker-start on use", "marker-start='url(#dot)'"),
            ("marker-end on use", "marker-end='url(#dot)'"),
            ("marker shorthand on use", "marker='url(#dot)'"),
            ("CSS marker shorthand on use", "style='marker: url(#dot)'"),
            (
                "marker-start and marker-end on use",
                "marker-start='url(#dot)' marker-end='url(#dot)'",
            ),
        ] {
            let uses = format!("<use href='#line' {use_attrs}/>").repeat(10);
            let svg = format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>\
                   <defs>\
                     <marker id='dot' markerWidth='4' markerHeight='4' viewBox='0 0 10 10'>\
                       <path d='M0 0{marker_path}' fill='none' stroke='red'/>\
                     </marker>\
                     <path id='line' d='M0 0 L4 1' fill='none' stroke='blue'/>\
                   </defs>\
                   {uses}\
                 </svg>"
            );
            let actual = usvg_segments(&svg);
            let est = estimated_segments(&svg);
            assert!(
                est >= actual,
                "{label}: estimate {est} < usvg actual {actual}"
            );
        }

        // Also test marker-start and marker-end inherited from an ancestor `<g>` onto `<use>`
        // across all 7 markable basic shapes (including multi-subpath `<path>`).
        for attr in ["marker-start='url(#dot)'", "marker-end='url(#dot)'"] {
            let svg = format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>\
                   <defs>\
                     <marker id='dot' markerWidth='4' markerHeight='4' viewBox='0 0 10 10'>\
                       <path d='M0 0{marker_path}' fill='none' stroke='red'/>\
                     </marker>\
                     <g id='grp'>\
                       <path d='M0 0 L4 1 M5 0 L9 1' fill='none' stroke='blue'/>\
                       <line x1='0' y1='0' x2='5' y2='5' stroke='blue'/>\
                       <polyline points='0,0 2,2 4,0' fill='none' stroke='blue'/>\
                       <polygon points='0,0 4,0 2,4' fill='none' stroke='blue'/>\
                       <rect x='0' y='0' width='4' height='4' fill='none' stroke='blue'/>\
                       <circle cx='5' cy='5' r='3' fill='none' stroke='blue'/>\
                       <ellipse cx='5' cy='5' rx='4' ry='2' fill='none' stroke='blue'/>\
                     </g>\
                   </defs>\
                   <g {attr}>\
                     <use href='#grp'/><use href='#grp'/><use href='#grp'/>\
                   </g>\
                 </svg>"
            );
            let actual = usvg_segments(&svg);
            let est = estimated_segments(&svg);
            assert!(
                est >= actual,
                "ancestor {attr}: estimate {est} < usvg actual {actual}"
            );
        }
    }

    #[test]
    fn stylesheet_selector_estimates_never_undercount_usvg() {
        let marker_def = "<defs>\
            <marker id='arrow' markerWidth='4' markerHeight='4' refX='3' refY='2' orient='auto'>\
              <path d='M0 0 L4 2 L0 4 Z' fill='#2468a0'/>\
            </marker>\
          </defs>";

        // Helper wrapping a style and body in a small SVG with the 4-segment arrow marker.
        let wrap = |style: &str, body: &str| {
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='60' viewBox='0 0 120 60'>\
                   <style>{style}</style>\
                   {marker_def}\
                   {body}\
                 </svg>"
            )
        };

        let three_escaped_paths = "\
            <path data-label='East\\West' d='M10 15 H105' stroke='#2468a0' fill='none'/>\
            <path data-label='East\\West' d='M10 30 H105' stroke='#2468a0' fill='none'/>\
            <path data-label='East\\West' d='M10 45 H105' stroke='#2468a0' fill='none'/>";

        let cases: &[(&str, &str, &str)] = &[
            // Type selector
            (
                "type selector",
                "path { marker-end: url(#arrow) }",
                "<path d='M0 10 H80' stroke='#2468a0' fill='none'/>\
                 <path d='M0 20 H80' stroke='#2468a0' fill='none'/>",
            ),
            // Universal selector
            (
                "universal selector",
                "* { marker-end: url(#arrow) }",
                "<path d='M0 10 H80' stroke='#2468a0' fill='none'/>\
                 <path d='M0 20 H80' stroke='#2468a0' fill='none'/>",
            ),
            // ID selector (two paths inside a matched group so marker-end is inherited by both)
            (
                "id selector",
                "#target { marker-end: url(#arrow) }",
                "<g id='target'>\
                   <path d='M0 10 H80' stroke='#2468a0' fill='none'/>\
                   <path d='M0 20 H80' stroke='#2468a0' fill='none'/>\
                 </g>\
                 <path id='other' d='M0 30 H80' stroke='#2468a0' fill='none'/>",
            ),
            // Class selector (space-separated and tab-separated)
            (
                "class selector space-separated",
                ".hit { marker-end: url(#arrow) }",
                "<path class='a hit b' d='M0 10 H80' stroke='#2468a0' fill='none'/>\
                 <path class='a hit b' d='M0 20 H80' stroke='#2468a0' fill='none'/>\
                 <path class='miss' d='M0 30 H80' stroke='#2468a0' fill='none'/>",
            ),
            (
                "class selector tab-separated",
                ".hit { marker-end: url(#arrow) }",
                "<path class='a&#9;hit' d='M0 10 H80' stroke='#2468a0' fill='none'/>\
                 <path class='a&#9;hit' d='M0 20 H80' stroke='#2468a0' fill='none'/>",
            ),
            // Attribute forms and operators
            (
                "attr exists",
                "path[data-k] { marker-end: url(#arrow) }",
                "<path data-k='' d='M0 10 H80' stroke='#2468a0' fill='none'/>\
                 <path data-k='x' d='M0 20 H80' stroke='#2468a0' fill='none'/>\
                 <path d='M0 30 H80' stroke='#2468a0' fill='none'/>",
            ),
            (
                "attr exact unquoted",
                "path[data-k=hit] { marker-end: url(#arrow) }",
                "<path data-k='hit' d='M0 10 H80' stroke='#2468a0' fill='none'/>\
                 <path data-k='hit' d='M0 20 H80' stroke='#2468a0' fill='none'/>",
            ),
            (
                "attr exact double-quoted",
                "path[data-k=\"hit\"] { marker-end: url(#arrow) }",
                "<path data-k='hit' d='M0 10 H80' stroke='#2468a0' fill='none'/>\
                 <path data-k='hit' d='M0 20 H80' stroke='#2468a0' fill='none'/>",
            ),
            (
                "attr exact single-quoted",
                "path[data-k='hit'] { marker-end: url(#arrow) }",
                "<path data-k='hit' d='M0 10 H80' stroke='#2468a0' fill='none'/>\
                 <path data-k='hit' d='M0 20 H80' stroke='#2468a0' fill='none'/>",
            ),
            (
                "attr includes word",
                "path[data-k~=hit] { marker-end: url(#arrow) }",
                "<path data-k='a hit b' d='M0 10 H80' stroke='#2468a0' fill='none'/>\
                 <path data-k='hit' d='M0 20 H80' stroke='#2468a0' fill='none'/>",
            ),
            (
                "attr includes empty value",
                "path[data-k~=\"\"] { marker-end: url(#arrow) }",
                "<path data-k='' d='M0 10 H80' stroke='#2468a0' fill='none'/>\
                 <path data-k='a  b' d='M0 20 H80' stroke='#2468a0' fill='none'/>",
            ),
            (
                "attr includes tab inside token",
                "path[data-k~=\"a\tb\"] { marker-end: url(#arrow) }",
                "<path data-k='a&#9;b' d='M0 10 H80' stroke='#2468a0' fill='none'/>\
                 <path data-k='a&#9;b' d='M0 20 H80' stroke='#2468a0' fill='none'/>",
            ),
            (
                "attr dash-match",
                "path[data-k|=en] { marker-end: url(#arrow) }",
                "<path data-k='en' d='M0 10 H80' stroke='#2468a0' fill='none'/>\
                 <path data-k='en-US' d='M0 20 H80' stroke='#2468a0' fill='none'/>",
            ),
            (
                "attr prefix/suffix/substring/flag not narrowed",
                "path[data-k^=\"en\"], path[data-k$=\"US\"], path[data-k*=\"n-\"], path[data-k=\"en\" i] { marker-end: url(#arrow) }",
                "<path data-k='en-US' d='M0 10 H80' stroke='#2468a0' fill='none'/>\
                 <path data-k='en-US' d='M0 20 H80' stroke='#2468a0' fill='none'/>",
            ),
            // Quoting and escapes
            (
                "quoted attr with backslash (double quotes)",
                "path[data-label=\"East\\West\"] { marker-end: url(#arrow) }",
                three_escaped_paths,
            ),
            (
                "quoted attr with backslash (single quotes)",
                "path[data-label='East\\West'] { marker-end: url(#arrow) }",
                three_escaped_paths,
            ),
            (
                "quoted attr with hex escape sequence",
                "path[data-label=\"a\\62 c\"] { marker-end: url(#arrow) }",
                "<path data-label='a\\62 c' d='M0 10 H80' stroke='#2468a0' fill='none'/>\
                 <path data-label='a\\62 c' d='M0 20 H80' stroke='#2468a0' fill='none'/>",
            ),
            (
                "quoted attr with escaped quote",
                "path[data-label=\"a\\\"b\"] { marker-end: url(#arrow) }",
                "<path data-label='a\\\"b' d='M0 10 H80' stroke='#2468a0' fill='none'/>\
                 <path data-label='a\\\"b' d='M0 20 H80' stroke='#2468a0' fill='none'/>",
            ),
            (
                "quoted attr with trailing double backslash",
                "path[data-label=\"a\\\\\"] { marker-end: url(#arrow) }",
                "<path data-label='a\\\\' d='M0 10 H80' stroke='#2468a0' fill='none'/>\
                 <path data-label='a\\\\' d='M0 20 H80' stroke='#2468a0' fill='none'/>",
            ),
            (
                "escaped ident in class and id",
                "path.\\68 it, #\\61 { marker-end: url(#arrow) }",
                "<path id='a' class='hit' d='M0 10 H80' stroke='#2468a0' fill='none'/>\
                 <path class='hit' d='M0 20 H80' stroke='#2468a0' fill='none'/>",
            ),
            // Letter case
            (
                "letter case type/id/class/attr/pseudo",
                "PATH, #Hit, .Hit, path[data-K=\"Hit\"], path:FIRST-CHILD { marker-end: url(#arrow) }",
                "<path id='Hit' class='Hit' data-K='Hit' d='M0 10 H80' stroke='#2468a0' fill='none'/>\
                 <path class='Hit' data-K='Hit' d='M0 20 H80' stroke='#2468a0' fill='none'/>",
            ),
            // Pseudo-classes
            (
                "first-child pseudo-class",
                "path:first-child { marker-end: url(#arrow) }",
                "<g><path d='M0 10 H80' stroke='#2468a0' fill='none'/>\
                 <path d='M0 20 H80' stroke='#2468a0' fill='none'/></g>\
                 <g><path d='M0 30 H80' stroke='#2468a0' fill='none'/></g>",
            ),
            (
                "unsupported pseudo-classes",
                "path:hover, path:lang(en), path:not(.miss), path:is(.hit) { marker-end: url(#arrow) }",
                "<path class='hit' d='M0 10 H80' stroke='#2468a0' fill='none'/>\
                 <path class='hit' d='M0 20 H80' stroke='#2468a0' fill='none'/>",
            ),
            // Combinators
            (
                "descendant combinator",
                "g.wrap path { marker-end: url(#arrow) }",
                "<g class='wrap'><g>\
                   <path d='M0 10 H80' stroke='#2468a0' fill='none'/>\
                   <path d='M0 20 H80' stroke='#2468a0' fill='none'/>\
                 </g></g>",
            ),
            (
                "child combinator",
                "g.wrap > path { marker-end: url(#arrow) }",
                "<g class='wrap'>\
                   <path d='M0 10 H80' stroke='#2468a0' fill='none'/>\
                   <path d='M0 20 H80' stroke='#2468a0' fill='none'/>\
                 </g>",
            ),
            (
                "next-sibling combinator",
                "rect + path { marker-end: url(#arrow) }",
                "<rect width='5' height='5'/><path d='M0 10 H80' stroke='#2468a0' fill='none'/>\
                 <rect width='5' height='5'/><path d='M0 20 H80' stroke='#2468a0' fill='none'/>",
            ),
            (
                "subsequent-sibling combinator",
                "rect ~ path { marker-end: url(#arrow) }",
                "<rect width='5' height='5'/><g/>\
                 <path d='M0 10 H80' stroke='#2468a0' fill='none'/>\
                 <path d='M0 20 H80' stroke='#2468a0' fill='none'/>",
            ),
            (
                "comments inside compound and around combinator",
                "g /*c*/ path/*c*/.hit { marker-end: url(#arrow) }",
                "<g>\
                   <path class='hit' d='M0 10 H80' stroke='#2468a0' fill='none'/>\
                   <path class='hit' d='M0 20 H80' stroke='#2468a0' fill='none'/>\
                 </g>",
            ),
        ];

        let mut failures = Vec::new();
        for (label, style, body) in cases {
            let svg = wrap(style, body);
            let actual = usvg_segments(&svg);
            let est = estimated_segments(&svg);
            if est < actual {
                failures.push(format!("{label}: estimate {est} < usvg actual {actual}"));
            }
        }
        assert!(
            failures.is_empty(),
            "selector estimate undercounted usvg:\n{}",
            failures.join("\n")
        );

        // Verify narrowing still excludes non-matching shapes for supported selectors.
        let non_matching = wrap(
            "path[data-label=\"North\"] { marker-end: url(#arrow) }",
            "<path data-label='South' d='M10 15 H105' stroke='#2468a0' fill='none'/>\
             <path data-label='South' d='M10 30 H105' stroke='#2468a0' fill='none'/>\
             <path data-label='South' d='M10 45 H105' stroke='#2468a0' fill='none'/>",
        );
        assert_eq!(usvg_segments(&non_matching), 6);
        assert_eq!(estimated_segments(&non_matching), 10);
    }

    fn checked_and_actual_segments(svg: &str) -> (u64, u64, Option<String>) {
        let xml = roxmltree::Document::parse(svg).unwrap();
        let limits = SvgLimits::default();
        let report = super::super::guard::check_tree_full(&xml, &limits).unwrap();
        let effective = report.stripped_xml.as_deref().unwrap_or(svg);
        let actual = usvg_segments(effective);
        (report.usage.path_segments, actual, report.stripped_xml)
    }

    #[test]
    fn rewritten_svg_selector_estimates_never_undercount_usvg() {
        let cases = [
            (
                "tab in class attribute after script strip",
                "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='55'>\
                   <style>.hit {marker-end:url(#arrow)}</style>\
                   <defs><marker id='arrow' markerWidth='5' markerHeight='5' viewBox='0 0 5 5' refX='4' refY='2'>\
                     <path class='hit&#9;second' d='M0 0 L4 2 L0 4 Z' fill='red'/>\
                   </marker></defs>\
                   <g><script/><path class='hit&#9;second' d='M10 10 H75' stroke='blue'/></g>\
                   <g><script/><path class='hit&#9;second' d='M10 20 H75' stroke='blue'/></g>\
                   <g><script/><path class='hit&#9;second' d='M10 30 H75' stroke='blue'/></g>\
                 </svg>",
            ),
            (
                "first-child after removed script sibling",
                "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='55'>\
                   <style>g > path:first-child {marker-end:url(#arrow)}</style>\
                   <defs><marker id='arrow' markerWidth='5' markerHeight='5' viewBox='0 0 5 5' refX='4' refY='2'>\
                     <path d='M0 0 L4 2 L0 4 Z' fill='red'/>\
                   </marker></defs>\
                   <g><script/><path d='M10 10 H75' stroke='blue'/></g>\
                   <g><script/><path d='M10 20 H75' stroke='blue'/></g>\
                   <g><script/><path d='M10 30 H75' stroke='blue'/></g>\
                 </svg>",
            ),
            (
                "adjacent-sibling after removed script sibling",
                "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='55'>\
                   <style>rect + path {marker-end:url(#arrow)}</style>\
                   <defs><marker id='arrow' markerWidth='5' markerHeight='5' viewBox='0 0 5 5' refX='4' refY='2'>\
                     <path d='M0 0 L4 2 L0 4 Z' fill='red'/>\
                   </marker></defs>\
                   <rect width='3' height='3'/><script/><path d='M10 10 H75' stroke='blue'/>\
                   <rect width='3' height='3'/><script/><path d='M10 20 H75' stroke='blue'/>\
                   <rect width='3' height='3'/><script/><path d='M10 30 H75' stroke='blue'/>\
                 </svg>",
            ),
        ];

        let mut failures = Vec::new();
        for (label, svg) in cases {
            let (est, actual, stripped) = checked_and_actual_segments(svg);
            assert!(stripped.is_some(), "{label}: expected SVG to be rewritten");
            if est < actual {
                failures.push(format!("{label}: estimate {est} < usvg actual {actual}"));
            }
        }
        assert!(
            failures.is_empty(),
            "rewritten SVG estimates undercounted usvg:\n{}",
            failures.join("\n")
        );
    }

    #[test]
    fn strip_xml_preserves_attribute_whitespace_values() {
        let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>\
                     <script/>\
                     <path id='p' class='a&#9;b' data-nl='line1&#10;line2' \
                           data-cr='x&#13;y' data-crlf='u&#13;&#10;v' \
                           data-mix='&#9;lead&#10;mid&#13;tail&#9;' d='M0 0 H10'/>\
                   </svg>";
        let before_xml = roxmltree::Document::parse(svg).unwrap();
        let report =
            super::super::guard::check_tree_full(&before_xml, &SvgLimits::default()).unwrap();
        let rewritten = report
            .stripped_xml
            .expect("SVG with <script/> must be rewritten");
        let after_xml = roxmltree::Document::parse(&rewritten).unwrap();

        let before_path = before_xml
            .descendants()
            .find(|n| n.attribute("id") == Some("p"))
            .unwrap();
        let after_path = after_xml
            .descendants()
            .find(|n| n.attribute("id") == Some("p"))
            .unwrap();

        for attr in ["class", "data-nl", "data-cr", "data-crlf", "data-mix"] {
            assert_eq!(
                after_path.attribute(attr),
                before_path.attribute(attr),
                "attribute `{attr}` changed meaning across rewrite:\nrewritten={rewritten}"
            );
        }
    }

    #[test]
    fn stylesheet_comparison_table_matches_usvg_on_original_and_rewritten_svgs() {
        let defs = "<defs>\
            <marker id='arrow' markerWidth='4' markerHeight='4' refX='3' refY='2' orient='auto'>\
              <path d='M0 0 L4 2 L0 4 Z' fill='#2468a0'/>\
            </marker>\
            <pattern id='pat' width='10' height='10' patternUnits='userSpaceOnUse'>\
              <path d='M0 0 L5 5 L10 0 L5 10 Z' fill='none' stroke='#aa3344'/>\
            </pattern>\
          </defs>";

        let wrap = |style_block: &str, body: &str| {
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='120' height='80' viewBox='0 0 120 80'>\
                   {style_block}\
                   {defs}\
                   {body}\
                 </svg>"
            )
        };

        // Every selector form `simplecss` accepts, several it rejects, rule order, specificity,
        // `!important`, inheritance, and shapes reached through `<use>` (including `<symbol>`).
        let table: &[(&str, &str, &str)] = &[
            (
                "type selector",
                "<style>path { marker-end: url(#arrow) }</style>",
                "<path d='M0 10 H80' stroke='#2468a0' fill='none'/>\
                 <path d='M0 20 H80' stroke='#2468a0' fill='none'/>",
            ),
            (
                "universal selector",
                "<style>* { marker-end: url(#arrow) }</style>",
                "<path d='M0 10 H80' stroke='#2468a0' fill='none'/>",
            ),
            (
                "id and class selectors",
                "<style>#g1 .hit { marker-end: url(#arrow) }</style>",
                "<g id='g1'><path class='a hit b' d='M0 10 H80' stroke='#2468a0' fill='none'/>\
                 <path class='hit&#9;b' d='M0 20 H80' stroke='#2468a0' fill='none'/></g>",
            ),
            (
                "attribute exists, exact, includes, dash-match",
                "<style>\
                   path[data-e] { marker-start: url(#arrow) }\
                   path[data-eq=\"East\\West\"] { marker-end: url(#arrow) }\
                   path[data-inc~=\"\"] { marker-end: url(#arrow) }\
                   path[data-lang|=en] { marker-start: url(#arrow) }\
                 </style>",
                "<path data-e='' data-eq='East\\West' d='M0 10 H80' stroke='#2468a0' fill='none'/>\
                 <path data-inc='a  b' data-lang='en-US' d='M0 20 H80' stroke='#2468a0' fill='none'/>",
            ),
            (
                "first-child, child, descendant, adjacent sibling",
                "<style>\
                   g.outer > path:first-child { marker-end: url(#arrow) }\
                   rect + path { marker-start: url(#arrow) }\
                   g.outer path.deep { marker-mid: url(#arrow) }\
                 </style>",
                "<g class='outer'><path d='M0 10 H80' stroke='#2468a0' fill='none'/>\
                 <rect width='4' height='4'/><path class='deep' d='M0 20 L40 20 L80 20' stroke='#2468a0' fill='none'/></g>",
            ),
            (
                "simplecss-parsed inactive pseudo-classes",
                "<style>path:hover, path:link, path:visited, path:active, path:focus, path:lang(en) { marker-end: url(#arrow) }</style>",
                "<path lang='en' d='M0 10 H80' stroke='#2468a0' fill='none'/>",
            ),
            (
                "simplecss-rejected selectors",
                "<style>\
                   path[data-k^=\"a\"] { marker-end: url(#arrow) }\
                   path[data-k$=\"z\"] { marker-end: url(#arrow) }\
                   path[data-k*=\"m\"] { marker-end: url(#arrow) }\
                   path[data-k=\"a\" i] { marker-end: url(#arrow) }\
                   rect ~ path { marker-end: url(#arrow) }\
                   path:not(.x) { marker-end: url(#arrow) }\
                   path:is(.y) { marker-end: url(#arrow) }\
                   path:FIRST-CHILD { marker-end: url(#arrow) }\
                 </style>",
                "<rect width='4' height='4'/><g/><path class='y' data-k='amz' d='M0 10 H80' stroke='#2468a0' fill='none'/>",
            ),
            (
                "rule order and specificity override",
                "<style>\
                   .plain { marker-end: none }\
                   path { marker-end: url(#arrow) }\
                   path.on { marker-end: url(#arrow) }\
                 </style>",
                "<path class='plain' d='M0 10 H80' stroke='#2468a0' fill='none'/>\
                 <path class='plain on' d='M0 20 H80' stroke='#2468a0' fill='none'/>",
            ),
            (
                "important beats later normal and later important (usvg precedence)",
                "<style>\
                   path { marker-end: url(#arrow) !important }\
                   .plain { marker-end: none }\
                   #p2 { marker-end: none !important }\
                 </style>",
                "<path class='plain' d='M0 10 H80' stroke='#2468a0' fill='none'/>\
                 <path id='p2' style='marker-end: none' d='M0 20 H80' stroke='#2468a0' fill='none'/>",
            ),
            (
                "marker shorthand with override and important",
                "<style>\
                   path.a { marker: url(#arrow); marker-end: none }\
                   path.b { marker-end: url(#arrow) !important }\
                   path.b { marker: none }\
                 </style>",
                "<path class='a' d='M0 10 L40 10 L80 10' stroke='#2468a0' fill='none'/>\
                 <path class='b' d='M0 20 L40 20 L80 20' stroke='#2468a0' fill='none'/>",
            ),
            (
                "multiple style elements and non-css style type ignored",
                "<style>path { marker-end: none }</style>\
                 <style type='text/css'>path { marker-end: url(#arrow) }</style>\
                 <style type='text/plain'>path { marker-end: none !important }</style>",
                "<path d='M0 10 H80' stroke='#2468a0' fill='none'/>",
            ),
            (
                "inherited values and explicit inherit keyword",
                "<style>\
                   .grp { marker-end: url(#arrow) !important }\
                   .child { marker-end: inherit; marker-end: none }\
                 </style>",
                "<g class='grp'>\
                   <path d='M0 10 H80' stroke='#2468a0' fill='none'/>\
                   <path class='child' d='M0 20 H80' stroke='#2468a0' fill='none'/>\
                 </g>",
            ),
            (
                "standalone symbol styled via stylesheet and reached through use",
                "<style>symbol.marked { marker-end: url(#arrow) }</style>",
                "<symbol id='sym' class='marked'><path d='M10 0 H75' stroke='#2468a0' fill='none'/></symbol>\
                 <use href='#sym' y='10'/><use href='#sym' y='20'/><use href='#sym' y='30'/>",
            ),
            (
                "shapes reached through use with group, use, and target id rules",
                "<style>\
                   g.outer { marker-start: url(#arrow) }\
                   use.marked { marker-end: url(#arrow) }\
                   #seg2 { marker-end: url(#arrow) }\
                 </style>",
                "<defs>\
                   <path id='seg1' d='M10 0 H75' stroke='#2468a0' fill='none'/>\
                   <path id='seg2' d='M10 0 H75' stroke='#2468a0' fill='none'/>\
                 </defs>\
                 <g class='outer'><use class='marked' href='#seg1' y='10'/></g>\
                 <use href='#seg2' y='20'/><use href='#seg2' y='30'/>",
            ),
        ];

        let mut failures = Vec::new();
        for (label, style_block, body) in table {
            let unrewritten = wrap(style_block, body);
            let (est, actual, stripped) = checked_and_actual_segments(&unrewritten);
            assert!(
                stripped.is_none(),
                "{label} (unrewritten): unexpected strip"
            );
            if est < actual {
                failures.push(format!(
                    "{label} (unrewritten): estimate {est} < usvg actual {actual}"
                ));
            }

            let rewritten = wrap(style_block, &format!("<script/>{body}"));
            let (est_r, actual_r, stripped_r) = checked_and_actual_segments(&rewritten);
            assert!(stripped_r.is_some(), "{label} (rewritten): expected strip");
            if est_r < actual_r {
                failures.push(format!(
                    "{label} (rewritten): estimate {est_r} < usvg actual {actual_r}"
                ));
            }
        }
        assert!(
            failures.is_empty(),
            "comparison table undercounted usvg:\n{}",
            failures.join("\n")
        );

        // Ordinary charts using selectors `simplecss` rejects or overrides must NOT be over-charged
        // to the point of refusal.
        let tile = "L1 1".repeat(1_100);
        let cells: String = (0..1_950)
            .map(|i| {
                format!(
                    "<rect class='reading' data-series='observed' x='{}' y='{}' width='4' height='4'/>",
                    (i % 65) * 5,
                    (i / 65) * 5
                )
            })
            .collect();
        for (label, css) in [
            (
                "prefix selector rejected by simplecss",
                ".reading { fill: #2680ad } [data-series^=\"legend\"] { fill: url(#hatch) } .legend { fill: url(#hatch) }",
            ),
            (
                "general sibling and :not rejected by simplecss",
                ".reading { fill: #2680ad } rect ~ rect { fill: url(#hatch) } rect:not(.legend) { fill: url(#hatch) } .legend { fill: url(#hatch) }",
            ),
            (
                "overridden base pattern rule",
                "rect { fill: url(#hatch) } .reading { fill: #2680ad } .legend { fill: url(#hatch) }",
            ),
        ] {
            let chart = format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='330' height='185'>\
                   <style>{css}</style>\
                   <defs><pattern id='hatch' width='18' height='18' patternUnits='userSpaceOnUse'>\
                     <path d='M0 0{tile}' fill='none' stroke='#92394e'/>\
                   </pattern></defs>\
                   <g>{cells}<rect class='legend' data-series='legend-modelled' x='5' y='159' width='64' height='16'/></g>\
                 </svg>"
            );
            let xml = roxmltree::Document::parse(&chart).unwrap();
            let report = super::super::guard::check_tree_full(&xml, &SvgLimits::default())
                .unwrap_or_else(|e| panic!("{label}: ordinary chart must not be refused: {e}"));
            assert!(
                report.usage.path_segments < 100_000,
                "{label}: ordinary chart over-charged at {} segments",
                report.usage.path_segments
            );
        }
    }

    #[test]
    fn duplicate_resource_ids_never_undercount_usvg() {
        // Duplicate `id`: in `usvg`, `doc.links` (used by `url(#id)`) is last-wins among
        // recognized SVG elements, whereas `<use>` `id_map` is first-wins.
        let dup_cases = [
            (
                "non-marker element shares id before marker",
                "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='55'>\
                   <defs>\
                     <g id='arrow'/>\
                     <marker id='arrow' markerWidth='5' markerHeight='5' viewBox='0 0 5 5'>\
                       <path d='M0 0 L4 2 L0 4 Z' fill='red'/>\
                     </marker>\
                   </defs>\
                   <path d='M10 10 H75' stroke='blue' marker-end='url(#arrow)'/>\
                   <path d='M10 20 H75' stroke='blue' marker-end='url(#arrow)'/>\
                 </svg>",
            ),
            (
                "empty marker shares id before detailed marker",
                "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='55'>\
                   <defs>\
                     <marker id='arrow' markerWidth='5' markerHeight='5'/>\
                     <marker id='arrow' markerWidth='5' markerHeight='5' viewBox='0 0 5 5'>\
                       <path d='M0 0 L4 2 L0 4 Z' fill='red'/>\
                     </marker>\
                   </defs>\
                   <path d='M10 10 H75' stroke='blue' marker-end='url(#arrow)'/>\
                   <path d='M10 20 H75' stroke='blue' marker-end='url(#arrow)'/>\
                 </svg>",
            ),
            (
                "unknown element after marker does not shadow marker in doc.links",
                "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='55'>\
                   <defs>\
                     <marker id='arrow' markerWidth='5' markerHeight='5' viewBox='0 0 5 5'>\
                       <path d='M0 0 L4 2 L0 4 Z' fill='red'/>\
                     </marker>\
                     <unknown id='arrow'/>\
                   </defs>\
                   <path d='M10 10 H75' stroke='blue' marker-end='url(#arrow)'/>\
                   <path d='M10 20 H75' stroke='blue' marker-end='url(#arrow)'/>\
                 </svg>",
            ),
        ];
        for (label, svg) in dup_cases {
            let (est, actual, _) = checked_and_actual_segments(svg);
            assert!(
                est >= actual,
                "{label}: estimate {est} < usvg actual {actual}"
            );
        }
    }

    /// Matching `nomatch g path` against a path nested in `depth` groups tries every group
    /// ancestor as the `g` and walks from each to the root looking for `nomatch`: about
    /// `depth * depth / 2` steps, which exceeds the step cap at 40 groups but not at 10.
    const SHALLOW_GROUPS: usize = 10;
    const DEEP_GROUPS: usize = 40;

    fn deep_groups(depth: usize, inner: &str) -> String {
        format!("{}{inner}{}", "<g>".repeat(depth), "</g>".repeat(depth))
    }

    #[test]
    fn selector_match_reports_step_cap_exhaustion() {
        let sheet = simplecss::StyleSheet::parse("nomatch g path { marker-end: url(#arrow) }");
        let [rule] = sheet.rules.as_slice() else {
            panic!("expected one rule, got {}", sheet.rules.len());
        };
        let match_at_depth = |depth: usize| {
            let svg = format!(
                "<svg xmlns='http://www.w3.org/2000/svg'>{}</svg>",
                deep_groups(depth, "<path id='p' d='M0 0 H1'/>")
            );
            let xml = roxmltree::Document::parse(&svg).unwrap();
            let path = xml
                .descendants()
                .find(|n| n.attribute("id") == Some("p"))
                .unwrap();
            selector_matches(path, &rule.selector)
        };
        assert!(
            match_at_depth(SHALLOW_GROUPS) == MatchResult::NotMatched,
            "a shallow non-matching selector must not exhaust the step cap"
        );
        assert!(
            match_at_depth(DEEP_GROUPS) == MatchResult::Exhausted,
            "backtracking past the step cap must report exhaustion"
        );
    }

    /// A rule whose match ran out of steps is charged as if it matched: removing the step cap
    /// could only make it match or not match, and the estimate must cover both.
    #[test]
    fn exhausted_selector_match_is_charged_as_matching() {
        let svg_with = |css: &str| {
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='55'>\
                   <style>{css}</style>\
                   <defs><marker id='arrow' markerWidth='5' markerHeight='5' viewBox='0 0 5 5'>\
                     <path d='M0 0 L4 2 L0 4 Z' fill='red'/>\
                   </marker></defs>\
                   {}\
                 </svg>",
                deep_groups(
                    DEEP_GROUPS,
                    "<path d='M10 10 H75' stroke='blue'/><path d='M10 20 H75' stroke='blue'/>"
                )
            )
        };
        let exhausted = estimated_segments(&svg_with("nomatch g path { marker-end: url(#arrow) }"));
        let matched = estimated_segments(&svg_with("g path { marker-end: url(#arrow) }"));
        let absent = estimated_segments(&svg_with(""));
        assert!(
            matched > absent,
            "control: a matching marker rule must be charged ({matched} vs {absent})"
        );
        assert_eq!(
            exhausted, matched,
            "an exhausted rule must be charged as matching (absent rule: {absent})"
        );
    }

    /// Each `url()` in a filter list adds its filter's cost once per filtered element.
    #[test]
    fn each_filter_in_a_filter_list_is_charged() {
        let big_path = "L1 1".repeat(20);
        let svg_with = |filter: &str| {
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>\
                   <style>.f {{ filter: {filter} }}</style>\
                   <defs>\
                     <path id='big' d='M0 0{big_path}' fill='none' stroke='blue'/>\
                     <filter id='f1'><feImage href='#big'/></filter>\
                     <filter id='f2'><feImage href='#big'/></filter>\
                   </defs>\
                   <rect class='f' width='10' height='10'/>\
                   <rect class='f' x='20' width='10' height='10'/>\
                 </svg>"
            )
        };
        let none = estimated_segments(&svg_with("none"));
        let one = estimated_segments(&svg_with("blur(1px) url(#f1)"));
        let both = estimated_segments(&svg_with("blur(1px) url(#f1) url(#f2)"));
        // Each filter draws `#big` (21 segments) for each of the two rectangles.
        let per_filter = 2 * 21;
        assert_eq!(one, none + per_filter, "first filter: {none} -> {one}");
        assert_eq!(both, one + per_filter, "second filter: {one} -> {both}");
    }

    /// A later recognised element of another kind that reuses a marker's `id` hides the marker
    /// from `usvg`, which then draws no marker. The estimate keeps the marker charge: it may be
    /// higher than the converted count here, never lower.
    #[test]
    fn later_resource_id_of_another_kind_estimates_not_lower_than_usvg() {
        let lines = "<path d='M10 10 H75' stroke='blue' marker-end='url(#arrow)'/>\
                     <path d='M10 20 H75' stroke='blue' marker-end='url(#arrow)'/>";
        let marker = "<marker id='arrow' markerWidth='5' markerHeight='5' viewBox='0 0 5 5'>\
                        <path d='M0 0 L4 2 L0 4 Z' fill='red'/>\
                      </marker>";
        let shadowed = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='55'>\
               <defs>{marker}<g id='arrow'/></defs>{lines}\
             </svg>"
        );
        let (est, actual, _) = checked_and_actual_segments(&shadowed);
        assert_eq!(actual, 4, "usvg must resolve `#arrow` to the later group");
        assert!(
            est >= actual,
            "shadowed marker id: estimate {est} < usvg actual {actual}"
        );
    }

    /// Paint and markers reaching a `<use>` target by inheritance are charged only to target
    /// shapes that inherit them under `usvg`'s rules, and never lower than `usvg` converts.
    #[test]
    fn inherited_paint_and_markers_across_use_charge_only_inheriting_shapes() {
        #[derive(Clone, Copy, Debug)]
        enum How {
            Attribute,
            Rule,
            Inline,
        }
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Target {
            Symbol,
            Group,
            Shape,
            NestedUse,
        }
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Override {
            OnShape,
            OnIntermediate,
            Absent,
            Inherit,
        }

        // Returns the attribute text for an element and appends any style-sheet rule it needs.
        fn declare(how: How, class: &str, prop: &str, value: &str, css: &mut String) -> String {
            match how {
                How::Attribute => format!(" {prop}='{value}'"),
                How::Rule => {
                    css.push_str(&format!(".{class} {{ {prop}: {value} }} "));
                    format!(" class='{class}'")
                }
                How::Inline => format!(" style='{prop}: {value}'"),
            }
        }

        #[allow(clippy::too_many_arguments)]
        fn build(
            prop: &str,
            bind_value: Option<&str>,
            override_value: &str,
            bind_how: How,
            on_ancestor: bool,
            target: Target,
            shape: Override,
            override_how: How,
        ) -> String {
            let mut css = String::new();
            let bind = bind_value.map_or_else(String::new, |v| {
                declare(bind_how, "bind", prop, v, &mut css)
            });
            let (on_shape, on_inter) = match shape {
                Override::OnShape => (
                    declare(override_how, "ov", prop, override_value, &mut css),
                    String::new(),
                ),
                Override::OnIntermediate => (
                    String::new(),
                    declare(override_how, "ov", prop, override_value, &mut css),
                ),
                Override::Absent => (String::new(), String::new()),
                Override::Inherit => (
                    declare(override_how, "ov", prop, "inherit", &mut css),
                    String::new(),
                ),
            };
            let leaf =
                |id: &str| format!("<path{id} d='M0 5 L20 5 L40 5 L40 15 L0 15'{on_shape}/>");
            let target_def = match target {
                Target::Symbol => {
                    format!("<symbol id='t'><g{on_inter}>{}</g></symbol>", leaf(""))
                }
                Target::Group => format!("<g id='t'><g{on_inter}>{}</g></g>", leaf("")),
                Target::Shape => leaf(" id='t'"),
                Target::NestedUse => format!(
                    "{}<g id='t'><use href='#leaf'{on_inter}/></g>",
                    leaf(" id='leaf'")
                ),
            };
            let uses = if on_ancestor {
                format!("<g{bind}><use href='#t'/><use href='#t' y='20'/></g>")
            } else {
                format!("<use href='#t'{bind}/><use href='#t' y='20'{bind}/>")
            };
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='60' height='60'>\
                   <style>{css}</style>\
                   <defs>\
                     <pattern id='pat' width='10' height='10' patternUnits='userSpaceOnUse'>\
                       <path d='M0 0 L5 5 L10 0 L5 10 Z' fill='none' stroke='#aa3344'/>\
                     </pattern>\
                     <marker id='m' markerWidth='4' markerHeight='4' refX='2' refY='2'>\
                       <path d='M0 0 L4 2 L0 4 Z'/>\
                     </marker>\
                     {target_def}\
                   </defs>\
                   {uses}\
                 </svg>"
            )
        }

        let props = [
            ("fill", "url(#pat)", "#123456"),
            ("stroke", "url(#pat)", "#123456"),
            ("marker-start", "url(#m)", "none"),
            ("marker-mid", "url(#m)", "none"),
            ("marker-end", "url(#m)", "none"),
        ];
        let hows = [How::Attribute, How::Rule, How::Inline];
        let targets = [
            Target::Symbol,
            Target::Group,
            Target::Shape,
            Target::NestedUse,
        ];
        let overrides = [
            Override::OnShape,
            Override::OnIntermediate,
            Override::Absent,
            Override::Inherit,
        ];

        let mut failures = Vec::new();
        let mut cases = 0usize;
        for (prop, bind_value, override_value) in props {
            for bind_how in hows {
                for on_ancestor in [false, true] {
                    for target in targets {
                        for shape in overrides {
                            if target == Target::Shape && shape == Override::OnIntermediate {
                                continue;
                            }
                            for override_how in hows {
                                cases += 1;
                                let label = format!(
                                    "{prop} via {bind_how:?} on {}, target {target:?}, \
                                     {shape:?} via {override_how:?}",
                                    if on_ancestor {
                                        "ancestor of use"
                                    } else {
                                        "use"
                                    }
                                );
                                let svg = build(
                                    prop,
                                    Some(bind_value),
                                    override_value,
                                    bind_how,
                                    on_ancestor,
                                    target,
                                    shape,
                                    override_how,
                                );
                                let control = build(
                                    prop,
                                    None,
                                    override_value,
                                    bind_how,
                                    on_ancestor,
                                    target,
                                    shape,
                                    override_how,
                                );
                                let est = estimated_segments(&svg);
                                let actual = usvg_segments_with_patterns(&svg);
                                let control_est = estimated_segments(&control);
                                let control_actual = usvg_segments_with_patterns(&control);
                                if est < actual {
                                    failures.push(format!(
                                        "{label}: estimate {est} < usvg actual {actual}"
                                    ));
                                }
                                let overridden =
                                    matches!(shape, Override::OnShape | Override::OnIntermediate);
                                if overridden {
                                    if actual != control_actual {
                                        failures.push(format!(
                                            "{label}: usvg drew the inherited value \
                                             ({actual} vs {control_actual})"
                                        ));
                                    }
                                    if est != control_est {
                                        failures.push(format!(
                                            "{label}: overridden value charged \
                                             ({est} vs {control_est} without it)"
                                        ));
                                    }
                                } else {
                                    if est <= control_est {
                                        failures.push(format!(
                                            "{label}: inherited value not charged \
                                             ({est} vs {control_est} without it)"
                                        ));
                                    }
                                    if matches!(prop, "fill" | "stroke") {
                                        // usvg draws the tile once for each path the
                                        // inherited pattern paints: the converted count must
                                        // see it, and the charge must cover all of it.
                                        let tiles = actual.saturating_sub(control_actual);
                                        if tiles == 0 {
                                            failures.push(format!(
                                                "{label}: usvg count did not rise \
                                                 ({actual} vs {control_actual})"
                                            ));
                                        }
                                        let charge = est.saturating_sub(control_est);
                                        if charge < tiles {
                                            failures.push(format!(
                                                "{label}: charge {charge} below the \
                                                 {tiles} segments of tile applications"
                                            ));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(cases, 5 * 3 * 2 * 15 * 3);
        assert!(
            failures.is_empty(),
            "{} of {cases} inheritance cases failed:\n{}",
            failures.len(),
            failures.join("\n")
        );
    }

    /// An `!important` solid fill on `<use>` makes a target shape's `inherit` stick, so a later
    /// rule giving that shape a pattern is ignored by `usvg` and must not be charged.
    #[test]
    fn important_solid_fill_inherited_across_use_blocks_later_pattern() {
        let svg_with = |use_style: &str| {
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='60' height='60'>\
                   <style>.own {{ fill: url(#pat) }}</style>\
                   <defs>\
                     <pattern id='pat' width='10' height='10' patternUnits='userSpaceOnUse'>\
                       <path d='M0 0 L5 5 L10 0 L5 10 Z' fill='none' stroke='#aa3344'/>\
                     </pattern>\
                     <path id='t' class='own' fill='inherit' d='M0 5 L40 5 L40 15 L0 15'/>\
                   </defs>\
                   <use href='#t'{use_style}/><use href='#t' y='20'{use_style}/>\
                 </svg>"
            )
        };
        let important = svg_with(" style='fill: #123456 !important'");
        let normal = svg_with(" style='fill: #123456'");
        assert_eq!(
            usvg_segments_with_patterns(&important),
            8,
            "usvg keeps the inherited solid fill"
        );
        assert!(
            usvg_segments_with_patterns(&normal) > 8,
            "usvg draws the later pattern"
        );
        let (est_important, est_normal) =
            (estimated_segments(&important), estimated_segments(&normal));
        assert!(est_normal >= usvg_segments_with_patterns(&normal));
        assert!(
            est_important < est_normal,
            "pattern charged under an important inherited fill ({est_important} vs {est_normal})"
        );
        assert!(est_important >= usvg_segments_with_patterns(&important));
    }

    /// One target reached in the same SVG through `<use>` elements carrying `!important` and
    /// ordinary values is charged, for each `<use>`, what that `<use>` is charged alone.
    #[test]
    fn one_target_under_important_and_normal_values_is_charged_per_use() {
        let uses = [
            " style='fill: #123456 !important'",
            " fill='#123456'",
            " style='fill: url(#pat) !important'",
            " style='fill: url(#pat)'",
        ];
        let svg_with = |chosen: &[&str]| {
            let uses: String = chosen
                .iter()
                .enumerate()
                .map(|(i, attrs)| format!("<use href='#t' y='{}'{attrs}/>", i * 20))
                .collect();
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='60' height='100'>\
                   <style>.own {{ fill: url(#pat) }}</style>\
                   <defs>\
                     <pattern id='pat' width='10' height='10' patternUnits='userSpaceOnUse'>\
                       <path d='M0 0 L5 5 L10 0 L5 10 Z' fill='none' stroke='#aa3344'/>\
                     </pattern>\
                     <g id='t'><path class='own' fill='inherit' d='M0 0 H18 V18 H0 Z'/></g>\
                   </defs>\
                   {uses}\
                 </svg>"
            )
        };
        let none = svg_with(&[]);
        let (est_none, actual_none) = (
            estimated_segments(&none),
            usvg_segments_with_patterns(&none),
        );
        // The tile `M0 0 L5 5 L10 0 L5 10 Z` has five segments.
        let tile = 5;
        let mut charges = Vec::new();
        for attrs in uses {
            let alone = svg_with(&[attrs]);
            let charge = estimated_segments(&alone) - est_none;
            let converted = usvg_segments_with_patterns(&alone) - actual_none;
            assert!(
                charge >= converted,
                "{attrs}: charge {charge} < converted {converted}"
            );
            charges.push(charge);
        }
        // Only the important solid fill keeps the target path from the pattern.
        for (attrs, &charge) in uses.iter().zip(&charges).skip(1) {
            assert!(
                charge >= charges[0] + tile,
                "{attrs}: pattern not charged ({charge} vs {} for the path alone)",
                charges[0]
            );
        }
        let total: u64 = charges.iter().sum();
        let forward: Vec<&str> = uses.to_vec();
        let backward: Vec<&str> = uses.iter().rev().copied().collect();
        let interleaved = [uses[2], uses[0], uses[3], uses[1]];
        for order in [&forward[..], &backward[..], &interleaved[..]] {
            let svg = svg_with(order);
            let est = estimated_segments(&svg);
            assert_eq!(
                est - est_none,
                total,
                "uses {order:?}: each use must be charged as alone ({charges:?})"
            );
            assert!(est >= usvg_segments_with_patterns(&svg));
        }
    }
}
