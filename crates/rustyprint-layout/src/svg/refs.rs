//! Reference, script, event-handler, `<foreignObject>`, cycle, and `<use>` / `<marker>` /
//! `<pattern>` expansion checks on a parsed SVG document, run before `usvg` converts it.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};

use resvg::usvg::roxmltree;
use rustyprint_css::svg_urls::{
    CssRefKind, CssText, PrintMedia, features, print_media_of, scan_declarations, scan_stylesheet,
    scan_value,
};

use super::element::is_event_handler;
use super::error::{CyclicRefKind, ExternalRefKind, SvgError, SvgWarning};
use super::limits::{MAX_EFFECT_CHAIN_DEPTH, SvgLimit, SvgLimits};
use super::segments;

/// Result of checking references, scripts, `<foreignObject>`, cycles, and expansion bounds.
pub(crate) struct RefReport {
    pub warnings: Vec<SvgWarning>,
    pub use_elements: u64,
    pub expanded_segments: u64,
    pub expanded_text_chars: u64,
    pub max_text_chunk_chars: u64,
    pub effective_depth: usize,
    /// Sanitized XML with `<foreignObject>`, `<script>`, external `<a>`, cycle-closing `<use>`,
    /// `on*` event handlers and the text of style sheets whose `media` print excludes removed,
    /// when any were present.
    pub stripped_xml: Option<String>,
}

struct Pass1Data<'a, 'input> {
    stripped_nodes: HashSet<roxmltree::NodeId>,
    strip_event_handlers: bool,
    /// Whether a colour is written as `rebeccapurple`, which the SVG library does not know, and
    /// is rewritten ([`recolored`]).
    recolor: bool,
    /// First-wins `id -> node` map (mirrors `usvg`'s `id_map` used by `<use href="#id">`).
    id_map: HashMap<&'a str, roxmltree::Node<'a, 'input>>,
    /// Last-wins `id -> node` map for SVG-namespace non-`<style>` elements (mirrors `usvg`'s
    /// `doc.links` used by `<feImage href="#id">`).
    link_id_map: HashMap<&'a str, roxmltree::Node<'a, 'input>>,
    /// Last-wins `(id, tag) -> node` map for recognized resource elements (`pattern`, `mask`,
    /// `clipPath`, `filter`, `marker`), mirroring `usvg`'s `doc.links` without allowing unknown
    /// elements to shadow a resource.
    resource_map: HashMap<(&'a str, &'a str), roxmltree::Node<'a, 'input>>,
    /// Every element carrying each `id` that more than one element carries, in document
    /// order. Lookups of these ids charge the costliest candidate instead of following
    /// usvg's choice (see [`check_expanded_segments`]).
    duplicates: HashMap<&'a str, Vec<roxmltree::Node<'a, 'input>>>,
    node_refs: HashMap<roxmltree::NodeId, ElementRefs>,
    has_resources: bool,
    has_preserve_on_use: bool,
}

fn scan_pass1<'a, 'input>(
    xml: &'a roxmltree::Document<'input>,
    warnings: &mut WarningSet,
) -> Pass1Data<'a, 'input> {
    let mut stripped_nodes = HashSet::new();
    let mut strip_event_handlers = false;
    let mut recolor = false;
    let mut id_map: HashMap<&'a str, roxmltree::Node<'a, 'input>> = HashMap::new();
    let mut link_id_map: HashMap<&'a str, roxmltree::Node<'a, 'input>> = HashMap::new();
    let mut resource_map: HashMap<(&'a str, &'a str), roxmltree::Node<'a, 'input>> = HashMap::new();
    let mut carriers: HashMap<&'a str, Vec<roxmltree::Node<'a, 'input>>> = HashMap::new();
    let mut node_refs: HashMap<roxmltree::NodeId, ElementRefs> = HashMap::new();
    let mut has_resources = false;
    let mut has_preserve_on_use = false;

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
        // A style sheet whose `media` print output excludes is not applied, as in page CSS.
        // Its text is left out and the element kept, so that selectors match as before; the
        // text gives no warning and is not recoloured.
        let sheet_left_out = is_style_sheet(node)
            && node
                .attribute("media")
                .is_some_and(|media| print_media_of(media) == PrintMedia::Excluded);
        if sheet_left_out {
            stripped_nodes.extend(node.children().filter(|c| c.is_text()).map(|c| c.id()));
        }

        let mut refs = ElementRefs::default();
        let mut href_unprefixed = false;
        // The inline style usvg splits: the first `style` in any namespace.
        let usvg_style = usvg_attr(node, "style");
        let mut style_attr_refs: Vec<(String, String)> = Vec::new();
        let mut strip_this = false;
        for attr in node.attributes() {
            let name = attr.name();
            if !recolor && is_usvg_attr_ns(attr.namespace()) {
                recolor = recolored(name, attr.value()).is_some();
            }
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
                    if val.starts_with('#') {
                        // Mirror `usvg`: only unprefixed `href` and `xlink:href` resolve, and
                        // unprefixed `href` takes precedence regardless of attribute order. The
                        // `id` is the one `svgtypes::IRI` reads from the value as written
                        // ([`href_id`]); it can only succeed on a value whose trimmed form
                        // starts with `#`.
                        if let Some(id) = href_id(attr.value())
                            && (is_unprefixed || (is_xlink && !href_unprefixed))
                        {
                            refs.href = Some(id.to_owned());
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
                // The style usvg reads, and any other in a namespace it reads attributes from,
                // which can only add references. Each declaration is split as usvg splits it
                // (`simplecss`), and its references are parsed as usvg parses that property
                // ([`property_ids`]).
                if usvg_style == Some(attr) || is_usvg_attr_ns(attr.namespace()) {
                    for decl in simplecss::DeclarationTokenizer::from(attr.value()) {
                        for id in property_ids(decl.name, decl.value) {
                            style_attr_refs.push((decl.name.to_owned(), id.to_owned()));
                        }
                    }
                }
                // External references, for the warnings only.
                for css_ref in scan_declarations(attr.value()) {
                    if !css_ref.url.is_empty() && !css_ref.url.starts_with('#') {
                        warnings.push(SvgWarning::ExternalReference {
                            kind: ExternalRefKind::StyleUrl,
                            target: css_ref.url,
                        });
                    }
                }
            } else if is_url_presentation_attr(name) {
                // References, parsed as usvg parses this property ([`property_ids`]).
                if is_usvg_attr_ns(attr.namespace()) {
                    for id in property_ids(name, attr.value()) {
                        refs.record_property(name, id);
                    }
                }
                // External references, for the warnings only.
                for url in scan_value(attr.value()) {
                    if !url.is_empty() && !url.starts_with('#') {
                        warnings.push(SvgWarning::ExternalReference {
                            kind: ExternalRefKind::PresentationUrl,
                            target: url,
                        });
                    }
                }
            }
        }
        // A reference in the inline style replaces the presentation attribute's reference for
        // the same property, whatever their order, as usvg resolves the property from the style
        // (`svgtree/parse.rs` `insert_attribute`). Each property keeps one reference, so the
        // presentation attribute's is no longer recorded; a declaration that names no
        // reference leaves it in place.
        for (prop, id) in style_attr_refs {
            refs.record_property(&prop, &id);
        }

        if strip_this {
            stripped_nodes.insert(node.id());
            skip_above_depth = Some(depth);
            continue;
        }

        // usvg resolves a `<use>` through a map of the first `id` of each element by local name
        // alone, in any namespace (`svgtree/parse.rs` `parse`), which this mirrors.
        if let Some(id) = node.attribute("id")
            && !id.is_empty()
        {
            id_map.entry(id).or_insert(node);
        }
        // Every `id` this element carries, as usvg reads one: unprefixed (its `id_map`) or in a
        // namespace it reads attributes from (its `doc.links`).
        let mut carried: Vec<&'a str> = Vec::new();
        for attr in node.attributes() {
            if attr.name() == "id"
                && is_usvg_attr_ns(attr.namespace())
                && !attr.value().is_empty()
                && !carried.contains(&attr.value())
            {
                carried.push(attr.value());
            }
        }
        for id in carried {
            carriers.entry(id).or_default().push(node);
        }
        if matches!(node.tag_name().namespace(), None | Some(SVG_NS))
            && tag != "style"
            && let Some(id) = usvg_attr(node, "id").map(|a| a.value())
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
        if tag == "use"
            && !has_preserve_on_use
            && node
                .ancestors()
                .find_map(|a| a.attribute((XML_NS, "space")))
                .is_some_and(|v| v.trim() == "preserve")
        {
            has_preserve_on_use = true;
        }

        if tag == "style" && !sheet_left_out {
            let css: String = node
                .children()
                .filter(roxmltree::Node::is_text)
                .filter_map(|c| c.text())
                .collect();
            recolor |= node
                .children()
                .filter_map(|c| c.text())
                .any(|text| recolored_sheet(text).is_some());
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
                        if !css_ref.url.starts_with('#') {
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

    carriers.retain(|_, nodes| nodes.len() > 1);

    Pass1Data {
        stripped_nodes,
        strip_event_handlers,
        recolor,
        id_map,
        link_id_map,
        resource_map,
        duplicates: carriers,
        node_refs,
        has_resources,
        has_preserve_on_use,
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

    if !pass1.stripped_nodes.is_empty() || pass1.strip_event_handlers || pass1.recolor {
        let nodes_limit = u32::try_from(limits.nodes()).unwrap_or(u32::MAX);
        let mut clean = strip_xml(
            xml,
            &pass1.stripped_nodes,
            pass1.strip_event_handlers,
            pass1.recolor,
        );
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
                if !clean_pass1.stripped_nodes.is_empty()
                    || clean_pass1.strip_event_handlers
                    || clean_pass1.recolor
                {
                    Some(strip_xml(
                        &clean_xml,
                        &clean_pass1.stripped_nodes,
                        clean_pass1.strip_event_handlers,
                        clean_pass1.recolor,
                    ))
                } else {
                    let clean_bounds = segments::Bounds::of(&clean_xml);
                    check_resource_cycles(
                        &clean_xml,
                        &clean_pass1.id_map,
                        &clean_pass1.link_id_map,
                        &clean_pass1.resource_map,
                        &clean_pass1.duplicates,
                        &clean_pass1.node_refs,
                        &clean_pass1.stripped_nodes,
                        clean_pass1.has_resources,
                        &mut warnings,
                    )?;
                    let (expanded_segments, expanded_text_chars, max_text_chunk_chars) =
                        check_expanded_segments(
                            &clean_xml,
                            &clean_bounds,
                            &clean_pass1.id_map,
                            &clean_pass1.link_id_map,
                            &clean_pass1.resource_map,
                            &clean_pass1.duplicates,
                            &clean_pass1.node_refs,
                            clean_pass1.has_resources,
                            clean_pass1.has_preserve_on_use,
                            &clean_pass1.stripped_nodes,
                            limits,
                        )?;
                    drop(clean_pass1);
                    drop(clean_xml);
                    return Ok(RefReport {
                        warnings: warnings.into_vec(),
                        use_elements: clean_use.use_created,
                        expanded_segments,
                        expanded_text_chars,
                        max_text_chunk_chars,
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
    check_resource_cycles(
        xml,
        &pass1.id_map,
        &pass1.link_id_map,
        &pass1.resource_map,
        &pass1.duplicates,
        &pass1.node_refs,
        &pass1.stripped_nodes,
        pass1.has_resources,
        &mut warnings,
    )?;

    // Pass 4: expanded path-segment and text-character bounds accounting for `<use>`,
    // `<marker>`, `<pattern>`, `<mask>`, `<clipPath>`, `<filter>`/`<feImage>`, and `<tref>`.
    let (expanded_segments, expanded_text_chars, max_text_chunk_chars) = check_expanded_segments(
        xml,
        bounds,
        &pass1.id_map,
        &pass1.link_id_map,
        &pass1.resource_map,
        &pass1.duplicates,
        &pass1.node_refs,
        pass1.has_resources,
        pass1.has_preserve_on_use,
        &pass1.stripped_nodes,
        limits,
    )?;

    Ok(RefReport {
        warnings: warnings.into_vec(),
        use_elements: use_result.use_created,
        expanded_segments,
        expanded_text_chars,
        max_text_chunk_chars,
        effective_depth: use_result.effective_depth,
        stripped_xml: None,
    })
}

/// Serializes `xml` back into clean XML while omitting every element subtree and text in
/// `stripped_nodes` and every `on*` event-handler attribute when `strip_event_handlers` is set,
/// and, when `recolor` is set, with each `rebeccapurple` colour written as the SVG library
/// reads it ([`recolored`]).
fn strip_xml(
    xml: &roxmltree::Document,
    stripped_nodes: &HashSet<roxmltree::NodeId>,
    strip_event_handlers: bool,
    recolor: bool,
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
                if node.is_text() && stripped_nodes.contains(&node.id()) {
                    continue;
                }
                if node.is_text() {
                    if let Some(text) = node.text() {
                        let in_style = node
                            .parent_element()
                            .is_some_and(|parent| parent.tag_name().name() == "style");
                        match recolor.then(|| recolored_sheet(text)).flatten() {
                            Some(text) if in_style => escape_xml_text(&mut out, &text),
                            Some(_) | None => escape_xml_text(&mut out, text),
                        }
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
                    let value = recolor
                        .then(|| is_usvg_attr_ns(attr.namespace()))
                        .filter(|read| *read)
                        .and_then(|_| recolored(attr.name(), attr.value()));
                    escape_xml_attr(&mut out, value.as_deref().unwrap_or(attr.value()));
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

/// The colour the SVG library does not know by name: `rebeccapurple`, which CSS Color 4 and
/// browsers know and SVG's own colour table (`svgtypes`) lacks. It is written as this, the
/// same colour.
const REBECCAPURPLE: &str = "#663399";

/// The presentation attributes whose value is a colour or a paint.
fn is_color_attr(name: &str) -> bool {
    rustyprint_css::svg_urls::is_color_property(name)
}

/// The value of the attribute `name`, a colour presentation attribute or a `style`, with
/// each `rebeccapurple` keyword in a value written as [`REBECCAPURPLE`], as the CSS tokenizer
/// finds it; `None` where it has none.
fn recolored(name: &str, value: &str) -> Option<String> {
    let kind = match name {
        "style" => CssText::Declarations,
        _ if is_color_attr(name) => CssText::Value,
        _ => return None,
    };
    respell(value, kind)
}

/// The style sheet `css` with each `rebeccapurple` keyword in a declaration written as
/// [`REBECCAPURPLE`]; `None` where it has none.
fn recolored_sheet(css: &str) -> Option<String> {
    respell(css, CssText::Sheet)
}

fn respell(css: &str, kind: CssText) -> Option<String> {
    let spans = features(css, kind).rebeccapurple;
    if spans.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(css.len());
    let mut at = 0;
    for span in spans {
        out.push_str(css.get(at..span.start)?);
        out.push_str(REBECCAPURPLE);
        at = span.end;
    }
    out.push_str(css.get(at..)?);
    Some(out)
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
pub(super) fn style_texts(xml: &roxmltree::Document) -> Vec<String> {
    xml.descendants()
        .filter(|n| is_style_sheet(*n))
        .map(|n| {
            n.children()
                .filter(roxmltree::Node::is_text)
                .filter_map(|c| c.text())
                .collect()
        })
        .collect()
}

/// Whether `node` is a `<style>` element whose text `usvg` reads as CSS: with no `type`, an
/// empty `type`, or `text/css`.
pub(super) fn is_style_sheet(node: roxmltree::Node) -> bool {
    node.has_tag_name("style")
        && node
            .attribute("type")
            .is_none_or(|t| t.is_empty() || t.eq_ignore_ascii_case("text/css"))
}

/// Mirrors `usvg`'s `resolve_css` (`src/parser/svgtree/parse.rs`).
pub(super) fn resolve_css<'a>(texts: &'a [String]) -> simplecss::StyleSheet<'a> {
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
pub(super) enum MatchResult {
    Matched,
    NotMatched,
    Exhausted,
}

pub(super) fn selector_matches(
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

/// The `id` a same-document `href` names, as usvg reads it: `svgtypes::IRI` on the value as
/// written. It skips ASCII spaces before the `#`, takes everything up to the next U+0020 as the
/// `id` (tabs, newlines and other spaces included), and then allows only ASCII spaces
/// (`svgtree/parse.rs` `resolve_href`,
/// `svgtree/mod.rs` `node_attribute`). `None` where it rejects the value: then usvg follows
/// nothing.
pub(super) fn href_id(value: &str) -> Option<&str> {
    svgtypes::IRI::from_str(value).ok().map(|iri| iri.0)
}

/// The `id` a `url()` in `clip-path`, `mask` or a marker property names, as usvg reads it:
/// `svgtypes::FuncIRI` on the value as written (`svgtree/mod.rs` `node_attribute` and the
/// `FromValue` for `SvgNode`). `None` where it rejects the value.
pub(super) fn func_iri_id(value: &str) -> Option<&str> {
    svgtypes::FuncIRI::from_str(value).ok().map(|iri| iri.0)
}

/// The `id` the `url()` of a `fill` or `stroke` names, as usvg reads it: `svgtypes::Paint` on
/// the value as written, which also takes a fallback after the `url()` (`style.rs`
/// `convert_paint`). `None` where it rejects the value: usvg then paints black or nothing.
fn paint_id(value: &str) -> Option<&str> {
    match svgtypes::Paint::from_str(value) {
        Ok(svgtypes::Paint::FuncIRI(id, _)) => Some(id),
        Ok(
            svgtypes::Paint::None
            | svgtypes::Paint::Inherit
            | svgtypes::Paint::CurrentColor
            | svgtypes::Paint::Color(_)
            | svgtypes::Paint::ContextFill
            | svgtypes::Paint::ContextStroke,
        )
        | Err(_) => None,
    }
}

/// Every `id` a `filter` value list names, as usvg reads it: each `url()` that
/// `svgtypes::FilterValueListParser` yields before the first value it rejects. usvg converts
/// those in turn and, at a rejected value, drops the whole list (`filter.rs` `convert`); its
/// cycle check takes the same ones (`svgtree/parse.rs`, `flatten`). So charging each of them is
/// never lower than what it converts.
fn filter_ids(value: &str) -> impl Iterator<Item = &str> {
    svgtypes::FilterValueListParser::from(value)
        .map_while(Result::ok)
        .filter_map(|filter| match filter {
            svgtypes::FilterValue::Url(id) => Some(id),
            svgtypes::FilterValue::Blur(_)
            | svgtypes::FilterValue::DropShadow { .. }
            | svgtypes::FilterValue::Brightness(_)
            | svgtypes::FilterValue::Contrast(_)
            | svgtypes::FilterValue::Grayscale(_)
            | svgtypes::FilterValue::HueRotate(_)
            | svgtypes::FilterValue::Invert(_)
            | svgtypes::FilterValue::Opacity(_)
            | svgtypes::FilterValue::Saturate(_)
            | svgtypes::FilterValue::Sepia(_) => None,
        })
}

/// Every `id` the value of `property` names, each parsed as usvg parses that property:
/// [`paint_id`] for `fill` and `stroke`, [`filter_ids`] for `filter`, and [`func_iri_id`] for
/// `clip-path`, `mask`, `marker` and the marker properties. Nothing for any other property.
fn property_ids<'v>(property: &str, value: &'v str) -> Vec<&'v str> {
    match property {
        "fill" | "stroke" => paint_id(value).into_iter().collect(),
        "filter" => filter_ids(value).collect(),
        "clip-path" | "mask" | "marker" | "marker-start" | "marker-mid" | "marker-end" => {
            func_iri_id(value).into_iter().collect()
        }
        _ => Vec::new(),
    }
}

pub(super) const SVG_NS: &str = "http://www.w3.org/2000/svg";
const XLINK_NS: &str = "http://www.w3.org/1999/xlink";
const XML_NS: &str = "http://www.w3.org/XML/1998/namespace";

/// Whether `usvg` reads attributes in namespace `ns` (`svgtree/parse.rs`).
pub(super) fn is_usvg_attr_ns(ns: Option<&str>) -> bool {
    matches!(ns, None | Some(SVG_NS) | Some(XLINK_NS) | Some(XML_NS))
}

/// The attribute usvg reads as `name` on `node`, by its own rule for that name
/// (`svgtree/parse.rs` `parse_svg_element`):
/// - `style`: the first of that local name in any namespace, the one it splits into
///   declarations;
/// - `href`: the one in no namespace, else the one in the XLink namespace, in either order;
/// - any other: the first of that local name in a namespace usvg reads attributes from
///   ([`is_usvg_attr_ns`]). usvg keeps them in source order and reads the first
///   (`svgtree/mod.rs` `attribute`).
///
/// An attribute of the same local name in any other namespace is skipped, as usvg skips it.
/// This is the one source of that rule for the checks made before usvg reads an SVG.
pub(super) fn usvg_attr<'a, 'input>(
    node: roxmltree::Node<'a, 'input>,
    name: &str,
) -> Option<roxmltree::Attribute<'a, 'input>> {
    match name {
        "style" => node.attribute_node("style"),
        "href" => node
            .attributes()
            .find(|a| a.name() == "href" && a.namespace().is_none())
            .or_else(|| {
                node.attributes()
                    .find(|a| a.name() == "href" && a.namespace() == Some(XLINK_NS))
            }),
        _ => node
            .attributes()
            .find(|a| a.name() == name && is_usvg_attr_ns(a.namespace())),
    }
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
            let max_depth = self.limits.effective_depth();
            if depth > max_depth {
                return Err(over(SvgLimit::Depth, max_depth));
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
                if depth.saturating_sub(1).saturating_add(cached.height) > max_depth {
                    return Err(over(SvgLimit::Depth, max_depth));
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
            if depth.saturating_sub(1).saturating_add(height) > max_depth {
                return Err(over(SvgLimit::Depth, max_depth));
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

/// The elements usvg keeps when it builds its tree (`svgtree/names.rs`), apart from `<style>`,
/// which it drops. Text, comments, elements of other namespaces and all other tags are dropped.
const USVG_ELEMENTS: [&str; 52] = [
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
    "svg",
    "switch",
    "symbol",
    "text",
    "textPath",
    "tref",
    "tspan",
    "use",
];

/// The segments of one rectangle as usvg builds it for a clip path or background of its own
/// (`tiny_skia_path::PathBuilder::from_rect`: a move, three lines and a close).
const RECT_SEGMENTS: u64 = 5;

/// Whether `preserveAspectRatio` on an `<image>` or `<feImage>` slices, after which usvg clips the
/// image to its viewport (`image.rs` `convert_inner`). A value that does not parse is charged as
/// slicing when it names `slice`. One in a namespace usvg does not read is skipped, before or
/// after the one it reads.
fn slices(node: roxmltree::Node) -> bool {
    usvg_attr(node, "preserveAspectRatio").is_some_and(|a| a.value().contains("slice"))
}

/// Whether the `href` usvg reads on an `<feImage>` (an unprefixed `href` over `xlink:href`) is
/// present, not blank, and not a fragment `svgtypes::IRI` reads ([`href_id`]): usvg then draws
/// it as a raster or held image (`filter.rs` `convert_image_inner`), or draws nothing when it
/// cannot load it. A blank one is left out as before; usvg can load nothing from it.
fn fe_image_href_is_not_fragment(node: roxmltree::Node) -> bool {
    usvg_attr(node, "href")
        .map(|a| a.value())
        .is_some_and(|v| !v.trim().is_empty() && href_id(v).is_none())
}

/// Whether usvg keeps any child of `node` in its tree. A `<pattern>` or `<filter>` without such
/// a child takes the content of the one its `href` names (`paint_server.rs`
/// `find_pattern_with_children`, `filter.rs` `find_filter_with_primitives`).
fn has_usvg_children(node: roxmltree::Node) -> bool {
    node.children().any(|child| {
        child.is_element()
            && matches!(child.tag_name().namespace(), None | Some(SVG_NS))
            && USVG_ELEMENTS.contains(&child.tag_name().name())
    })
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
///
/// A gradient `href` cycle draws no path segments, and a resource whose own content (or own
/// inherited paint or marker) refers to itself is always left out by usvg at exactly that
/// reference, whatever order it walks in: both are left out with a warning, and the estimate
/// leaves the self-reference out too. Any other reference cycle, through any candidate of a
/// duplicated `id` and through presentation attributes, inline styles and style-sheet rules
/// alike, declines the document with [`SvgError::CyclicReference`]: which of its references
/// usvg leaves out depends on the order it meets them, so what it draws is not estimated.
#[allow(clippy::too_many_arguments)]
fn check_resource_cycles<'a, 'input>(
    xml: &'a roxmltree::Document<'input>,
    id_map: &HashMap<&'a str, roxmltree::Node<'a, 'input>>,
    link_id_map: &HashMap<&'a str, roxmltree::Node<'a, 'input>>,
    resource_map: &HashMap<(&'a str, &'a str), roxmltree::Node<'a, 'input>>,
    duplicates: &HashMap<&'a str, Vec<roxmltree::Node<'a, 'input>>>,
    node_refs: &HashMap<roxmltree::NodeId, ElementRefs>,
    stripped_nodes: &HashSet<roxmltree::NodeId>,
    has_resources: bool,
    warnings: &mut WarningSet,
) -> Result<(), SvgError> {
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

    // The same style-sheet rules the estimate resolves values through.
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

    let mut walk = ResourceWalk {
        id_map,
        link_id_map,
        resource_map,
        duplicates,
        node_refs,
        stripped_nodes,
        rules: &relevant_rules,
        state: HashMap::new(),
        groups: HashMap::new(),
        warnings,
    };

    for res in resources {
        if walk.state.contains_key(&res.id()) {
            continue;
        }
        walk.dfs(res)?;
    }
    Ok(())
}

/// The depth-first walk over resource references behind [`check_resource_cycles`].
struct ResourceWalk<'a, 'input, 'm, 'css, 'w> {
    id_map: &'m HashMap<&'a str, roxmltree::Node<'a, 'input>>,
    link_id_map: &'m HashMap<&'a str, roxmltree::Node<'a, 'input>>,
    resource_map: &'m HashMap<(&'a str, &'a str), roxmltree::Node<'a, 'input>>,
    duplicates: &'m HashMap<&'a str, Vec<roxmltree::Node<'a, 'input>>>,
    node_refs: &'m HashMap<roxmltree::NodeId, ElementRefs>,
    stripped_nodes: &'m HashSet<roxmltree::NodeId>,
    rules: &'m [&'css simplecss::Rule<'css>],
    state: HashMap<roxmltree::NodeId, VisitState>,
    /// The deepest chain among the candidates of a duplicated `id`, per expected kind.
    groups: HashMap<(&'a str, Option<&'static str>), VisitState>,
    warnings: &'w mut WarningSet,
}

/// The kind of reference that closed a cycle at `target`, reached from `from`.
fn cycle_kind(target: roxmltree::Node, from: roxmltree::Node) -> CyclicRefKind {
    resource_kind(target.tag_name().name())
        .or_else(|| resource_kind(from.tag_name().name()))
        .unwrap_or(CyclicRefKind::FeImage)
}

impl<'a, 'input> ResourceWalk<'a, 'input, '_, '_, '_> {
    fn dfs(&mut self, node: roxmltree::Node<'a, 'input>) -> Result<usize, SvgError> {
        rustyprint_dom::budget::check_deadline();
        self.state.insert(node.id(), VisitState::InProgress);
        let own = usize::from(resource_kind(node.tag_name().name()).is_some());
        let mut max_below = 0usize;

        let (edges, groups) = collect_resource_edges(
            node,
            self.id_map,
            self.link_id_map,
            self.resource_map,
            self.duplicates,
            self.node_refs,
            self.stripped_nodes,
            self.rules,
        );
        for (target_id, target_node) in edges {
            if target_node == node {
                // A reference to itself, which usvg leaves out.
                self.warnings.push(SvgWarning::CyclicReference {
                    kind: cycle_kind(target_node, node),
                    id: target_id,
                });
                continue;
            }
            match self.state.get(&target_node.id()).copied() {
                Some(VisitState::InProgress) => {
                    return Err(SvgError::CyclicReference {
                        kind: cycle_kind(target_node, node),
                        id: target_id,
                    });
                }
                Some(VisitState::Done(child_depth)) => {
                    max_below = max_below.max(child_depth);
                }
                None => {
                    let child_depth = self.dfs(target_node)?;
                    max_below = max_below.max(child_depth);
                }
            }
            if own.saturating_add(max_below) > MAX_EFFECT_CHAIN_DEPTH {
                return Err(over(SvgLimit::EffectDepth, MAX_EFFECT_CHAIN_DEPTH));
            }
        }
        // A duplicated `id` counts as deep as its deepest candidate, whichever one usvg
        // follows. Every candidate is walked, so a cycle through any of them is found.
        for (key, kind) in groups {
            let depth = self.group_depth(node, key, kind)?;
            max_below = max_below.max(depth);
            if own.saturating_add(max_below) > MAX_EFFECT_CHAIN_DEPTH {
                return Err(over(SvgLimit::EffectDepth, MAX_EFFECT_CHAIN_DEPTH));
            }
        }

        let total = own.saturating_add(max_below);
        self.state.insert(node.id(), VisitState::Done(total));
        Ok(total)
    }

    /// The deepest chain starting at any element carrying `key` that a reference from `from`
    /// expecting `kind` (any element for `None`) could reach. `from` itself is a
    /// self-reference, left out; any other candidate already being walked closes a cycle,
    /// which declines the document. Each candidate is walked once; a group met again while it
    /// is being walked only looks at its candidates' states.
    fn group_depth(
        &mut self,
        from: roxmltree::Node<'a, 'input>,
        key: &'a str,
        kind: Option<&'static str>,
    ) -> Result<usize, SvgError> {
        let cycle = |target: roxmltree::Node| SvgError::CyclicReference {
            kind: cycle_kind(target, from),
            id: key.to_owned(),
        };
        let first = match self.groups.get(&(key, kind)).copied() {
            Some(VisitState::Done(depth)) => return Ok(depth),
            Some(VisitState::InProgress) => false,
            None => true,
        };
        if first {
            self.groups.insert((key, kind), VisitState::InProgress);
        }
        let candidates: &[roxmltree::Node<'a, 'input>] =
            self.duplicates.get(key).map_or(&[], Vec::as_slice);
        let mut best = 0usize;
        for &candidate in candidates {
            rustyprint_dom::budget::check_deadline();
            let accepted = kind.is_none_or(|tag| {
                candidate.tag_name().name() == tag
                    && matches!(candidate.tag_name().namespace(), None | Some(SVG_NS))
            });
            if !accepted || self.stripped_nodes.contains(&candidate.id()) {
                continue;
            }
            if candidate == from {
                // A reference to itself, which usvg leaves out if it takes this candidate.
                self.warnings.push(SvgWarning::CyclicReference {
                    kind: cycle_kind(candidate, from),
                    id: key.to_owned(),
                });
                continue;
            }
            let depth = match self.state.get(&candidate.id()).copied() {
                Some(VisitState::InProgress) => return Err(cycle(candidate)),
                Some(VisitState::Done(depth)) => depth,
                None => self.dfs(candidate)?,
            };
            best = best.max(depth);
        }
        if first {
            self.groups.insert((key, kind), VisitState::Done(best));
        }
        Ok(best)
    }
}

/// Which of `clip-path`, `mask` and `filter` a declaration for `node` sets to `inherit`: a
/// presentation attribute, its inline style, or a matching (or step-capped) style-sheet rule.
/// usvg resolves such a value from the parent element (`svgtree/parse.rs` `resolve_inherit`).
fn effect_inherits(node: roxmltree::Node, rules: &[&simplecss::Rule<'_>]) -> [bool; 3] {
    let mut inherits = [false; 3];
    let mut note = |name: &str, value: &str| {
        if value.trim() == "inherit" {
            match name {
                "clip-path" => inherits[0] = true,
                "mask" => inherits[1] = true,
                "filter" => inherits[2] = true,
                _ => {}
            }
        }
    };
    for attr in node.attributes() {
        if is_usvg_attr_ns(attr.namespace()) {
            note(attr.name(), attr.value());
        }
    }
    for rule in rules {
        if selector_matches(node, &rule.selector) != MatchResult::NotMatched {
            for decl in &rule.declarations {
                note(decl.name, decl.value);
            }
        }
    }
    if let Some(style) = usvg_attr(node, "style") {
        for decl in simplecss::DeclarationTokenizer::from(style.value()) {
            note(decl.name, decl.value);
        }
    }
    inherits
}

/// The same-document references `node` makes through matching (or step-capped) style-sheet
/// rules: each declaration's property and the `id` it names. Several `url()`s in one `filter`
/// value are each listed.
fn style_sheet_refs<'v>(
    node: roxmltree::Node,
    rules: &[&simplecss::Rule<'v>],
) -> Vec<(&'v str, &'v str)> {
    let mut out = Vec::new();
    for rule in rules {
        if selector_matches(node, &rule.selector) == MatchResult::NotMatched {
            continue;
        }
        for decl in &rule.declarations {
            out.extend(
                property_ids(decl.name, decl.value)
                    .into_iter()
                    .map(|id| (decl.name, id)),
            );
        }
    }
    out
}

/// Collects direct outgoing resource/feImage targets of `root` (a resource definition or
/// `<feImage>` target), through presentation attributes, inline styles and style-sheet rules,
/// and through a clip path, mask or filter `root` sets to `inherit` from its ancestors.
///
/// Also returns, for each referenced `id` that more than one element carries, that `id` and
/// the kind expected, so the chain depth can follow every candidate.
#[allow(clippy::type_complexity, clippy::too_many_arguments)]
fn collect_resource_edges<'a, 'input>(
    root: roxmltree::Node<'a, 'input>,
    id_map: &HashMap<&'a str, roxmltree::Node<'a, 'input>>,
    link_id_map: &HashMap<&'a str, roxmltree::Node<'a, 'input>>,
    resource_map: &HashMap<(&'a str, &'a str), roxmltree::Node<'a, 'input>>,
    duplicates: &HashMap<&'a str, Vec<roxmltree::Node<'a, 'input>>>,
    node_refs: &HashMap<roxmltree::NodeId, ElementRefs>,
    stripped_nodes: &HashSet<roxmltree::NodeId>,
    rules: &[&simplecss::Rule<'_>],
) -> (
    Vec<(String, roxmltree::Node<'a, 'input>)>,
    Vec<(&'a str, Option<&'static str>)>,
) {
    let mut out = Vec::new();
    let mut groups: Vec<(&'a str, Option<&'static str>)> = Vec::new();
    let mut seen_groups: HashSet<(&'a str, Option<&'static str>)> = HashSet::new();
    let tag = root.tag_name().name();

    let mut push_target = |id: Option<&str>, expected_tag: Option<&'static str>| {
        let Some(id) = id else {
            return;
        };
        if let Some((&key, _)) = duplicates.get_key_value(id)
            && seen_groups.insert((key, expected_tag))
        {
            groups.push((key, expected_tag));
        }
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
    // The resource kind a property's `url()` names.
    let kind_of = |property: &str| match property {
        "fill" | "stroke" => Some("pattern"),
        "clip-path" => Some("clipPath"),
        "mask" => Some("mask"),
        "filter" => Some("filter"),
        "marker" | "marker-start" | "marker-mid" | "marker-end" => Some("marker"),
        _ => None,
    };
    // Every property reference `node` makes, from its attributes, inline style and matching
    // style-sheet rules, kept when `keep` accepts the property.
    let refs_of = |node: roxmltree::Node, keep: &dyn Fn(&str) -> bool| {
        let mut list: Vec<(&'static str, String)> = Vec::new();
        if let Some(refs) = node_refs.get(&node.id()) {
            for (property, id) in [
                ("fill", &refs.fill),
                ("stroke", &refs.stroke),
                ("clip-path", &refs.clip_path),
                ("mask", &refs.mask),
                ("filter", &refs.filter),
                ("marker", &refs.marker),
                ("marker-start", &refs.marker_start),
                ("marker-mid", &refs.marker_mid),
                ("marker-end", &refs.marker_end),
            ] {
                if let Some(id) = id
                    && keep(property)
                {
                    list.push((property, id.clone()));
                }
            }
        }
        for (property, id) in style_sheet_refs(node, rules) {
            if let Some(property) = [
                "fill",
                "stroke",
                "clip-path",
                "mask",
                "filter",
                "marker",
                "marker-start",
                "marker-mid",
                "marker-end",
            ]
            .into_iter()
            .find(|p| *p == property)
                && keep(property)
            {
                list.push((property, id.to_owned()));
            }
        }
        list
    };
    let all = |_: &str| true;
    // Paint and markers the content inherits from the resource element itself.
    let inherited = |property: &str| {
        matches!(
            property,
            "fill" | "stroke" | "marker" | "marker-start" | "marker-mid" | "marker-end"
        )
    };

    let root_keep: &dyn Fn(&str) -> bool = match tag {
        "pattern" => &inherited,
        "filter" => &|_: &str| false,
        "mask" => &|p: &str| p == "mask" || inherited(p),
        "clipPath" => &|p: &str| p == "clip-path",
        _ => &all,
    };
    for (property, id) in refs_of(root, root_keep) {
        push_target(Some(&id), kind_of(property));
    }
    // A clip path, mask or filter the root sets to `inherit` takes its parent's, up the
    // ancestors for as long as each sets it to `inherit` in turn, as the estimate resolves it.
    let mut scope = effect_inherits(root, rules);
    let mut ancestor = root.parent_element();
    while scope != [false; 3]
        && let Some(node) = ancestor
    {
        let wanted = |p: &str| match p {
            "clip-path" => scope[0],
            "mask" => scope[1],
            "filter" => scope[2],
            _ => false,
        };
        for (property, id) in refs_of(node, &|p: &str| wanted(p) && root_keep(p)) {
            push_target(Some(&id), kind_of(property));
        }
        let own = effect_inherits(node, rules);
        scope = [scope[0] && own[0], scope[1] && own[1], scope[2] && own[2]];
        ancestor = node.parent_element();
    }
    // A template is followed only where usvg takes its content.
    if let Some(refs) = node_refs.get(&root.id())
        && !has_usvg_children(root)
    {
        match tag {
            "pattern" => push_target(refs.href.as_deref(), Some("pattern")),
            "filter" => push_target(refs.href.as_deref(), Some("filter")),
            _ => {}
        }
    }

    // Walk content descendants (skipping nested resource definitions and `<defs>`), following
    // `<use>` references inside the resource.
    let mut stack: Vec<roxmltree::Node<'a, 'input>> = root
        .children()
        .filter(roxmltree::Node::is_element)
        .collect();
    let mut visited_sub = HashSet::new();
    let clip = |p: &str| p == "clip-path";
    let none = |_: &str| false;
    let content_keep: &dyn Fn(&str) -> bool = match tag {
        "clipPath" => &clip,
        "filter" => &none,
        _ => &all,
    };
    while let Some(desc) = stack.pop() {
        if stripped_nodes.contains(&desc.id()) || !visited_sub.insert(desc.id()) {
            continue;
        }
        let dtag = desc.tag_name().name();
        if dtag == "defs" || resource_kind(dtag).is_some() {
            continue;
        }
        for (property, id) in refs_of(desc, content_keep) {
            push_target(Some(&id), kind_of(property));
        }
        if let Some(refs) = node_refs.get(&desc.id()) {
            if tag == "filter" && dtag == "feImage" {
                push_target(refs.href.as_deref(), None);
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

    (out, groups)
}

// ---------------------------------------------------------------------------
// Pass 4: Path segments after `<use>`, `<marker>`, and `<pattern>` repetition
// ---------------------------------------------------------------------------

/// Which of the two paints a placeholder stands for, or a keyword names.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum PaintRef {
    Fill,
    Stroke,
}

/// The paint `context-fill` or `context-stroke` names, trimmed as `svgtypes` trims a paint.
fn context_keyword(value: &str) -> Option<PaintRef> {
    match value.trim() {
        "context-fill" => Some(PaintRef::Fill),
        "context-stroke" => Some(PaintRef::Stroke),
        _ => None,
    }
}

/// A count for each of the two paints of a context.
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
struct ContextCounts {
    fill: u64,
    stroke: u64,
}

impl ContextCounts {
    fn add(&mut self, paint: PaintRef, n: u64) {
        match paint {
            PaintRef::Fill => self.fill = self.fill.saturating_add(n),
            PaintRef::Stroke => self.stroke = self.stroke.saturating_add(n),
        }
    }

    fn sum(&self, other: &Self) -> Self {
        Self {
            fill: self.fill.saturating_add(other.fill),
            stroke: self.stroke.saturating_add(other.stroke),
        }
    }

    fn max(&self, other: &Self) -> Self {
        Self {
            fill: self.fill.max(other.fill),
            stroke: self.stroke.max(other.stroke),
        }
    }

    fn total(&self) -> u64 {
        self.fill.saturating_add(self.stroke)
    }
}

/// What a reference to a resource costs: its segments, and, for a marker, how many fill and
/// stroke uses in its content take `context-fill` and `context-stroke` from the shape the marker
/// is drawn on. Those are charged for each drawing by that shape's own paint.
#[derive(Clone, Copy, Default)]
struct Charge {
    segments: u64,
    text_chars: u64,
    context: ContextCounts,
}

impl Charge {
    fn max(self, other: Self) -> Self {
        Self {
            segments: self.segments.max(other.segments),
            text_chars: self.text_chars.max(other.text_chars),
            context: self.context.max(&other.context),
        }
    }
}

/// A resolved property value on an element (or inherited from an ancestor), mirroring `usvg`'s
/// stored attribute + `important` flag so `inherit` and `!important` precedence agree exactly.
///
/// `outer` marks a placeholder for a value of the element whose content is being costed: the
/// `<use>` whose target this is, or an ancestor outside a resource definition reached by
/// reference. Its cost is not known while costing that content (and is left out of `cost`), so
/// the shapes it reaches are counted in [`OuterCounts`] and the value's cost is charged for that
/// count afterwards.
///
/// `keyword` marks `context-fill` / `context-stroke`, and which paint of the context it takes.
/// `context` is, for a marker value, the marker's uses of the marked shape's paints (see
/// [`Charge`]).
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
struct PropSlot {
    cost: u64,
    text_chars: u64,
    important: bool,
    outer: bool,
    keyword: Option<PaintRef>,
    context: ContextCounts,
}

impl PropSlot {
    /// The value content sees in place of `slot`: a placeholder that keeps `important` (which
    /// decides whether a later `inherit` sticks) and drops the cost. An absent value behaves as
    /// a non-important value with no cost. So a target has at most 2⁵ placeholder contexts.
    fn as_outer(slot: Option<Self>) -> Option<Self> {
        Some(Self {
            important: slot.is_some_and(|s| s.important),
            outer: true,
            ..Self::default()
        })
    }

    fn is_outer_placeholder(slot: Option<Self>) -> bool {
        slot.is_none_or(|s| s.outer && s.cost == 0 && s.text_chars == 0)
    }

    fn cost(slot: Option<Self>) -> u64 {
        slot.map_or(0, |s| s.cost)
    }

    fn text_chars(slot: Option<Self>) -> u64 {
        slot.map_or(0, |s| s.text_chars)
    }

    fn is_outer(slot: Option<Self>) -> bool {
        slot.is_some_and(|s| s.outer)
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
    /// Placeholders for each of these values.
    fn as_outer(&self) -> Self {
        Self {
            fill: PropSlot::as_outer(self.fill),
            stroke: PropSlot::as_outer(self.stroke),
            marker_start: PropSlot::as_outer(self.marker_start),
            marker_mid: PropSlot::as_outer(self.marker_mid),
            marker_end: PropSlot::as_outer(self.marker_end),
        }
    }

    /// Whether no value has a cost.
    fn costs_nothing(&self) -> bool {
        [
            self.fill,
            self.stroke,
            self.marker_start,
            self.marker_mid,
            self.marker_end,
        ]
        .iter()
        .all(|&slot| PropSlot::cost(slot) == 0 && PropSlot::text_chars(slot) == 0)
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

#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
struct ParentEffects {
    clip_path: Option<PropSlot>,
    mask: Option<PropSlot>,
    filter: Option<PropSlot>,
}

fn merge_slot(
    own: Option<PropSlot>,
    inherited: Option<PropSlot>,
    uncertain: (u64, u64),
) -> Option<PropSlot> {
    let base = own.or(inherited);
    if uncertain == (0, 0) {
        base
    } else {
        // An uncertain rule may or may not apply: keep the base (including an outer value, still
        // counted) and charge the uncertain cost on top as a floor.
        let mut slot = base.unwrap_or_default();
        slot.cost = slot.cost.max(uncertain.0);
        slot.text_chars = slot.text_chars.max(uncertain.1);
        Some(slot)
    }
}

/// How many shapes (fill, stroke), subpaths (marker-start, marker-end) and vertices
/// (marker-mid) of costed content take each value from outside it: from the `<use>` whose
/// target it is, or from the ancestors of a resource definition reached by reference. And, in
/// marker content and `<use>` targets, how many fill and stroke uses take `context-fill` and
/// `context-stroke` from that context.
#[derive(Clone, Copy, Default)]
struct OuterCounts {
    fill: u64,
    stroke: u64,
    marker_start: u64,
    marker_mid: u64,
    marker_end: u64,
    context: ContextCounts,
}

impl OuterCounts {
    fn add(&mut self, other: &Self) {
        self.fill = self.fill.saturating_add(other.fill);
        self.stroke = self.stroke.saturating_add(other.stroke);
        self.marker_start = self.marker_start.saturating_add(other.marker_start);
        self.marker_mid = self.marker_mid.saturating_add(other.marker_mid);
        self.marker_end = self.marker_end.saturating_add(other.marker_end);
        self.context = self.context.sum(&other.context);
    }

    /// Charges `n` uses of the paint `slot` (property `paint`), and passes them further out
    /// when that paint is itself a placeholder.
    fn take_paint(
        &mut self,
        charged: &mut (u64, u64),
        n: u64,
        slot: Option<PropSlot>,
        paint: PaintRef,
    ) {
        charged.0 = charged
            .0
            .saturating_add(n.saturating_mul(PropSlot::cost(slot)));
        charged.1 = charged
            .1
            .saturating_add(n.saturating_mul(PropSlot::text_chars(slot)));
        if PropSlot::is_outer(slot) {
            match paint {
                PaintRef::Fill => self.fill = self.fill.saturating_add(n),
                PaintRef::Stroke => self.stroke = self.stroke.saturating_add(n),
            }
        }
    }

    /// Charges `n` markers drawn with the marker value `slot`, and returns how many pass
    /// further out because that value is itself a placeholder.
    fn take_marker(charged: &mut (u64, u64), n: u64, slot: Option<PropSlot>) -> u64 {
        charged.0 = charged
            .0
            .saturating_add(n.saturating_mul(PropSlot::cost(slot)));
        charged.1 = charged
            .1
            .saturating_add(n.saturating_mul(PropSlot::text_chars(slot)));
        if PropSlot::is_outer(slot) { n } else { 0 }
    }

    /// The cost of `fill` and `stroke` uses and of `markers` (start, mid, end) under the values
    /// `costs`, and the counts that pass further out because those values are themselves
    /// placeholders.
    fn charge(
        fill: u64,
        stroke: u64,
        markers: [u64; 3],
        costs: &InheritedCosts,
    ) -> ((u64, u64), Self) {
        let mut charged = (0u64, 0u64);
        let mut passed = Self::default();
        passed.take_paint(&mut charged, fill, costs.fill, PaintRef::Fill);
        passed.take_paint(&mut charged, stroke, costs.stroke, PaintRef::Stroke);
        let [start, mid, end] = markers;
        passed.marker_start = Self::take_marker(&mut charged, start, costs.marker_start);
        passed.marker_mid = Self::take_marker(&mut charged, mid, costs.marker_mid);
        passed.marker_end = Self::take_marker(&mut charged, end, costs.marker_end);
        (charged, passed)
    }

    /// The cost of these counts under the values `costs`, and the counts that pass further out
    /// because those values are themselves placeholders.
    fn apply(&self, costs: &InheritedCosts) -> ((u64, u64), Self) {
        Self::charge(
            self.fill,
            self.stroke,
            [self.marker_start, self.marker_mid, self.marker_end],
            costs,
        )
    }
}

#[derive(Clone, Copy, Default)]
struct SegMetrics {
    segments: u64,
    text_chars: u64,
    outer: OuterCounts,
}

/// How an element is reached by the walk in [`check_expanded_segments`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reached {
    /// Where it is written in the document.
    InPlace,
    /// As the target of a `<use>`, which usvg copies under the `<use>`.
    UseTarget,
    /// As a resource, or the element an `<feImage>` draws, which usvg converts where it is
    /// written, inheriting from its ancestors there.
    Reference,
}

/// What a shape is charged where its paint or marker is not followed: `context-fill` and
/// `context-stroke`, which take the paint of whatever context usvg draws the shape in, and a
/// value a shape inside a resource definition inherits from outside it.
#[derive(Clone, Copy)]
struct Unfollowed {
    /// The charge for each such fill or stroke: a bound on a pattern application.
    paint: u64,
    paint_chars: u64,
    /// The charge for each marker drawn with such a value: a bound on a marker drawing.
    marker: u64,
    marker_chars: u64,
    /// Whether the shapes' own segments are counted, or only these charges.
    count_own: bool,
    /// Whether `paint` and `marker` also cap what a pattern or marker reference is charged.
    capped: bool,
}

impl Unfollowed {
    const NONE: Self = Self {
        paint: 0,
        paint_chars: 0,
        marker: 0,
        marker_chars: 0,
        count_own: true,
        capped: false,
    };
}

#[allow(clippy::too_many_arguments)]
fn check_expanded_segments<'a, 'input>(
    xml: &'a roxmltree::Document<'input>,
    bounds: &segments::Bounds,
    id_map: &HashMap<&'a str, roxmltree::Node<'a, 'input>>,
    link_id_map: &HashMap<&'a str, roxmltree::Node<'a, 'input>>,
    resource_map: &HashMap<(&'a str, &'a str), roxmltree::Node<'a, 'input>>,
    duplicates: &HashMap<&'a str, Vec<roxmltree::Node<'a, 'input>>>,
    node_refs: &'a HashMap<roxmltree::NodeId, ElementRefs>,
    has_resources: bool,
    has_preserve_on_use: bool,
    stripped_nodes: &HashSet<roxmltree::NodeId>,
    limits: &SvgLimits,
) -> Result<(u64, u64, u64), SvgError> {
    // The style sheet is read even without resources: `overflow` and `background-color` decide
    // whether usvg adds rectangles of its own (see `own_rectangles`).
    let texts = style_texts(xml);
    let sheet = resolve_css(&texts);
    let relevant_rules: Vec<&simplecss::Rule<'_>> = if has_resources {
        sheet
            .rules
            .iter()
            .filter(|rule| {
                rule.declarations
                    .iter()
                    .any(|d| is_relevant_css_prop(d.name))
            })
            .collect()
    } else {
        Vec::new()
    };
    let viewport_rules: Vec<&simplecss::Rule<'_>> = sheet
        .rules
        .iter()
        .filter(|rule| {
            rule.declarations
                .iter()
                .any(|d| matches!(d.name, "overflow" | "background-color"))
        })
        .collect();

    /// What [`SegCounter::enter`] leaves for the walk into a node's children.
    struct Entered {
        /// The context to cache the node's metrics under, when they can be cached.
        cache_key: Option<(
            InheritedCosts,
            ParentEffects,
            Option<roxmltree::NodeId>,
            bool,
        )>,
        total: u64,
        total_chars: u64,
        outer: OuterCounts,
        child_costs: InheritedCosts,
        child_effects: ParentEffects,
        /// Whether the node was pushed onto [`SegCounter::enclosing`].
        encloses: bool,
    }

    // Returned once per visited node and taken apart at once: boxing the large variant would
    // allocate for every node.
    #[allow(clippy::large_enum_variant)]
    enum Entry {
        Cached(SegMetrics),
        Entered(Entered),
    }

    struct SegCounter<'a, 'input, 'm, 'css> {
        bounds: &'m segments::Bounds,
        id_map: &'m HashMap<&'a str, roxmltree::Node<'a, 'input>>,
        link_id_map: &'m HashMap<&'a str, roxmltree::Node<'a, 'input>>,
        resource_map: &'m HashMap<(&'a str, &'a str), roxmltree::Node<'a, 'input>>,
        duplicates: &'m HashMap<&'a str, Vec<roxmltree::Node<'a, 'input>>>,
        node_refs: &'a HashMap<roxmltree::NodeId, ElementRefs>,
        has_resources: bool,
        has_preserve_on_use: bool,
        relevant_rules: &'m [&'css simplecss::Rule<'css>],
        /// The style-sheet rules that set `overflow` or `background-color`.
        viewport_rules: &'m [&'css simplecss::Rule<'css>],
        stripped_nodes: &'m HashSet<roxmltree::NodeId>,
        limits: &'m SvgLimits,
        unfollowed: Unfollowed,
        /// Each node's metrics per inherited context and, for an element that is not itself a
        /// resource, the resource it is costed within (see [`Self::enclosing`]).
        #[allow(clippy::type_complexity)]
        memo: HashMap<
            (
                roxmltree::NodeId,
                InheritedCosts,
                ParentEffects,
                Option<roxmltree::NodeId>,
                bool,
            ),
            SegMetrics,
        >,
        /// The largest cost among the candidates of a duplicated `id`, per resource kind, and the
        /// candidate left out as a self-reference, if any.
        duplicate_memo: HashMap<(&'a str, CyclicRefKind, Option<roxmltree::NodeId>), Charge>,
        /// The largest cost among the candidates of a duplicated `id` drawn by `<feImage>`, and
        /// the candidate left out as a self-reference, if any.
        image_memo: HashMap<(&'a str, Option<roxmltree::NodeId>), (u64, u64)>,
        /// Normalized `(total_chars, max_chunk_chars)` of each `<text>` element (including
        /// `<tref>`), memoized.
        text_chars_memo: HashMap<roxmltree::NodeId, (u64, u64)>,
        /// Longest single text chunk observed across all reached `<text>` elements.
        max_text_chunk_chars: u64,
        /// For each element whose children's inherited values have been resolved where it is
        /// written: those values, with `cost` 1 for a pattern or marker reference or a
        /// `context-fill` / `context-stroke`, and 0 otherwise.
        lexical: HashMap<roxmltree::NodeId, InheritedCosts>,
        /// While set, references are resolved to whether they name a pattern or marker, without
        /// costing it (see `lexical`).
        symbolic: bool,
        /// While set, `context-fill` and `context-stroke` take the paint of the context being
        /// costed (the shape a marker is drawn on, or a `<use>`): each use is counted in
        /// [`OuterCounts::context`], not charged, and charged by that element's own paint (see
        /// [`Self::context_charge`]). Set for a marker's content and a `<use>`'s target, and
        /// cleared for any other resource reached from them, whose content usvg may convert in
        /// another context.
        keywords_counted: bool,
        /// While set, only these of `clip-path`, `mask` and `filter` are resolved, and nothing
        /// else (see [`Self::parent_effects`]).
        effect_scope: Option<[bool; 3]>,
        /// For each element reached by reference that sets one of those to `inherit`, the
        /// values its parent gives it.
        parent_effects_memo: HashMap<roxmltree::NodeId, ParentEffects>,
        open: HashSet<roxmltree::NodeId>,
        /// The resource elements, and elements an `<feImage>` draws, being costed on the walk's
        /// path, innermost last. A reference from within the innermost resource to itself is
        /// the one usvg always leaves out.
        enclosing: Vec<roxmltree::NodeId>,
        steps: usize,
    }

    impl<'a, 'input> SegCounter<'a, 'input, '_, '_> {
        fn step(&mut self) {
            self.steps = self.steps.saturating_add(1);
            if self.steps.is_multiple_of(4096) {
                rustyprint_dom::budget::check_deadline();
            }
        }

        /// The values `node`'s ancestors give it where it is written, as usvg resolves them by
        /// walking the ancestors in the document: through `<defs>`, `<symbol>` and resource
        /// definitions alike. Each value has `cost` 1 when it names a pattern (fill, stroke) or a
        /// marker, or is `context-fill` / `context-stroke`, and 0 otherwise.
        #[inline(never)]
        fn ancestor_values(
            &mut self,
            node: roxmltree::Node<'a, 'input>,
        ) -> Result<InheritedCosts, SvgError> {
            if let Some(parent) = node.parent_element()
                && let Some(values) = self.lexical.get(&parent.id())
            {
                return Ok(*values);
            }
            let ancestors: Vec<roxmltree::Node<'a, 'input>> = node
                .ancestors()
                .skip(1)
                .filter(roxmltree::Node::is_element)
                .collect();
            let known = ancestors
                .iter()
                .position(|a| self.lexical.contains_key(&a.id()));
            let mut values = known
                .and_then(|i| ancestors.get(i))
                .and_then(|a| self.lexical.get(&a.id()).copied())
                .unwrap_or_default();
            let unknown = known.unwrap_or(ancestors.len());
            let was_symbolic = std::mem::replace(&mut self.symbolic, true);
            let mut result = Ok(());
            for &ancestor in ancestors.iter().take(unknown).rev() {
                self.step();
                match self.resolve_element_props(ancestor, values, ParentEffects::default()) {
                    Ok((costs, _)) => {
                        values = costs;
                        self.lexical.insert(ancestor.id(), values);
                    }
                    Err(e) => {
                        result = Err(e);
                        break;
                    }
                }
            }
            self.symbolic = was_symbolic;
            result.map(|()| values)
        }

        fn effect_inherits(&self, node: roxmltree::Node<'a, 'input>) -> [bool; 3] {
            effect_inherits(node, self.relevant_rules)
        }

        /// The `clip-path`, `mask` and `filter` values `node`'s parent gives it where it is
        /// written, for those `node` sets to `inherit` (usvg resolves `inherit` on these from
        /// the parent element, `svgtree/parse.rs` `resolve_inherit`); none when it sets none.
        /// Only those properties are resolved, up the ancestors for as long as each sets them to
        /// `inherit` in turn.
        #[inline(never)]
        fn parent_effects(
            &mut self,
            node: roxmltree::Node<'a, 'input>,
        ) -> Result<ParentEffects, SvgError> {
            let wanted = self.effect_inherits(node);
            if wanted == [false; 3] {
                return Ok(ParentEffects::default());
            }
            if let Some(&known) = self.parent_effects_memo.get(&node.id()) {
                return Ok(known);
            }
            // The parent, and each ancestor above it that the one below inherits from.
            let mut chain: Vec<(roxmltree::Node<'a, 'input>, [bool; 3])> = Vec::new();
            let mut scope = wanted;
            let mut next = node.parent_element();
            while let Some(ancestor) = next {
                self.step();
                chain.push((ancestor, scope));
                let own = self.effect_inherits(ancestor);
                scope = [scope[0] && own[0], scope[1] && own[1], scope[2] && own[2]];
                if scope == [false; 3] {
                    break;
                }
                next = ancestor.parent_element();
            }
            let mut effects = ParentEffects::default();
            let outer_scope = self.effect_scope;
            let mut result = Ok(());
            for &(ancestor, scope) in chain.iter().rev() {
                self.effect_scope = Some(scope);
                match self.resolve_element_props(ancestor, InheritedCosts::default(), effects) {
                    Ok((_, resolved)) => effects = resolved,
                    Err(e) => {
                        result = Err(e);
                        break;
                    }
                }
            }
            self.effect_scope = outer_scope;
            result?;
            self.parent_effects_memo.insert(node.id(), effects);
            Ok(effects)
        }

        /// The cost of `target`, converted by usvg where it is written: a resource, or the
        /// element an `<feImage>` draws. Its content is costed under placeholders for the
        /// values its ancestors give it. Each shape taking a pattern value (or a keyword) from
        /// outside it is charged the bound on a pattern application, and each marker drawn with
        /// a marker value from outside it the bound on a marker drawing (see [`Unfollowed`]).
        ///
        /// With `counted`, for a marker, the keywords its content takes from the marked shape
        /// are counted in the result rather than charged (see [`Self::keywords_counted`]).
        #[inline(never)]
        fn referenced(
            &mut self,
            target: roxmltree::Node<'a, 'input>,
            counted: bool,
        ) -> Result<Charge, SvgError> {
            let lexical = self.ancestor_values(target)?;
            // With no such value outside it, the content is costed as where it is written.
            let inherited = if lexical.costs_nothing() {
                InheritedCosts::default()
            } else {
                lexical.as_outer()
            };
            // The values `target` inherits are references it makes itself: resolved with it as
            // the innermost element being costed, so that one naming the resource being costed
            // around it is met as open rather than left out as a self-reference.
            self.enclosing.push(target.id());
            let parent_effects = self.parent_effects(target);
            self.enclosing.pop();
            let parent_effects = parent_effects?;
            // Whatever `target` is reached from, its content is costed in full: no property is
            // left out, as `effect_scope` leaves them out while resolving a parent's values.
            let outer_scope = self.effect_scope.take();
            let outer_counted = std::mem::replace(&mut self.keywords_counted, counted);
            let metrics = self.visit(target, &inherited, &parent_effects, Reached::Reference);
            self.keywords_counted = outer_counted;
            self.effect_scope = outer_scope;
            let metrics = metrics?;
            let bounded = |slot: Option<PropSlot>, charge: u64, chars_charge: u64| {
                Some(PropSlot {
                    cost: if PropSlot::cost(slot) > 0 { charge } else { 0 },
                    text_chars: if PropSlot::text_chars(slot) > 0 || PropSlot::cost(slot) > 0 {
                        chars_charge
                    } else {
                        0
                    },
                    ..PropSlot::default()
                })
            };
            let Unfollowed {
                paint,
                paint_chars,
                marker,
                marker_chars,
                ..
            } = self.unfollowed;
            let charges = InheritedCosts {
                fill: bounded(lexical.fill, paint, paint_chars),
                stroke: bounded(lexical.stroke, paint, paint_chars),
                marker_start: bounded(lexical.marker_start, marker, marker_chars),
                marker_mid: bounded(lexical.marker_mid, marker, marker_chars),
                marker_end: bounded(lexical.marker_end, marker, marker_chars),
            };
            let ((charged, charged_chars), _) = metrics.outer.apply(&charges);
            Ok(Charge {
                segments: metrics.segments.saturating_add(charged),
                text_chars: metrics.text_chars.saturating_add(charged_chars),
                context: metrics.outer.context,
            })
        }

        /// The resource being costed innermost on the walk's path.
        fn innermost(&self) -> Option<roxmltree::NodeId> {
            self.enclosing.last().copied()
        }

        /// Of `candidates`, the one a reference from the innermost resource being costed would
        /// leave out as a reference to itself.
        fn self_candidate(
            &self,
            candidates: &[roxmltree::Node<'a, 'input>],
        ) -> Option<roxmltree::NodeId> {
            self.innermost()
                .filter(|inner| candidates.iter().any(|c| c.id() == *inner))
        }

        /// The cost of one resource reached by reference (see [`Self::referenced`]). A
        /// reference from within the innermost resource being costed to that resource itself is
        /// left out and costs nothing: usvg always leaves it out (see [`check_resource_cycles`]).
        #[inline(never)]
        fn candidate_cost(
            &mut self,
            target: roxmltree::Node<'a, 'input>,
            counted: bool,
        ) -> Result<Charge, SvgError> {
            if self.stripped_nodes.contains(&target.id()) || self.innermost() == Some(target.id()) {
                return Ok(Charge::default());
            }
            self.referenced(target, counted)
        }

        /// Whether a resource of kind `expected_tag` carries `id`.
        fn names_resource(&self, id: &str, expected_tag: &str) -> bool {
            self.resource_map.contains_key(&(id, expected_tag))
                || self.duplicates.get(id).is_some_and(|candidates| {
                    candidates.iter().any(|c| {
                        c.tag_name().name() == expected_tag
                            && matches!(c.tag_name().namespace(), None | Some(SVG_NS))
                    })
                })
        }

        /// The cost of the resource `url(#id)` names, of kind `expected_tag`.
        ///
        /// When more than one element carries `id`, the estimate does not try to follow
        /// usvg's choice among them: it charges the costliest candidate of the expected kind,
        /// wherever it is in the document. A pattern is charged at most the bound on a pattern
        /// application, and a marker's segments at most the bound on a marker drawing (see
        /// [`Unfollowed`]). A marker's keyword uses of the marked shape's paint are counted, not
        /// charged (see [`Charge`]).
        #[inline(never)]
        fn resource_segs(&mut self, id: &str, expected_tag: &str) -> Result<Charge, SvgError> {
            let counted = expected_tag == "marker";
            let mut memo_key = None;
            let cost = if let Some((&key, candidates)) = self.duplicates.get_key_value(id) {
                memo_key = resource_kind(expected_tag)
                    .map(|kind| (key, kind, self.self_candidate(candidates)));
                if let Some(cached) = memo_key.and_then(|k| self.duplicate_memo.get(&k)) {
                    return Ok(*cached);
                }
                let mut best = Charge::default();
                for &candidate in candidates {
                    self.step();
                    if candidate.tag_name().name() != expected_tag
                        || !matches!(candidate.tag_name().namespace(), None | Some(SVG_NS))
                    {
                        continue;
                    }
                    best = best.max(self.candidate_cost(candidate, counted)?);
                }
                best
            } else {
                let Some(&target) = self.resource_map.get(&(id, expected_tag)) else {
                    return Ok(Charge::default());
                };
                self.candidate_cost(target, counted)?
            };
            let segments = match (self.unfollowed.capped, expected_tag) {
                (true, "pattern") => cost.segments.min(self.unfollowed.paint),
                (true, "marker") => cost.segments.min(self.unfollowed.marker),
                (true | false, _) => cost.segments,
            };
            let text_chars = match (self.unfollowed.capped, expected_tag) {
                (true, "pattern") => cost.text_chars.min(self.unfollowed.paint_chars),
                (true, "marker") => cost.text_chars.min(self.unfollowed.marker_chars),
                (true | false, _) => cost.text_chars,
            };
            let cost = Charge {
                segments,
                text_chars,
                ..cost
            };
            if let Some(memo_key) = memo_key {
                self.duplicate_memo.insert(memo_key, cost);
            }
            Ok(cost)
        }

        /// The cost of the element an `<feImage>` draws. When more than one element carries
        /// `id`, the costliest of them is charged.
        #[inline(never)]
        fn image_segs(&mut self, id: &str) -> Result<(u64, u64), SvgError> {
            if let Some((&key, candidates)) = self.duplicates.get_key_value(id) {
                let memo_key = (key, self.self_candidate(candidates));
                if let Some(&cached) = self.image_memo.get(&memo_key) {
                    return Ok(cached);
                }
                let mut best = (0u64, 0u64);
                for &candidate in candidates {
                    self.step();
                    let c = self.candidate_cost(candidate, false)?;
                    best = (best.0.max(c.segments), best.1.max(c.text_chars));
                }
                self.image_memo.insert(memo_key, best);
                return Ok(best);
            }
            let Some(&target) = self.link_id_map.get(id).or_else(|| self.id_map.get(id)) else {
                return Ok((0, 0));
            };
            let c = self.candidate_cost(target, false)?;
            Ok((c.segments, c.text_chars))
        }

        /// The cost of a reference to the resource `id` of kind `expected_tag`, or, while
        /// [`Self::symbolic`], 1 when a pattern or marker carries `id` and 0 otherwise.
        fn reference_cost(&mut self, id: &str, expected_tag: &str) -> Result<(u64, u64), SvgError> {
            if self.symbolic {
                let followed = matches!(expected_tag, "pattern" | "marker")
                    && self.names_resource(id, expected_tag);
                let flag = u64::from(followed);
                return Ok((flag, flag));
            }
            let charge = self.resource_segs(id, expected_tag)?;
            // Not knowing the marked shape, each keyword use is charged the bound.
            Ok((
                charge
                    .segments
                    .saturating_add(charge.context.total().saturating_mul(self.unfollowed.paint)),
                charge.text_chars.saturating_add(
                    charge
                        .context
                        .total()
                        .saturating_mul(self.unfollowed.paint_chars),
                ),
            ))
        }

        /// What `context-fill` / `context-stroke` is charged: the bound on a pattern
        /// application, or, while [`Self::symbolic`], 1.
        fn keyword_cost(&self) -> (u64, u64) {
            if self.symbolic {
                (1, 1)
            } else {
                (self.unfollowed.paint, self.unfollowed.paint_chars)
            }
        }

        /// What one use of the context paint `slot` costs where a keyword takes it: nothing
        /// for a colour, `none` or no value, the pattern's cost for a pattern, and the bound on
        /// a pattern application where the paint is itself a keyword or a value from outside
        /// what is being costed.
        fn context_charge(&self, slot: Option<PropSlot>) -> (u64, u64) {
            match slot {
                None => (0, 0),
                Some(s) if s.keyword.is_some() => {
                    (self.unfollowed.paint, self.unfollowed.paint_chars)
                }
                Some(s) if s.outer => (
                    s.cost.saturating_add(self.unfollowed.paint),
                    s.text_chars.saturating_add(self.unfollowed.paint_chars),
                ),
                Some(s) => (s.cost, s.text_chars),
            }
        }

        /// What one drawing of the marker value `slot` costs on a shape whose fill and stroke
        /// are `fill` and `stroke`: the marker's segments, and each of its keyword uses charged
        /// by the shape's paint it takes; no more than the bound on a marker drawing.
        fn marker_drawing(
            &self,
            slot: Option<PropSlot>,
            fill: Option<PropSlot>,
            stroke: Option<PropSlot>,
        ) -> (u64, u64) {
            let Some(marker) = slot else {
                return (0, 0);
            };
            let fill_c = self.context_charge(fill);
            let stroke_c = self.context_charge(stroke);
            let total_segs = marker
                .cost
                .saturating_add(marker.context.fill.saturating_mul(fill_c.0))
                .saturating_add(marker.context.stroke.saturating_mul(stroke_c.0));
            let total_chars = marker
                .text_chars
                .saturating_add(marker.context.fill.saturating_mul(fill_c.1))
                .saturating_add(marker.context.stroke.saturating_mul(stroke_c.1));
            if self.unfollowed.capped {
                (
                    total_segs.min(self.unfollowed.marker),
                    total_chars.min(self.unfollowed.marker_chars),
                )
            } else {
                (total_segs, total_chars)
            }
        }

        #[allow(clippy::too_many_arguments)]
        fn apply_slot(
            &mut self,
            slot: &mut Option<PropSlot>,
            raw_val: &str,
            important: bool,
            expected_tag: &str,
            inherited_slot: Option<PropSlot>,
            is_pres_attr: bool,
            is_paint: bool,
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

            // `context-fill` / `context-stroke` take the paint of whatever context usvg draws
            // the shape in. Where that is the marked shape or the `<use>` being costed, it is
            // counted and charged there by that element's own paint; elsewhere it is charged
            // the bound on a pattern application.
            let keyword = if is_paint {
                context_keyword(raw_val)
            } else {
                None
            };
            let mut context = ContextCounts::default();
            let (cost, text_chars) = if keyword.is_some() {
                if self.keywords_counted && !self.symbolic {
                    (0, 0)
                } else {
                    self.keyword_cost()
                }
            } else {
                let target = if is_paint {
                    paint_id(raw_val)
                } else {
                    func_iri_id(raw_val)
                };
                match target {
                    Some(target_id) if expected_tag == "marker" && !self.symbolic => {
                        let charge = self.resource_segs(target_id, expected_tag)?;
                        context = charge.context;
                        (charge.segments, charge.text_chars)
                    }
                    Some(target_id) => self.reference_cost(target_id, expected_tag)?,
                    None => (0, 0),
                }
            };
            *slot = Some(PropSlot {
                cost,
                text_chars,
                important,
                keyword,
                context,
                ..PropSlot::default()
            });
            Ok(())
        }

        #[allow(clippy::too_many_arguments)]
        fn apply_prop(
            &mut self,
            name: &str,
            value: &str,
            important: bool,
            is_pres_attr: bool,
            inherited: &InheritedCosts,
            parent_effects: &ParentEffects,
            own_paint: &mut InheritedCosts,
            own_effects: &mut ParentEffects,
        ) -> Result<(), SvgError> {
            if let Some(scope) = self.effect_scope {
                let wanted = match name {
                    "clip-path" => scope[0],
                    "mask" => scope[1],
                    "filter" => scope[2],
                    _ => false,
                };
                if !wanted {
                    return Ok(());
                }
            }
            match name {
                "fill" => self.apply_slot(
                    &mut own_paint.fill,
                    value,
                    important,
                    "pattern",
                    inherited.fill,
                    is_pres_attr,
                    true,
                ),
                "stroke" => self.apply_slot(
                    &mut own_paint.stroke,
                    value,
                    important,
                    "pattern",
                    inherited.stroke,
                    is_pres_attr,
                    true,
                ),
                // `usvg` expands the `marker` shorthand only in CSS rules and inline `style`,
                // not as a presentation attribute.
                "marker" if !is_pres_attr => {
                    self.apply_slot(
                        &mut own_paint.marker_start,
                        value,
                        important,
                        "marker",
                        inherited.marker_start,
                        false,
                        false,
                    )?;
                    self.apply_slot(
                        &mut own_paint.marker_mid,
                        value,
                        important,
                        "marker",
                        inherited.marker_mid,
                        false,
                        false,
                    )?;
                    self.apply_slot(
                        &mut own_paint.marker_end,
                        value,
                        important,
                        "marker",
                        inherited.marker_end,
                        false,
                        false,
                    )
                }
                "marker-start" => self.apply_slot(
                    &mut own_paint.marker_start,
                    value,
                    important,
                    "marker",
                    inherited.marker_start,
                    is_pres_attr,
                    false,
                ),
                "marker-mid" => self.apply_slot(
                    &mut own_paint.marker_mid,
                    value,
                    important,
                    "marker",
                    inherited.marker_mid,
                    is_pres_attr,
                    false,
                ),
                "marker-end" => self.apply_slot(
                    &mut own_paint.marker_end,
                    value,
                    important,
                    "marker",
                    inherited.marker_end,
                    is_pres_attr,
                    false,
                ),
                "clip-path" => self.apply_slot(
                    &mut own_effects.clip_path,
                    value,
                    important,
                    "clipPath",
                    parent_effects.clip_path,
                    is_pres_attr,
                    false,
                ),
                "mask" => self.apply_slot(
                    &mut own_effects.mask,
                    value,
                    important,
                    "mask",
                    parent_effects.mask,
                    is_pres_attr,
                    false,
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
                    let mut text_chars = 0u64;
                    for target_id in filter_ids(value) {
                        let c = self.reference_cost(target_id, "filter")?;
                        cost = cost.saturating_add(c.0);
                        text_chars = text_chars.saturating_add(c.1);
                    }
                    own_effects.filter = Some(PropSlot {
                        cost,
                        text_chars,
                        important,
                        ..PropSlot::default()
                    });
                    Ok(())
                }
                _ => Ok(()),
            }
        }

        fn apply_uncertain_decl(
            &mut self,
            name: &str,
            value: &str,
            uncertain_paint: &mut [(u64, u64); 5],
            uncertain_effects: &mut [(u64, u64); 3],
        ) -> Result<(), SvgError> {
            let max_pair = |a: (u64, u64), b: (u64, u64)| (a.0.max(b.0), a.1.max(b.1));
            if let Some(scope) = self.effect_scope {
                let wanted = match name {
                    "clip-path" => scope[0],
                    "mask" => scope[1],
                    "filter" => scope[2],
                    _ => false,
                };
                if !wanted {
                    return Ok(());
                }
            }
            match name {
                "fill" | "stroke" => {
                    let mut c = (0u64, 0u64);
                    if context_keyword(value).is_some() {
                        c = self.keyword_cost();
                    }
                    if let Some(target_id) = paint_id(value) {
                        c = max_pair(c, self.reference_cost(target_id, "pattern")?);
                    }
                    if name == "fill" {
                        uncertain_paint[0] = max_pair(uncertain_paint[0], c);
                    } else {
                        uncertain_paint[1] = max_pair(uncertain_paint[1], c);
                    }
                }
                "marker" => {
                    if let Some(target_id) = func_iri_id(value) {
                        let c = self.reference_cost(target_id, "marker")?;
                        uncertain_paint[2] = max_pair(uncertain_paint[2], c);
                        uncertain_paint[3] = max_pair(uncertain_paint[3], c);
                        uncertain_paint[4] = max_pair(uncertain_paint[4], c);
                    }
                }
                "marker-start" => {
                    if let Some(target_id) = func_iri_id(value) {
                        let c = self.reference_cost(target_id, "marker")?;
                        uncertain_paint[2] = max_pair(uncertain_paint[2], c);
                    }
                }
                "marker-mid" => {
                    if let Some(target_id) = func_iri_id(value) {
                        let c = self.reference_cost(target_id, "marker")?;
                        uncertain_paint[3] = max_pair(uncertain_paint[3], c);
                    }
                }
                "marker-end" => {
                    if let Some(target_id) = func_iri_id(value) {
                        let c = self.reference_cost(target_id, "marker")?;
                        uncertain_paint[4] = max_pair(uncertain_paint[4], c);
                    }
                }
                "clip-path" => {
                    if let Some(target_id) = func_iri_id(value) {
                        let c = self.reference_cost(target_id, "clipPath")?;
                        uncertain_effects[0] = max_pair(uncertain_effects[0], c);
                    }
                }
                "mask" => {
                    if let Some(target_id) = func_iri_id(value) {
                        let c = self.reference_cost(target_id, "mask")?;
                        uncertain_effects[1] = max_pair(uncertain_effects[1], c);
                    }
                }
                "filter" => {
                    let mut c = (0u64, 0u64);
                    for target_id in filter_ids(value) {
                        let f = self.reference_cost(target_id, "filter")?;
                        c = (c.0.saturating_add(f.0), c.1.saturating_add(f.1));
                    }
                    uncertain_effects[2] = max_pair(uncertain_effects[2], c);
                }
                _ => {}
            }
            Ok(())
        }

        /// Resolves effective inheritable paint/marker costs and non-inheritable effect costs for
        /// `node`, mirroring `usvg`'s `parse_svg_element` order: presentation attributes, then
        /// specificity-sorted `simplecss` stylesheet rules, then inline `style="..."`.
        // Kept out of line so that the recursive walk's frame stays small.
        #[inline(never)]
        fn resolve_element_props(
            &mut self,
            node: roxmltree::Node<'a, 'input>,
            inherited: InheritedCosts,
            parent_effects: ParentEffects,
        ) -> Result<(InheritedCosts, ParentEffects), SvgError> {
            if !self.has_resources {
                return Ok((InheritedCosts::default(), ParentEffects::default()));
            }
            let mut own_paint = InheritedCosts::default();
            let mut own_effects = ParentEffects::default();
            let mut uncertain_paint = [(0u64, 0u64); 5];
            let mut uncertain_effects = [(0u64, 0u64); 3];

            // 1. Presentation attributes in namespaces `usvg` reads.
            for attr in node.attributes() {
                if !is_usvg_attr_ns(attr.namespace()) {
                    continue;
                }
                self.apply_prop(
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
            if let Some(style) = usvg_attr(node, "style") {
                for decl in simplecss::DeclarationTokenizer::from(style.value()) {
                    self.apply_prop(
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

            let [u_fill, u_stroke, u_start, u_mid, u_end] = uncertain_paint;
            let [u_clip, u_mask, u_filter] = uncertain_effects;
            let effective_paint = InheritedCosts {
                fill: merge_slot(own_paint.fill, inherited.fill, u_fill),
                stroke: merge_slot(own_paint.stroke, inherited.stroke, u_stroke),
                marker_start: merge_slot(own_paint.marker_start, inherited.marker_start, u_start),
                marker_mid: merge_slot(own_paint.marker_mid, inherited.marker_mid, u_mid),
                marker_end: merge_slot(own_paint.marker_end, inherited.marker_end, u_end),
            };
            let effective_effects = ParentEffects {
                clip_path: merge_slot(own_effects.clip_path, None, u_clip),
                mask: merge_slot(own_effects.mask, None, u_mask),
                filter: merge_slot(own_effects.filter, None, u_filter),
            };
            Ok((effective_paint, effective_effects))
        }

        /// The value of `name` usvg stores for `node`: its presentation attribute, then
        /// matching style-sheet rules, then its inline style, with `!important` kept. `None`
        /// when it cannot be told: a rule whose match ran out of steps, or `inherit`;
        /// `Some(None)` when nothing sets it.
        fn own_value(
            &self,
            node: roxmltree::Node<'a, 'input>,
            name: &str,
        ) -> Option<Option<String>> {
            let mut value: Option<(String, bool)> =
                usvg_attr(node, name).map(|a| (a.value().to_owned(), false));
            let mut set = |v: &str, important: bool| {
                if !value.as_ref().is_some_and(|(_, held)| *held) {
                    value = Some((v.to_owned(), important));
                }
            };
            for rule in self.viewport_rules {
                let declares = rule.declarations.iter().any(|d| d.name == name);
                if !declares {
                    continue;
                }
                match selector_matches(node, &rule.selector) {
                    MatchResult::NotMatched => {}
                    MatchResult::Exhausted => return None,
                    MatchResult::Matched => {
                        for decl in rule.declarations.iter().filter(|d| d.name == name) {
                            set(decl.value, decl.important);
                        }
                    }
                }
            }
            if let Some(style) = usvg_attr(node, "style") {
                for decl in simplecss::DeclarationTokenizer::from(style.value()) {
                    if decl.name == name {
                        set(decl.value, decl.important);
                    }
                }
            }
            match value {
                Some((v, _)) if v.trim() == "inherit" => None,
                Some((v, _)) => Some(Some(v)),
                None => Some(None),
            }
        }

        /// The segments of the rectangles usvg adds of its own for `node`, as one more drawing
        /// of it: a clip path to the viewport of each marker drawing (`marker.rs`), unless the
        /// marker's `overflow` is other than `hidden` or `scroll`; a clip path to the viewport of
        /// a nested `<svg>` (`use_node.rs` `convert_svg`), unless its `overflow` is `visible`
        /// or `auto`; a clip path to a sliced `<image>` (`image.rs`), or to a sliced raster an
        /// `<feImage>` draws, on each application of its filter; and the background of the
        /// root `<svg>` (`converter.rs`). Each is one rectangle of [`RECT_SEGMENTS`] segments.
        /// Where usvg leaves one out for a reason the estimate does not follow (a nested `<svg>`
        /// without a size, a viewport that is not a valid rectangle, a marker or image that
        /// draws nothing), it is still charged.
        fn own_rectangles(&self, node: roxmltree::Node<'a, 'input>, reached: Reached) -> u64 {
            let tag = node.tag_name().name();
            let clips = match tag {
                "marker" if reached == Reached::Reference => {
                    match self.own_value(node, "overflow") {
                        Some(Some(v)) => matches!(v.as_str(), "hidden" | "scroll"),
                        Some(None) | None => true,
                    }
                }
                "svg" if node.parent_element().is_some() => self.viewport_clips(node),
                "svg" => !matches!(self.own_value(node, "background-color"), Some(None)),
                "image" => slices(node),
                // usvg converts the raster through the same routine as `<image>` (`filter.rs`
                // `convert_image_inner`). An `href` naming an element of the document draws
                // that element instead, costed as itself, and any other fragment draws nothing.
                "feImage" => slices(node) && fe_image_href_is_not_fragment(node),
                _ => false,
            };
            if clips { RECT_SEGMENTS } else { 0 }
        }

        /// Whether usvg clips the viewport of a nested `<svg>` or a `<symbol>` drawn by
        /// `<use>`: unless its `overflow` is `visible` or `auto` (`use_node.rs`
        /// `get_clip_rect`).
        fn viewport_clips(&self, node: roxmltree::Node<'a, 'input>) -> bool {
            !matches!(
                self.own_value(node, "overflow"),
                Some(Some(v)) if matches!(v.as_str(), "visible" | "auto")
            )
        }

        /// What the target of a `<use>` whose own values are `costs` is charged for the counts
        /// `counts` it gives, and the counts that pass further out because those values are
        /// themselves placeholders. usvg resolves a keyword in the target, set there or
        /// inherited from the `<use>`, against the `<use>`'s own fill and stroke. The shapes that
        /// draw markers inherited from the `<use>` are not known here, so each keyword use in
        /// such a marker is charged the bound on a pattern application.
        fn use_charges(
            &self,
            counts: &OuterCounts,
            costs: &InheritedCosts,
        ) -> ((u64, u64), OuterCounts) {
            let paint_of = |paint: PaintRef| match paint {
                PaintRef::Fill => costs.fill,
                PaintRef::Stroke => costs.stroke,
            };
            let fill_c = self.context_charge(costs.fill);
            let stroke_c = self.context_charge(costs.stroke);
            let mut charged = (
                counts
                    .context
                    .fill
                    .saturating_mul(fill_c.0)
                    .saturating_add(counts.context.stroke.saturating_mul(stroke_c.0)),
                counts
                    .context
                    .fill
                    .saturating_mul(fill_c.1)
                    .saturating_add(counts.context.stroke.saturating_mul(stroke_c.1)),
            );
            let mut passed = OuterCounts::default();
            for (n, slot, paint) in [
                (counts.fill, costs.fill, PaintRef::Fill),
                (counts.stroke, costs.stroke, PaintRef::Stroke),
            ] {
                match slot.and_then(|s| s.keyword) {
                    Some(keyword) => {
                        let kc = self.context_charge(paint_of(keyword));
                        charged.0 = charged.0.saturating_add(n.saturating_mul(kc.0));
                        charged.1 = charged.1.saturating_add(n.saturating_mul(kc.1));
                    }
                    None => passed.take_paint(&mut charged, n, slot, paint),
                }
            }
            let unknown = Some(PropSlot {
                keyword: Some(PaintRef::Fill),
                ..PropSlot::default()
            });
            let drawing = |slot: Option<PropSlot>| {
                slot.map(|marker| {
                    let (cost, text_chars) = self.marker_drawing(slot, unknown, unknown);
                    PropSlot {
                        cost,
                        text_chars,
                        ..marker
                    }
                })
            };
            passed.marker_start = OuterCounts::take_marker(
                &mut charged,
                counts.marker_start,
                drawing(costs.marker_start),
            );
            passed.marker_mid = OuterCounts::take_marker(
                &mut charged,
                counts.marker_mid,
                drawing(costs.marker_mid),
            );
            passed.marker_end = OuterCounts::take_marker(
                &mut charged,
                counts.marker_end,
                drawing(costs.marker_end),
            );
            (charged, passed)
        }

        /// Charges a shape's own paint and markers: a value that is a placeholder passes on to
        /// the element it stands for.
        #[inline(never)]
        fn shape_paint(
            &mut self,
            node: roxmltree::Node<'a, 'input>,
            own: u64,
            is_markable: bool,
            costs: &InheritedCosts,
            outer: &mut OuterCounts,
        ) -> (u64, u64) {
            let marked = is_markable && own > 0;
            let (subpaths, vertices) = if marked {
                (segments::subpaths_of_element(node), own.max(2))
            } else {
                (0, 0)
            };
            // Each marker drawing is charged by this shape's own fill and stroke.
            let drawing = |slot: Option<PropSlot>| {
                slot.map(|marker| {
                    let (cost, text_chars) = self.marker_drawing(slot, costs.fill, costs.stroke);
                    PropSlot {
                        cost,
                        text_chars,
                        context: ContextCounts::default(),
                        ..marker
                    }
                })
            };
            let drawn = InheritedCosts {
                marker_start: drawing(costs.marker_start),
                marker_mid: drawing(costs.marker_mid),
                marker_end: drawing(costs.marker_end),
                ..*costs
            };
            let (charged, mut passed) =
                OuterCounts::charge(1, 1, [subpaths, vertices, subpaths], &drawn);
            if self.keywords_counted {
                for paint in [costs.fill, costs.stroke] {
                    if let Some(keyword) = paint.and_then(|p| p.keyword) {
                        passed.context.add(keyword, 1);
                    }
                }
            }
            outer.add(&passed);
            charged
        }

        /// Normalized character count of one `<text>` element (including `<tspan>`, `<a>`,
        /// `<textPath>`, and `<tref>`), memoized per `<text>` node. Also updates
        /// `self.max_text_chunk_chars` with the longest single chunk inside the element.
        fn own_text_chars(&mut self, text_node: roxmltree::Node<'a, 'input>) -> u64 {
            if let Some(&(cached, max_chunk)) = self.text_chars_memo.get(&text_node.id()) {
                self.max_text_chunk_chars = self.max_text_chunk_chars.max(max_chunk);
                return cached;
            }
            let preserve = self.has_preserve_on_use
                || text_node
                    .ancestors()
                    .find_map(|a| a.attribute((XML_NS, "space")))
                    .is_some_and(|v| v.trim() == "preserve");
            let (count, max_chunk) = count_text_element_chars(text_node, self.id_map, preserve);
            self.max_text_chunk_chars = self.max_text_chunk_chars.max(max_chunk);
            self.text_chars_memo
                .insert(text_node.id(), (count, max_chunk));
            count
        }

        /// Costs `node` and its subtree under the inherited values `inherited`.
        ///
        /// A `<use>` costs its target under [`InheritedCosts::as_outer`] placeholders and charges
        /// each of its own values only to the shapes counted as inheriting it (see
        /// [`OuterCounts`]); `usvg` places a copy of the target under the `<use>`, so even a
        /// `<symbol>` target inherits from it.
        ///
        /// Only the walk into children stays in this frame; the node itself is costed out of
        /// line by [`Self::enter`], which keeps deep nesting within the stack.
        fn visit(
            &mut self,
            node: roxmltree::Node<'a, 'input>,
            inherited: &InheritedCosts,
            parent_effects: &ParentEffects,
            reached: Reached,
        ) -> Result<SegMetrics, SvgError> {
            self.step();
            if self.stripped_nodes.contains(&node.id()) {
                return Ok(SegMetrics::default());
            }
            // An element met again while it is still being costed: a reference leads back into
            // itself. Its cost is not estimated, and the document is declined.
            if self.open.contains(&node.id()) {
                return Err(SvgError::CyclicReference {
                    kind: resource_kind(node.tag_name().name()).unwrap_or(match reached {
                        Reached::UseTarget => CyclicRefKind::Use,
                        Reached::InPlace | Reached::Reference => CyclicRefKind::FeImage,
                    }),
                    id: node.attribute("id").unwrap_or_default().to_owned(),
                });
            }
            let Entered {
                cache_key,
                mut total,
                mut total_chars,
                mut outer,
                child_costs,
                child_effects,
                encloses,
            } = match self.enter(node, inherited, parent_effects, reached)? {
                Entry::Cached(metrics) => return Ok(metrics),
                Entry::Entered(entered) => entered,
            };

            for child in node.children().filter(roxmltree::Node::is_element) {
                let cm = self.visit(child, &child_costs, &child_effects, Reached::InPlace)?;
                total = total.saturating_add(cm.segments);
                let child_tag = child.tag_name().name();
                if resource_kind(child_tag).is_none() && !matches!(child_tag, "defs" | "symbol") {
                    outer.add(&cm.outer);
                    if !matches!(
                        child_tag,
                        "style" | "title" | "desc" | "metadata" | "script" | "foreignObject"
                    ) {
                        total_chars = total_chars.saturating_add(cm.text_chars);
                    }
                }
                if total > self.limits.path_segments {
                    self.open.remove(&node.id());
                    return Err(over(SvgLimit::PathSegments, self.limits.path_segments));
                }
            }

            self.open.remove(&node.id());
            if encloses {
                self.enclosing.pop();
            }
            let metrics = SegMetrics {
                segments: total,
                text_chars: total_chars,
                outer,
            };
            if let Some((inherited, effects, within, counted)) = cache_key {
                self.memo
                    .insert((node.id(), inherited, effects, within, counted), metrics);
            }
            Ok(metrics)
        }

        /// Costs `node` itself, without its children: its own segments, paint, markers and
        /// effects, and the target of a `<use>` or `<feImage>`. Returns the cached metrics, or
        /// what the walk into the children needs.
        #[inline(never)]
        fn enter(
            &mut self,
            node: roxmltree::Node<'a, 'input>,
            inherited: &InheritedCosts,
            parent_effects: &ParentEffects,
            reached: Reached,
        ) -> Result<Entry, SvgError> {
            let tag = node.tag_name().name();
            // A resource definition or `<symbol>` walked where it is written is counted there as
            // well, without the values of its ancestors, though its own attributes and matching
            // CSS rules do apply to its children. Reached by reference, a resource takes
            // placeholders for its ancestors' values (see `referenced`).
            let resets = match reached {
                Reached::InPlace => resource_kind(tag).is_some() || tag == "symbol",
                Reached::UseTarget => resource_kind(tag).is_some(),
                Reached::Reference => false,
            };
            let (inherited, parent_effects) = if resets {
                (InheritedCosts::default(), ParentEffects::default())
            } else {
                (*inherited, *parent_effects)
            };
            // Costs under placeholder contexts depend only on the node and the context, so they
            // are cached by both: a target is costed once per distinct context however many
            // `<use>` elements or references reach it. A `<use>` target or an element reached by
            // reference is also cached by the effects its parent gives it.
            let cacheable = inherited.is_outer_placeholder()
                && (reached != Reached::InPlace || parent_effects == ParentEffects::default());
            // A resource, or an element an `<feImage>` draws, is costed as the innermost element:
            // its cost does not depend on where it is reached from. Any other element's may leave
            // out a reference to the resource it is costed within.
            let encloses = resource_kind(tag).is_some() || reached == Reached::Reference;
            let within = if encloses { None } else { self.innermost() };
            if cacheable
                && let Some(cached) = self.memo.get(&(
                    node.id(),
                    inherited,
                    parent_effects,
                    within,
                    self.keywords_counted,
                ))
            {
                return Ok(Entry::Cached(*cached));
            }

            self.open.insert(node.id());
            if encloses {
                self.enclosing.push(node.id());
            }
            let refs = self.node_refs.get(&node.id());
            let (costs, effects) = self.resolve_element_props(node, inherited, parent_effects)?;

            let own = segments::of_element(node, self.bounds);
            let mut total = if self.unfollowed.count_own {
                own.saturating_add(self.own_rectangles(node, reached))
            } else {
                0
            };
            let mut total_chars = if self.unfollowed.count_own
                && tag == "text"
                && matches!(node.tag_name().namespace(), None | Some(SVG_NS))
            {
                self.own_text_chars(node)
            } else {
                0
            };
            let mut outer = OuterCounts::default();
            let is_markable = matches!(
                tag,
                "path" | "polyline" | "polygon" | "line" | "rect" | "circle" | "ellipse"
            );
            let is_shape = is_markable || matches!(tag, "text" | "tspan" | "textPath");

            if is_shape {
                let (paint_segs, paint_chars) =
                    self.shape_paint(node, own, is_markable, &costs, &mut outer);
                total = total.saturating_add(paint_segs);
                total_chars = total_chars.saturating_add(paint_chars);
            }

            total = total
                .saturating_add(PropSlot::cost(effects.mask))
                .saturating_add(PropSlot::cost(effects.clip_path))
                .saturating_add(PropSlot::cost(effects.filter));
            total_chars = total_chars
                .saturating_add(PropSlot::text_chars(effects.mask))
                .saturating_add(PropSlot::text_chars(effects.clip_path))
                .saturating_add(PropSlot::text_chars(effects.filter));

            if let Some(refs) = refs {
                if tag == "feImage"
                    && let Some(href_id) = refs.href.as_deref()
                {
                    let (img_segs, img_chars) = self.image_segs(href_id)?;
                    total = total.saturating_add(img_segs);
                    total_chars = total_chars.saturating_add(img_chars);
                }
                if matches!(tag, "pattern" | "filter")
                    && !has_usvg_children(node)
                    && let Some(href_id) = refs.href.as_deref()
                {
                    let res = self.resource_segs(href_id, tag)?;
                    total = total.saturating_add(res.segments);
                    total_chars = total_chars.saturating_add(res.text_chars);
                }
                // `<use>` lookup is first-wins, exactly as usvg's (`svgtree/parse.rs`
                // `resolve_href` over the first element with each `id`).
                if tag == "use"
                    && let Some(href_id) = refs.href.as_deref()
                    && let Some(&target) = self.id_map.get(href_id)
                {
                    // usvg places the copy under the `<use>`: an `inherit` on its `clip-path`,
                    // `mask` or `filter` takes the `<use>`'s, and `context-fill` and
                    // `context-stroke` in it take the `<use>`'s own fill and stroke.
                    let outer_counted = std::mem::replace(&mut self.keywords_counted, true);
                    let tm = self.visit(target, &costs.as_outer(), &effects, Reached::UseTarget);
                    self.keywords_counted = outer_counted;
                    let tm = tm?;
                    // Each value of this `<use>` reaches only the target shapes inheriting it;
                    // values this `<use>` itself takes from outside pass on further.
                    let ((charged_segs, charged_chars), passed) =
                        self.use_charges(&tm.outer, &costs);
                    total = total
                        .saturating_add(tm.segments)
                        .saturating_add(charged_segs);
                    total_chars = total_chars
                        .saturating_add(tm.text_chars)
                        .saturating_add(charged_chars);
                    outer.add(&passed);
                    // usvg clips a `<symbol>` it draws to its viewport (`use_node.rs`).
                    if self.unfollowed.count_own
                        && target.tag_name().name() == "symbol"
                        && self.viewport_clips(target)
                    {
                        total = total.saturating_add(RECT_SEGMENTS);
                    }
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
            Ok(Entry::Entered(Entered {
                cache_key: cacheable.then_some((
                    inherited,
                    parent_effects,
                    within,
                    self.keywords_counted,
                )),
                total,
                total_chars,
                outer,
                child_costs,
                child_effects,
                encloses,
            }))
        }
    }

    let counter = |unfollowed: Unfollowed| SegCounter {
        bounds,
        id_map,
        link_id_map,
        resource_map,
        duplicates,
        node_refs,
        has_resources,
        has_preserve_on_use,
        relevant_rules: &relevant_rules,
        viewport_rules: &viewport_rules,
        stripped_nodes,
        limits,
        unfollowed,
        memo: HashMap::new(),
        duplicate_memo: HashMap::new(),
        image_memo: HashMap::new(),
        text_chars_memo: HashMap::new(),
        max_text_chunk_chars: 0,
        lexical: HashMap::new(),
        symbolic: false,
        keywords_counted: false,
        effect_scope: None,
        parent_effects_memo: HashMap::new(),
        open: HashSet::new(),
        enclosing: Vec::new(),
        steps: 0,
    };

    // usvg resolves `context-fill` / `context-stroke` against whatever context it draws the
    // shape in, and a value inherited into a resource definition from outside it names some
    // pattern or marker. The estimate follows neither: it charges each such paint a bound on
    // every pattern application, and each marker drawn with such a value a bound on every marker
    // drawing.
    let unfollowed = if has_resources {
        let drawn: Vec<roxmltree::Node<'a, 'input>> = xml
            .descendants()
            .filter(|n| {
                n.is_element()
                    && matches!(n.tag_name().name(), "pattern" | "marker")
                    && matches!(n.tag_name().namespace(), None | Some(SVG_NS))
                    && !n.ancestors().any(|a| stripped_nodes.contains(&a.id()))
            })
            .collect();
        // Each one's cost with those charges at 0, then how many paint charges and how many
        // marker charges it holds.
        let mut costs = Vec::with_capacity(drawn.len());
        let mut alone_chars = Vec::with_capacity(drawn.len());
        for (idx, unfollowed) in [
            Unfollowed::NONE,
            Unfollowed {
                paint: 1,
                count_own: false,
                ..Unfollowed::NONE
            },
            Unfollowed {
                marker: 1,
                count_own: false,
                ..Unfollowed::NONE
            },
        ]
        .into_iter()
        .enumerate()
        {
            let mut walk = counter(unfollowed);
            let mut each = Vec::with_capacity(drawn.len());
            for &node in &drawn {
                let c = walk.referenced(node, false)?;
                each.push(c.segments);
                if idx == 0 {
                    alone_chars.push(c.text_chars);
                }
            }
            costs.push(each);
        }
        let held_segs: Vec<Held> = drawn
            .iter()
            .enumerate()
            .map(|(i, node)| {
                let of = |walk: usize| costs.get(walk).and_then(|c| c.get(i)).copied();
                Held {
                    is_pattern: node.tag_name().name() == "pattern",
                    alone: of(0).unwrap_or_default(),
                    paint: of(1).unwrap_or_default(),
                    marker: of(2).unwrap_or_default(),
                }
            })
            .collect();
        let held_chars: Vec<Held> = drawn
            .iter()
            .enumerate()
            .map(|(i, node)| {
                let of = |walk: usize| costs.get(walk).and_then(|c| c.get(i)).copied();
                Held {
                    is_pattern: node.tag_name().name() == "pattern",
                    alone: alone_chars.get(i).copied().unwrap_or_default(),
                    paint: of(1).unwrap_or_default(),
                    marker: of(2).unwrap_or_default(),
                }
            })
            .collect();
        let (paint, marker) = unfollowed_bounds(&held_segs, limits.path_segments);
        let char_cap = limits.glyphs.saturating_mul(4).saturating_add(256);
        let (paint_chars, marker_chars) = unfollowed_bounds(&held_chars, char_cap);
        Unfollowed {
            paint,
            paint_chars,
            marker,
            marker_chars,
            count_own: true,
            capped: true,
        }
    } else {
        Unfollowed::NONE
    };
    let mut c = counter(unfollowed);
    let root = c.visit(
        xml.root_element(),
        &InheritedCosts::default(),
        &ParentEffects::default(),
        Reached::InPlace,
    )?;
    Ok((root.segments, root.text_chars, c.max_text_chunk_chars))
}

/// Counts normalized Unicode scalar values in a `<text>` element (including `<tspan>`, `<a>`,
/// `<textPath>`, and `<tref>` targets), applying SVG whitespace normalization and trimming
/// outer non-preserved spaces. Returns `(total_chars, max_chunk_chars)`.
pub(super) fn count_text_element_chars<'a, 'input>(
    text_node: roxmltree::Node<'a, 'input>,
    id_map: &HashMap<&'a str, roxmltree::Node<'a, 'input>>,
    initial_preserve: bool,
) -> (u64, u64) {
    let mut text = String::new();
    let mut spans: Vec<(std::ops::Range<usize>, bool)> = Vec::new();
    let mut chunk_breaks: Vec<usize> = Vec::new();
    let mut in_ws = false;
    collect_text_element_data(
        text_node,
        id_map,
        initial_preserve,
        0,
        &mut text,
        &mut spans,
        Some(&mut chunk_breaks),
        &mut in_ws,
    );
    let (trim_start, trim_end) = trim_outer_non_preserved(&text, &spans);
    let total = text
        .get(trim_start..trim_end)
        .map_or(0, |s| u64::try_from(s.chars().count()).unwrap_or(u64::MAX));
    if chunk_breaks.is_empty() {
        return (total, total);
    }
    let mut max_chunk = 0u64;
    let mut prev = trim_start;
    for pos in chunk_breaks.into_iter().chain(std::iter::once(trim_end)) {
        let clamped = pos.clamp(trim_start, trim_end);
        if clamped > prev {
            let chunk_chars = text
                .get(prev..clamped)
                .map_or(0, |s| u64::try_from(s.chars().count()).unwrap_or(u64::MAX));
            max_chunk = max_chunk.max(chunk_chars);
            prev = clamped;
        }
    }
    (total, max_chunk)
}

/// Collects the normalized character data of a `<text>` element (including `<tspan>`, `<a>`,
/// `<textPath>`, and `<tref>` targets), applying SVG whitespace normalization and trimming
/// outer non-preserved spaces.
pub(super) fn collect_text_element_string<'a, 'input>(
    text_node: roxmltree::Node<'a, 'input>,
    id_map: &HashMap<&'a str, roxmltree::Node<'a, 'input>>,
    initial_preserve: bool,
) -> String {
    let initial_preserve = initial_preserve
        || text_node
            .ancestors()
            .find_map(|a| a.attribute((XML_NS, "space")))
            .is_some_and(|v| v.trim() == "preserve");
    let mut text = String::new();
    let mut spans: Vec<(std::ops::Range<usize>, bool)> = Vec::new();
    let mut in_ws = false;
    collect_text_element_data(
        text_node,
        id_map,
        initial_preserve,
        0,
        &mut text,
        &mut spans,
        None,
        &mut in_ws,
    );
    let (trim_start, trim_end) = trim_outer_non_preserved(&text, &spans);
    text.get(trim_start..trim_end).unwrap_or("").to_owned()
}

fn has_valid_coord_attr(node: roxmltree::Node<'_, '_>) -> bool {
    ["x", "y"].into_iter().any(|name| {
        node.attribute(name).is_some_and(|val| {
            svgtypes::LengthListParser::from(val)
                .next()
                .is_some_and(|res| res.is_ok())
        })
    })
}

fn is_display_none_value(value: &str) -> Option<bool> {
    use rustyprint_css::properties::types::Display;
    use rustyprint_css::properties::{PropertyDeclaration, SpecifiedValue, parse_declaration};
    let decls = parse_declaration("display", value).ok()?;
    match decls.into_iter().next()? {
        PropertyDeclaration::Value(SpecifiedValue::Display(display)) => {
            Some(display == Display::None)
        }
        PropertyDeclaration::Value(_)
        | PropertyDeclaration::CssWide(_, _)
        | PropertyDeclaration::Unparsed { .. }
        | PropertyDeclaration::Custom { .. } => None,
    }
}

fn has_inline_display_none(node: roxmltree::Node<'_, '_>) -> bool {
    let mut none = node
        .attribute("display")
        .and_then(is_display_none_value)
        .unwrap_or(false);
    if let Some(style) = node.attribute("style") {
        for decl in simplecss::DeclarationTokenizer::from(style) {
            if decl.name.eq_ignore_ascii_case("display")
                && let Some(is_none) = is_display_none_value(decl.value)
            {
                none = is_none;
            }
        }
    }
    none
}

fn is_zero_font_size_value(value: &str) -> Option<bool> {
    use rustyprint_css::properties::types::{FontSize, SpecifiedLengthPercentage};
    use rustyprint_css::properties::{PropertyDeclaration, SpecifiedValue, parse_declaration};
    if let Ok(decls) = parse_declaration("font-size", value)
        && let Some(decl) = decls.into_iter().next()
    {
        return match decl {
            PropertyDeclaration::Value(SpecifiedValue::FontSize(fs)) => Some(match fs {
                FontSize::Absolute(factor) => !(factor > 0.0 && factor.is_finite()),
                FontSize::Larger | FontSize::Smaller => false,
                FontSize::Value(SpecifiedLengthPercentage::Length(len)) => {
                    !(len.value > 0.0 && len.value.is_finite())
                }
                FontSize::Value(SpecifiedLengthPercentage::Percentage(pct)) => {
                    !(pct > 0.0 && pct.is_finite())
                }
                FontSize::Value(SpecifiedLengthPercentage::Calc(_)) => false,
            }),
            PropertyDeclaration::Value(_)
            | PropertyDeclaration::CssWide(_, _)
            | PropertyDeclaration::Unparsed { .. }
            | PropertyDeclaration::Custom { .. } => None,
        };
    }
    let len = value.trim().parse::<svgtypes::Length>().ok()?;
    Some(!(len.number > 0.0 && len.number.is_finite()))
}

fn has_inline_zero_font_size(node: roxmltree::Node<'_, '_>) -> bool {
    let mut zero = node
        .attribute("font-size")
        .and_then(is_zero_font_size_value)
        .unwrap_or(false);
    if let Some(style) = node.attribute("style") {
        for decl in simplecss::DeclarationTokenizer::from(style) {
            if decl.name.eq_ignore_ascii_case("font-size")
                && let Some(is_zero) = is_zero_font_size_value(decl.value)
            {
                zero = is_zero;
            }
        }
    }
    zero
}

#[allow(clippy::too_many_arguments)]
fn collect_text_element_data<'a, 'input>(
    node: roxmltree::Node<'a, 'input>,
    id_map: &HashMap<&'a str, roxmltree::Node<'a, 'input>>,
    preserve: bool,
    depth: usize,
    out: &mut String,
    spans: &mut Vec<(std::ops::Range<usize>, bool)>,
    mut chunk_breaks: Option<&mut Vec<usize>>,
    in_ws: &mut bool,
) {
    if depth > 256 {
        return;
    }
    for child in node.children() {
        if child.is_text() {
            if let Some(raw) = child.text() {
                let start = out.len();
                append_normalized_svg_text(raw, preserve, out, in_ws);
                let end = out.len();
                if end > start {
                    spans.push((start..end, preserve));
                }
            }
        } else if child.is_element() && matches!(child.tag_name().namespace(), None | Some(SVG_NS))
        {
            let tag = child.tag_name().name();
            if !matches!(tag, "tspan" | "a" | "textPath" | "tref") {
                continue;
            }
            let child_preserve = match child.attribute((XML_NS, "space")).map(str::trim) {
                Some("preserve") => true,
                Some(_) => false,
                None => preserve,
            };
            let hidden_display = has_inline_display_none(child);
            let zero_fs = has_inline_zero_font_size(child);
            let valid_text_path = tag == "textPath"
                && (child
                    .attribute("path")
                    .is_some_and(|p| !p.trim().is_empty())
                    || child
                        .attribute((XLINK_NS, "href"))
                        .or_else(|| child.attribute("href"))
                        .and_then(href_id)
                        .is_some_and(|id| id_map.contains_key(id)));
            let starts_chunk = valid_text_path || has_valid_coord_attr(child);
            let before = out.len();
            let breaks_pos = chunk_breaks.as_deref().map_or(0, Vec::len);
            if tag == "tref" {
                let link = child
                    .attribute((XLINK_NS, "href"))
                    .or_else(|| child.attribute("href"));
                if let Some(id) = link.and_then(href_id)
                    && let Some(&target) = id_map.get(id)
                    && matches!(target.tag_name().namespace(), None | Some(SVG_NS))
                {
                    let start = out.len();
                    for desc in target.descendants().filter(roxmltree::Node::is_text) {
                        if let Some(raw) = desc.text() {
                            append_normalized_svg_text(raw, child_preserve, out, in_ws);
                        }
                    }
                    let end = out.len();
                    if end > start {
                        spans.push((start..end, child_preserve));
                    }
                }
            } else {
                let child_breaks = if hidden_display {
                    None
                } else {
                    chunk_breaks.as_deref_mut()
                };
                collect_text_element_data(
                    child,
                    id_map,
                    child_preserve,
                    depth + 1,
                    out,
                    spans,
                    child_breaks,
                    in_ws,
                );
            }
            if !hidden_display
                && !zero_fs
                && out.len() > before
                && let Some(breaks) = chunk_breaks.as_deref_mut()
            {
                if starts_chunk {
                    breaks.insert(breaks_pos, before);
                }
                if valid_text_path {
                    breaks.push(out.len());
                }
            }
        }
    }
}

fn append_normalized_svg_text(raw: &str, preserve: bool, out: &mut String, in_ws: &mut bool) {
    if preserve {
        for c in raw.chars() {
            match c {
                '\n' | '\r' | '\t' => out.push(' '),
                other => out.push(other),
            }
        }
        *in_ws = false;
    } else {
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

fn trim_outer_non_preserved(
    text: &str,
    spans: &[(std::ops::Range<usize>, bool)],
) -> (usize, usize) {
    let mut trim_start = 0usize;
    for (range, preserve) in spans {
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
    for (range, preserve) in spans.iter().rev() {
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
        (0, 0)
    } else {
        (trim_start, trim_end)
    }
}

/// A pattern or marker, its cost when the unfollowed paints and markers inside it are charged
/// nothing, and how many of each it holds.
struct Held {
    is_pattern: bool,
    alone: u64,
    paint: u64,
    marker: u64,
}

/// Bounds on the cost of every pattern application and of every marker drawing usvg makes.
///
/// A pattern or marker converted by usvg costs at most `alone + paint × Cp + marker × Cm`, where
/// `Cp` and `Cm` bound the pattern applications and marker drawings usvg finished converting
/// before it: `context-fill` / `context-stroke` take the paint of a context set before the
/// content is converted, and a value inherited from outside names a pattern or marker converted
/// within it, never itself (usvg leaves circular references out, resolving inherited paint and
/// markers to find them). So the bounds start at the costliest pattern and the costliest marker
/// alone, and grow only through conversions holding such charges. Along any chain of them usvg
/// converts each pattern once (it caches them) and each marker at most once between two patterns
/// (a marker within itself is circular), so a chain is at most `(patterns + 1) × (markers + 1)
/// − 1` long, counting those holding charges.
fn unfollowed_bounds(held: &[Held], limit: u64) -> (u64, u64) {
    /// For one kind: the costliest alone, the costliest alone among those holding charges, and
    /// the most paint and marker charges any of them holds.
    #[derive(Default)]
    struct Kind {
        most: u64,
        most_holding: u64,
        paint: u64,
        marker: u64,
        holding: u64,
    }
    impl Kind {
        fn next(&self, paint: u64, marker: u64) -> u64 {
            self.most.max(
                self.most_holding
                    .saturating_add(self.paint.saturating_mul(paint))
                    .saturating_add(self.marker.saturating_mul(marker)),
            )
        }
    }
    let mut patterns = Kind::default();
    let mut markers = Kind::default();
    for h in held {
        let kind = if h.is_pattern {
            &mut patterns
        } else {
            &mut markers
        };
        kind.most = kind.most.max(h.alone);
        if h.paint > 0 || h.marker > 0 {
            kind.most_holding = kind.most_holding.max(h.alone);
            kind.paint = kind.paint.max(h.paint);
            kind.marker = kind.marker.max(h.marker);
            kind.holding = kind.holding.saturating_add(1);
        }
    }
    let levels = patterns
        .holding
        .saturating_add(1)
        .saturating_mul(markers.holding.saturating_add(1))
        .saturating_sub(1);
    // Past the limit a bound is held at one more than it, which still exceeds it: so each bound
    // only grows, by at least one at every level that changes either, and the walk ends.
    let over = limit.saturating_add(1);
    let (mut paint, mut marker) = (patterns.most.min(over), markers.most.min(over));
    let mut level = 0u64;
    while level < levels {
        let next = (
            patterns.next(paint, marker).min(over),
            markers.next(paint, marker).min(over),
        );
        if next == (paint, marker) {
            break;
        }
        (paint, marker) = next;
        level = level.saturating_add(1);
    }
    (paint, marker)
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
    fn a_style_sheet_print_excludes_is_emptied_in_what_is_checked_and_converted() {
        let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='55'>\
                     <defs><marker id='arrow' markerWidth='5' markerHeight='5' viewBox='0 0 5 5' refX='4' refY='2'>\
                       <path d='M0 0 L4 2 L0 4 Z' fill='red'/>\
                     </marker></defs>\
                     <style media='screen'>path {marker-start:url(#arrow)}</style>\
                     <style media='print and (min-width: 1px)'>.k {stroke:blue}</style>\
                     <style media='print'>style + path {marker-end:url(#arrow)}</style>\
                     <g><style media='not print'>.k {stroke:red}</style>\
                       <path class='k' d='M10 10 H75' stroke='blue'/></g>\
                     <style media='screen'/>\
                   </svg>";
        let (est, actual, stripped) = checked_and_actual_segments(svg);
        let stripped = stripped.expect("a sheet print excludes is left out");
        assert!(est >= actual, "estimate {est} < usvg actual {actual}");
        let xml = roxmltree::Document::parse(&stripped).unwrap();
        let sheets: Vec<(Option<&str>, String)> = xml
            .descendants()
            .filter(|n| n.has_tag_name("style"))
            .map(|n| {
                let text = n.children().filter_map(|c| c.text()).collect();
                (n.attribute("media"), text)
            })
            .collect();
        // The elements stay, so `style + path` still matches as it did.
        assert_eq!(
            sheets,
            [
                (Some("screen"), String::new()),
                (
                    Some("print and (min-width: 1px)"),
                    ".k {stroke:blue}".into()
                ),
                (
                    Some("print"),
                    "style + path {marker-end:url(#arrow)}".into()
                ),
                (Some("not print"), String::new()),
                (Some("screen"), String::new()),
            ]
        );
        // What the library converts has the end marker only.
        assert_eq!(
            actual,
            usvg_segments(&svg.replace("marker-start", "marker-x"))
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

    /// Like [`usvg_segments_with_patterns`], and also counts the content of clip paths and masks
    /// once for each element they apply to, and the element each `<feImage>` draws.
    fn usvg_segments_with_effects(svg: &str) -> u64 {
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
        fn clip(clip_path: Option<&usvg::ClipPath>) -> u64 {
            clip_path.map_or(0, |c| count(c.root()).saturating_add(clip(c.clip_path())))
        }
        fn mask(m: Option<&usvg::Mask>) -> u64 {
            m.map_or(0, |m| count(m.root()).saturating_add(mask(m.mask())))
        }
        fn effects(group: &usvg::Group) -> u64 {
            let images: u64 = group
                .filters()
                .iter()
                .flat_map(|f| f.primitives())
                .map(|p| match p.kind() {
                    usvg::filter::Kind::Image(image) => count(image.root()),
                    _ => 0,
                })
                .sum();
            clip(group.clip_path())
                .saturating_add(mask(group.mask()))
                .saturating_add(images)
        }
        fn count(group: &usvg::Group) -> u64 {
            group
                .children()
                .iter()
                .map(|child| match child {
                    usvg::Node::Group(g) => count(g).saturating_add(effects(g)),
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

    /// The two badge drawings from review: a target shape painted `context-fill` or
    /// `context-stroke`, with a pattern on each `<use>`.
    #[test]
    fn context_paint_badges_never_undercount_usvg() {
        let badge = |keyword: &str, use_paint: &str| {
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='130' height='35'><style></style>\
                   <defs>\
                     <pattern id='zig' width='8' height='8' patternUnits='userSpaceOnUse'>\
                       <path d='M0 4 L2 1 L4 4 L6 1 L8 4 L6 7 L4 4 L2 7 Z' fill='#369'/>\
                     </pattern>\
                     <symbol id='badge' viewBox='0 0 20 20'>\
                       <rect x='1' y='1' width='18' height='18' fill='{keyword}'/>\
                     </symbol>\
                   </defs>\
                   <use href='#badge' x='0' width='20' height='20' {use_paint}/>\
                   <use href='#badge' x='32' width='20' height='20' {use_paint}/>\
                   <use href='#badge' x='64' width='20' height='20' {use_paint}/>\
                 </svg>"
            )
        };
        for (label, svg, converted) in [
            ("fill", badge("context-fill", "fill='url(#zig)'"), 42),
            ("stroke", badge("context-stroke", "stroke='url(#zig)'"), 69),
        ] {
            let actual = usvg_segments_with_patterns(&svg);
            assert_eq!(actual, converted, "{label}: usvg count");
            let est = estimated_segments(&svg);
            assert!(
                est >= actual,
                "{label} badge: estimate {est} < usvg actual {actual}"
            );
        }
    }

    /// `context-fill` and `context-stroke` on a `<use>` target take the paint of the nearest
    /// `<use>`, the fill and the stroke crossed as well as straight. Each case is compared with
    /// usvg, counting pattern tiles, and with a control that has a solid colour in place of the
    /// keyword.
    #[test]
    fn context_paint_across_use_never_undercounts_usvg() {
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Source {
            UseFill,
            UseStroke,
            AncestorFill,
            AncestorStroke,
        }
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Target {
            Symbol,
            Group,
            Shape,
            NestedUse,
            NestedUseKeyword,
            NestedUseOwnPaint,
        }

        fn build(prop: &str, keyword: &str, source: Source, paint: &str, target: Target) -> String {
            let (source_prop, on_ancestor) = match source {
                Source::UseFill => ("fill", false),
                Source::UseStroke => ("stroke", false),
                Source::AncestorFill => ("fill", true),
                Source::AncestorStroke => ("stroke", true),
            };
            let bind = format!(" {source_prop}='{paint}'");
            let keyword_attr = format!(" {prop}='{keyword}'");
            let leaf = |id: &str, attrs: &str| {
                format!("<path{id} d='M0 5 L20 5 L40 5 L40 15 L0 15'{attrs}/>")
            };
            let target_def = match target {
                Target::Symbol => {
                    format!("<symbol id='t'><g>{}</g></symbol>", leaf("", &keyword_attr))
                }
                Target::Group => format!("<g id='t'><g>{}</g></g>", leaf("", &keyword_attr)),
                Target::Shape => leaf(" id='t'", &keyword_attr),
                Target::NestedUse => format!(
                    "{}<g id='t'><use href='#leaf'/></g>",
                    leaf(" id='leaf'", &keyword_attr)
                ),
                // The inner `<use>` says the keyword; the leaf inherits it and resolves it
                // against the inner `<use>`.
                Target::NestedUseKeyword => format!(
                    "{}<g id='t'><use href='#leaf'{keyword_attr}/></g>",
                    leaf(" id='leaf'", "")
                ),
                // The inner `<use>` has solid paint of its own: the leaf's keyword resolves to
                // that, never to the outer `<use>`.
                Target::NestedUseOwnPaint => format!(
                    "{}<g id='t'><use href='#leaf' fill='#654321' stroke='#654321'/></g>",
                    leaf(" id='leaf'", &keyword_attr)
                ),
            };
            let uses = if on_ancestor {
                format!("<g{bind}><use href='#t'/><use href='#t' y='20'/></g>")
            } else {
                format!("<use href='#t'{bind}/><use href='#t' y='20'{bind}/>")
            };
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='60' height='60'>\
                   <defs>\
                     <pattern id='pat' width='10' height='10' patternUnits='userSpaceOnUse'>\
                       <path d='M0 0 L5 5 L10 0 L5 10 Z' fill='none' stroke='#aa3344'/>\
                     </pattern>\
                     {target_def}\
                   </defs>\
                   {uses}\
                 </svg>"
            )
        }

        let mut failures = Vec::new();
        let mut cases = 0usize;
        let mut charged_cases = 0usize;
        for prop in ["fill", "stroke"] {
            for keyword in ["context-fill", "context-stroke"] {
                for source in [
                    Source::UseFill,
                    Source::UseStroke,
                    Source::AncestorFill,
                    Source::AncestorStroke,
                ] {
                    for target in [
                        Target::Symbol,
                        Target::Group,
                        Target::Shape,
                        Target::NestedUse,
                        Target::NestedUseKeyword,
                        Target::NestedUseOwnPaint,
                    ] {
                        cases += 1;
                        let label = format!("{prop}={keyword}, pattern on {source:?}, {target:?}");
                        let svg = build(prop, keyword, source, "url(#pat)", target);
                        // What the keyword adds, in usvg's count and in the estimate: over the same
                        // SVG with a solid colour in its place.
                        let plain = build(prop, "#123456", source, "url(#pat)", target);
                        let est = estimated_segments(&svg);
                        let actual = usvg_segments_with_patterns(&svg);
                        let control_est = estimated_segments(&plain);
                        let control_actual = usvg_segments_with_patterns(&plain);
                        if est < actual {
                            failures
                                .push(format!("{label}: estimate {est} < usvg actual {actual}"));
                        }
                        let picks_source = matches!(
                            (keyword, source),
                            ("context-fill", Source::UseFill | Source::AncestorFill)
                                | ("context-stroke", Source::UseStroke | Source::AncestorStroke)
                        );
                        if picks_source && target != Target::NestedUseOwnPaint {
                            charged_cases += 1;
                            let tiles = actual.saturating_sub(control_actual);
                            if tiles == 0 {
                                failures.push(format!(
                                    "{label}: usvg count did not rise ({actual} vs {control_actual})"
                                ));
                            }
                            let charge = est.saturating_sub(control_est);
                            if charge < tiles {
                                failures.push(format!(
                                    "{label}: charge {charge} below {tiles} segments of tiles"
                                ));
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(cases, 2 * 2 * 4 * 6);
        assert_eq!(charged_cases, 2 * 2 * 2 * 5);
        assert!(
            failures.is_empty(),
            "{} of {cases} context-paint cases failed:\n{}",
            failures.len(),
            failures.join("\n")
        );
    }

    /// Shapes inside a marker that say `context-fill` or `context-stroke` take the paint of the
    /// shape the marker is drawn on, once for each marker drawn. Each case is compared with
    /// usvg, counting pattern tiles, and with a control that has a solid colour in place of the
    /// keyword.
    #[test]
    fn context_paint_inside_markers_never_undercounts_usvg() {
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Placement {
            /// The marked shape is drawn directly, with its own paint.
            Direct,
            /// The marked shape is a `<use>` target and inherits the paint of the `<use>`.
            PaintFromUse,
            /// The marked shape has its own paint and takes its markers from the `<use>`.
            MarkersFromUse,
        }
        fn build(
            prop: &str,
            keyword: &str,
            markers: &str,
            fill: &str,
            stroke: &str,
            placement: Placement,
        ) -> String {
            let paint = format!(" fill='{fill}' stroke='{stroke}'");
            let marker_attrs = format!(" {markers}");
            let host = |attrs: &str| format!("<path d='M0 5 L20 5 L40 5 L40 15'{attrs}/>");
            let body = match placement {
                Placement::Direct => format!(
                    "{}{}",
                    host(&format!("{paint}{marker_attrs}")),
                    host(&format!(
                        "{paint}{marker_attrs} transform='translate(0 20)'"
                    ))
                ),
                Placement::PaintFromUse => format!(
                    "<g id='t'>{}</g><use href='#t'{paint}/><use href='#t' y='20'{paint}/>",
                    host(&marker_attrs)
                ),
                Placement::MarkersFromUse => format!(
                    "<g id='t'>{}</g><use href='#t'{marker_attrs}/>\
                     <use href='#t' y='20'{marker_attrs}/>",
                    host(&paint)
                ),
            };
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='60' height='60'>\
                   <defs>\
                     <pattern id='pat' width='10' height='10' patternUnits='userSpaceOnUse'>\
                       <path d='M0 0 L5 5 L10 0 L5 10 Z' fill='none' stroke='#aa3344'/>\
                     </pattern>\
                     <marker id='m' markerWidth='4' markerHeight='4' refX='2' refY='2'>\
                       <path d='M0 0 L4 2 L0 4 Z' {prop}='{keyword}'/>\
                     </marker>\
                   </defs>\
                   {body}\
                 </svg>"
            )
        }

        let mut failures = Vec::new();
        let mut cases = 0usize;
        for prop in ["fill", "stroke"] {
            for keyword in ["context-fill", "context-stroke"] {
                for markers in ["marker-end='url(#m)'", "marker-mid='url(#m)'"] {
                    for patterned_fill in [true, false] {
                        for placement in [
                            Placement::Direct,
                            Placement::PaintFromUse,
                            Placement::MarkersFromUse,
                        ] {
                            cases += 1;
                            let label = format!(
                                "{prop}={keyword} in marker, {markers}, pattern on host {}, \
                                 {placement:?}",
                                if patterned_fill { "fill" } else { "stroke" }
                            );
                            let (fill, stroke) = if patterned_fill {
                                ("url(#pat)", "#123456")
                            } else {
                                ("#123456", "url(#pat)")
                            };
                            let svg = build(prop, keyword, markers, fill, stroke, placement);
                            // What the keyword adds, in usvg's count and in the estimate: over
                            // the same SVG with a solid colour in its place.
                            let plain = build(prop, "#123456", markers, fill, stroke, placement);
                            let est = estimated_segments(&svg);
                            let actual = usvg_segments_with_patterns(&svg);
                            if est < actual {
                                failures.push(format!(
                                    "{label}: estimate {est} < usvg actual {actual}"
                                ));
                            }
                            let tiles = actual.saturating_sub(usvg_segments_with_patterns(&plain));
                            let charge = est.saturating_sub(estimated_segments(&plain));
                            if charge < tiles {
                                failures.push(format!(
                                    "{label}: charge {charge} below {tiles} segments of tiles"
                                ));
                            }
                            let picks_pattern = (keyword == "context-fill") == patterned_fill;
                            if picks_pattern && tiles == 0 {
                                failures.push(format!("{label}: usvg drew no marker tiles"));
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(cases, 2 * 2 * 2 * 2 * 3);
        assert!(
            failures.is_empty(),
            "{} of {cases} marker context-paint cases failed:\n{}",
            failures.len(),
            failures.join("\n")
        );
    }

    /// A shape inside a pattern that says `context-fill` or `context-stroke` is drawn by usvg
    /// with the paint of whatever context the pattern is first converted in. The estimate does
    /// not follow which one: it charges the shape as the costliest pattern, whether the context
    /// that gets there first has a solid or a pattern stroke.
    #[test]
    fn context_paint_inside_patterns_is_charged() {
        let zig = " L2 1 L4 4".repeat(10);
        let svg_with = |use_stroke: &str, line_stroke: &str| {
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='60' height='60'>\
                   <defs>\
                     <pattern id='hatch' width='6' height='6' patternUnits='userSpaceOnUse'>\
                       <path d='M0 6 L6 0' fill='none' stroke='{line_stroke}'/>\
                     </pattern>\
                     <pattern id='zig' width='8' height='8' patternUnits='userSpaceOnUse'>\
                       <path d='M0 4{zig} Z' fill='#369'/>\
                     </pattern>\
                     <g id='t'><rect width='10' height='10' fill='url(#hatch)'/></g>\
                   </defs>\
                   <use href='#t' stroke='{use_stroke}'/>{}\
                 </svg>",
                "<rect x='20' width='10' height='10' fill='url(#hatch)' stroke='#123'/>".repeat(20)
            )
        };
        for (label, use_stroke) in [("solid", "#123456"), ("pattern", "url(#zig)")] {
            let svg = svg_with(use_stroke, "context-stroke");
            let report = check_svg(&svg).unwrap_or_else(|e| panic!("{label}: refused: {e}"));
            let actual = usvg_segments_with_patterns(&svg);
            assert!(
                report.expanded_segments >= actual,
                "{label}: estimate {} < usvg actual {actual}",
                report.expanded_segments
            );
            // Against the same document with a colour in place of the keyword: usvg converts the
            // hatch once, in the context of the `<use>`, and every rect then draws the zigzag
            // inside it; the keyword's charge must cover that.
            let control = svg_with(use_stroke, "#123");
            let rise = actual.saturating_sub(usvg_segments_with_patterns(&control));
            let charged = report
                .expanded_segments
                .saturating_sub(estimated_segments(&control));
            assert!(
                charged >= rise,
                "{label}: keyword charged {charged} below usvg's rise {rise}"
            );
            if label == "pattern" {
                assert!(
                    rise >= 20 * 22,
                    "{label}: usvg draws the zigzag in every rect"
                );
            }
        }
    }

    /// The reviewed `<feImage>` case: a later element of a kind usvg does not convert reuses the
    /// target's `id`. usvg still draws the original target, so its charge must stay.
    #[test]
    fn fe_image_target_id_reused_by_later_unknown_element_is_still_charged() {
        let big = "L1 1".repeat(20);
        let svg_with = |extra: &str| {
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>\
                   <defs>\
                     <path id='big' d='M0 0{big}' fill='none' stroke='blue'/>\
                     <filter id='f'><feImage href='#big'/></filter>\
                     {extra}\
                   </defs>\
                   {}\
                 </svg>",
                "<rect filter='url(#f)' width='10' height='10'/>".repeat(10)
            )
        };
        let control = svg_with("");
        let reused = svg_with("<metadata id='big'/>");
        let control_actual = usvg_segments_with_effects(&control);
        assert!(
            control_actual >= 21,
            "usvg draws the image target ({control_actual})"
        );
        assert_eq!(usvg_segments_with_effects(&reused), control_actual);
        for (label, svg) in [("control", &control), ("reused id", &reused)] {
            let est = estimated_segments(svg);
            let actual = usvg_segments_with_effects(svg);
            assert!(
                est >= actual,
                "{label}: estimate {est} < usvg actual {actual}"
            );
        }
        assert!(estimated_segments(&reused) >= estimated_segments(&control));
    }

    /// For every kind of `id` lookup, two elements share an `id` and differ in cost, in both
    /// orders, both reachable or the later one inside an element usvg does not convert. The
    /// estimate is never below usvg's count.
    #[test]
    fn duplicate_ids_of_every_lookup_never_undercount_usvg() {
        fn path(n: usize) -> String {
            format!("M0 0{}", " L1 1".repeat(n))
        }
        // (kind, definition of a candidate with the given id and segment count, users)
        let def = |kind: &str, id: &str, n: usize| -> String {
            let d = path(n);
            match kind {
                "use" => format!("<g id='{id}'><path d='{d}' fill='none' stroke='blue'/></g>"),
                "pattern" => format!(
                    "<pattern id='{id}' width='10' height='10' patternUnits='userSpaceOnUse'>\
                       <path d='{d}' fill='none' stroke='red'/></pattern>"
                ),
                "marker" => format!(
                    "<marker id='{id}' markerWidth='4' markerHeight='4'>\
                       <path d='{d}' fill='none' stroke='red'/></marker>"
                ),
                "filter" => format!("<filter id='{id}'><feImage href='#src{n}'/></filter>"),
                "clipPath" => format!("<clipPath id='{id}'><path d='{d}'/></clipPath>"),
                "mask" => format!("<mask id='{id}'><path d='{d}' fill='white'/></mask>"),
                "feImage" => format!("<path id='{id}' d='{d}' fill='none' stroke='blue'/>"),
                _ => panic!("unknown kind {kind}"),
            }
        };
        let users = |kind: &str| -> String {
            let one = match kind {
                "use" => "<use href='#r'/>".to_owned(),
                "pattern" => "<rect width='20' height='20' fill='url(#r)'/>".to_owned(),
                "marker" => "<path d='M0 5 H40' stroke='blue' marker-end='url(#r)'/>".to_owned(),
                "filter" => "<rect width='20' height='20' filter='url(#r)'/>".to_owned(),
                "clipPath" => "<rect width='20' height='20' clip-path='url(#r)'/>".to_owned(),
                "mask" => "<rect width='20' height='20' mask='url(#r)'/>".to_owned(),
                "feImage" => "<rect width='20' height='20' filter='url(#fi)'/>".to_owned(),
                _ => panic!("unknown kind {kind}"),
            };
            // Enough users that the definitions' own geometry cannot cover a missed charge.
            one.repeat(10)
        };
        let svg = |kind: &str, first: usize, second: usize, later_hidden: bool, rename: bool| {
            let later_id = if rename { "r2" } else { "r" };
            let later = def(kind, later_id, second);
            let later = if later_hidden {
                format!("<unknownwrap>{later}</unknownwrap>")
            } else {
                later
            };
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>\
                   <defs>\
                     <path id='src2' d='{}' fill='none' stroke='blue'/>\
                     <path id='src30' d='{}' fill='none' stroke='blue'/>\
                     {}{}{later}\
                   </defs>\
                   {}\
                 </svg>",
                path(2),
                path(30),
                if kind == "feImage" {
                    "<filter id='fi'><feImage href='#r'/></filter>"
                } else {
                    ""
                },
                def(kind, "r", first),
                users(kind)
            )
        };
        let mut failures = Vec::new();
        for kind in [
            "use", "pattern", "marker", "filter", "clipPath", "mask", "feImage",
        ] {
            for (first, second) in [(2, 30), (30, 2)] {
                for later_hidden in [false, true] {
                    let doc = svg(kind, first, second, later_hidden, false);
                    let est = estimated_segments(&doc);
                    let actual = usvg_segments_with_effects(&doc);
                    let label = format!(
                        "{kind}: {first} then {second} segments{}",
                        if later_hidden {
                            ", later one hidden"
                        } else {
                            ""
                        }
                    );
                    if est < actual {
                        failures.push(format!("{label}: estimate {est} < usvg actual {actual}"));
                    }
                    if kind == "use" {
                        // `<use>` lookup is exact: usvg and the estimate both take the first
                        // element with the `id`, so renaming the later one changes neither.
                        let renamed = svg(kind, first, second, later_hidden, true);
                        if usvg_segments_with_effects(&renamed) != actual {
                            failures.push(format!("{label}: usvg does not take the first"));
                        }
                        if estimated_segments(&renamed) != est {
                            failures.push(format!("{label}: estimate does not take the first"));
                        }
                    }
                }
            }
        }
        assert!(
            failures.is_empty(),
            "{} duplicate-id cases failed:\n{}",
            failures.len(),
            failures.join("\n")
        );
    }

    /// A document whose ids are unique is estimated exactly as before duplicate ids were
    /// charged at their costliest candidate.
    #[test]
    fn unique_ids_estimate_unchanged() {
        let svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>\
               <defs>\
                 <path id='src' d='M0 0{l}' fill='none' stroke='blue'/>\
                 <g id='u'><path d='M0 0{l}' fill='none' stroke='blue'/></g>\
                 <pattern id='p' width='10' height='10' patternUnits='userSpaceOnUse'>\
                   <path d='M0 0{l}' fill='none' stroke='red'/></pattern>\
                 <marker id='m' markerWidth='4' markerHeight='4'>\
                   <path d='M0 0{l}' fill='none' stroke='red'/></marker>\
                 <filter id='f'><feImage href='#src'/></filter>\
                 <clipPath id='c'><path d='M0 0{l}'/></clipPath>\
                 <mask id='k'><path d='M0 0{l}' fill='white'/></mask>\
               </defs>\
               <use href='#u'/><use href='#u'/>\
               <rect width='20' height='20' fill='url(#p)' filter='url(#f)'/>\
               <path d='M0 5 H40 V50' stroke='url(#p)' marker-mid='url(#m)' marker-end='url(#m)'/>\
               <rect width='20' height='20' clip-path='url(#c)' mask='url(#k)'/>\
             </svg>",
            l = " L1 1".repeat(7)
        );
        assert_eq!(estimated_segments(&svg), UNIQUE_IDS_ESTIMATE);
    }

    /// The estimate of [`unique_ids_estimate_unchanged`]'s document before this change: 159,
    /// and 20 more since usvg's own clip rectangle is charged for each of its four marker
    /// drawings.
    const UNIQUE_IDS_ESTIMATE: u64 = 179;

    /// The linked effect chain depth takes the deepest chain among elements sharing an `id`:
    /// usvg may follow either one.
    #[test]
    fn effect_chain_depth_follows_every_candidate_of_a_duplicate_id() {
        let chain = |from: usize, to: usize| -> String {
            (from..to)
                .map(|i| {
                    format!(
                        "<mask id='m{i}' mask='url(#m{})'><rect width='1' height='1' \
                         fill='white'/></mask>",
                        i + 1
                    )
                })
                .collect()
        };
        let end = "<rect width='1' height='1' fill='white'/>";
        let svg_with = |defs: &str| {
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='10' height='10'>\
                   <defs>{defs}</defs><rect width='5' height='5' mask='url(#m0)'/>\
                 </svg>"
            )
        };
        let refused = |svg: &str| {
            let xml = roxmltree::Document::parse(svg).unwrap();
            let bounds = segments::Bounds::of(&xml);
            matches!(
                check(&xml, &bounds, &SvgLimits::default()),
                Err(SvgError::LimitExceeded {
                    limit: SvgLimit::EffectDepth,
                    ..
                })
            )
        };
        let long = format!("{}<mask id='m12'>{end}</mask>", chain(0, 12));
        assert!(
            refused(&svg_with(&long)),
            "control: a 13-mask chain is refused"
        );
        let short = format!("{}<mask id='m3'>{end}</mask>", chain(0, 3));
        assert!(
            !refused(&svg_with(&short)),
            "control: a 4-mask chain is accepted"
        );
        // `m5` continues the chain, and a later `m5` inside an element usvg does not convert
        // ends it: usvg follows the first.
        let later_short = format!(
            "{}<unknownwrap><mask id='m5'>{end}</mask></unknownwrap>",
            long
        );
        assert!(refused(&svg_with(&later_short)), "later short candidate");
        // The reverse: a short `m5` first, inside an element usvg does not convert, and the
        // long chain after it.
        let earlier_short = format!("<unknownwrap><mask id='m5'>{end}</mask></unknownwrap>{long}");
        assert!(
            refused(&svg_with(&earlier_short)),
            "earlier short candidate"
        );
    }

    fn check_svg(svg: &str) -> Result<RefReport, SvgError> {
        let xml = roxmltree::Document::parse(svg).unwrap();
        let bounds = segments::Bounds::of(&xml);
        check(&xml, &bounds, &SvgLimits::default())
    }

    /// The definitions shared by the reviewed chart and icon sheets: a hatch whose line takes
    /// the stroke of its context, a dot pattern, a legend and an arrow marker.
    const REVIEWED_CHART_DEFS: &str = r##"
    <pattern id="hatch" width="9" height="9" patternUnits="userSpaceOnUse">
      <path d="M0 9L9 0" fill="none" stroke="context-stroke" stroke-width="2"/>
    </pattern>
    <pattern id="dots" width="6" height="6" patternUnits="userSpaceOnUse">
      <rect width="6" height="6" fill="#bfdbfe"/>
      <circle cx="3" cy="3" r="1" fill="#1d4ed8"/>
    </pattern>
    <g id="legend">
      <rect width="24" height="15" fill="#f1f5f9" stroke="none"/>
      <rect width="24" height="15" fill="url(#hatch)" stroke="none"/>
    </g>
    <marker id="arrow" markerWidth="6" markerHeight="6" refX="5" refY="3" orient="auto">
      <path d="M0 0L6 3L0 6Z" fill="#1d4ed8"/>
    </marker>"##;

    /// The reviewed chart: the legend's `<use>` gives the hatch line its stroke, and an
    /// unrelated data line has a dotted stroke and an arrow marker.
    fn reviewed_chart() -> String {
        format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="420" height="220" viewBox="0 0 420 220">
  <defs>{REVIEWED_CHART_DEFS}
  </defs>
  <rect width="420" height="220" fill="white"/>
  <path d="M40 25V180H395" fill="none" stroke="#475569"/>
  <path d="M50 155L117 118L184 128L251 77L311 88L376 46" fill="none"
        stroke="url(#dots)" stroke-width="5" marker-end="url(#arrow)"/>
  <use href="#legend" x="48" y="191" stroke="#475569"/>
  <text x="80" y="202" font-size="13">Forecast</text>
</svg>"##
        )
    }

    /// The reviewed icon sheets: icons whose square says `fill="context-fill"`, every ninth
    /// one coloured by the dot pattern (or, unpatterned, by a solid colour), and the legend.
    fn reviewed_icon_sheet(icons: usize, patterned: bool) -> String {
        let colors = ["#0f766e", "#7c3aed", "#0369a1"];
        let uses: String = (0..icons)
            .map(|i| {
                let fill = match (i % 9, patterned) {
                    (0, true) => "url(#dots)",
                    (0, false) => "#0369a1",
                    _ => colors[(i - 1) % 3],
                };
                format!(
                    "<use href=\"#icon\" x=\"{}\" y=\"{}\" fill=\"{fill}\"/>\n",
                    5 + 8 * (i % 70),
                    5 + 10 * (i / 70)
                )
            })
            .collect();
        format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="600" height="480" viewBox="0 0 600 480"><defs>{REVIEWED_CHART_DEFS}
  <g id="icon"><rect width="8" height="8" rx="1" fill="context-fill"/><path d="M2 4h4" stroke="white"/></g></defs>
{uses}<use href="#legend" x="12" y="428" stroke="#475569"/><text x="44" y="440" font-size="13">Forecast</text></svg>"##
        )
    }

    /// Valid drawings in which a pattern's content says `context-stroke` and an unrelated
    /// element has a pattern paint are estimated, not refused, and not below usvg's count.
    #[test]
    fn context_paint_beside_unrelated_pattern_paint_is_estimated_not_refused() {
        for (label, svg) in [
            ("chart", reviewed_chart()),
            ("70 icons", reviewed_icon_sheet(70, true)),
            ("2,800 icons", reviewed_icon_sheet(2_800, true)),
            ("70 solid icons", reviewed_icon_sheet(70, false)),
        ] {
            let report = check_svg(&svg).unwrap_or_else(|e| panic!("{label}: refused: {e}"));
            let actual = usvg_segments_with_patterns(&svg);
            assert!(
                report.expanded_segments >= actual,
                "{label}: estimate {} < usvg actual {actual}",
                report.expanded_segments
            );
        }
    }

    /// Where a value is declared on an element outside a resource definition.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Ancestor {
        Svg,
        Defs,
        Group,
    }

    /// How a value is declared.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum How {
        Attribute,
        Rule,
        Inline,
    }

    /// A resource whose content inherits a value from an ancestor outside it.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Kind {
        Marker,
        Pattern,
        Mask,
        ClipPath,
        Filter,
    }

    const ANCESTORS: [Ancestor; 3] = [Ancestor::Svg, Ancestor::Defs, Ancestor::Group];
    const HOWS: [How; 3] = [How::Attribute, How::Rule, How::Inline];
    const KINDS: [Kind; 5] = [
        Kind::Marker,
        Kind::Pattern,
        Kind::Mask,
        Kind::ClipPath,
        Kind::Filter,
    ];

    /// An SVG in which `prop: value` is declared on `ancestor`, outside the definition of a
    /// resource of `kind` whose content does not set `prop` itself. The resource is drawn ten
    /// times, each time in a context (a marked shape, or a `<use>`) whose fill and stroke are
    /// `context`. Every other shape sets its own fill, stroke and markers.
    fn inherited_into_resource(
        prop: &str,
        value: &str,
        ancestor: Ancestor,
        how: How,
        kind: Kind,
        context: &str,
    ) -> String {
        let (decl, css) = match how {
            How::Attribute => (format!(" {prop}='{value}'"), String::new()),
            How::Rule => (
                " id='anc'".to_owned(),
                format!("#anc {{ {prop}: {value} }}"),
            ),
            How::Inline => (format!(" style='{prop}: {value}'"), String::new()),
        };
        let own = "fill='#123456' stroke='none' marker-end='none'";
        let resource = match kind {
            Kind::Marker => "<marker id='m' markerWidth='4' markerHeight='4' refX='2' refY='2'>\
                               <path d='M0 0 L4 2 L0 4 Z'/></marker>"
                .to_owned(),
            Kind::Pattern => "<pattern id='inner' width='6' height='6' \
                                patternUnits='userSpaceOnUse'>\
                                <path d='M0 6 L6 0 L3 3 Z'/></pattern>"
                .to_owned(),
            Kind::Mask => "<mask id='k'><path d='M0 0 H20 V20 Z'/></mask>".to_owned(),
            Kind::ClipPath => "<clipPath id='c'><path d='M0 0 H20 V20 Z'/></clipPath>".to_owned(),
            Kind::Filter => "<filter id='f'><feImage href='#src'/></filter>\
                             <path id='src' d='M0 0 L4 2 L0 4 Z'/>"
                .to_owned(),
        };
        let user = match kind {
            Kind::Marker => String::new(),
            Kind::Pattern => {
                "<g id='t'><rect width='20' height='20' fill='url(#inner)' stroke='none' \
                 marker-end='none'/></g>"
                    .to_owned()
            }
            Kind::Mask => {
                format!("<g id='t'><rect width='20' height='20' mask='url(#k)' {own}/></g>")
            }
            Kind::ClipPath => {
                format!("<g id='t'><rect width='20' height='20' clip-path='url(#c)' {own}/></g>")
            }
            Kind::Filter => {
                format!("<g id='t'><rect width='20' height='20' filter='url(#f)' {own}/></g>")
            }
        };
        let body = match kind {
            Kind::Marker => format!(
                "<path d='M0 5 L20 5 L40 5' fill='{context}' stroke='{context}' \
                 marker-mid='url(#m)' marker-end='url(#m)'/>"
            )
            .repeat(10),
            _ => format!("<use href='#t' fill='{context}' stroke='{context}'/>").repeat(10),
        };
        let big = format!(
            "<pattern id='big' width='10' height='10' patternUnits='userSpaceOnUse'>\
               <path d='M0 0{}' fill='none' stroke='red' marker-end='none'/></pattern>\
             <marker id='dot' markerWidth='4' markerHeight='4'>\
               <path d='M0 0{}' {own}/></marker>",
            " L1 1".repeat(20),
            " L1 1".repeat(7)
        );
        let (svg_decl, defs_decl, inner) = match ancestor {
            Ancestor::Svg => (decl.as_str(), "", resource),
            Ancestor::Defs => ("", decl.as_str(), resource),
            Ancestor::Group => ("", "", format!("<g{decl}>{resource}</g>")),
        };
        format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='60' height='60'{svg_decl}>\
               <style>{css}</style>\
               <defs>{big}{user}</defs>\
               <defs{defs_decl}>{inner}</defs>\
               {body}\
             </svg>"
        )
    }

    /// `context-fill` and `context-stroke` declared on an ancestor outside a marker, pattern,
    /// mask, clip path or filter reach the shapes inside it: usvg walks a shape's ancestors in
    /// the document, through the resource definition, and resolves the keyword against the
    /// context it is drawn in. The estimate is never below usvg's count with pattern tiles.
    #[test]
    fn context_paint_inherited_into_resources_never_undercounts_usvg() {
        let mut failures = Vec::new();
        let mut cases = 0usize;
        let mut rising = 0usize;
        for prop in ["fill", "stroke"] {
            for keyword in ["context-fill", "context-stroke"] {
                for ancestor in ANCESTORS {
                    for how in HOWS {
                        for kind in KINDS {
                            cases += 1;
                            let label = format!(
                                "{prop}={keyword} on {ancestor:?} by {how:?} into {kind:?}"
                            );
                            let svg = inherited_into_resource(
                                prop,
                                keyword,
                                ancestor,
                                how,
                                kind,
                                "url(#big)",
                            );
                            let est = estimated_segments(&svg);
                            let actual = usvg_segments_with_effects(&svg);
                            if est < actual {
                                failures.push(format!(
                                    "{label}: estimate {est} < usvg actual {actual}"
                                ));
                            }
                            // What the keyword adds, in usvg's count and in the estimate: over
                            // the same SVG with a solid colour in its place.
                            let plain = inherited_into_resource(
                                prop,
                                "#123456",
                                ancestor,
                                how,
                                kind,
                                "url(#big)",
                            );
                            let tiles = actual.saturating_sub(usvg_segments_with_effects(&plain));
                            if tiles > 0 {
                                rising += 1;
                            }
                            // usvg fills clip paths black and never strokes them.
                            if kind != Kind::ClipPath && tiles == 0 {
                                failures.push(format!(
                                    "{label}: usvg drew no tiles through the keyword"
                                ));
                            }
                            let charge = est.saturating_sub(estimated_segments(&plain));
                            if charge < tiles {
                                failures.push(format!(
                                    "{label}: charge {charge} below {tiles} segments of tiles"
                                ));
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(cases, 2 * 2 * 3 * 3 * 5);
        assert_eq!(rising, 2 * 2 * 3 * 3 * 4);
        assert!(
            failures.is_empty(),
            "{} failures in {cases} inherited context-paint cases:\n{}",
            failures.len(),
            failures.join("\n")
        );
    }

    /// Pattern paint and markers declared on an ancestor outside a resource definition reach
    /// the shapes inside it in usvg as well, so the estimate must not drop them there either.
    #[test]
    fn paint_and_markers_inherited_into_resources_never_undercount_usvg() {
        let mut failures = Vec::new();
        let mut cases = 0usize;
        for (prop, value) in [
            ("fill", "url(#big)"),
            ("stroke", "url(#big)"),
            ("marker-end", "url(#dot)"),
        ] {
            for ancestor in ANCESTORS {
                for how in HOWS {
                    for kind in KINDS {
                        cases += 1;
                        let label =
                            format!("{prop}: {value} on {ancestor:?} by {how:?} into {kind:?}");
                        let svg =
                            inherited_into_resource(prop, value, ancestor, how, kind, "#123456");
                        let est = estimated_segments(&svg);
                        let actual = usvg_segments_with_effects(&svg);
                        if est < actual {
                            failures
                                .push(format!("{label}: estimate {est} < usvg actual {actual}"));
                        }
                    }
                }
            }
        }
        assert_eq!(cases, 3 * 3 * 3 * 5);
        assert!(
            failures.is_empty(),
            "{} failures in {cases} inherited paint cases:\n{}",
            failures.len(),
            failures.join("\n")
        );
    }

    /// The reviewed cases: a keyword on `<svg>`, `<defs>` or a `<g>` enclosing a marker or a
    /// pattern.
    #[test]
    fn reviewed_inherited_context_paint_cases_never_undercount_usvg() {
        let pat = format!(
            "<pattern id='pat' width='10' height='10' patternUnits='userSpaceOnUse'>\
               <path d='M0 0{}' fill='none' stroke='red'/></pattern>",
            " L1 1".repeat(20)
        );
        let marker = "<marker id='m' markerWidth='10' markerHeight='10'>\
                        <path d='M0 0 L4 2 L0 4 Z'/></marker>";
        let hosts = |paint: &str| {
            format!(
                "<path d='M0 5 L20 5 L40 5' {paint} marker-mid='url(#m)' marker-end='url(#m)'/>"
            )
            .repeat(10)
        };
        let svg_open = "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'";
        for (label, svg) in [
            (
                "fill on svg, marker",
                format!(
                    "{svg_open} fill='context-fill'><defs>{pat}{marker}</defs>{}</svg>",
                    hosts("fill='url(#pat)' stroke='black'")
                ),
            ),
            (
                "fill on group, marker",
                format!(
                    "{svg_open}><defs>{pat}<g fill='context-fill'>{marker}</g></defs>{}</svg>",
                    hosts("fill='url(#pat)' stroke='black'")
                ),
            ),
            (
                "stroke on defs, marker",
                format!(
                    "{svg_open}><defs stroke='context-stroke'>{pat}{marker}</defs>{}</svg>",
                    hosts("fill='black' stroke='url(#pat)'")
                ),
            ),
            (
                "stroke on svg, pattern",
                format!(
                    "{svg_open} stroke='context-stroke'><defs>\
                       <pattern id='big' width='10' height='10' patternUnits='userSpaceOnUse'>\
                         <path d='M0 0{}' fill='none' stroke='red'/></pattern>\
                       <pattern id='hatch' width='6' height='6' patternUnits='userSpaceOnUse'>\
                         <path d='M0 6 L6 0' fill='none'/></pattern>\
                       <g id='t'><rect width='20' height='20' fill='url(#hatch)'/></g>\
                     </defs>{}</svg>",
                    " L1 1".repeat(20),
                    "<use href='#t' stroke='url(#big)'/>".repeat(10)
                ),
            ),
        ] {
            let actual = usvg_segments_with_patterns(&svg);
            let report = check_svg(&svg).unwrap_or_else(|e| panic!("{label}: refused: {e}"));
            assert!(
                report.expanded_segments >= actual,
                "{label}: estimate {} < usvg actual {actual}",
                report.expanded_segments
            );
        }
    }

    /// A `<use>` (or a `<g>` around it) says `fill='context-stroke'` while that `<use>` has a
    /// pattern stroke of its own, or the reverse. The leaf inherits the keyword and usvg
    /// resolves it against that `<use>`'s pattern. Four uses, so that a charge dropped at the
    /// `<use>` shows below usvg's count.
    #[test]
    fn context_paint_on_a_use_with_its_own_pattern_is_charged() {
        #[derive(Clone, Copy, Debug)]
        enum Place {
            Direct,
            GroupAround,
            Nested,
        }
        fn build(
            keyword_prop: &str,
            keyword: &str,
            paint_prop: &str,
            paint: &str,
            place: Place,
        ) -> String {
            let leaf = "<path id='leaf' d='M0 5 L20 5 L40 5 L40 15 L0 15'/>";
            let body = match place {
                Place::Direct => {
                    format!("<use href='#leaf' {keyword_prop}='{keyword}' {paint_prop}='{paint}'/>")
                        .repeat(4)
                }
                Place::GroupAround => format!(
                    "<g {keyword_prop}='{keyword}'><use href='#leaf' {paint_prop}='{paint}'/></g>"
                )
                .repeat(4),
                Place::Nested => "<use href='#t' fill='#654321' stroke='#654321'/>".repeat(4),
            };
            let nested = format!(
                "<g id='t'><use href='#leaf' {keyword_prop}='{keyword}' {paint_prop}='{paint}'/></g>"
            );
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='60' height='120'><defs>\
                   <pattern id='pat' width='10' height='10' patternUnits='userSpaceOnUse'>\
                     <path d='M0 0 L5 5 L10 0 L5 10 Z' fill='none' stroke='#aa3344'/></pattern>\
                   {leaf}{nested}</defs>{body}</svg>"
            )
        }
        let mut failures = Vec::new();
        for (keyword_prop, keyword, paint_prop) in [
            ("fill", "context-stroke", "stroke"),
            ("stroke", "context-fill", "fill"),
        ] {
            for place in [Place::Direct, Place::GroupAround, Place::Nested] {
                let label =
                    format!("{keyword_prop}={keyword} with {paint_prop} pattern, {place:?}");
                let svg = build(keyword_prop, keyword, paint_prop, "url(#pat)", place);
                let control = build(keyword_prop, keyword, paint_prop, "#123456", place);
                let est = estimated_segments(&svg);
                let actual = usvg_segments_with_patterns(&svg);
                if est < actual {
                    failures.push(format!("{label}: estimate {est} < usvg actual {actual}"));
                }
                // What the keyword adds, in usvg's count and in the estimate: over the same SVG
                // with a solid colour in its place, and with solid paint on the `<use>`.
                let plain = build(keyword_prop, "#123456", paint_prop, "url(#pat)", place);
                let tiles = actual.saturating_sub(usvg_segments_with_patterns(&plain));
                if actual <= usvg_segments_with_patterns(&control) || tiles == 0 {
                    failures.push(format!("{label}: usvg drew no tiles through the keyword"));
                }
                let charge = est.saturating_sub(estimated_segments(&plain));
                if charge < tiles {
                    failures.push(format!(
                        "{label}: charge {charge} below {tiles} segments of tiles"
                    ));
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// usvg converts each pattern once, in the context of its first use, and a keyword inside
    /// it takes the paint of that context, which may be another pattern converted earlier in
    /// another context. Here `p2`'s lines take `p3`, and `p1`'s lines take `p2`: one level
    /// deeper than the costliest pattern alone covers.
    #[test]
    fn context_paint_nested_through_patterns_never_undercounts_usvg() {
        let lines = "<path d='M0 0 L1 1' fill='none' stroke='context-stroke'/>".repeat(5);
        let svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'><defs>\
               <pattern id='p3' width='10' height='10' patternUnits='userSpaceOnUse'>\
                 <path d='M0 0{}' fill='none' stroke='red'/></pattern>\
               <pattern id='p2' width='10' height='10' patternUnits='userSpaceOnUse'>{lines}</pattern>\
               <pattern id='p1' width='10' height='10' patternUnits='userSpaceOnUse'>{lines}</pattern>\
               <rect id='a' width='10' height='10' fill='url(#p2)' stroke='none'/>\
               <rect id='b' width='10' height='10' fill='url(#p1)' stroke='none'/>\
             </defs>\
             <use href='#a' stroke='url(#p3)'/>\
             <use href='#b' stroke='url(#p2)'/>\
             {}</svg>",
            " L1 1".repeat(20),
            "<rect width='10' height='10' fill='url(#p1)' stroke='none'/>".repeat(10)
        );
        let actual = usvg_segments_with_patterns(&svg);
        assert!(actual > 5_000, "usvg nests the patterns ({actual})");
        let est = estimated_segments(&svg);
        assert!(est >= actual, "estimate {est} < usvg actual {actual}");
    }

    /// The reviewed pattern case's shape: `<pattern id='a'>` draws `#x`, `<pattern id='b'>`
    /// takes `a`'s content, twenty rects draw `#b`, and the given elements come before and
    /// after `a`.
    fn pattern_chain(before_a: &str, after_a: &str) -> String {
        format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'><defs>{before_a}\
               <pattern id='a' width='10' height='10' patternUnits='userSpaceOnUse'>\
                 <path d='M0 0{}' fill='none' stroke='blue'/>\
                 <rect width='5' height='5' fill='url(#x)'/></pattern>\
               {after_a}<pattern id='b' href='#a'/>\
             </defs>{}</svg>",
            " L1 1".repeat(50),
            "<rect width='20' height='20' fill='url(#b)'/>".repeat(20)
        )
    }

    /// The reviewed mask case's shape, built the same way.
    fn mask_chain(before_a: &str, after_a: &str) -> String {
        format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'><defs>{before_a}\
               <mask id='a' mask='url(#x)'><path d='M0 0{}' fill='none' stroke='white'/></mask>\
               {after_a}<mask id='b' mask='url(#a)'><rect width='5' height='5' fill='white'/></mask>\
             </defs>{}</svg>",
            " L1 1".repeat(50),
            "<rect width='20' height='20' mask='url(#b)'/>".repeat(20)
        )
    }

    const PLAIN_X: &str = "<pattern id='x' width='10' height='10' patternUnits='userSpaceOnUse'>\
                           <path d='M0 0 L1 1' stroke='black'/></pattern>";
    const CYCLIC_X: &str = "<pattern id='x' width='10' height='10' patternUnits='userSpaceOnUse'>\
                            <rect width='5' height='5' fill='url(#b)'/></pattern>";

    /// A pattern drawing `refs` rects in itself, beside `others` empty patterns sharing its id.
    fn self_cycle_with_repeated_id(refs: usize, others: usize) -> String {
        format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='10' height='10'><defs>\
               <pattern id='p' width='1' height='1'>{}</pattern>{}\
             </defs><rect width='10' height='10' fill='url(#p)'/></svg>",
            "<rect width='1' height='1' fill='url(#p)'/>".repeat(refs),
            "<pattern id='p'/>".repeat(others)
        )
    }

    /// A reference cycle among resources declines the document whatever its ids: unique,
    /// repeated and referenced (the cycle running through the candidate usvg takes, through
    /// one it does not, or through the earlier of two), or repeated and never referenced.
    #[test]
    fn resource_cycles_are_declined_whatever_the_ids() {
        let hidden = |x: &str| format!("<unknownwrap>{x}</unknownwrap>");
        for (label, svg) in [
            ("unique ids", pattern_chain(CYCLIC_X, "")),
            ("pattern", pattern_chain(PLAIN_X, &hidden(CYCLIC_X))),
            (
                "mask",
                mask_chain(
                    "<mask id='x'><path d='M0 0 L1 1' stroke='white'/></mask>",
                    &hidden(
                        "<mask id='x' mask='url(#b)'><rect width='5' height='5' fill='white'/></mask>",
                    ),
                ),
            ),
            ("earlier candidate", pattern_chain(CYCLIC_X, PLAIN_X)),
            (
                "unreferenced repeated id",
                pattern_chain(CYCLIC_X, "<g id='unused'/><g id='unused'/>"),
            ),
            // A pattern past the limit before the cycle: the cycle pass declines the document
            // before any of it is costed, so the cycle is named rather than the limit.
            (
                "earlier candidate, after a pattern past the limit",
                pattern_chain(CYCLIC_X, PLAIN_X).replacen(
                    "'><defs>",
                    &format!(
                        "'><pattern id='huge' width='1' height='1'><g id='big'>\
                           <path d='M0 0{}'/></g>{}</pattern><defs>",
                        " L1 1".repeat(20_000),
                        "<use href='#big'/>".repeat(101)
                    ),
                    1,
                ),
            ),
        ] {
            assert!(
                declined_for_cycle(&svg),
                "{label}: must be declined for the cycle, got {:?}",
                check_svg(&svg).map(|r| r.expanded_segments)
            );
        }
    }

    /// The estimate at the start of round 6 of the document with repeated ids and no cycle in
    /// [`gradient_cycles_are_left_out_not_declined`].
    const REPEATED_ID_ONLY_ESTIMATE: u64 = 1_514;

    /// Documents with unique ids and no `context-fill` / `context-stroke`, estimated exactly as
    /// at the start of this change.
    #[test]
    fn unique_ids_without_context_keywords_estimate_as_before() {
        let l = " L1 1".repeat(9);
        let docs = [
            (
                "markers and pattern from a use",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'><defs>\
                       <pattern id='p' width='8' height='8' patternUnits='userSpaceOnUse'>\
                         <path d='M0 0{l}' fill='none' stroke='red'/></pattern>\
                       <marker id='m' markerWidth='4' markerHeight='4'>\
                         <path d='M0 0{l}' fill='none' stroke='blue'/></marker>\
                       <g id='t'><path d='M0 5 H40 V20 H60'/><rect width='5' height='5' fill='#123'/></g>\
                     </defs>\
                     <use href='#t' fill='url(#p)' marker-start='url(#m)' marker-end='url(#m)'/>\
                     <use href='#t' stroke='url(#p)' style='marker: url(#m)'/>\
                     <g fill='url(#p)'><use href='#t'/></g></svg>"
                ),
                // 280 before usvg's own clip rectangles were charged: 18 of them.
                370u64,
            ),
            (
                "style sheet classes with importance",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>\
                       <style>.a {{ fill: url(#p) }} .b {{ fill: #123 !important }} \
                              g > .c {{ stroke: url(#p) }} .d:first-child {{ marker-mid: url(#m) }}</style>\
                       <defs>\
                         <pattern id='p' width='8' height='8' patternUnits='userSpaceOnUse'>\
                           <path d='M0 0{l}' fill='none' stroke='red'/></pattern>\
                         <marker id='m' markerWidth='4' markerHeight='4'>\
                           <path d='M0 0{l}' fill='none' stroke='blue'/></marker>\
                         <symbol id='s' viewBox='0 0 10 10'>\
                           <path class='d' d='M0 0 L5 5 L10 0 L5 10'/>\
                           <rect class='a' width='4' height='4'/>\
                           <g><rect class='c' width='4' height='4'/></g></symbol>\
                       </defs>\
                       <use href='#s' class='a'/><use href='#s' class='b'/>\
                       <use href='#s' style='fill: url(#p) !important'/>\
                       <g class='a'><use href='#s'/><use href='#s' fill='inherit'/></g></svg>"
                ),
                // 556 before: 29 rectangles, for markers and `<symbol>` viewports.
                701,
            ),
            (
                "resources referring to resources",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'><defs>\
                       <pattern id='q' width='4' height='4' patternUnits='userSpaceOnUse'>\
                         <path d='M0 0{l}' fill='none' stroke='red'/></pattern>\
                       <pattern id='p' width='8' height='8' patternUnits='userSpaceOnUse'>\
                         <rect width='4' height='4' fill='url(#q)'/></pattern>\
                       <pattern id='p2' href='#p'/>\
                       <clipPath id='c0'><path d='M0 0{l}'/></clipPath>\
                       <clipPath id='c' clip-path='url(#c0)'><rect width='9' height='9'/></clipPath>\
                       <mask id='k0'><path d='M0 0{l}' fill='white'/></mask>\
                       <mask id='k' mask='url(#k0)'><rect width='9' height='9' fill='url(#p2)'/></mask>\
                       <g id='src'><use href='#leaf'/><path d='M0 0{l}'/></g>\
                       <path id='leaf' d='M0 0{l}' stroke='url(#p)'/>\
                       <filter id='f'><feImage href='#src'/></filter>\
                     </defs>\
                     <rect width='20' height='20' fill='url(#p2)' clip-path='url(#c)'/>\
                     <rect width='20' height='20' mask='url(#k)' filter='url(#f)'/>\
                     <use href='#leaf' fill='url(#q)'/></svg>"
                ),
                356,
            ),
            (
                "colours on ancestors of definitions",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100' fill='#333' \
                       stroke='#000' style='stroke-width: 2'><defs fill='red'>\
                       <pattern id='p' width='8' height='8' patternUnits='userSpaceOnUse'>\
                         <path d='M0 0{l}'/></pattern>\
                       <g stroke='blue'><marker id='m' markerWidth='4' markerHeight='4'>\
                         <path d='M0 0{l}'/></marker></g>\
                       <mask id='k'><path d='M0 0{l}'/></mask>\
                     </defs>\
                     <path d='M0 0 L5 5 L9 9' fill='url(#p)' marker-mid='url(#m)' mask='url(#k)'/>\
                     <text x='1' y='9' fill='url(#p)'>Ab</text></svg>"
                ),
                // 93 before: 3 marker rectangles.
                108,
            ),
            (
                "polyline markers and symbol targets",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'><defs>\
                       <pattern id='p' width='8' height='8' patternUnits='userSpaceOnUse'>\
                         <path d='M0 0{l}' fill='none' stroke='red'/></pattern>\
                       <marker id='m' markerWidth='4' markerHeight='4'>\
                         <circle r='2' fill='url(#p)'/></marker>\
                       <symbol id='s'><polyline points='0,0 5,5 9,0 12,8' marker-mid='url(#m)'/></symbol>\
                     </defs>\
                     <use href='#s' stroke='url(#p)'/><use href='#s'/>\
                     <polygon points='0,0 5,5 9,0' marker-start='url(#m)' stroke='url(#p)'/></svg>"
                ),
                // 326 before: 15 rectangles, for markers and `<symbol>` viewports.
                401,
            ),
        ];
        let mut failures = Vec::new();
        for (label, svg, expected) in &docs {
            let est = estimated_segments(svg);
            if est != *expected {
                failures.push(format!("{label}: estimate {est}, before {expected}"));
            }
            let actual = usvg_segments_with_effects(svg);
            if est < actual {
                failures.push(format!("{label}: estimate {est} < usvg actual {actual}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// Arrowheads that take the line's stroke with `context-stroke`, in a document with no
    /// pattern: the keyword can only resolve to a colour or nothing, so it adds nothing, and a
    /// large chart of such arrows is estimated exactly as with solid arrowheads, under the limit.
    #[test]
    fn context_stroke_arrowheads_without_patterns_add_nothing() {
        let chart = |fill: &str, lines: usize, vertices: usize| {
            let points: String = (0..vertices).map(|i| format!("{i},{} ", i % 7)).collect();
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='400' height='400'><defs>\
                   <marker id='arrow' markerWidth='6' markerHeight='6' refX='5' refY='3' \
                     orient='auto'><path d='M0 0L6 3L0 6Z' fill='{fill}'/></marker>\
                 </defs>{}</svg>",
                format!(
                    "<polyline points='{points}' fill='none' stroke='#1d4ed8' \
                     marker-mid='url(#arrow)' marker-end='url(#arrow)'/>"
                )
                .repeat(lines)
            )
        };
        let small = chart("context-stroke", 3, 8);
        assert_eq!(
            estimated_segments(&small),
            estimated_segments(&chart("#1d4ed8", 3, 8))
        );
        assert!(estimated_segments(&small) >= usvg_segments_with_patterns(&small));
        // About 1.5 million segments with solid arrowheads, counting usvg's clip rectangle on
        // each arrowhead: charging each keyword more than nothing (say the arrow's own cost)
        // would put it past `max_svg_path_segments`.
        let large = chart("context-stroke", 500, 300);
        let solid = estimated_segments(&chart("#1d4ed8", 500, 300));
        assert!(solid > 1_000_000, "control estimate {solid}");
        assert_eq!(
            check_svg(&large).map(|r| r.expanded_segments).ok(),
            Some(solid)
        );
    }

    /// Each bound keeps growing while the other is past the limit, so a marker whose content
    /// takes a pattern that is past the limit is bounded past the limit too.
    #[test]
    fn unfollowed_bounds_grow_together_past_the_limit() {
        let limit = 2_000_000;
        let held = |is_pattern, alone, paint, marker| Held {
            is_pattern,
            alone,
            paint,
            marker,
        };
        // No pattern: paint charges are bounded by nothing; the marker by itself.
        assert_eq!(unfollowed_bounds(&[held(false, 4, 1, 0)], limit), (0, 4));
        let (paint, marker) = unfollowed_bounds(
            &[
                held(true, 10, 0, 0),
                held(true, 1, limit, 0),
                held(false, 1, 1, 0),
            ],
            limit,
        );
        assert!(paint > limit && marker > limit, "({paint}, {marker})");
        // One level of nesting: the hatch whose line takes the costliest pattern.
        assert_eq!(
            unfollowed_bounds(&[held(true, 9, 0, 0), held(true, 1, 1, 0)], limit),
            (10, 0)
        );
    }

    /// The error a document was declined with, if it was.
    fn declined(svg: &str) -> Option<String> {
        check_svg(svg).err().map(|e| e.to_string())
    }

    /// Whether a document was declined for a reference cycle.
    fn declined_for_cycle(svg: &str) -> bool {
        declined(svg).is_some_and(|e| e.contains("cycle"))
    }

    /// What one application of the texture adds to an estimate.
    fn texture_charge() -> u64 {
        let doc = |fill: &str| {
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='10' height='10'><defs>{}</defs>\
                   <rect width='10' height='10' fill='{fill}'/></svg>",
                texture_pattern()
            )
        };
        estimated_segments(&doc("url(#texture)")) - estimated_segments(&doc("#e9eff2"))
    }

    /// The two reviewed vector-field charts: thousands of solid-stroke arrows share one
    /// arrowhead that takes the arrow's stroke with `context-stroke`, and only the legend has a
    /// pattern. Each arrowhead is charged by its own arrow's stroke, a colour, so the charts are
    /// estimated as with a solid arrowhead, apart from the definition counted where it is
    /// written.
    #[test]
    fn vector_field_charts_are_estimated_by_their_arrows_own_strokes() {
        for (cols, rows) in [(44, 39), (57, 48)] {
            let label = format!("{} arrows", cols * rows);
            let chart = vector_field(cols, rows, "context-stroke", "url(#texture)", None);
            let report = check_svg(&chart).unwrap_or_else(|e| panic!("{label}: declined: {e}"));
            let actual = usvg_segments_with_patterns(&chart);
            assert!(
                report.expanded_segments >= actual,
                "{label}: estimate {} < usvg actual {actual}",
                report.expanded_segments
            );
            let solid_tip =
                estimated_segments(&vector_field(cols, rows, "#236192", "url(#texture)", None));
            assert!(
                report.expanded_segments <= solid_tip + texture_charge(),
                "{label}: estimate {} beyond {solid_tip} with a solid arrowhead and one texture",
                report.expanded_segments
            );
        }
    }

    /// The control for the charts above: when the arrows' strokes are the texture, each
    /// arrowhead takes the texture too, and that is charged.
    #[test]
    fn patterned_arrow_strokes_charge_the_arrowhead_keyword() {
        let with = |tip: &str| vector_field(12, 10, tip, "url(#texture)", Some("url(#texture)"));
        let chart = with("context-stroke");
        let control = with("#236192");
        let est = estimated_segments(&chart);
        let actual = usvg_segments_with_patterns(&chart);
        assert!(est >= actual, "estimate {est} < usvg actual {actual}");
        let rise = actual - usvg_segments_with_patterns(&control);
        let charged = est - estimated_segments(&control);
        assert!(rise > 0, "usvg draws the texture in each arrowhead");
        assert!(
            charged >= rise,
            "arrowhead keyword charged {charged} below usvg's {rise}"
        );
    }

    /// Marker content placing a keyword.
    type MarkerContent = fn(&str) -> String;

    /// `context-fill` / `context-stroke` in marker content against the paint of the shape the
    /// marker is drawn on, compared with usvg. Where the keyword is in the marker's own content
    /// and the marked shape's paint it names is a colour, `none` or absent, it adds nothing to
    /// the estimate; where that paint is a pattern, the estimate rises at least as much as
    /// usvg's count. Where the keyword is reached otherwise (through a `<use>` in the marker
    /// that sets its own paint, through a nested marker, or on a marked shape whose own paint
    /// is a keyword), the estimate is never lower than usvg's count.
    #[test]
    fn marker_content_keywords_never_undercount_usvg() {
        let seg = " L1 1".repeat(19);
        let defs = format!(
            "<pattern id='pat' width='8' height='8' patternUnits='userSpaceOnUse'>\
               <path d='M0 0{seg}' fill='none' stroke='#258'/></pattern>\
             <pattern id='alt' width='8' height='8' patternUnits='userSpaceOnUse'>\
               <path d='M0 0{seg} L2 2' fill='none' stroke='#852'/></pattern>"
        );
        let attr = |name: &str, value: &str| {
            if value.is_empty() {
                String::new()
            } else {
                format!(" {name}='{value}'")
            }
        };
        // Marker content placing `kw` directly; `true` when the keyword's context is the
        // marked shape.
        let contents: [(&str, MarkerContent, bool); 7] = [
            (
                "fill",
                |kw| format!("<path d='M0 0L6 3L0 6Z' fill='{kw}'/>"),
                true,
            ),
            (
                "stroke",
                |kw| format!("<path d='M0 0L6 3L0 6Z' fill='none' stroke='{kw}'/>"),
                true,
            ),
            (
                "inherited from a group",
                |kw| format!("<g fill='{kw}'><path d='M0 0L6 3L0 6Z'/><circle r='1'/></g>"),
                true,
            ),
            (
                "on the marker",
                |kw| format!("<path d='M0 0L6 3L0 6Z' fill='inherit' data-kw='{kw}'/>"),
                true,
            ),
            (
                "through a use with its own paint",
                |kw| {
                    format!(
                        "<use href='#tri' fill='url(#alt)' stroke='url(#alt)'/>\
                         <path id='tri-holder' d='M0 0' data-kw='{kw}'/>"
                    )
                },
                false,
            ),
            (
                "through a use without paint",
                |kw| format!("<use href='#tri'/><path d='M0 0' data-kw='{kw}'/>"),
                false,
            ),
            (
                "through a nested marker",
                |kw| {
                    format!(
                        "<path d='M0 0L6 3L0 6' fill='{kw}' stroke='{kw}' \
                           marker-end='url(#inner)'/>"
                    )
                },
                false,
            ),
        ];
        let paints = [
            ("colour", "#357"),
            ("none", "none"),
            ("absent", ""),
            ("pattern", "url(#pat)"),
        ];
        let doc = |content: &str, kw: &str, marker_attrs: &str, fill: &str, stroke: &str, n| {
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'><defs>{defs}\
                   <path id='tri' d='M0 0L6 3L0 6Z' fill='{kw}' stroke='{kw}'/>\
                   <marker id='inner' markerWidth='4' markerHeight='4' overflow='visible'>\
                     <circle r='2' fill='{kw}' stroke='{kw}'/></marker>\
                   <marker id='m' markerWidth='6' markerHeight='6' overflow='visible'{marker_attrs}>\
                     {content}</marker>\
                 </defs>{}</svg>",
                format!(
                    "<path d='M10 10 L40 10 L40 30'{}{} marker-start='url(#m)' \
                       marker-mid='url(#m)' marker-end='url(#m)'/>",
                    attr("fill", fill),
                    attr("stroke", stroke)
                )
                .repeat(n)
            )
        };
        // What five more marked shapes add: the definitions, also counted where they are
        // written, drop out.
        let added = |svg: &dyn Fn(usize) -> String, count: &dyn Fn(&str) -> u64| {
            count(&svg(10)).saturating_sub(count(&svg(5)))
        };
        let mut failures = Vec::new();
        let mut cases = 0;
        for (label, content, direct) in contents {
            for kw in ["context-fill", "context-stroke"] {
                let marker_attrs = if label == "on the marker" {
                    format!(" fill='{kw}'")
                } else {
                    String::new()
                };
                for (fill_label, fill) in paints {
                    for (stroke_label, stroke) in paints {
                        cases += 1;
                        let name =
                            format!("{label}, {kw}, fill {fill_label}, stroke {stroke_label}");
                        let control_attrs = marker_attrs.replace(kw, "#123");
                        let svg = |n| doc(&content(kw), kw, &marker_attrs, fill, stroke, n);
                        let control =
                            |n| doc(&content("#123"), "#123", &control_attrs, fill, stroke, n);
                        let Ok(report) = check_svg(&svg(5)) else {
                            failures.push(format!("{name}: declined"));
                            continue;
                        };
                        let est = report.expanded_segments;
                        let actual = usvg_segments_with_patterns(&svg(5));
                        if est < actual {
                            failures.push(format!("{name}: estimate {est} < usvg actual {actual}"));
                        }
                        if !direct {
                            continue;
                        }
                        let named = if kw == "context-fill" { fill } else { stroke };
                        let charged = added(&svg, &estimated_segments)
                            .saturating_sub(added(&control, &estimated_segments));
                        if named == "url(#pat)" {
                            let rise = added(&svg, &usvg_segments_with_patterns)
                                .saturating_sub(added(&control, &usvg_segments_with_patterns));
                            if rise == 0 || charged < rise {
                                failures.push(format!(
                                    "{name}: five shapes charged {charged} below usvg's rise {rise}"
                                ));
                            }
                        } else if added(&svg, &estimated_segments)
                            != added(&control, &estimated_segments)
                        {
                            failures.push(format!(
                                "{name}: five shapes add {} against {} with a colour",
                                added(&svg, &estimated_segments),
                                added(&control, &estimated_segments)
                            ));
                        }
                    }
                }
            }
        }
        assert_eq!(cases, 7 * 2 * 16);
        assert!(
            failures.is_empty(),
            "{} of {cases} cases:\n{}",
            failures.len(),
            failures.join("\n")
        );
    }

    /// A marked shape whose own fill or stroke is itself a keyword, inside a `<use>` target: the
    /// arrowhead's keyword is charged the bound, never less than usvg.
    #[test]
    fn marker_keywords_on_a_marked_shape_with_keyword_paint_never_undercount_usvg() {
        let seg = " L1 1".repeat(19);
        for (use_paint, shape_paint) in [
            ("stroke='url(#pat)'", "stroke='context-stroke'"),
            ("fill='url(#pat)'", "fill='context-fill'"),
            ("fill='url(#pat)'", "stroke='context-fill' fill='none'"),
        ] {
            for kw in ["context-fill", "context-stroke"] {
                let svg = format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'><defs>\
                       <pattern id='pat' width='8' height='8' patternUnits='userSpaceOnUse'>\
                         <path d='M0 0{seg}' fill='none' stroke='#258'/></pattern>\
                       <marker id='m' markerWidth='6' markerHeight='6' overflow='visible'>\
                         <path d='M0 0L6 3L0 6Z' fill='{kw}' stroke='{kw}'/></marker>\
                       <g id='t'><path d='M0 0 L20 0 L20 20' {shape_paint} \
                         marker-mid='url(#m)' marker-end='url(#m)'/></g>\
                     </defs>{}</svg>",
                    format!("<use href='#t' {use_paint}/>").repeat(5)
                );
                let est = estimated_segments(&svg);
                let actual = usvg_segments_with_patterns(&svg);
                assert!(
                    est >= actual,
                    "{use_paint} / {shape_paint} / {kw}: estimate {est} < usvg actual {actual}"
                );
            }
        }
    }

    /// The reviewed icon sheet: icons take the solid fill of their `<use>` with `context-fill`,
    /// and only the legend has a pattern. Each icon is charged by its own `<use>`'s fill.
    #[test]
    fn use_context_keywords_are_charged_by_the_use_own_paint() {
        let sheet = |icon_fill: &str, use_fill: Option<&str>| {
            let colours = ["#5d809e", "#236192", "#327a6a", "#594f86"];
            let uses: String = (0..39)
                .flat_map(|y| (0..64).map(move |x| (x, y)))
                .map(|(x, y)| {
                    format!(
                        "<use href='#icon' x='{}' y='{}' fill='{}'/>",
                        24 + 12 * x,
                        35 + 11 * y,
                        use_fill.unwrap_or(colours[(x / 8 + y / 5) % 4])
                    )
                })
                .collect();
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='900' height='480'><defs>{}\
                   <g id='icon'><rect width='9' height='9' rx='2' fill='{icon_fill}'/>\
                     <path d='M2 5L4 7L7 3' stroke='white' fill='none'/></g></defs>\
                   <rect x='703' y='53' width='32' height='21' fill='url(#texture)'/>\
                   {uses}</svg>",
                texture_pattern()
            )
        };
        let svg = sheet("context-fill", None);
        let report = check_svg(&svg).unwrap_or_else(|e| panic!("2,496 icons: declined: {e}"));
        let actual = usvg_segments_with_patterns(&svg);
        assert!(
            report.expanded_segments >= actual,
            "estimate {} < usvg actual {actual}",
            report.expanded_segments
        );
        let solid = estimated_segments(&sheet("#236192", None));
        assert!(
            report.expanded_segments <= solid + texture_charge(),
            "estimate {} beyond {solid} with a solid icon and one texture",
            report.expanded_segments
        );
        // The control: icons whose `<use>` has the texture take it, and that is charged.
        let small = |icon_fill: &str| {
            sheet(icon_fill, Some("url(#texture)"))
                .split("<use ")
                .take(41)
                .collect::<Vec<_>>()
                .join("<use ")
                + "</svg>"
        };
        let (patterned, control) = (small("context-fill"), small("#236192"));
        let est = estimated_segments(&patterned);
        let actual = usvg_segments_with_patterns(&patterned);
        assert!(
            est >= actual,
            "patterned: estimate {est} < usvg actual {actual}"
        );
        let rise = actual - usvg_segments_with_patterns(&control);
        let charged = est - estimated_segments(&control);
        assert!(
            rise > 0 && charged >= rise,
            "charged {charged}, usvg rise {rise}"
        );
    }

    /// A self-reference and a two-element cycle for each resource kind, by attribute and through
    /// a style-sheet rule, with unique ids, each drawn twenty times. A filter's "self" case is a
    /// filter drawing, with `<feImage>`, a group that uses the filter: two elements.
    fn resource_cycles() -> Vec<(String, String)> {
        let big = " L1 1".repeat(50);
        // (kind, the referring declaration's property, the resource's opening and closing
        // tags, what the referring element is, how the document draws the resource)
        let kinds: [(&str, &str, &str, &str, &str, &str); 5] = [
            (
                "pattern",
                "fill",
                "<pattern id='{id}' width='10' height='10' patternUnits='userSpaceOnUse'>",
                "</pattern>",
                "rect width='5' height='5'",
                "<rect width='20' height='20' fill='url(#a)'/>",
            ),
            (
                "marker",
                "marker-end",
                "<marker id='{id}' markerWidth='4' markerHeight='4' overflow='visible'>",
                "</marker>",
                "path d='M0 0 L1 1'",
                "<path d='M0 0 L10 10' marker-end='url(#a)'/>",
            ),
            (
                "mask",
                "mask",
                "<mask id='{id}'>",
                "</mask>",
                "rect width='5' height='5' fill='white'",
                "<rect width='20' height='20' mask='url(#a)'/>",
            ),
            (
                "clip path",
                "clip-path",
                "<clipPath id='{id}'>",
                "</clipPath>",
                "rect width='5' height='5'",
                "<rect width='20' height='20' clip-path='url(#a)'/>",
            ),
            (
                "filter",
                "filter",
                "<filter id='{id}'><feImage href='#src-{id}'/>",
                "</filter>",
                "rect width='5' height='5'",
                "<rect width='20' height='20' filter='url(#a)'/>",
            ),
        ];
        let mut docs = Vec::new();
        for (kind, prop, open, close, referrer, user) in kinds {
            for (by, sheet) in [("attribute", false), ("style sheet", true)] {
                for (shape, pairs) in [
                    ("self", vec![("a", "a")]),
                    ("two", vec![("a", "b"), ("b", "a")]),
                ] {
                    let mut style = String::new();
                    let mut defs = String::new();
                    for (id, to) in pairs {
                        let refer = if sheet {
                            style.push_str(&format!(".to-{to} {{ {prop}: url(#{to}) }} "));
                            format!("<{referrer} class='to-{to}'/>")
                        } else {
                            format!("<{referrer} {prop}='url(#{to})'/>")
                        };
                        let content = format!("<path d='M0 0{big}' fill='none' stroke='blue'/>");
                        if kind == "filter" {
                            defs.push_str(&open.replace("{id}", id));
                            defs.push_str(close);
                            defs.push_str(&format!("<g id='src-{id}'>{content}{refer}</g>"));
                        } else {
                            defs.push_str(&open.replace("{id}", id));
                            defs.push_str(&content);
                            defs.push_str(&refer);
                            defs.push_str(close);
                        }
                    }
                    docs.push((
                        format!("{kind}, {shape}, by {by}"),
                        format!(
                            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>\
                               <style>{style}</style><defs>{defs}</defs>{}</svg>",
                            user.repeat(20)
                        ),
                    ));
                }
            }
        }
        docs
    }

    /// The reviewed documents with unique ids: a cycle between two patterns, markers or masks
    /// whose closing edge the walk meets from a different element than the cycle pass, by
    /// attribute and through a style sheet.
    fn reviewed_open_node_cycles(rects: usize, path: usize) -> Vec<(String, String)> {
        let big = " L1 1".repeat(path);
        let mut docs = Vec::new();
        for (kind, sheet) in [
            ("pattern", false),
            ("pattern", true),
            ("marker", false),
            ("marker", true),
            ("mask", false),
        ] {
            let (prop, open, close, filler, user) = match kind {
                "pattern" => (
                    "fill",
                    "pattern width='10' height='10' patternUnits='userSpaceOnUse'",
                    "pattern",
                    "rect width='5' height='5'",
                    "rect width='20' height='20'",
                ),
                "marker" => (
                    "marker-end",
                    "marker markerWidth='4' markerHeight='4' overflow='visible'",
                    "marker",
                    "path d='M0 0 L1 1'",
                    "path d='M0 0 L10 10'",
                ),
                _ => (
                    "mask",
                    "mask",
                    "mask",
                    "rect width='5' height='5' fill='white'",
                    "rect width='20' height='20'",
                ),
            };
            let refer = |to: &str| {
                if sheet {
                    format!("class='to-{to}'")
                } else {
                    format!("{prop}='url(#{to})'")
                }
            };
            let style = if sheet {
                format!("<style>.to-a {{ {prop}: url(#a) }} .to-b {{ {prop}: url(#b) }}</style>")
            } else {
                String::new()
            };
            docs.push((
                format!(
                    "{kind}, by {}",
                    if sheet { "style sheet" } else { "attribute" }
                ),
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>{style}\
                       <{user} {prop}='url(#a)'/>\
                       <defs>\
                         <{open} id='b'><path d='M0 0 L1 1' fill='none' stroke='red'/>\
                           <{filler} {}/></{close}>\
                         <{open} id='a'><path d='M0 0{big}' fill='none' stroke='blue'/>\
                           <{filler} {}/></{close}>\
                       </defs>{}</svg>",
                    refer("a"),
                    refer("b"),
                    format!("<{user} {prop}='url(#b)'/>").repeat(rects)
                ),
            ));
        }
        docs
    }

    /// The reviewed documents with an id carried by two elements and a cycle through a
    /// style-sheet rule.
    fn reviewed_repeated_id_style_sheet_cycles() -> Vec<(String, String)> {
        let big = " L1 1".repeat(50);
        vec![
            (
                "pattern self-cycle".into(),
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>\
                       <style>.usep {{ fill: url(#p) }}</style><g id='p'/><defs>\
                       <pattern id='p' width='10' height='10' patternUnits='userSpaceOnUse'>\
                         <path d='M0 0{big}' fill='none' stroke='blue'/>\
                         <rect width='5' height='5' class='usep'/></pattern></defs>{}</svg>",
                    "<rect width='20' height='20' fill='url(#p)'/>".repeat(20)
                ),
            ),
            (
                "marker self-cycle".into(),
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>\
                       <style>.m {{ marker-end: url(#m) }}</style><g id='m'/><defs>\
                       <marker id='m' markerWidth='4' markerHeight='4' overflow='visible'>\
                         <path d='M0 0{big}' fill='none' stroke='blue' class='m'/></marker>\
                       </defs>{}</svg>",
                    "<path d='M0 0 L10 10' marker-end='url(#m)'/>".repeat(20)
                ),
            ),
            (
                "pattern cycle through a hidden candidate".into(),
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>\
                       <style>.tob {{ fill: url(#b) }}</style><defs>\
                       <pattern id='x' width='10' height='10' patternUnits='userSpaceOnUse'>\
                         <path d='M0 0 L1 1' stroke='black'/></pattern>\
                       <pattern id='a' width='10' height='10' patternUnits='userSpaceOnUse'>\
                         <path d='M0 0{big}' fill='none' stroke='blue'/>\
                         <rect width='5' height='5' fill='url(#x)'/></pattern>\
                       <unknownwrap><pattern id='x' width='10' height='10' \
                         patternUnits='userSpaceOnUse'><rect width='5' height='5' class='tob'/>\
                       </pattern></unknownwrap><pattern id='b' href='#a'/></defs>{}</svg>",
                    "<rect width='20' height='20' fill='url(#b)'/>".repeat(20)
                ),
            ),
        ]
    }

    /// Every reference cycle of two or more elements among patterns, markers, masks, clip paths,
    /// filters and the elements filters draw is declined, whatever the ids and whether it runs
    /// through attributes or a style sheet; so is every reviewed such document, including one
    /// past the limit with an estimate far below usvg's count.
    #[test]
    fn resource_cycles_are_declined() {
        let mut docs: Vec<(String, String)> = resource_cycles()
            .into_iter()
            .filter(|(label, _)| label.contains(", two,") || label.starts_with("filter"))
            .collect();
        docs.extend(reviewed_open_node_cycles(20, 50));
        docs.extend(
            reviewed_open_node_cycles(1_200, 2_000)
                .into_iter()
                .take(1)
                .map(|(label, svg)| (format!("{label}, past the limit"), svg)),
        );
        docs.extend(
            reviewed_repeated_id_style_sheet_cycles()
                .into_iter()
                .filter(|(label, _)| !label.contains("self")),
        );
        // An element an `<feImage>` draws, setting its clip path, mask or filter to `inherit`
        // from a parent whose value leads back to that filter.
        let big = " L1 1".repeat(50);
        for (prop, id) in [("filter", "f"), ("mask", "m"), ("clip-path", "c")] {
            docs.push((
                format!("{prop} inherited by the element a filter draws"),
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'><defs>\
                       <filter id='f'><feImage href='#t'/></filter>\
                       <mask id='m'><rect width='9' height='9' fill='white' filter='url(#f)'/></mask>\
                       <clipPath id='c'><rect width='9' height='9' filter='url(#f)'/></clipPath>\
                     </defs><g {prop}='url(#{id})'><path id='t' d='M0 0{big}' {prop}='inherit'/></g>\
                     {}</svg>",
                    "<rect width='20' height='20' filter='url(#f)'/>".repeat(20)
                ),
            ));
        }
        // A pattern past the limit first: only the cycle pass, which runs before any costing,
        // names the cycle; the estimate's walk would stop at the limit.
        let past_limit = |svg: &str| {
            svg.replacen(
                "'>",
                &format!(
                    "'><pattern id='huge' width='1' height='1'><g id='big'><path d='M0 0{}'/></g>\
                       {}</pattern>",
                    " L1 1".repeat(20_000),
                    "<use href='#big'/>".repeat(101)
                ),
                1,
            )
        };
        let first_two = docs
            .iter()
            .find(|(label, _)| label == "pattern, two, by attribute")
            .map(|(_, svg)| past_limit(svg));
        let inherited = docs
            .iter()
            .find(|(label, _)| label.starts_with("filter inherited"))
            .map(|(_, svg)| past_limit(svg));
        for (label, svg) in [
            ("two patterns, after a pattern past the limit", first_two),
            (
                "inherited filter, after a pattern past the limit",
                inherited,
            ),
        ] {
            docs.push((label.into(), svg.unwrap_or_default()));
        }
        let failures: Vec<String> = docs
            .iter()
            .filter(|(_, svg)| !declined_for_cycle(svg))
            .map(|(label, svg)| match check_svg(svg) {
                Ok(report) => format!("{label}: estimated {}", report.expanded_segments),
                Err(e) => format!("{label}: declined otherwise: {e}"),
            })
            .collect();
        assert_eq!(docs.len(), 5 * 2 + 2 + 5 + 1 + 1 + 3 + 2);
        assert!(
            failures.is_empty(),
            "{} of {} not declined for the cycle:\n{}",
            failures.len(),
            docs.len(),
            failures.join("\n")
        );
    }

    /// A resource whose own content, or own inherited paint or marker, refers to itself: usvg
    /// leaves exactly that reference out whatever order it walks in, and so does the estimate.
    /// Each kind by attribute and through a style sheet, references from the resource element
    /// itself and through a template, with ids unique and repeated, and a broad style-sheet
    /// rule that gives an arrowhead's own path the arrow marker: each is estimated, warned
    /// about, and not lower than usvg's count.
    #[test]
    fn self_references_are_left_out_as_usvg_leaves_them_out() {
        let big = " L1 1".repeat(50);
        let mut docs: Vec<(String, String)> = resource_cycles()
            .into_iter()
            .filter(|(label, _)| label.contains(", self,") && !label.starts_with("filter"))
            .collect();
        docs.extend(
            reviewed_repeated_id_style_sheet_cycles()
                .into_iter()
                .filter(|(label, _)| label.contains("self")),
        );
        let rects = |paint: &str| format!("<rect width='20' height='20' {paint}/>").repeat(20);
        for (label, defs, body) in [
            (
                "pattern inheriting its own fill",
                format!(
                    "<pattern id='p' width='10' height='10' patternUnits='userSpaceOnUse' \
                       fill='url(#p)'><path d='M0 0{big}'/><rect width='5' height='5'/></pattern>"
                ),
                rects("fill='url(#p)'"),
            ),
            (
                "pattern template naming itself",
                "<pattern id='p' href='#p' width='10' height='10'/>".to_string(),
                rects("fill='url(#p)'"),
            ),
            (
                "filter template naming itself",
                "<filter id='f' href='#f'/>".to_string(),
                rects("filter='url(#f)'"),
            ),
            (
                "mask masked by itself",
                format!("<mask id='m' mask='url(#m)'><path d='M0 0{big}' fill='white'/></mask>"),
                rects("mask='url(#m)'"),
            ),
            (
                "clip path clipped by itself",
                format!("<clipPath id='c' clip-path='url(#c)'><path d='M0 0{big}'/></clipPath>"),
                rects("clip-path='url(#c)'"),
            ),
        ] {
            docs.push((
                label.into(),
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>\
                       <defs>{defs}</defs>{body}</svg>"
                ),
            ));
        }
        docs.push((
            "repeated id drawing itself".into(),
            self_cycle_with_repeated_id(200, 199),
        ));
        docs.push((
            "arrowhead path given its own marker".into(),
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>\
                   <style>path {{ marker-end: url(#arrow) }}</style><defs>\
                   <marker id='arrow' markerWidth='4' markerHeight='4' overflow='visible'>\
                     <path d='M0 0L4 2L0 4Z' fill='#123'/></marker></defs>{}</svg>",
                "<path d='M0 0 L10 10' stroke='#123'/>".repeat(20)
            ),
        ));
        let mut failures = Vec::new();
        for (label, svg) in &docs {
            match check_svg(svg) {
                Ok(report) => {
                    let actual = usvg_segments_with_effects(svg);
                    if report.expanded_segments < actual {
                        failures.push(format!(
                            "{label}: estimate {} < usvg actual {actual}",
                            report.expanded_segments
                        ));
                    }
                    if !report
                        .warnings
                        .iter()
                        .any(|w| matches!(w, SvgWarning::CyclicReference { .. }))
                    {
                        failures.push(format!("{label}: not warned about"));
                    }
                }
                Err(e) => failures.push(format!("{label}: declined: {e}")),
            }
        }
        assert_eq!(docs.len(), 4 * 2 + 2 + 5 + 2);
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// A reference the cycle pass does not treat as one, which the estimate's walk follows to
    /// an element still open on its own path, other than a resource's reference to itself,
    /// declines the document: nothing is counted as zero or kept. The first two are definitions
    /// the estimate counts where they are written, inside what they refer to; in the third a
    /// pattern draws, with `<use>`, a group that refers back to the pattern, which usvg leaves
    /// out on its copy of the group but the walk meets while the group is still open.
    #[test]
    fn a_walk_meeting_an_open_element_declines_the_document() {
        let big = " L1 1".repeat(50);
        for (label, svg) in [
            (
                "pattern defined inside the pattern it draws",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'><defs>\
                       <pattern id='p' width='10' height='10' patternUnits='userSpaceOnUse'>\
                         <path d='M0 0{big}'/><pattern id='q' width='5' height='5'>\
                         <rect width='5' height='5' fill='url(#p)'/></pattern></pattern>\
                     </defs>{}</svg>",
                    "<rect width='20' height='20' fill='url(#p)'/>".repeat(20)
                ),
            ),
            (
                "pattern drawn by a use in itself",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'><defs>\
                       <g id='g'><path d='M0 0{big}' fill='url(#p)'/></g>\
                       <pattern id='p' width='10' height='10' patternUnits='userSpaceOnUse'>\
                         <use href='#g'/></pattern></defs>{}</svg>",
                    "<rect width='20' height='20' fill='url(#p)'/>".repeat(20)
                ),
            ),
            (
                "definition inside the element it draws",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>\
                       <g id='a'><path d='M0 0{big}'/><defs><filter id='f'>\
                         <feImage href='#a'/></filter></defs></g>\
                       {}</svg>",
                    "<rect width='20' height='20' filter='url(#f)'/>".repeat(20)
                ),
            ),
        ] {
            assert!(
                declined_for_cycle(&svg),
                "{label}: {:?}",
                check_svg(&svg).map(|r| r.expanded_segments)
            );
        }
    }

    /// `href` cycles between gradients draw no path segments: they are still left out with a
    /// warning, not declined, with unique ids and with a repeated id, referenced or not.
    #[test]
    fn gradient_cycles_are_left_out_not_declined() {
        for (label, extra) in [
            ("unique ids", ""),
            ("unreferenced repeated id", "<g id='dup'/><g id='dup'/>"),
            (
                "referenced repeated id",
                "<g id='dup'/><g id='dup'/><a href='#dup'><rect width='1' height='1'/></a>",
            ),
        ] {
            let svg = format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>{extra}\
                   <defs><linearGradient id='g' href='#h'/><linearGradient id='h' href='#g'/>\
                   </defs><rect width='20' height='20' fill='url(#g)'/></svg>"
            );
            let report = check_svg(&svg).unwrap_or_else(|e| panic!("{label}: declined: {e}"));
            assert!(
                report
                    .warnings
                    .iter()
                    .any(|w| matches!(w, SvgWarning::CyclicReference { .. })),
                "{label}: the cycle is warned about"
            );
        }
        // Repeated ids without a cycle: as before.
        let repeated_only = pattern_chain(
            PLAIN_X,
            "<unknownwrap><pattern id='x' width='10' height='10' patternUnits='userSpaceOnUse'>\
               <rect width='5' height='5'/></pattern></unknownwrap>",
        );
        assert_eq!(
            estimated_segments(&repeated_only),
            REPEATED_ID_ONLY_ESTIMATE
        );
    }

    /// usvg drops, while building its tree, children that are not elements it knows in the SVG
    /// namespace (and `<style>`), so a `<pattern>` or `<filter>` with only such children takes
    /// the content of the one its `href` names. One with a child usvg keeps does not.
    #[test]
    fn templates_are_followed_past_children_usvg_drops() {
        let big = " L1 1".repeat(50);
        let pattern_doc = |children: &str, href: bool| {
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'><defs>\
                   <pattern id='p1' width='10' height='10' patternUnits='userSpaceOnUse'>\
                     <path d='M0 0{big}' fill='none' stroke='blue'/></pattern>\
                   <pattern id='p2' width='10' height='10' patternUnits='userSpaceOnUse'{}>\
                     {children}</pattern>\
                 </defs>{}</svg>",
                if href { " href='#p1'" } else { "" },
                "<rect width='20' height='20' fill='url(#p2)'/>".repeat(20)
            )
        };
        let filter_doc = |children: &str, href: bool| {
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'><defs>\
                   <path id='src' d='M0 0{big}'/>\
                   <filter id='f1'><feImage href='#src'/></filter>\
                   <filter id='f2'{}>{children}</filter>\
                 </defs>{}</svg>",
                if href { " href='#f1'" } else { "" },
                "<rect width='20' height='20' filter='url(#f2)'/>".repeat(20)
            )
        };
        let dropped = [
            ("title", "<title>a pattern</title>"),
            ("desc", "<desc>a pattern</desc>"),
            ("metadata", "<metadata><x/></metadata>"),
            ("comment", "<!-- a comment -->"),
            ("whitespace", "\n    \n  "),
            ("text", "some text"),
            (
                "unknown element",
                "<unknown><rect width='1' height='1'/></unknown>",
            ),
            (
                "other namespace",
                "<o:rect xmlns:o='urn:example:other' width='1' height='1'/>",
            ),
            ("style", "<style>.unused { fill: red }</style>"),
        ];
        let mut failures = Vec::new();
        for (label, children) in dropped {
            let svg = pattern_doc(children, true);
            let (est, actual) = (estimated_segments(&svg), usvg_segments_with_patterns(&svg));
            if est < actual {
                failures.push(format!(
                    "pattern, {label}: estimate {est} < usvg actual {actual}"
                ));
            }
            let svg = filter_doc(children, true);
            let (est, actual) = (estimated_segments(&svg), usvg_segments_with_effects(&svg));
            if est < actual {
                failures.push(format!(
                    "filter, {label}: estimate {est} < usvg actual {actual}"
                ));
            }
        }
        // A child usvg keeps: the template is not followed, as without `href`.
        for (kind, doc, kept) in [
            (
                "pattern",
                &pattern_doc as &dyn Fn(&str, bool) -> String,
                "<rect width='1' height='1'/>",
            ),
            ("filter", &filter_doc, "<feFlood flood-color='red'/>"),
        ] {
            let with = estimated_segments(&doc(kept, true));
            let without = estimated_segments(&doc(kept, false));
            if with != without {
                failures.push(format!(
                    "{kind} with a drawing child: {with}, without href {without}"
                ));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// `mask`, `clip-path` and `filter` set to `inherit` on an element drawn by reference (an
    /// `<feImage>` target) or as a `<use>` target take the value of its parent there, as usvg
    /// resolves them: by attribute, inline style and style sheet.
    #[test]
    fn effects_inherited_into_referenced_targets_never_undercount_usvg() {
        let big = " L1 1".repeat(50);
        let defs = format!(
            "<mask id='bigm'><path d='M0 0{big}' fill='white'/></mask>\
             <clipPath id='bigc'><path d='M0 0{big}'/></clipPath>\
             <path id='bp' d='M0 0{big}'/>\
             <filter id='bigf'><feImage href='#bp'/></filter>"
        );
        let mut failures = Vec::new();
        for (prop, value) in [
            ("mask", "url(#bigm)"),
            ("clip-path", "url(#bigc)"),
            ("filter", "url(#bigf)"),
        ] {
            for (by, target_decl, style) in [
                ("attribute", format!("{prop}='inherit'"), String::new()),
                (
                    "inline style",
                    format!("style='{prop}: inherit'"),
                    String::new(),
                ),
                (
                    "style sheet",
                    "class='inh'".to_string(),
                    format!("<style>.inh {{ {prop}: inherit }}</style>"),
                ),
            ] {
                let fe_image = format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>{style}\
                       <defs>{defs}<filter id='f'><feImage href='#src'/></filter>\
                       <g {prop}='{value}'><rect id='src' width='10' height='10' fill='red' \
                         {target_decl}/></g></defs>{}</svg>",
                    "<rect width='20' height='20' filter='url(#f)'/>".repeat(20)
                );
                let use_target = format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>{style}\
                       <defs>{defs}<rect id='src' width='10' height='10' fill='red' \
                         {target_decl}/></defs>{}</svg>",
                    format!("<use href='#src' {prop}='{value}'/>").repeat(20)
                );
                for (via, svg) in [("feImage", fe_image), ("use", use_target)] {
                    match check_svg(&svg) {
                        Ok(report) => {
                            let actual = usvg_segments_with_effects(&svg);
                            if report.expanded_segments < actual {
                                failures.push(format!(
                                    "{prop} by {by} through {via}: estimate {} < usvg actual \
                                     {actual}",
                                    report.expanded_segments
                                ));
                            }
                        }
                        Err(e) => failures.push(format!("{prop} by {by} through {via}: {e}")),
                    }
                }
            }
        }
        // A mask whose content has a pattern, first reached as the value an `<feImage>` target
        // inherits (the filter comes first in the document), then drawn directly by twenty
        // rects: it is costed in full both times.
        let pattern_mask = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'><defs>\
               <filter id='f'><feImage href='#src'/></filter>\
               <g mask='url(#pm)'><rect id='src' width='10' height='10' mask='inherit'/></g>\
               <pattern id='p' width='8' height='8' patternUnits='userSpaceOnUse'>\
                 <path d='M0 0{big}' fill='none' stroke='red'/></pattern>\
               <mask id='pm'><rect width='9' height='9' fill='url(#p)'/></mask>\
             </defs><rect width='20' height='20' filter='url(#f)'/>{}</svg>",
            "<rect width='20' height='20' mask='url(#pm)'/>".repeat(20)
        );
        let est = estimated_segments(&pattern_mask);
        let actual = usvg_segments_with_effects(&pattern_mask);
        if est < actual {
            failures.push(format!(
                "mask with a pattern: estimate {est} < usvg actual {actual}"
            ));
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// The 144-dot texture of the reviewed vector-field chart.
    fn texture_pattern() -> String {
        let dots: String = (0..12)
            .flat_map(|y| (0..12).map(move |x| (x, y)))
            .map(|(x, y)| {
                format!(
                    "<circle cx='{}' cy='{}' r='.55' fill='{}'/>",
                    2 + x * 2,
                    2 + y * 2,
                    ["#5b7989", "#91a7b0"][(x + y) % 2]
                )
            })
            .collect();
        format!(
            "<pattern id='texture' width='26' height='26' patternUnits='userSpaceOnUse'>\
               <rect width='26' height='26' fill='#e9eff2'/>{dots}</pattern>"
        )
    }

    /// The reviewed vector-field chart: `cols × rows` arrows with solid strokes (or
    /// `arrow_stroke`), one arrowhead filled with `tip_fill`, and a legend swatch filled with
    /// `legend_fill`.
    fn vector_field(
        cols: usize,
        rows: usize,
        tip_fill: &str,
        legend_fill: &str,
        arrow_stroke: Option<&str>,
    ) -> String {
        let colours = ["#4186b2", "#236192", "#327a6a", "#594f86"];
        let mut arrows = String::new();
        for y in 0..rows {
            for x in 0..cols {
                let dy = ((x / 4 + y / 6) % 7) as i64 - 3;
                let stroke = arrow_stroke.unwrap_or(colours[(x / 10 + y / 8) % 4]);
                arrows.push_str(&format!(
                    "<path d='M{} {}l{} {dy}' stroke='{stroke}'/>\n",
                    35 + 11 * x,
                    47 + 8 * y,
                    3 + (x + y) % 4
                ));
            }
        }
        format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='865' height='480'>\
               <rect width='865' height='480' fill='white'/>\
               <defs>{}\
                 <marker id='tip' viewBox='0 0 6 6' markerWidth='4' markerHeight='4' refX='5' \
                   refY='3' orient='auto'><path d='M0 0L6 3L0 6Z' fill='{tip_fill}'/></marker>\
               </defs>\
               <path d='M27 41V440H680' fill='none' stroke='#8599a4'/>\
               <text x='35' y='27' font-family='sans-serif' font-size='17'>Vector field</text>\
               <rect x='703' y='53' width='32' height='21' fill='{legend_fill}'/>\
               <text x='743' y='68' font-family='sans-serif' font-size='13'>Reference area</text>\
               <g fill='none' marker-end='url(#tip)'>{arrows}</g></svg>",
            texture_pattern()
        )
    }

    /// Documents with unique ids, no cycles, no `context-fill` / `context-stroke`, no pattern or
    /// filter whose only children usvg drops, and no `inherit` on `mask`, `clip-path` or
    /// `filter`, estimated exactly as at the start of this change; those with markers more by
    /// usvg's own clip rectangles, charged since.
    #[test]
    fn ordinary_documents_estimate_as_before_round_seven() {
        let l = " L1 1".repeat(9);
        let docs = [
            (
                "effects on uses and their targets",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'><defs>\
                       <mask id='k'><path d='M0 0{l}' fill='white'/></mask>\
                       <clipPath id='c'><path d='M0 0{l}'/></clipPath>\
                       <filter id='f'><feImage href='#leaf'/></filter>\
                       <path id='leaf' d='M0 0{l}'/>\
                       <g id='t' mask='url(#k)'><rect width='5' height='5' clip-path='url(#c)'/>\
                         <path d='M0 0{l}' filter='url(#f)'/></g>\
                     </defs>\
                     <use href='#t' mask='url(#k)'/><use href='#t' clip-path='url(#c)'/>\
                     <g filter='url(#f)'><use href='#t'/></g>\
                     <rect width='9' height='9' filter='url(#f)' mask='url(#k)'/></svg>"
                ),
                280u64,
            ),
            (
                "templates with drawing children and empty templates",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'><defs>\
                       <pattern id='p1' width='8' height='8' patternUnits='userSpaceOnUse'>\
                         <path d='M0 0{l}' fill='none' stroke='red'/></pattern>\
                       <pattern id='p2' href='#p1'><rect width='2' height='2'/></pattern>\
                       <pattern id='p3' href='#p1'/>\
                       <filter id='f1'><feImage href='#leaf'/></filter>\
                       <filter id='f2' href='#f1'/>\
                       <path id='leaf' d='M0 0{l}'/>\
                     </defs>\
                     <rect width='9' height='9' fill='url(#p2)'/>\
                     <rect width='9' height='9' fill='url(#p3)' filter='url(#f2)'/>\
                     <rect width='9' height='9' stroke='url(#p3)' filter='url(#f1)'/></svg>"
                ),
                120,
            ),
            (
                "style sheet rules inside resources",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>\
                       <style>.hp {{ fill: url(#q) }} .mk {{ marker-end: url(#m) }} \
                              .km {{ mask: url(#k) }}</style><defs>\
                       <pattern id='q' width='4' height='4' patternUnits='userSpaceOnUse'>\
                         <path d='M0 0{l}' fill='none' stroke='red'/></pattern>\
                       <marker id='m' markerWidth='4' markerHeight='4'>\
                         <path d='M0 0{l}' class='hp'/></marker>\
                       <mask id='k'><rect width='9' height='9' fill='white' class='hp'/></mask>\
                       <pattern id='p' width='8' height='8' patternUnits='userSpaceOnUse'>\
                         <path d='M0 0 L4 4 L8 0' class='mk km'/></pattern>\
                     </defs>\
                     <rect width='20' height='20' fill='url(#p)'/>\
                     <path d='M0 0 L5 5 L9 0' class='mk' stroke='url(#p)'/></svg>"
                ),
                // 192 at `bc79a46`; 4 marker clip rectangles since.
                212,
            ),
            (
                "markers with solid content on many shapes",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'><defs>\
                       <pattern id='p' width='8' height='8' patternUnits='userSpaceOnUse'>\
                         <path d='M0 0{l}' fill='none' stroke='red'/></pattern>\
                       <marker id='m' markerWidth='4' markerHeight='4'>\
                         <path d='M0 0L4 2L0 4Z' fill='#123' stroke='#456'/></marker>\
                     </defs><g marker-end='url(#m)' marker-mid='url(#m)'>{}</g>\
                     <path d='M0 0 L9 9 L18 0' fill='url(#p)' marker-start='url(#m)'/></svg>",
                    "<polyline points='0,0 5,5 9,0' fill='none' stroke='#1d4ed8'/>".repeat(30)
                ),
                // 601 at `bc79a46`; 121 marker clip rectangles since.
                1_206,
            ),
            (
                "the reviewed chart with solid arrowheads",
                vector_field(57, 48, "#236192", "url(#texture)", None),
                // 19,327 at `bc79a46`; one marker clip rectangle per arrow since.
                33_007,
            ),
        ];
        let mut failures = Vec::new();
        for (label, svg, expected) in &docs {
            let est = estimated_segments(svg);
            if est != *expected {
                failures.push(format!("{label}: estimate {est}, before {expected}"));
            }
            // usvg's own clip path on each marker drawing is counted too.
            let actual = usvg_segments_with_effects(svg);
            if est < actual {
                failures.push(format!("{label}: estimate {est} < usvg actual {actual}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// Documents in which usvg makes clip paths of its own, each with the number of them, and
    /// controls in which it makes none: markers by `overflow` and by viewport attributes, nested
    /// `<svg>` by size and `overflow`, `<symbol>` through `<use>`, sliced images, `<feImage>` by
    /// `href` and `preserveAspectRatio`, and the root's background colour. The estimate is never lower than usvg's count with them.
    fn synthesised_clip_cases() -> Vec<(String, String, u64)> {
        let mut cases = Vec::new();
        let doc = |defs: &str, body: &str| {
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='200'>\
                   <defs>{defs}</defs>{body}</svg>"
            )
        };
        // Markers: ten polylines of four vertices, each with start, mid and end markers: 40
        // drawings.
        let lines = "<polyline points='0,0 10,5 20,0 30,8' fill='none' stroke='#123' \
                     marker-start='url(#m)' marker-mid='url(#m)' marker-end='url(#m)'/>"
            .repeat(10);
        for (label, attrs, style, clipped) in [
            (
                "marker, no overflow",
                " markerWidth='4' markerHeight='4'",
                "",
                true,
            ),
            ("marker, overflow hidden", " overflow='hidden'", "", true),
            ("marker, overflow scroll", " overflow='scroll'", "", true),
            ("marker, overflow visible", " overflow='visible'", "", false),
            ("marker, overflow auto", " overflow='auto'", "", false),
            (
                "marker, inline overflow visible",
                " style='overflow: visible'",
                "",
                false,
            ),
            (
                "marker, style-sheet overflow visible",
                " class='v'",
                ".v { overflow: visible }",
                false,
            ),
            (
                "marker, style sheet over a visible attribute",
                " class='h' overflow='visible'",
                ".h { overflow: hidden }",
                true,
            ),
            (
                "marker, viewBox and size",
                " viewBox='0 0 4 4' markerWidth='8' markerHeight='2'",
                "",
                true,
            ),
            (
                "marker, userSpaceOnUse",
                " markerUnits='userSpaceOnUse' markerWidth='3' markerHeight='3'",
                "",
                true,
            ),
        ] {
            cases.push((
                label.to_string(),
                doc(
                    &format!(
                        "<style>{style}</style><marker id='m' \
                           refX='2' refY='2'{attrs}><circle cx='2' cy='2' r='2' fill='#123'/>\
                         </marker>"
                    ),
                    &lines,
                ),
                if clipped { 40 } else { 0 },
            ));
        }
        // Nested `<svg>`, twenty times.
        for (label, attrs, clipped) in [
            (
                "nested svg with size",
                " x='5' y='5' width='20' height='20'",
                true,
            ),
            (
                "nested svg with size and viewBox",
                " width='20' height='20' viewBox='0 0 10 10'",
                true,
            ),
            (
                "nested svg, overflow visible",
                " width='20' height='20' overflow='visible'",
                false,
            ),
            (
                "nested svg, overflow auto",
                " width='20' height='20' overflow='auto'",
                false,
            ),
            (
                "nested svg without a height",
                " width='20' viewBox='0 0 10 10'",
                false,
            ),
            ("nested svg without a size", " viewBox='0 0 10 10'", false),
            (
                "nested svg, style sheet over a visible attribute",
                " class='h' width='20' height='20' overflow='visible'",
                true,
            ),
        ] {
            cases.push((
                label.to_string(),
                doc(
                    "<style>.h { overflow: hidden }</style>",
                    &format!("<svg{attrs}><rect width='9' height='9' fill='#123'/></svg>")
                        .repeat(20),
                ),
                if clipped { 20 } else { 0 },
            ));
        }
        // `<use>` of a nested `<svg>` and of a `<symbol>`, twenty times.
        for (label, defs, use_attrs, clipped) in [
            (
                "use of a sized svg",
                "<svg id='t' width='20' height='20'><rect width='9' height='9'/></svg>",
                "",
                true,
            ),
            (
                "use with a size, of an svg without one",
                "<svg id='t' viewBox='0 0 10 10'><rect width='9' height='9'/></svg>",
                " width='20' height='20'",
                true,
            ),
            (
                "use of an svg without a size",
                "<svg id='t' viewBox='0 0 10 10'><rect width='9' height='9'/></svg>",
                "",
                false,
            ),
            (
                "use of a symbol",
                "<symbol id='t' viewBox='0 0 10 10'><rect width='9' height='9'/></symbol>",
                "",
                true,
            ),
            (
                "use of a symbol with a size",
                "<symbol id='t'><rect width='9' height='9'/></symbol>",
                " width='20' height='20'",
                true,
            ),
            (
                "use of a symbol, overflow visible",
                "<symbol id='t' overflow='visible'><rect width='9' height='9'/></symbol>",
                "",
                false,
            ),
            (
                "use of a group",
                "<g id='t'><rect width='9' height='9'/></g>",
                "",
                false,
            ),
        ] {
            cases.push((
                label.to_string(),
                doc(defs, &format!("<use href='#t'{use_attrs}/>").repeat(20)),
                if clipped { 20 } else { 0 },
            ));
        }
        // Images, twenty times: only `slice` clips.
        let png = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYPgPAAEDAQAIicLsAAAAAElFTkSuQmCC";
        for (label, aspect, clipped) in [
            ("image, slice", "xMidYMid slice", true),
            ("image, meet", "xMidYMid meet", false),
            ("image, none", "none", false),
        ] {
            cases.push((
                label.to_string(),
                doc(
                    "",
                    &format!(
                        "<image href='{png}' width='20' height='10' preserveAspectRatio='{aspect}'/>"
                    )
                    .repeat(20),
                ),
                if clipped { 20 } else { 0 },
            ));
        }
        // `<feImage>`: usvg clips a raster it draws (`filter.rs` `convert_image_inner`, through
        // `image.rs` `convert_inner`) when the effective `href` is not an element of the
        // document and `preserveAspectRatio` slices; an element it draws is converted as itself.
        // Twenty filtered rectangles, unless said otherwise.
        let fe = |href: &str, aspect: &str| {
            format!("<filter id='f'><feImage {href} preserveAspectRatio='{aspect}'/></filter>")
        };
        let data = format!("href='{png}'");
        let target = |aspect: &str| {
            format!(
                "<image id='t' href='{png}' width='20' height='10' preserveAspectRatio='{aspect}'/>"
            )
        };
        let filtered = "<rect width='10' height='10' filter='url(#f)'/>".repeat(20);
        for (label, defs, body, clipped) in [
            (
                "feImage, data, slice",
                fe(&data, "xMidYMid slice"),
                filtered.clone(),
                20,
            ),
            (
                "feImage, data, meet",
                fe(&data, "xMidYMid meet"),
                filtered.clone(),
                0,
            ),
            (
                "feImage, data, none",
                fe(&data, "none"),
                filtered.clone(),
                0,
            ),
            (
                "feImage, data, slice, applied once",
                fe(&data, "xMinYMax slice"),
                "<rect width='10' height='10' filter='url(#f)'/>".to_string(),
                1,
            ),
            (
                "feImage, data, slice, through a template",
                fe(&data, "xMidYMid slice").replacen("id='f'", "id='f1'", 1)
                    + "<filter id='f' href='#f1'><title>t</title></filter>",
                filtered.clone(),
                20,
            ),
            (
                "feImage, data, slice, xlink:href under an unprefixed data href",
                format!(
                    "<filter id='f'><feImage xmlns:xlink='http://www.w3.org/1999/xlink' \
                       xlink:href='#t' {data} preserveAspectRatio='xMidYMid slice'/></filter>{}",
                    target("none")
                ),
                filtered.clone(),
                20,
            ),
            (
                "feImage, data, slice, in pattern content",
                fe(&data, "xMidYMid slice")
                    + "<pattern id='p' width='10' height='10' patternUnits='userSpaceOnUse'>\
                         <rect width='5' height='5' filter='url(#f)'/></pattern>",
                "<rect width='20' height='20' fill='url(#p)'/>".repeat(20),
                20,
            ),
            (
                "feImage, data, slice, in marker content",
                fe(&data, "xMidYMid slice")
                    + "<marker id='m' overflow='visible'>\
                         <rect width='5' height='5' filter='url(#f)'/></marker>",
                "<line x2='10' y2='10' stroke='#123' marker-end='url(#m)'/>".repeat(20),
                20,
            ),
            (
                "feImage, same-document image, slice on the feImage",
                fe("href='#t'", "xMidYMid slice") + &target("none"),
                filtered.clone(),
                0,
            ),
            (
                "feImage, same-document sliced image",
                fe("href='#t'", "none") + &target("xMidYMid slice"),
                filtered.clone(),
                20,
            ),
        ] {
            cases.push((label.to_string(), doc(&defs, &body), clipped));
        }
        // The root's background colour: one rectangle drawn, not a clip.
        cases.push((
            "root background colour".to_string(),
            "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='200' \
               background-color='#eee'><rect width='9' height='9'/></svg>"
                .to_string(),
            1,
        ));
        cases
    }

    /// usvg clips each marker drawing, nested `<svg>`, `<symbol>` through `<use>`, sliced image
    /// and sliced raster drawn by `<feImage>` to its viewport with a rectangle of its own, and draws the root's background colour
    /// as one: the estimate counts each such rectangle, at the five segments usvg gives it, never
    /// lower than usvg's count with them. A control in which usvg makes none is estimated as
    /// before.
    #[test]
    fn synthesised_clip_paths_never_undercount_usvg() {
        let mut failures = Vec::new();
        for (label, svg, made) in synthesised_clip_cases() {
            let report = match check_svg(&svg) {
                Ok(report) => report,
                Err(e) => {
                    failures.push(format!("{label}: declined: {e}"));
                    continue;
                }
            };
            let est = report.expanded_segments;
            let actual = usvg_segments_with_effects(&svg);
            let without = usvg_segments_with_patterns(&svg);
            let own = if label.starts_with("root background") {
                // Drawn as a path, so already in both counts; checked against the same document
                // without the colour.
                without.saturating_sub(usvg_segments_with_patterns(
                    &svg.replace(" background-color='#eee'", ""),
                ))
            } else {
                actual.saturating_sub(without)
            };
            if own != made * RECT_SEGMENTS {
                failures.push(format!(
                    "{label}: usvg made {own} segments of its own, expected {}",
                    made * RECT_SEGMENTS
                ));
            }
            if est < actual {
                failures.push(format!("{label}: estimate {est} < usvg actual {actual}"));
            }
            // For markers the estimate's other charges could hide a missing clip: its rise over
            // the same document with `overflow='visible'` must cover usvg's rectangles.
            if made > 0 && label.starts_with("marker") {
                let control = if svg.contains(" class='h'") {
                    svg.replacen(" class='h'", "", 1)
                } else if svg.contains("overflow") {
                    continue;
                } else {
                    svg.replacen("<marker id='m'", "<marker id='m' overflow='visible'", 1)
                };
                let rise = est.saturating_sub(estimated_segments(&control));
                if rise < made * RECT_SEGMENTS {
                    failures.push(format!(
                        "{label}: clips charged {rise}, usvg made {}",
                        made * RECT_SEGMENTS
                    ));
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// A cycle closed only through a fill, stroke or marker that a resource inherits from an
    /// ancestor outside it: the cycle pass does not follow such a value, and the estimate charges
    /// it the document-wide bound on a pattern application or marker drawing. Such a document is
    /// estimated, never lower than usvg's count, which leaves the circular reference out.
    #[test]
    fn cycles_closed_through_values_inherited_from_outside_never_undercount_usvg() {
        let long = format!("M0 0{}", " L1 1".repeat(50));
        let tile = "width='10' height='10' patternUnits='userSpaceOnUse'";
        let docs = [
            (
                "two patterns, through an inherited fill",
                format!(
                    "<defs><pattern id='p1' {tile}><rect width='5' height='5' fill='url(#p2)'/>\
                       <path d='{long}'/></pattern>\
                     <g fill='url(#p1)'><pattern id='p2' {tile}><rect width='5' height='5'/>\
                       <path d='{long}'/></pattern></g></defs>{}",
                    "<rect width='20' height='20' fill='url(#p2)'/>".repeat(20)
                ),
            ),
            (
                "two markers, through an inherited marker",
                format!(
                    "<defs><marker id='m1' markerWidth='4' markerHeight='4' overflow='visible'>\
                       <path d='M0 0L5 5' marker-end='url(#m2)'/></marker>\
                     <g marker-end='url(#m1)'><marker id='m2' markerWidth='4' markerHeight='4' \
                       overflow='visible'><path d='{long}'/></marker></g></defs>{}",
                    "<path d='M0 0L10 10' marker-end='url(#m2)'/>".repeat(20)
                ),
            ),
            (
                "filter, pattern and the element the filter draws, through an inherited fill",
                format!(
                    "<defs><filter id='f'><feImage href='#t'/></filter>\
                     <pattern id='p' {tile}><rect width='5' height='5' filter='url(#f)'/>\
                       <path d='{long}'/></pattern>\
                     <g fill='url(#p)'><rect id='t' width='10' height='10'/></g></defs>{}",
                    "<rect width='20' height='20' filter='url(#f)'/>".repeat(20)
                ),
            ),
        ];
        let mut failures = Vec::new();
        for (label, body) in docs {
            let svg = format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>{body}</svg>"
            );
            let actual = usvg_segments_with_effects(&svg);
            match check_svg(&svg) {
                Ok(report) if report.expanded_segments < actual => failures.push(format!(
                    "{label}: estimate {} < usvg actual {actual}",
                    report.expanded_segments
                )),
                Ok(_) => {}
                Err(SvgError::CyclicReference { .. }) => {}
                Err(e) => failures.push(format!("{label}: declined otherwise: {e}")),
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// The root element shared by the namespace tests: the SVG, XLink and an unrelated namespace
    /// are bound to prefixes, and `xml:` is bound by XML itself.
    const NS_ROOT: &str = "<svg xmlns='http://www.w3.org/2000/svg' \
        xmlns:svg='http://www.w3.org/2000/svg' xmlns:xlink='http://www.w3.org/1999/xlink' \
        xmlns:x='http://example.com/ns' width='200' height='200'";

    /// Checks one document against the one usvg sees in its place: the estimate is never lower
    /// than usvg's count, usvg counts both alike, and the two are estimated alike.
    fn check_as_read(label: &str, svg: &str, read: &str, failures: &mut Vec<String>) {
        let actual = usvg_segments_with_effects(svg);
        let read_actual = usvg_segments_with_effects(read);
        if actual != read_actual {
            failures.push(format!(
                "{label}: usvg counts {actual}, but {read_actual} for the document it reads"
            ));
        }
        match (check_svg(svg), check_svg(read)) {
            (Ok(report), Ok(read_report)) => {
                let est = report.expanded_segments;
                if est < actual {
                    failures.push(format!("{label}: estimate {est} < usvg actual {actual}"));
                }
                if est != read_report.expanded_segments {
                    failures.push(format!(
                        "{label}: estimate {est}, but {} for the document usvg reads",
                        read_report.expanded_segments
                    ));
                }
            }
            (Err(e), Err(read_e)) if e.to_string() == read_e.to_string() => {}
            (result, read_result) => failures.push(format!(
                "{label}: {:?}, but {:?} for the document usvg reads",
                result.map(|r| r.expanded_segments),
                read_result.map(|r| r.expanded_segments)
            )),
        }
    }

    /// A `preserveAspectRatio` in a namespace usvg does not read, written before or after the
    /// one it reads, on `<image>` and `<feImage>`: usvg skips it, so the estimate must too. Each
    /// document is estimated as the same document without it, and never lower than usvg's count.
    #[test]
    fn preserve_aspect_ratio_in_a_foreign_namespace_never_hides_the_one_usvg_reads() {
        let png = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYPgPAAEDAQAIicLsAAAAAElFTkSuQmCC";
        let doc = |defs: &str, body: &str| format!("{NS_ROOT}><defs>{defs}</defs>{body}</svg>");
        let filtered = "<rect width='10' height='10' filter='url(#f)'/>".repeat(20);
        let fe = |aspect: &str| format!("<filter id='f'><feImage href='{png}' {aspect}/></filter>");
        let image = |aspect: &str| {
            format!("<image href='{png}' width='20' height='10' {aspect}/>").repeat(20)
        };
        let foreign = "x:preserveAspectRatio='none'";
        let foreign_slice = "x:preserveAspectRatio='xMidYMid slice'";
        let mut cases: Vec<(String, String, String)> = Vec::new();
        for (spelling, real) in [
            ("unprefixed", "preserveAspectRatio='xMidYMid slice'"),
            ("svg:", "svg:preserveAspectRatio='xMidYMid slice'"),
            ("xlink:", "xlink:preserveAspectRatio='xMidYMid slice'"),
            ("xml:", "xml:preserveAspectRatio='xMidYMid slice'"),
        ] {
            for (order, attrs) in [
                ("before", format!("{foreign} {real}")),
                ("after", format!("{real} {foreign}")),
            ] {
                cases.push((
                    format!("feImage, foreign {order} {spelling} slice"),
                    doc(&fe(&attrs), &filtered),
                    doc(&fe(real), &filtered),
                ));
                cases.push((
                    format!("image, foreign {order} {spelling} slice"),
                    doc("", &image(&attrs)),
                    doc("", &image(real)),
                ));
            }
        }
        let attrs = format!("{foreign} preserveAspectRatio='xMidYMid slice'");
        let real = "preserveAspectRatio='xMidYMid slice'";
        let template = |aspect: &str| {
            fe(aspect).replacen("id='f'", "id='f1'", 1)
                + "<filter id='f' href='#f1'><title>t</title></filter>"
        };
        let in_pattern = |aspect: &str| {
            fe(aspect)
                + "<pattern id='p' width='10' height='10' patternUnits='userSpaceOnUse'>\
                     <rect width='5' height='5' filter='url(#f)'/></pattern>"
        };
        let pattern_body = "<rect width='20' height='20' fill='url(#p)'/>".repeat(20);
        let in_marker = |aspect: &str| {
            fe(aspect)
                + "<marker id='m' overflow='visible'>\
                     <rect width='5' height='5' filter='url(#f)'/></marker>"
        };
        let marker_body = "<line x2='10' y2='10' stroke='#123' marker-end='url(#m)'/>".repeat(20);
        let image_pattern = |aspect: &str| {
            format!(
                "<pattern id='p' width='10' height='10' patternUnits='userSpaceOnUse'>{}</pattern>",
                image(aspect)
            )
        };
        cases.extend([
            (
                "feImage, foreign before slice, through a template".to_string(),
                doc(&template(&attrs), &filtered),
                doc(&template(real), &filtered),
            ),
            (
                "feImage, foreign before slice, in pattern content".to_string(),
                doc(&in_pattern(&attrs), &pattern_body),
                doc(&in_pattern(real), &pattern_body),
            ),
            (
                "feImage, foreign before slice, in marker content".to_string(),
                doc(&in_marker(&attrs), &marker_body),
                doc(&in_marker(real), &marker_body),
            ),
            (
                "image, foreign before slice, in pattern content".to_string(),
                doc(&image_pattern(&attrs), &pattern_body),
                doc(&image_pattern(real), &pattern_body),
            ),
            (
                "feImage, foreign slice alone".to_string(),
                doc(&fe(foreign_slice), &filtered),
                doc(&fe(""), &filtered),
            ),
            (
                "image, foreign slice alone".to_string(),
                doc("", &image(foreign_slice)),
                doc("", &image("")),
            ),
        ]);
        let mut failures = Vec::new();
        for (label, svg, read) in cases {
            check_as_read(&label, &svg, &read, &mut failures);
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// What usvg makes of an attribute in a namespace it does not read, next to one of the same
    /// local name that it does read.
    #[derive(Clone, Copy)]
    enum ForeignRead {
        /// It skips it (`svgtree/parse.rs` `parse_svg_element`).
        Skipped,
        /// It reads whichever comes first, whatever its namespace: the inline `style` it splits
        /// and the attributes its style-sheet selectors match.
        First,
    }

    /// For each attribute the estimate, the cycle pass or the decision to decline depends on, an
    /// attribute of the same local name in a namespace usvg does not read, written before and
    /// after the one it reads. The estimate is never lower than usvg's count, and equals the
    /// estimate of the document usvg reads in its place: the same document without it where usvg
    /// skips it, or with it in no namespace in place of the other where usvg reads it first.
    #[test]
    fn attributes_in_a_foreign_namespace_are_read_as_usvg_reads_them() {
        let long = format!("M0 0{}", " L1 1".repeat(50));
        let tile = "width='10' height='10' patternUnits='userSpaceOnUse'";
        let defs = format!(
            "<g id='big'><path d='{long}'/></g><g id='small'><rect width='1' height='1'/></g>\
             <pattern id='pbig' {tile}><path d='{long}'/></pattern>\
             <pattern id='psmall' {tile}><rect width='1' height='1'/></pattern>\
             <marker id='mbig' overflow='visible'><path d='{long}'/></marker>\
             <mask id='kbig'><path d='{long}' fill='white'/></mask>\
             <clipPath id='cbig'><path d='{long}'/></clipPath>\
             <filter id='fbig'><feImage href='#big'/></filter>\
             <filter id='fsmall'><feFlood/></filter>\
             <style>.big {{ fill: url(#pbig) }} .small {{ fill: none }}</style>"
        );
        let rects = "<rect width='20' height='20' {A}/>".repeat(20);
        let lines = "<polyline points='0,0 10,5 20,0' fill='none' stroke='#123' {A}/>".repeat(20);
        let marked = "<polyline points='0,0 10,5 20,0 30,8' fill='none' stroke='#123' \
                      marker-start='url(#m)' marker-mid='url(#m)' marker-end='url(#m)'/>"
            .repeat(10);
        let png = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYPgPAAEDAQAIicLsAAAAAElFTkSuQmCC";
        let filtered = "<rect width='10' height='10' filter='url(#f)'/>".repeat(20);
        use ForeignRead::{First, Skipped};
        // Label, extra definitions, body (`{A}` marks the attributes), the attribute usvg reads,
        // the foreign one, and what usvg makes of the foreign one.
        let rows: Vec<(&str, String, String, &str, &str, ForeignRead)> = vec![
            (
                "href on use",
                String::new(),
                "<use {A}/>".repeat(20),
                "href='#big'",
                "x:href='#small'",
                Skipped,
            ),
            (
                "xlink:href on use",
                String::new(),
                "<use {A}/>".repeat(20),
                "xlink:href='#big'",
                "x:href='#small'",
                Skipped,
            ),
            (
                "href on a pattern template",
                "<pattern id='p' {A}/>".to_string(),
                "<rect width='20' height='20' fill='url(#p)'/>".repeat(20),
                "href='#pbig'",
                "x:href='#psmall'",
                Skipped,
            ),
            (
                "xlink:href on a pattern template",
                "<pattern id='p' {A}/>".to_string(),
                "<rect width='20' height='20' fill='url(#p)'/>".repeat(20),
                "xlink:href='#pbig'",
                "x:href='#psmall'",
                Skipped,
            ),
            (
                "href on a filter template",
                "<filter id='f' {A}><title>t</title></filter>".to_string(),
                filtered.clone(),
                "href='#fbig'",
                "x:href='#fsmall'",
                Skipped,
            ),
            (
                "href on feImage",
                "<filter id='f'><feImage {A}/></filter>".to_string(),
                filtered.clone(),
                "href='#big'",
                "x:href='#small'",
                Skipped,
            ),
            (
                "xlink:href on feImage",
                "<filter id='f'><feImage {A}/></filter>".to_string(),
                filtered.clone(),
                "xlink:href='#big'",
                "x:href='#small'",
                Skipped,
            ),
            (
                "fill",
                String::new(),
                rects.clone(),
                "fill='url(#pbig)'",
                "x:fill='none'",
                Skipped,
            ),
            (
                "stroke",
                String::new(),
                rects.clone(),
                "stroke='url(#pbig)'",
                "x:stroke='none'",
                Skipped,
            ),
            (
                "marker-start",
                String::new(),
                lines.clone(),
                "marker-start='url(#mbig)'",
                "x:marker-start='none'",
                Skipped,
            ),
            (
                "marker-mid",
                String::new(),
                lines.clone(),
                "marker-mid='url(#mbig)'",
                "x:marker-mid='none'",
                Skipped,
            ),
            (
                "marker-end",
                String::new(),
                lines.clone(),
                "marker-end='url(#mbig)'",
                "x:marker-end='none'",
                Skipped,
            ),
            (
                "mask",
                String::new(),
                rects.clone(),
                "mask='url(#kbig)'",
                "x:mask='none'",
                Skipped,
            ),
            (
                "clip-path",
                String::new(),
                rects.clone(),
                "clip-path='url(#cbig)'",
                "x:clip-path='none'",
                Skipped,
            ),
            (
                "filter",
                String::new(),
                rects.clone(),
                "filter='url(#fbig)'",
                "x:filter='none'",
                Skipped,
            ),
            (
                "style",
                String::new(),
                rects.clone(),
                "style='fill: url(#pbig)'",
                "x:style='fill: none'",
                First,
            ),
            (
                "class",
                String::new(),
                rects.clone(),
                "class='big'",
                "x:class='small'",
                First,
            ),
            (
                "id of a pattern",
                format!("<pattern {{A}} {tile}><path d='{long}'/></pattern>"),
                "<rect width='20' height='20' fill='url(#p)'/>".repeat(20),
                "id='p'",
                "x:id='q'",
                Skipped,
            ),
            (
                "overflow of a marker",
                format!("<marker id='m' {{A}}><path d='{long}'/></marker>"),
                marked.clone(),
                "overflow='hidden'",
                "x:overflow='visible'",
                Skipped,
            ),
            (
                "overflow of a nested svg",
                String::new(),
                "<svg width='10' height='10' {A}><rect width='5' height='5'/></svg>".repeat(20),
                "overflow='hidden'",
                "x:overflow='visible'",
                Skipped,
            ),
            (
                "overflow of a symbol",
                "<symbol id='s' viewBox='0 0 10 10' {A}><rect width='5' height='5'/></symbol>"
                    .to_string(),
                "<use href='#s' width='10' height='10'/>".repeat(20),
                "overflow='hidden'",
                "x:overflow='visible'",
                Skipped,
            ),
            (
                "preserveAspectRatio of an image",
                String::new(),
                format!("<image href='{png}' width='20' height='10' {{A}}/>").repeat(20),
                "preserveAspectRatio='xMidYMid slice'",
                "x:preserveAspectRatio='none'",
                Skipped,
            ),
            (
                "preserveAspectRatio of an feImage",
                format!("<filter id='f'><feImage href='{png}' {{A}}/></filter>"),
                filtered.clone(),
                "preserveAspectRatio='xMidYMid slice'",
                "x:preserveAspectRatio='none'",
                Skipped,
            ),
            (
                "width of a nested svg",
                String::new(),
                "<svg {A} height='10' overflow='hidden'><rect width='5' height='5'/></svg>"
                    .repeat(20),
                "width='10'",
                "x:width='0'",
                Skipped,
            ),
            (
                "height of a nested svg",
                String::new(),
                "<svg width='10' {A} overflow='hidden'><rect width='5' height='5'/></svg>"
                    .repeat(20),
                "height='10'",
                "x:height='0'",
                Skipped,
            ),
            (
                "markerWidth of a marker",
                format!("<marker id='m' markerHeight='4' {{A}}><path d='{long}'/></marker>"),
                marked.clone(),
                "markerWidth='4'",
                "x:markerWidth='0'",
                Skipped,
            ),
        ];
        let mut failures = Vec::new();
        for (label, extra, body, real, foreign, read) in rows {
            let doc = |attrs: &str| {
                format!(
                    "{NS_ROOT}><defs>{defs}{}</defs>{}</svg>",
                    extra.replace("{A}", attrs),
                    body.replace("{A}", attrs)
                )
            };
            let unprefixed = foreign.trim_start_matches("x:");
            let read_before = match read {
                Skipped => real,
                First => unprefixed,
            };
            check_as_read(
                &format!("{label}, foreign before"),
                &doc(&format!("{foreign} {real}")),
                &doc(read_before),
                &mut failures,
            );
            check_as_read(
                &format!("{label}, foreign after"),
                &doc(&format!("{real} {foreign}")),
                &doc(real),
                &mut failures,
            );
        }
        // The root's background colour, which usvg draws as a rectangle of its own.
        let root = |attrs: &str| format!("{NS_ROOT} {attrs}><rect width='9' height='9'/></svg>");
        for (order, attrs) in [
            (
                "before",
                "x:background-color='none' background-color='#eee'",
            ),
            ("after", "background-color='#eee' x:background-color='none'"),
        ] {
            check_as_read(
                &format!("background-color of the root, foreign {order}"),
                &root(attrs),
                &root("background-color='#eee'"),
                &mut failures,
            );
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// `value` written for XML, in an attribute or in text: markup characters, quotes and
    /// every character outside printable ASCII are written as character references, so the
    /// parser reads tabs, newlines and other spaces as written instead of normalising them.
    fn xml_escaped(value: &str) -> String {
        let mut out = String::new();
        for c in value.chars() {
            if matches!(c, '&' | '<' | '>' | '\'' | '"') || !(' '..='~').contains(&c) {
                out.push_str(&format!("&#x{:X};", u32::from(c)));
            } else {
                out.push(c);
            }
        }
        out
    }

    /// The shape count of the pre-check that leaves an SVG blank (`MAX_SHAPES`).
    fn shape_count(svg: &str) -> u64 {
        super::super::expanded_shapes(&roxmltree::Document::parse(svg).unwrap())
    }

    /// The reviewed case: an `id` ending in U+1680 and four `<use>` of it. `svgtypes::IRI` keeps
    /// the U+1680 in the fragment, so usvg draws the path four times. The estimate and the shape
    /// count must be those of the same document with the U+1680 removed from both.
    #[test]
    fn a_fragment_ending_in_a_unicode_space_is_resolved_as_usvg_resolves_it() {
        let doc = |id: &str| {
            let id = xml_escaped(id);
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' xmlns:xlink='http://www.w3.org/1999/xlink' \
                 width='40' height='30'><defs><path id='{id}' d='M0 0 L10.000 10.000 L20.000 \
                 0.000 Z'/></defs>{}</svg>",
                format!("<use xlink:href='#{id}'/>").repeat(4)
            )
        };
        let case = doc("p\u{1680}");
        let control = doc("p");
        let actual = usvg_segments_with_effects(&case);
        assert_eq!(actual, usvg_segments_with_effects(&control));
        let est = estimated_segments(&case);
        let control_est = estimated_segments(&control);
        let shapes = shape_count(&case);
        let control_shapes = shape_count(&control);
        assert!(
            est >= actual && est == control_est && shapes == control_shapes,
            "estimate {est} (control {control_est}), usvg {actual}; shapes {shapes} \
             (control {control_shapes})"
        );
    }

    /// How one spelling of a reference is written: the `id` of the target, the `href` value
    /// naming it and the `url()` values naming it.
    struct Spelling {
        label: String,
        id: String,
        href: String,
        urls: Vec<String>,
    }

    /// Every spelling the table compares: spaces of every kind at either end of the `id` and of
    /// the value, quotes, CSS escapes, an empty fragment, a `#` in the `id`, percent-encoding,
    /// the case of `url(` and what may follow `url()`.
    fn spellings() -> Vec<Spelling> {
        let mut out = Vec::new();
        let mut add = |label: String, id: &str, href: String, urls: Vec<String>| {
            out.push(Spelling {
                label,
                id: id.to_owned(),
                href,
                urls,
            });
        };
        add(
            "plain".into(),
            "p",
            "#p".into(),
            vec!["url(#p)".into(), "url('#p')".into(), "url(\"#p\")".into()],
        );
        for (name, c) in [
            ("space", ' '),
            ("tab", '\t'),
            ("newline", '\n'),
            ("U+00A0", '\u{a0}'),
            ("U+1680", '\u{1680}'),
            ("U+2003", '\u{2003}'),
            ("U+3000", '\u{3000}'),
            ("U+FEFF", '\u{feff}'),
        ] {
            let id = format!("p{c}");
            add(
                format!("id ending in {name}"),
                &id,
                format!("#{id}"),
                vec![
                    format!("url(#{id})"),
                    format!("url('#{id}')"),
                    format!("url(\"#{id}\")"),
                ],
            );
            let id = format!("{c}p");
            add(
                format!("id starting with {name}"),
                &id,
                format!("#{id}"),
                vec![format!("url(#{id})"), format!("url('#{id}')")],
            );
            add(
                format!("value framed by {name}"),
                "p",
                format!("{c}#p{c}"),
                vec![
                    format!("{c}url(#p){c}"),
                    format!("url({c}#p{c})"),
                    format!("url('{c}#p{c}')"),
                    format!("url(\"{c}#p{c}\")"),
                ],
            );
            add(
                format!("fragment ending in {name}, plain id"),
                "p",
                format!("#p{c}"),
                vec![format!("url(#p{c})"), format!("url('#p{c}')")],
            );
        }
        add(
            "quotes".into(),
            "p",
            "'#p'".into(),
            vec![
                "url(\"#p')".into(),
                "url('#p\")".into(),
                "url(\"#p)".into(),
                "url(#p')".into(),
            ],
        );
        add(
            "quote in the id".into(),
            "p'q",
            "#p'q".into(),
            vec!["url(\"#p'q\")".into(), "url(#p'q)".into()],
        );
        add(
            "CSS escape naming p".into(),
            "p",
            "#\\70".into(),
            vec![
                "url(#\\70)".into(),
                "url('#\\70')".into(),
                "url(#\\70 )".into(),
            ],
        );
        add(
            "CSS escape in the id".into(),
            "\\70",
            "#\\70".into(),
            vec!["url(#\\70)".into(), "url('#\\70')".into()],
        );
        add(
            "empty fragment".into(),
            "p",
            "#".into(),
            vec!["url(#)".into(), "url('#')".into(), "url( # )".into()],
        );
        add(
            "# in the id".into(),
            "p#q",
            "#p#q".into(),
            vec!["url(#p#q)".into(), "url('#p#q')".into()],
        );
        add(
            "percent-encoded space, id with a space".into(),
            "p q",
            "#p%20q".into(),
            vec!["url(#p%20q)".into(), "url('#p q')".into()],
        );
        add(
            "percent-encoding in the id".into(),
            "p%20q",
            "#p%20q".into(),
            vec!["url(#p%20q)".into()],
        );
        add(
            "upper and mixed case".into(),
            "p",
            "#p".into(),
            vec!["URL(#p)".into(), "Url(#p)".into(), "uRl('#p')".into()],
        );
        add(
            "after url()".into(),
            "p",
            "#p".into(),
            vec![
                "url(#p) red".into(),
                "url(#p) none".into(),
                "url(#p) currentColor".into(),
                "url(#p)red".into(),
                "url(#p) bogus".into(),
                "url(#p) url(#p)".into(),
                "url(#p) #123".into(),
            ],
        );
        out
    }

    /// Every way the estimate reads a reference to an element by `id`, compared with what usvg
    /// converts for the same document: `href` on `<use>` (unprefixed and `xlink:`), a
    /// `<pattern>` and a `<filter>` template and `<feImage>`, and `url()` in `fill`, `stroke`,
    /// each marker property, `mask`, `clip-path` and `filter` (alone and in a list), each by
    /// attribute, style sheet and inline style, in every spelling of [`spellings`]. The estimate
    /// is never lower than usvg's count, and the shape count of a `<use>` that usvg draws is
    /// never lower than that of the plain spelling.
    #[test]
    fn references_are_resolved_as_usvg_resolves_them() {
        let long = format!("M0 0{}", " L1 1".repeat(40));
        let tile = "width='10' height='10' patternUnits='userSpaceOnUse'";
        // The target of each kind, with `{I}` for its `id`.
        let path = format!("<path id='{{I}}' d='{long}'/>");
        let pattern = format!("<pattern id='{{I}}' {tile}><path d='{long}'/></pattern>");
        let marker = format!("<marker id='{{I}}' overflow='visible'><path d='{long}'/></marker>");
        let mask = format!("<mask id='{{I}}'><path d='{long}' fill='white'/></mask>");
        let clip = format!("<clipPath id='{{I}}'><path d='{long}'/></clipPath>");
        let filter = format!(
            "<g id='drawn'><path d='{long}'/></g><filter id='{{I}}'><feImage href='#drawn'/></filter>"
        );
        let rects = "<rect class='r' width='20' height='20' {A}/>".repeat(4);
        let lines = "<polyline class='r' points='0,0 10,5 20,0 30,8' fill='none' stroke='#123' \
                     {A}/>"
            .repeat(4);
        // The `href` kinds: label, the attribute's name, definitions and body, where `{A}`
        // marks the `href` and `{I}` the target's `id`.
        let hrefs: Vec<(&str, &str, String, String)> = vec![
            ("use", "href", path.clone(), "<use {A}/>".repeat(4)),
            ("use", "xlink:href", path.clone(), "<use {A}/>".repeat(4)),
            (
                "pattern template",
                "href",
                format!("{pattern}<pattern id='uses' {{A}}/>"),
                "<rect width='20' height='20' fill='url(#uses)'/>".repeat(4),
            ),
            (
                "pattern template",
                "xlink:href",
                format!("{pattern}<pattern id='uses' {{A}}/>"),
                "<rect width='20' height='20' fill='url(#uses)'/>".repeat(4),
            ),
            (
                "filter template",
                "href",
                format!("{filter}<filter id='uses' {{A}}/>"),
                "<rect width='20' height='20' filter='url(#uses)'/>".repeat(4),
            ),
            (
                "feImage",
                "href",
                format!("{path}<filter id='uses'><feImage {{A}}/></filter>"),
                "<rect width='20' height='20' filter='url(#uses)'/>".repeat(4),
            ),
            (
                "feImage",
                "xlink:href",
                format!("{path}<filter id='uses'><feImage {{A}}/></filter>"),
                "<rect width='20' height='20' filter='url(#uses)'/>".repeat(4),
            ),
        ];
        // The `url()` kinds: property, target and body.
        let urls: Vec<(&str, &String, &String)> = vec![
            ("fill", &pattern, &rects),
            ("stroke", &pattern, &rects),
            ("marker-start", &marker, &lines),
            ("marker-mid", &marker, &lines),
            ("marker-end", &marker, &lines),
            ("marker", &marker, &lines),
            ("mask", &mask, &rects),
            ("clip-path", &clip, &rects),
            ("filter", &filter, &rects),
        ];
        let doc = |defs: &str, body: &str, sheet: &str| {
            format!("{NS_ROOT}><defs>{defs}<style>{sheet}</style></defs>{body}</svg>")
        };
        let mut failures = Vec::new();
        let mut checked = 0usize;
        let mut drawn = 0usize;
        let mut compare = |label: String, svg: String, failures: &mut Vec<String>| {
            checked += 1;
            let actual = usvg_segments_with_effects(&svg);
            if actual > 0 {
                drawn += 1;
            }
            match check_svg(&svg) {
                Ok(report) if report.expanded_segments < actual => failures.push(format!(
                    "{label}: estimate {} < usvg {actual}",
                    report.expanded_segments
                )),
                Ok(_) => {}
                Err(e) => failures.push(format!("{label}: declined: {e}")),
            }
            actual
        };
        for spelling in spellings() {
            let id = xml_escaped(&spelling.id);
            for (kind, attr, defs, body) in &hrefs {
                let written = |part: &str, id: &str, href: &str| {
                    part.replace("{A}", &format!("{attr}='{}'", xml_escaped(href)))
                        .replace("{I}", id)
                };
                let label = format!("{attr} of {kind}, {}: {:?}", spelling.label, spelling.href);
                let svg = doc(
                    &written(defs, &id, &spelling.href),
                    &written(body, &id, &spelling.href),
                    "",
                );
                let actual = compare(label.clone(), svg.clone(), &mut failures);
                if *kind == "use" && actual > 0 {
                    // usvg draws the target, so the shape count must not be lower than for
                    // the plain spelling of the same document.
                    let plain = doc(
                        &written(defs, "plain", "#plain"),
                        &written(body, "plain", "#plain"),
                        "",
                    );
                    let (shapes, plain_shapes) = (shape_count(&svg), shape_count(&plain));
                    if shapes < plain_shapes {
                        failures.push(format!(
                            "{label}: shape count {shapes} < {plain_shapes} for the plain spelling"
                        ));
                    }
                }
            }
            for (property, target, body) in &urls {
                let defs = target.replace("{I}", &id);
                let mut values: Vec<String> = spelling.urls.clone();
                if *property == "filter" {
                    for url in &spelling.urls {
                        values.push(format!("blur(1) {url}"));
                        values.push(format!("{url} {url}"));
                    }
                }
                for value in &values {
                    let escaped = xml_escaped(value);
                    // `marker` is a shorthand only in CSS, so it has no attribute row.
                    if *property != "marker" {
                        let svg = doc(
                            &defs,
                            &body.replace("{A}", &format!("{property}='{escaped}'")),
                            "",
                        );
                        compare(
                            format!("{property} attribute, {}: {value:?}", spelling.label),
                            svg,
                            &mut failures,
                        );
                    }
                    let svg = doc(
                        &defs,
                        &body.replace("{A}", ""),
                        &format!(".r {{ {property}: {escaped} }}"),
                    );
                    compare(
                        format!("{property} in a style sheet, {}: {value:?}", spelling.label),
                        svg,
                        &mut failures,
                    );
                    let inline = xml_escaped(&format!("{property}: {value}"));
                    let svg = doc(
                        &defs,
                        &body.replace("{A}", &format!("style='{inline}'")),
                        "",
                    );
                    compare(
                        format!("{property} in inline style, {}: {value:?}", spelling.label),
                        svg,
                        &mut failures,
                    );
                }
            }
        }
        assert!(
            drawn > checked / 4,
            "only {drawn} of {checked} documents draw anything"
        );
        assert!(
            failures.is_empty(),
            "{} of {checked}:\n{}",
            failures.len(),
            failures.join("\n")
        );
    }

    /// A `style` in a foreign namespace is the one usvg splits when it is the first `style` by
    /// local name, and its `fill` replaces the presentation attribute's. Here it closes a cycle
    /// between two patterns that the attribute alone leaves open, so the cycle pass itself must
    /// record its reference and decline the document.
    #[test]
    fn a_foreign_inline_style_supplies_the_cycle_pass_reference() {
        let svg = format!(
            "{NS_ROOT}><defs>\
               <pattern id='a' width='1' height='1'>\
                 <rect id='r' width='5' height='5' fill='url(#missing)' x:style='fill: url(#b)'/>\
               </pattern>\
               <pattern id='b' width='1' height='1'>\
                 <rect width='5' height='5' fill='url(#a)'/>\
               </pattern>\
             </defs><rect width='15' height='15' fill='url(#a)'/></svg>"
        );
        let xml = roxmltree::Document::parse(&svg).unwrap();
        let mut warnings = WarningSet::default();
        let pass1 = scan_pass1(&xml, &mut warnings);
        let rect = xml
            .descendants()
            .find(|n| n.attribute("id") == Some("r"))
            .unwrap();
        let fill = pass1
            .node_refs
            .get(&rect.id())
            .and_then(|refs| refs.fill.as_deref());
        assert_eq!(fill, Some("b"));
        let result = check_resource_cycles(
            &xml,
            &pass1.id_map,
            &pass1.link_id_map,
            &pass1.resource_map,
            &pass1.duplicates,
            &pass1.node_refs,
            &pass1.stripped_nodes,
            pass1.has_resources,
            &mut warnings,
        );
        assert!(
            result
                .as_ref()
                .is_err_and(|e| e.to_string().contains("cycle")),
            "{:?}",
            result.err().map(|e| e.to_string())
        );
    }

    /// Reference cycles that run only through one `url()` of a `filter` list: `first` puts the
    /// `url()` that leads back first (`url(#back) url(#plain)`), otherwise last. For each kind
    /// of resource the cycle tests cover, as a cycle of the resource with the filter it uses
    /// ("self") and through a second resource of the kind ("two"), with the list written by
    /// attribute, style sheet and inline style. `#plain` floods and leads nowhere.
    fn filter_list_cycles(first: bool) -> Vec<(String, String)> {
        let big = " L1 1".repeat(50);
        let content = format!("<path d='M0 0{big}' fill='none' stroke='blue'/>");
        // (kind, the property that names it, its opening and closing tags, the element in its
        // content that carries the filter list, how the document draws it)
        let kinds: [(&str, &str, &str, &str, &str, &str); 5] = [
            (
                "pattern",
                "fill",
                "<pattern id='{id}' width='10' height='10' patternUnits='userSpaceOnUse'>",
                "</pattern>",
                "rect width='5' height='5'",
                "<rect width='20' height='20' fill='url(#a)'/>",
            ),
            (
                "marker",
                "marker-end",
                "<marker id='{id}' markerWidth='4' markerHeight='4' overflow='visible'>",
                "</marker>",
                "path d='M0 0 L1 1'",
                "<path d='M0 0 L10 10' marker-end='url(#a)'/>",
            ),
            (
                "mask",
                "mask",
                "<mask id='{id}'>",
                "</mask>",
                "rect width='5' height='5' fill='white'",
                "<rect width='20' height='20' mask='url(#a)'/>",
            ),
            (
                "clip path",
                "clip-path",
                "<clipPath id='{id}'>",
                "</clipPath>",
                "rect width='5' height='5'",
                "<rect width='20' height='20' clip-path='url(#a)'/>",
            ),
            (
                "filter",
                "filter",
                "<filter id='{id}'><feImage href='#src-{id}'/>",
                "</filter>",
                "rect width='5' height='5'",
                "<rect width='20' height='20' filter='url(#a)'/>",
            ),
        ];
        let mut docs = Vec::new();
        for (kind, prop, open, close, carrier, user) in kinds {
            for by in ["attribute", "style sheet", "inline style"] {
                for shape in ["self", "two"] {
                    let mut style = String::new();
                    let mut defs = String::from("<filter id='plain'><feFlood/></filter>");
                    // The element that carries the list in the content of `id`, the list's
                    // `url()` that leads back naming `back`.
                    let carry = |id: &str, back: &str, style: &mut String| {
                        let list = if first {
                            format!("url(#{back}) url(#plain)")
                        } else {
                            format!("url(#plain) url(#{back})")
                        };
                        match by {
                            "attribute" => format!("<{carrier} filter='{list}'/>"),
                            "style sheet" => {
                                style.push_str(&format!(".from-{id} {{ filter: {list} }} "));
                                format!("<{carrier} class='from-{id}'/>")
                            }
                            _ => format!("<{carrier} style='filter: {list}'/>"),
                        }
                    };
                    if kind == "filter" {
                        // A filter whose image draws an element that uses, first in its list,
                        // the same filter ("self") or a second one that leads back ("two").
                        let pairs: &[(&str, &str)] = if shape == "self" {
                            &[("a", "a")]
                        } else {
                            &[("a", "b"), ("b", "a")]
                        };
                        for (id, to) in pairs {
                            defs.push_str(&open.replace("{id}", id));
                            defs.push_str(close);
                            let element = carry(id, to, &mut style);
                            defs.push_str(&format!("<g id='src-{id}'>{content}{element}</g>"));
                        }
                    } else {
                        // The resource's content uses, first in its list, a filter whose image
                        // draws an element naming the resource again ("self"), or a second
                        // resource of the kind that names the first ("two").
                        let back = if shape == "self" { "a" } else { "b" };
                        let element = carry("a", "fa", &mut style);
                        defs.push_str(&open.replace("{id}", "a"));
                        defs.push_str(&format!("{content}{element}{close}"));
                        defs.push_str(&format!(
                            "<filter id='fa'><feImage href='#src-fa'/></filter>\
                             <g id='src-fa'>{content}<{carrier} {prop}='url(#{back})'/></g>"
                        ));
                        if shape == "two" {
                            defs.push_str(&open.replace("{id}", "b"));
                            defs.push_str(&format!(
                                "{content}<{carrier} {prop}='url(#a)'/>{close}"
                            ));
                        }
                    }
                    docs.push((
                        format!("{kind}, {shape}, by {by}"),
                        format!(
                            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>\
                               <style>{style}</style><defs>{defs}</defs>{}</svg>",
                            user.repeat(20)
                        ),
                    ));
                }
            }
        }
        docs
    }

    /// The costing walk on its own, and the whole check.
    fn walk_and_check(svg: &str) -> (Result<u64, String>, Result<u64, String>) {
        let xml = roxmltree::Document::parse(svg).unwrap();
        let pass1 = scan_pass1(&xml, &mut WarningSet::default());
        let walk = check_expanded_segments(
            &xml,
            &segments::Bounds::of(&xml),
            &pass1.id_map,
            &pass1.link_id_map,
            &pass1.resource_map,
            &pass1.duplicates,
            &pass1.node_refs,
            pass1.has_resources,
            pass1.has_preserve_on_use,
            &pass1.stripped_nodes,
            &SvgLimits::default(),
        )
        .map(|(segs, _, _)| segs)
        .map_err(|e| e.to_string());
        let whole = check_svg(svg)
            .map(|r| r.expanded_segments)
            .map_err(|e| e.to_string());
        (walk, whole)
    }

    /// The cycle pass keeps one `id` per property, so of `filter='url(#back) url(#plain)'` by
    /// attribute or inline style it records only `#plain` and misses a cycle that runs only
    /// through the first `url()`. The costing walk follows every `url()` of the list and
    /// declines each such document for the cycle, whichever `url()` closes it and however the
    /// list is written, so none is estimated, and none below usvg's count.
    #[test]
    fn cycles_through_any_url_of_a_filter_list_are_declined() {
        let mut failures = Vec::new();
        for first in [true, false] {
            for (label, svg) in filter_list_cycles(first) {
                let label = format!("{label}, {} url()", if first { "first" } else { "last" });
                let (walk, whole) = walk_and_check(&svg);
                if !walk.as_ref().is_err_and(|e| e.contains("cycle")) {
                    failures.push(format!("{label}: the walk gave {walk:?}"));
                }
                if !whole.as_ref().is_err_and(|e| e.contains("cycle")) {
                    failures.push(format!("{label}: the check gave {whole:?}"));
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn expanded_text_chars_covers_all_reference_paths() {
        let sample = "A".repeat(120);
        let cases: &[(&str, String, u64)] = &[
            (
                "feImage",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='40'>\
                     <defs>\
                       <text id='t' x='5' y='20'>{sample}</text>\
                       <filter id='f'><feImage href='#t'/></filter>\
                     </defs>\
                     <rect width='100' height='40' filter='url(#f)'/>\
                     </svg>"
                ),
                120,
            ),
            (
                "pattern-href",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='40'>\
                     <defs>\
                       <pattern id='p1' width='20' height='20' patternUnits='userSpaceOnUse'>\
                         <text x='5' y='15'>{sample}</text>\
                       </pattern>\
                       <pattern id='p2' href='#p1'/>\
                     </defs>\
                     <rect width='100' height='40' fill='url(#p2)'/>\
                     </svg>"
                ),
                120,
            ),
            (
                "dup-id-pattern",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='40'>\
                     <defs>\
                       <pattern id='p' width='20' height='20' patternUnits='userSpaceOnUse'/>\
                       <pattern id='p' width='20' height='20' patternUnits='userSpaceOnUse'>\
                         <text x='5' y='15'>{sample}</text>\
                       </pattern>\
                     </defs>\
                     <rect width='100' height='40' fill='url(#p)'/>\
                     </svg>"
                ),
                120,
            ),
            (
                "mask",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='40'>\
                     <defs><mask id='m'><text x='5' y='20'>{sample}</text></mask></defs>\
                     <rect width='100' height='40' mask='url(#m)'/>\
                     </svg>"
                ),
                120,
            ),
            (
                "clipPath",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='40'>\
                     <defs><clipPath id='c'><text x='5' y='20'>{sample}</text></clipPath></defs>\
                     <rect width='100' height='40' clip-path='url(#c)'/>\
                     </svg>"
                ),
                120,
            ),
            (
                "marker-repeated",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='40'>\
                     <defs><marker id='mk' markerWidth='10' markerHeight='10'><text x='5' y='10'>{sample}</text></marker></defs>\
                     <path d='M0 0 L10 0 L20 0' marker-mid='url(#mk)'/>\
                     </svg>"
                ),
                360,
            ),
            (
                "use-repeated",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='40'>\
                     <defs><text id='t' x='5' y='20'>{sample}</text></defs>\
                     <use href='#t'/><use href='#t'/><use href='#t'/>\
                     </svg>"
                ),
                360,
            ),
            (
                "tref",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='40'>\
                     <defs><g id='src'>{sample}</g></defs>\
                     <text x='5' y='20'><tref href='#src'/></text>\
                     </svg>"
                ),
                120,
            ),
            (
                "unused-defs-not-counted",
                format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='40'>\
                     <defs><text id='unused' x='5' y='20'>{sample}</text></defs>\
                     <text x='5' y='20'>Hello</text>\
                     </svg>"
                ),
                5,
            ),
        ];

        for &(label, ref svg, expected_min) in cases {
            let report = check_svg(svg).expect("check succeeds");
            assert!(
                report.expanded_text_chars >= expected_min,
                "{label}: expanded_text_chars {} < expected {expected_min}",
                report.expanded_text_chars
            );
            if label == "unused-defs-not-counted" {
                assert_eq!(
                    report.expanded_text_chars, 5,
                    "unused <defs><text> must not inflate drawn text count"
                );
            }
        }
    }
}
