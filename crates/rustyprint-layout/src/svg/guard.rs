//! What an SVG passes before it is drawn. Each check comes before the work it bounds:
//!
//! 1. its size in bytes, before it is parsed (the loaders check it before reading a file in
//!    full, see [`crate::images::read_image`]);
//! 2. its encoding: UTF-8, or a declared encoding that reads plain ASCII the same way;
//! 3. its document type declaration: an external one is never read, external and parameter
//!    entities are refused, and internal entities are bounded in the references and text
//!    they expand to, all before the XML parser expands any of them;
//! 4. the XML nodes the parser keeps, which the parser itself stops at;
//! 5. how deeply its elements nest, how many there are, how many path segments its shapes
//!    are made of, and how often its style sheets are checked against its elements, before
//!    it is read into shapes.
//!
//! An SVG that fails a check is not drawn; the error names the limit or the cause.

use std::collections::{HashMap, HashSet};

use resvg::usvg::roxmltree;

use super::error::{Encoding, SvgError, SvgWarning};
use super::limits::{
    MAX_ENTITY_BYTES, MAX_ENTITY_NAMES, MAX_ENTITY_REFERENCES, MAX_STYLE_CHECKS,
    MAX_STYLE_OPERATIONS, SvgLimit, SvgLimits, SvgUsage,
};
use super::{refs, segments, style, tags};

/// An SVG that has passed the checks before parsing, parsed.
pub(crate) struct Checked<'a> {
    pub text: &'a str,
    pub xml: roxmltree::Document<'a>,
    /// What the checks left out, such as an external document type definition.
    pub warnings: Vec<SvgWarning>,
}

/// Checks the SVG file `bytes` against `limits` and parses it. Nothing is parsed or
/// expanded before it is known to be within them.
pub(crate) fn read<'a>(bytes: &'a [u8], limits: &SvgLimits) -> Result<Checked<'a>, SvgError> {
    if bytes.len() > limits.bytes {
        return Err(over(SvgLimit::Bytes, limits.bytes));
    }
    if let Some(encoding) = byte_order_mark(bytes) {
        return Err(SvgError::UnsupportedEncoding(encoding));
    }
    let text = std::str::from_utf8(bytes)?;
    check_declared_encoding(text)?;
    let prolog = Prolog::read(text)?;
    prolog.check_expansion(text)?;
    // Start tags in the document and in what its entities expand to, before the parser
    // checks each of their attributes against every other.
    let body = text.get(prolog.end..).unwrap_or_default();
    tags::check(std::iter::once(body).chain(prolog.entities.iter().map(|entity| entity.value)))
        .map_err(|crowded| match crowded {
            tags::Crowded::Attributes => over(SvgLimit::Attributes, tags::MAX_ELEMENT_ATTRIBUTES),
            tags::Crowded::Namespaces => over(SvgLimit::Namespaces, tags::MAX_NAMESPACE_PREFIXES),
        })?;
    let options = roxmltree::ParsingOptions {
        allow_dtd: true,
        nodes_limit: u32::try_from(limits.nodes()).unwrap_or(u32::MAX),
        entity_resolver: None,
    };
    let xml = match roxmltree::Document::parse_with_options(text, options) {
        Ok(xml) => xml,
        Err(roxmltree::Error::NodesLimitReached) => {
            return Err(over(SvgLimit::Nodes, limits.nodes()));
        }
        Err(error) => return Err(error.into()),
    };
    let warnings = prolog
        .external_dtd
        .filter(|id| !id.is_svg())
        .map(|id| SvgWarning::ExternalDtdNotRead {
            system_id: id.system.to_owned(),
        })
        .into_iter()
        .collect();
    Ok(Checked {
        text,
        xml,
        warnings,
    })
}

fn over(limit: SvgLimit, max: impl TryInto<u64>) -> SvgError {
    SvgError::LimitExceeded {
        limit,
        max: max.try_into().unwrap_or(u64::MAX),
    }
}

/// The encoding a byte order mark other than UTF-8's says the bytes are in.
fn byte_order_mark(bytes: &[u8]) -> Option<Encoding> {
    if bytes.starts_with(&[0, 0, 0xFE, 0xFF]) || bytes.starts_with(&[0xFF, 0xFE, 0, 0]) {
        Some(Encoding::Utf32)
    } else if bytes.starts_with(&[0xFE, 0xFF]) || bytes.starts_with(&[0xFF, 0xFE]) {
        Some(Encoding::Utf16)
    } else {
        None
    }
}

/// Refuses text whose XML declaration names an encoding other than UTF-8 unless the text is
/// plain ASCII, which every such encoding an SVG may name reads the same way.
fn check_declared_encoding(text: &str) -> Result<(), SvgError> {
    let Some(name) = declared_encoding(text) else {
        return Ok(());
    };
    if name.eq_ignore_ascii_case("utf-8") || name.eq_ignore_ascii_case("utf8") || text.is_ascii() {
        return Ok(());
    }
    Err(SvgError::UnsupportedEncoding(Encoding::Declared(
        name.to_owned(),
    )))
}

/// The encoding named in the XML declaration at the start of `text`, if any.
fn declared_encoding(text: &str) -> Option<&str> {
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let rest = text.strip_prefix("<?xml")?;
    if !rest.starts_with(is_xml_space) {
        return None;
    }
    let declaration = rest.get(..rest.find("?>")?)?;
    let after = declaration.get(declaration.find("encoding")? + "encoding".len()..)?;
    let after = after.trim_start_matches(is_xml_space).strip_prefix('=')?;
    let after = after.trim_start_matches(is_xml_space);
    let quote = after.chars().next().filter(|c| matches!(c, '"' | '\''))?;
    let value = after.get(1..)?;
    value.get(..value.find(quote)?)
}

fn is_xml_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\r' | '\n')
}

/// An external identifier: the public identifier, if any, and the system identifier.
#[derive(Debug, PartialEq)]
struct ExternalId<'a> {
    public: Option<&'a str>,
    system: &'a str,
}

impl ExternalId<'_> {
    /// Whether it names SVG's own document type definition, which every SVG may carry as a
    /// marker of its format and which is never needed to read it.
    fn is_svg(&self) -> bool {
        self.public
            .is_some_and(|public| public.starts_with("-//W3C//DTD SVG "))
            || (self.public.is_none() && self.system.starts_with("http://www.w3.org/"))
    }
}

/// An internal entity: its name and its replacement text as written.
#[derive(Debug, PartialEq)]
struct Entity<'a> {
    name: &'a str,
    value: &'a str,
}

/// What the prolog of an SVG declares: an external document type definition and internal
/// entities, and where the document after it starts.
#[derive(Debug, Default, PartialEq)]
struct Prolog<'a> {
    external_dtd: Option<ExternalId<'a>>,
    entities: Vec<Entity<'a>>,
    /// The names in `entities`.
    declared: HashSet<&'a str>,
    /// The bytes of names declared, one more for each declaration, a name declared again
    /// included: the list the parser looks each reference up in.
    names: u64,
    /// Where the prolog ends: entity references can only be expanded after it.
    end: usize,
}

impl<'a> Prolog<'a> {
    /// Reads the prolog of `text` as the XML parser does: comments, processing instructions
    /// and document type declarations before the first element. A prolog the parser could
    /// not read either is left to it, except inside an internal subset, where an entity this
    /// reader missed could be one the parser declares: there it is refused.
    fn read(text: &'a str) -> Result<Self, SvgError> {
        let mut prolog = Prolog::default();
        let mut cursor = Cursor::new(text);
        cursor.eat("\u{FEFF}");
        loop {
            cursor.skip_spaces();
            if cursor.rest().starts_with("<?") {
                if !cursor.skip_past("?>") {
                    break;
                }
            } else if cursor.rest().starts_with("<!--") {
                if !cursor.skip_past("-->") {
                    break;
                }
            } else if cursor.rest().starts_with("<!DOCTYPE") {
                cursor.advance("<!DOCTYPE".len());
                if !prolog.read_doctype(&mut cursor)? {
                    break;
                }
            } else {
                break;
            }
        }
        prolog.end = cursor.at;
        Ok(prolog)
    }

    /// Reads a document type declaration after `<!DOCTYPE`. `false` if it cannot be read
    /// before any internal subset, which leaves the error to the parser.
    fn read_doctype(&mut self, cursor: &mut Cursor<'a>) -> Result<bool, SvgError> {
        if !cursor.skip_spaces() || cursor.name().is_none() {
            return Ok(false);
        }
        cursor.skip_spaces();
        if let Some(id) = cursor.external_id() {
            self.external_dtd = Some(id);
            cursor.skip_spaces();
        }
        if cursor.eat(">") {
            return Ok(true);
        }
        if !cursor.eat("[") {
            return Ok(false);
        }
        self.read_internal_subset(cursor)?;
        Ok(true)
    }

    /// Reads the internal subset after `[`, through `]` and the `>` after it.
    fn read_internal_subset(&mut self, cursor: &mut Cursor<'a>) -> Result<(), SvgError> {
        loop {
            cursor.skip_spaces();
            let rest = cursor.rest();
            if rest.starts_with("<!ENTITY") {
                cursor.advance("<!ENTITY".len());
                self.read_entity(cursor)?;
            } else if rest.starts_with("<!--") {
                if !cursor.skip_past("-->") {
                    return Err(SvgError::Doctype);
                }
            } else if rest.starts_with("<?") {
                if !cursor.skip_past("?>") {
                    return Err(SvgError::Doctype);
                }
            } else if rest.starts_with("<!ELEMENT")
                || rest.starts_with("<!ATTLIST")
                || rest.starts_with("<!NOTATION")
            {
                // As the parser reads them: to the first `>`, quoted or not.
                if !cursor.skip_past(">") {
                    return Err(SvgError::Doctype);
                }
            } else if cursor.eat("]") {
                cursor.skip_spaces();
                return if cursor.eat(">") {
                    Ok(())
                } else {
                    Err(SvgError::Doctype)
                };
            } else {
                return Err(SvgError::Doctype);
            }
        }
    }

    /// Reads an entity declaration after `<!ENTITY`.
    fn read_entity(&mut self, cursor: &mut Cursor<'a>) -> Result<(), SvgError> {
        if !cursor.skip_spaces() {
            return Err(SvgError::Doctype);
        }
        let parameter = cursor.eat("%");
        if parameter {
            cursor.skip_spaces();
        }
        let name = cursor.name().ok_or(SvgError::Doctype)?;
        self.names = self
            .names
            .saturating_add(u64::try_from(name.len()).unwrap_or(u64::MAX))
            .saturating_add(1);
        if self.names > MAX_ENTITY_NAMES {
            return Err(over(SvgLimit::EntityNames, MAX_ENTITY_NAMES));
        }
        if parameter {
            return Err(SvgError::ParameterEntity {
                name: name.to_owned(),
            });
        }
        if !cursor.skip_spaces() {
            return Err(SvgError::Doctype);
        }
        if cursor.external_id().is_some() {
            return Err(SvgError::ExternalEntity {
                name: name.to_owned(),
            });
        }
        let value = cursor.quoted().ok_or(SvgError::Doctype)?;
        cursor.skip_spaces();
        if !cursor.eat(">") {
            return Err(SvgError::Doctype);
        }
        // The parser uses the first declaration of a name, as XML says.
        if self.declared.insert(name) {
            self.entities.push(Entity { name, value });
        }
        Ok(())
    }

    /// Checks that expanding every reference to an internal entity in the document after
    /// the prolog stays within [`MAX_ENTITY_REFERENCES`] and [`MAX_ENTITY_BYTES`].
    ///
    /// The count is an upper bound: a reference in a comment or a CDATA section counts
    /// though the parser leaves it as it is, and an entity's own text counts in full though
    /// its references are replaced.
    fn check_expansion(&self, text: &str) -> Result<(), SvgError> {
        if self.entities.is_empty() {
            return Ok(());
        }
        let mut costs = Costs {
            entities: self
                .entities
                .iter()
                .map(|entity| (entity.name, entity.value))
                .collect(),
            known: HashMap::new(),
        };
        let mut total = Cost::default();
        let body = text.get(self.end..).unwrap_or_default();
        for (seen, (_, name)) in references(body).enumerate() {
            if seen % 4096 == 0 {
                rustyprint_dom::budget::check_deadline();
            }
            if !costs.entities.contains_key(name) {
                continue;
            }
            total = total.and(&costs.of_reference(name, 0)?);
            total.check()?;
        }
        Ok(())
    }
}

/// How much expanding an entity reference makes: references expanded, the outer one
/// included, and bytes of text.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Cost {
    references: u64,
    bytes: u64,
}

impl Cost {
    fn and(&self, other: &Self) -> Self {
        Self {
            references: self.references.saturating_add(other.references),
            bytes: self.bytes.saturating_add(other.bytes),
        }
    }

    fn check(&self) -> Result<(), SvgError> {
        if self.references > MAX_ENTITY_REFERENCES {
            return Err(over(SvgLimit::EntityReferences, MAX_ENTITY_REFERENCES));
        }
        if self.bytes > MAX_ENTITY_BYTES {
            return Err(over(SvgLimit::EntityBytes, MAX_ENTITY_BYTES));
        }
        Ok(())
    }
}

/// How deeply entity references inside entities are followed. The parser stops at ten.
const MAX_ENTITY_DEPTH: usize = 16;

/// The cost of each entity, worked out once.
struct Costs<'a> {
    entities: HashMap<&'a str, &'a str>,
    /// `None` while an entity is being worked out, which finds one that refers to itself.
    known: HashMap<&'a str, Option<Cost>>,
}

impl<'a> Costs<'a> {
    /// The cost of a reference to the declared entity `name`, `depth` references deep.
    fn of_reference(&mut self, name: &'a str, depth: usize) -> Result<Cost, SvgError> {
        match self.known.get(name) {
            Some(Some(cost)) => return Ok(*cost),
            Some(None) => {
                return Err(SvgError::EntityLoop {
                    name: name.to_owned(),
                });
            }
            None => {}
        }
        let Some(&value) = self.entities.get(name) else {
            return Ok(Cost::default());
        };
        if depth > MAX_ENTITY_DEPTH {
            // Deeper than the parser follows, which it refuses: as many as allowed and more.
            return Err(over(SvgLimit::EntityReferences, MAX_ENTITY_REFERENCES));
        }
        self.known.insert(name, None);
        let mut cost = Cost {
            references: 1,
            bytes: u64::try_from(value.len()).unwrap_or(u64::MAX),
        };
        for (_, inner) in references(value) {
            if self.entities.contains_key(inner) {
                cost = cost.and(&self.of_reference(inner, depth + 1)?);
                cost.check()?;
            }
        }
        self.known.insert(name, Some(cost));
        Ok(cost)
    }
}

/// The named entity references in `text` (`&name;`, not character references), with where
/// each starts. One pass forward: a candidate ends at the first character that cannot be in
/// a name, and the scan goes on from there. It checks the render deadline as it goes,
/// whether or not it finds anything.
fn references(text: &str) -> impl Iterator<Item = (usize, &str)> {
    /// How far the scan goes between checks of the deadline.
    const STRIDE: usize = 64 * 1024;
    let mut at = 0usize;
    let mut checked = 0usize;
    std::iter::from_fn(move || {
        loop {
            if at >= checked {
                rustyprint_dom::budget::check_deadline();
                checked = at.saturating_add(STRIDE);
            }
            let start = at + text.get(at..)?.find('&')?;
            let rest = text.get(start + 1..)?;
            let name_end = rest
                .char_indices()
                .find(|&(i, c)| {
                    if i == 0 {
                        !is_name_start(c)
                    } else {
                        !is_name_char(c)
                    }
                })
                .map_or(rest.len(), |(i, _)| i);
            // Past the name, or past the `&` if there is none: no reference starts inside a
            // name, as `&` is not a name character.
            at = start + 1 + name_end;
            if name_end > 0 && rest.get(name_end..).is_some_and(|r| r.starts_with(';')) {
                return Some((start, rest.get(..name_end)?));
            }
        }
    })
}

/// XML 1.0 `NameStartChar`.
fn is_name_start(c: char) -> bool {
    matches!(c,
        ':' | 'A'..='Z' | '_' | 'a'..='z'
        | '\u{C0}'..='\u{D6}' | '\u{D8}'..='\u{F6}' | '\u{F8}'..='\u{2FF}'
        | '\u{370}'..='\u{37D}' | '\u{37F}'..='\u{1FFF}' | '\u{200C}'..='\u{200D}'
        | '\u{2070}'..='\u{218F}' | '\u{2C00}'..='\u{2FEF}' | '\u{3001}'..='\u{D7FF}'
        | '\u{F900}'..='\u{FDCF}' | '\u{FDF0}'..='\u{FFFD}' | '\u{10000}'..='\u{EFFFF}')
}

/// XML 1.0 `NameChar`.
fn is_name_char(c: char) -> bool {
    is_name_start(c)
        || matches!(c, '-' | '.' | '0'..='9' | '\u{B7}' | '\u{300}'..='\u{36F}'
            | '\u{203F}'..='\u{2040}')
}

/// A position in the prolog, moving forward.
struct Cursor<'a> {
    text: &'a str,
    at: usize,
}

impl<'a> Cursor<'a> {
    fn new(text: &'a str) -> Self {
        Self { text, at: 0 }
    }

    fn rest(&self) -> &'a str {
        self.text.get(self.at..).unwrap_or_default()
    }

    /// Moves past `n` bytes, which the caller has seen to be whole characters.
    fn advance(&mut self, n: usize) {
        self.at = self.at.saturating_add(n).min(self.text.len());
    }

    /// Moves past `prefix` if the text continues with it.
    fn eat(&mut self, prefix: &str) -> bool {
        let found = self.rest().starts_with(prefix);
        if found {
            self.advance(prefix.len());
        }
        found
    }

    /// Moves past white space; whether there was any.
    fn skip_spaces(&mut self) -> bool {
        let rest = self.rest();
        let skipped = rest.len() - rest.trim_start_matches(is_xml_space).len();
        self.advance(skipped);
        skipped > 0
    }

    /// Moves past the next `end`; `false`, at the end of the text, if there is none.
    fn skip_past(&mut self, end: &str) -> bool {
        match self.rest().find(end) {
            Some(found) => {
                self.advance(found + end.len());
                true
            }
            None => {
                self.at = self.text.len();
                false
            }
        }
    }

    /// Reads an XML name.
    fn name(&mut self) -> Option<&'a str> {
        let rest = self.rest();
        if !rest.chars().next().is_some_and(is_name_start) {
            return None;
        }
        let end = rest
            .char_indices()
            .find(|&(_, c)| !is_name_char(c))
            .map_or(rest.len(), |(at, _)| at);
        self.advance(end);
        rest.get(..end)
    }

    /// Reads a quoted literal, without its quotes.
    fn quoted(&mut self) -> Option<&'a str> {
        let rest = self.rest();
        let quote = rest.chars().next().filter(|c| matches!(c, '"' | '\''))?;
        let inner = rest.get(1..)?;
        let end = inner.find(quote)?;
        self.advance(end + 2);
        inner.get(..end)
    }

    /// Reads an external identifier: `SYSTEM "uri"` or `PUBLIC "id" "uri"`.
    fn external_id(&mut self) -> Option<ExternalId<'a>> {
        let start = self.at;
        let public = if self.eat("SYSTEM") {
            false
        } else if self.eat("PUBLIC") {
            true
        } else {
            return None;
        };
        let id = (|| {
            self.skip_spaces();
            let first = self.quoted()?;
            if !public {
                return Some(ExternalId {
                    public: None,
                    system: first,
                });
            }
            self.skip_spaces();
            let system = self.quoted()?;
            Some(ExternalId {
                public: Some(first),
                system,
            })
        })();
        if id.is_none() {
            self.at = start;
        }
        id
    }
}

/// Result of checking a parsed SVG document before `usvg` conversion.
pub(crate) struct TreeReport {
    pub usage: SvgUsage,
    pub expanded_text_chars: u64,
    pub max_text_chunk_chars: u64,
    pub warnings: Vec<SvgWarning>,
    /// Sanitized XML with `<foreignObject>`, `<script>`, external `<a>`, cycle-closing `<use>`,
    /// and `on*` event handlers removed, when any were present.
    pub stripped_xml: Option<String>,
}

/// Checks the parsed SVG against the limits on depth, elements, path segments, `<use>`
/// expansion, reference cycles, and style sheet work, before it is read into shapes.
#[cfg(test)]
pub(crate) fn check_tree(
    xml: &roxmltree::Document,
    limits: &SvgLimits,
) -> Result<SvgUsage, SvgError> {
    check_tree_full(xml, limits).map(|report| report.usage)
}

/// Checks the parsed SVG against all tree-level limits and reference/script guards before
/// `usvg` conversion.
pub(crate) fn check_tree_full(
    xml: &roxmltree::Document,
    limits: &SvgLimits,
) -> Result<TreeReport, SvgError> {
    let bounds = segments::Bounds::of(xml);
    let mut usage = SvgUsage::default();
    let mut style_sheets = Vec::new();
    for (visited, (node, depth)) in segments::walk(xml).enumerate() {
        if visited % 4096 == 0 {
            rustyprint_dom::budget::check_deadline();
        }
        if !node.is_element() {
            continue;
        }
        if depth > limits.effective_depth() {
            return Err(over(SvgLimit::Depth, limits.effective_depth()));
        }
        usage.depth = usage.depth.max(depth);
        usage.elements += 1;
        if usage.elements > limits.elements {
            return Err(over(SvgLimit::Elements, limits.elements));
        }
        usage.path_segments = usage
            .path_segments
            .saturating_add(segments::of_element(node, &bounds));
        if usage.path_segments > limits.path_segments {
            return Err(over(SvgLimit::PathSegments, limits.path_segments));
        }
        if node.tag_name().name() == "style" {
            style_sheets.push(node);
        }
    }
    let elements = u64::try_from(usage.elements).unwrap_or(u64::MAX);
    let cost = style_cost(xml, &style_sheets, usage.depth, elements)?;
    if cost.checks > MAX_STYLE_CHECKS {
        return Err(over(SvgLimit::StyleChecks, MAX_STYLE_CHECKS));
    }
    if cost.operations > MAX_STYLE_OPERATIONS {
        return Err(over(SvgLimit::StyleOperations, MAX_STYLE_OPERATIONS));
    }
    let ref_report = refs::check(xml, &bounds, limits)?;
    usage.depth = usage.depth.max(ref_report.effective_depth);
    usage.use_elements = ref_report.use_elements;
    usage.path_segments = usage.path_segments.max(ref_report.expanded_segments);
    Ok(TreeReport {
        usage,
        expanded_text_chars: ref_report.expanded_text_chars,
        max_text_chunk_chars: ref_report.max_text_chunk_chars,
        warnings: ref_report.warnings,
        stripped_xml: ref_report.stripped_xml,
    })
}

/// The most attribute names the SVG library knows, more than it has: the attributes it
/// keeps for one element, each name in at most four namespaces it reads.
const KNOWN_ATTRIBUTES: u64 = 512;

/// What matching an SVG's style sheets against its elements costs, at most.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StyleCost {
    /// Elements times, for each rule entry, the steps one test of it takes and its
    /// declarations: bounded by [`MAX_STYLE_CHECKS`].
    checks: u64,
    /// The byte comparisons and steps inside those tests and in applying declarations:
    /// bounded by [`MAX_STYLE_OPERATIONS`].
    operations: u64,
}

/// What matching the style sheets `sheets` of `xml`, `depth` deep with `elements` elements,
/// against its elements costs, at most.
///
/// Each test of a rule entry is one of `c · C(a + k, k)` steps (see [`style`]); each step
/// tests one compound selector against one element, which costs, at most:
/// - for each class, id or attribute selector, a look-up of the attribute by local name
///   through all the element's attributes, comparing names (`M`: the most attributes plus
///   bytes of attribute names on any element), then reading the value against the
///   selector's (`2·V`: twice the longest value of an attribute of that name anywhere);
/// - for each `:first-child` or adjacent sibling step, a step back over the nodes before
///   the element to the element before it (`R + 1`: the longest run of nodes other than
///   elements before an element, and one).
///
/// Applying a matched entry writes its declarations' attributes, each after a search
/// through the attributes the library keeps for the element (`K`: the most attributes on
/// an element, up to four for each name the library knows, and one for each property the
/// style sheets write and each the element's inline `style` attribute can write, up to one
/// for each name).
///
/// A declaration whose value is `inherit` also searches each ancestor's attributes for the
/// value, `a · K` more.
///
/// `operations = elements · Σ entries (tests · (Σ attributes (M + 2·V + 1) + siblings ·
/// (R + 1)) + inserts · K + inherits · a · K)`.
fn style_cost(
    xml: &roxmltree::Document,
    sheets: &[roxmltree::Node],
    depth: usize,
    elements: u64,
) -> Result<StyleCost, SvgError> {
    // The library reads the text of a style sheet that comments split as one.
    let texts: Vec<String> = sheets
        .iter()
        .map(|sheet| {
            sheet
                .children()
                .filter(roxmltree::Node::is_text)
                .filter_map(|child| child.text())
                .collect()
        })
        .collect();
    let mut entries = Vec::new();
    let mut properties = HashSet::new();
    for text in &texts {
        rustyprint_dom::budget::check_deadline();
        let read = style::sheet(text).map_err(|style::CommentChain| {
            over(SvgLimit::StyleComments, style::MAX_COMMENT_CHAIN)
        })?;
        entries.extend(read.entries);
        properties.extend(read.properties);
    }
    if entries.is_empty() {
        return Ok(StyleCost {
            checks: 0,
            operations: 0,
        });
    }
    // The elements with the most ancestors are the deepest.
    let ancestors = depth.saturating_sub(1);
    let shape = Shape::of(xml, &entries);
    // An attribute written again replaces the one before, so an element keeps one for
    // each property the style sheets write, at most.
    let written = properties
        .iter()
        .fold(0u64, |sum, name| sum.saturating_add(style::written(name)));
    let kept = shape
        .most_attributes
        .min(4 * KNOWN_ATTRIBUTES)
        .saturating_add(
            written
                .saturating_add(shape.most_inline)
                .min(KNOWN_ATTRIBUTES),
        );
    let (mut checks, mut operations) = (0u64, 0u64);
    for entry in &entries {
        let tests = entry.tests(ancestors);
        checks = checks
            .saturating_add(tests)
            .saturating_add(entry.declarations);
        let per_test = entry
            .attributes
            .iter()
            .fold(0u64, |sum, name| {
                let value = shape.longest_value.get(name).copied().unwrap_or(0);
                sum.saturating_add(
                    shape
                        .most_names
                        .saturating_add(value.saturating_mul(2))
                        .saturating_add(1),
                )
            })
            .saturating_add(
                entry
                    .siblings
                    .saturating_mul(shape.longest_run.saturating_add(1)),
            );
        // A value of `inherit` is looked for in each ancestor's attributes in turn.
        let inheriting = entry
            .inherits
            .saturating_mul(u64::try_from(ancestors).unwrap_or(u64::MAX))
            .saturating_mul(kept);
        operations = operations
            .saturating_add(tests.saturating_mul(per_test))
            .saturating_add(entry.inserts.saturating_mul(kept))
            .saturating_add(inheriting);
    }
    Ok(StyleCost {
        checks: checks.saturating_mul(elements),
        operations: operations.saturating_mul(elements),
    })
}

/// What in an SVG's elements makes testing a selector against them slow.
struct Shape<'a> {
    /// The most attributes plus bytes of attribute names on any element.
    most_names: u64,
    /// The most attributes on any element.
    most_attributes: u64,
    /// The most attributes the declarations of an element's inline `style` attributes can
    /// write, on any element.
    most_inline: u64,
    /// For each attribute name a selector looks up, the longest value of an attribute of
    /// that local name, in any namespace.
    longest_value: HashMap<&'a str, u64>,
    /// The longest run of nodes other than elements before an element among its siblings.
    longest_run: u64,
}

impl<'a> Shape<'a> {
    fn of(xml: &roxmltree::Document, entries: &[style::Entry<'a>]) -> Self {
        let mut shape = Shape {
            most_names: 0,
            most_attributes: 0,
            most_inline: 0,
            longest_value: entries
                .iter()
                .flat_map(|entry| entry.attributes.iter().map(|&name| (name, 0)))
                .collect(),
            longest_run: 0,
        };
        let length = |text: &str| u64::try_from(text.len()).unwrap_or(u64::MAX);
        for (visited, node) in xml.descendants().filter(|n| n.is_element()).enumerate() {
            if visited % 4096 == 0 {
                rustyprint_dom::budget::check_deadline();
            }
            let (mut count, mut names, mut inline) = (0u64, 0u64, 0u64);
            for attribute in node.attributes() {
                count += 1;
                names = names.saturating_add(length(attribute.name()));
                if attribute.name() == "style" {
                    inline = inline.saturating_add(inline_writes(attribute.value()));
                }
                if let Some(longest) = shape.longest_value.get_mut(attribute.name()) {
                    *longest = (*longest).max(length(attribute.value()));
                }
            }
            shape.most_attributes = shape.most_attributes.max(count);
            shape.most_inline = shape.most_inline.max(inline);
            shape.most_names = shape.most_names.max(count.saturating_add(names));
            // Each node other than an element is counted once, for the element after it.
            let mut run = 0u64;
            let mut before = node.prev_sibling();
            while let Some(sibling) = before.filter(|sibling| !sibling.is_element()) {
                run += 1;
                before = sibling.prev_sibling();
            }
            shape.longest_run = shape.longest_run.max(run);
        }
        shape
    }
}

/// The most attributes the declarations of the inline style `text` can write. Each
/// declaration has a colon of its own and writes one attribute, but one of `font` writes
/// [`style::written`] of them and has the word `font` in its name, and so does one of
/// `marker`: counting colons and those words cannot fall short of the declarations the
/// CSS parser reads, however comments, strings and escapes fall.
fn inline_writes(text: &str) -> u64 {
    let count = |pattern: &str| u64::try_from(text.matches(pattern).count()).unwrap_or(u64::MAX);
    count(":")
        .saturating_add(count("font").saturating_mul(style::written("font") - 1))
        .saturating_add(count("marker").saturating_mul(style::written("marker") - 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_default(text: &str) -> Result<Checked<'_>, SvgError> {
        read(text.as_bytes(), &SvgLimits::DEFAULT)
    }

    const SVG: &str = "<svg xmlns='http://www.w3.org/2000/svg' width='10' height='10'/>";

    #[test]
    fn bytes_over_the_limit_are_refused_before_anything_else() {
        let limits = SvgLimits {
            bytes: 10,
            ..SvgLimits::DEFAULT
        };
        // Not even UTF-8: the size is what is checked first.
        let error = read(&[0xFF; 11], &limits).err();
        assert!(matches!(
            error,
            Some(SvgError::LimitExceeded {
                limit: SvgLimit::Bytes,
                max: 10
            })
        ));
        assert!(read(&b"<svg/>    "[..], &limits).is_ok());
    }

    #[test]
    fn byte_order_marks_name_the_encoding() {
        for (bytes, encoding) in [
            (&[0xFF, 0xFE, b'<', 0][..], Encoding::Utf16),
            (&[0xFE, 0xFF, 0, b'<'][..], Encoding::Utf16),
            (&[0xFF, 0xFE, 0, 0, b'<', 0, 0, 0][..], Encoding::Utf32),
            (&[0, 0, 0xFE, 0xFF, 0, 0, 0, b'<'][..], Encoding::Utf32),
        ] {
            match read(bytes, &SvgLimits::DEFAULT) {
                Err(SvgError::UnsupportedEncoding(found)) => assert_eq!(found, encoding),
                other => panic!("{bytes:?}: {:?}", other.err()),
            }
        }
        // UTF-8's own mark is read past.
        assert!(read_default(&format!("\u{FEFF}{SVG}")).is_ok());
    }

    #[test]
    fn declared_encodings() {
        assert_eq!(
            declared_encoding("<?xml version='1.0' encoding = \"latin1\"?><svg/>"),
            Some("latin1")
        );
        assert_eq!(declared_encoding("<?xml version='1.0'?><svg/>"), None);
        assert_eq!(declared_encoding("<?xml-stylesheet encoding='x'?>"), None);
        assert_eq!(declared_encoding("<svg/>"), None);
        assert_eq!(declared_encoding("<?xml encoding='x'"), None);
        assert!(check_declared_encoding("<?xml version='1.0' encoding='UTF-8'?>é").is_ok());
        assert!(check_declared_encoding("<?xml version='1.0' encoding='ascii'?><a/>").is_ok());
        assert!(matches!(
            check_declared_encoding("<?xml version='1.0' encoding='windows-1252'?>é"),
            Err(SvgError::UnsupportedEncoding(Encoding::Declared(name))) if name == "windows-1252"
        ));
    }

    #[test]
    fn prologs_are_read_as_the_parser_reads_them() {
        let prolog = Prolog::read(
            "<?xml version='1.0'?><!-- <!ENTITY no 'x'> -->\n\
             <!DOCTYPE svg PUBLIC \"-//W3C//DTD SVG 1.1//EN\" \"http://www.w3.org/x.dtd\" [\n\
               <!-- <!ENTITY no2 'x'> --><?pi <!ENTITY no3 'x'> ?>\n\
               <!ATTLIST svg a CDATA 'x'>\n\
               <!ENTITY a \"one ] > two\">\n\
               <!ENTITY a 'second'>\n\
               <!ENTITY b '&a;'>\n\
             ]><svg/>",
        )
        .unwrap();
        assert_eq!(
            prolog.external_dtd,
            Some(ExternalId {
                public: Some("-//W3C//DTD SVG 1.1//EN"),
                system: "http://www.w3.org/x.dtd",
            })
        );
        assert_eq!(
            prolog.entities,
            [
                Entity {
                    name: "a",
                    value: "one ] > two"
                },
                Entity {
                    name: "b",
                    value: "&a;"
                },
            ]
        );
    }

    #[test]
    fn a_doctype_the_parser_cannot_read_is_left_to_it() {
        for text in [
            "<!DOCTYPE svg PUBLIC 'x'",
            "<!DOCTYPE",
            "<!DOCTYPEsvg>",
            "<!DOCTYPE svg junk>",
        ] {
            let prolog = Prolog::read(text).unwrap();
            assert!(prolog.entities.is_empty(), "{text}");
            assert!(read_default(text).is_err(), "{text}");
        }
    }

    #[test]
    fn an_internal_subset_that_cannot_be_read_is_refused() {
        for text in [
            "<!DOCTYPE svg [ <!ENTITY a 'x' ",
            "<!DOCTYPE svg [ <!ENTITY a x> ]><svg/>",
            "<!DOCTYPE svg [ junk ]><svg/>",
            "<!DOCTYPE svg [ <!-- unterminated",
            "<!DOCTYPE svg [ ] junk><svg/>",
            "<!DOCTYPE svg [ <!ENTITYa 'x'> ]><svg/>",
        ] {
            assert!(
                matches!(Prolog::read(text), Err(SvgError::Doctype)),
                "{text}"
            );
        }
    }

    #[test]
    fn external_and_parameter_entities_are_refused() {
        for (text, external) in [
            ("<!DOCTYPE svg [<!ENTITY e SYSTEM 'x.ent'>]><svg/>", true),
            (
                "<!DOCTYPE svg [<!ENTITY e PUBLIC 'p' 'x.ent'>]><svg/>",
                true,
            ),
            (
                "<!DOCTYPE svg [<!ENTITY e SYSTEM 'x' NDATA gif>]><svg/>",
                true,
            ),
            ("<!DOCTYPE svg [<!ENTITY % e 'x'>]><svg/>", false),
            ("<!DOCTYPE svg [<!ENTITY % e SYSTEM 'x'>]><svg/>", false),
        ] {
            match Prolog::read(text) {
                Err(SvgError::ExternalEntity { name }) if external => assert_eq!(name, "e"),
                Err(SvgError::ParameterEntity { name }) if !external => assert_eq!(name, "e"),
                other => panic!("{text}: {other:?}"),
            }
        }
    }

    #[test]
    fn standard_document_types_are_known() {
        let svg = |public, system| ExternalId { public, system }.is_svg();
        assert!(svg(Some("-//W3C//DTD SVG 1.1//EN"), "x"));
        assert!(svg(Some("-//W3C//DTD SVG 1.0//EN"), "x"));
        assert!(svg(
            None,
            "http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd"
        ));
        assert!(!svg(None, "file:///etc/x.dtd"));
        assert!(!svg(None, "https://example.com/svg11.dtd"));
        assert!(!svg(Some("-//X//DTD Other//EN"), "http://www.w3.org/x.dtd"));
    }

    #[test]
    fn an_external_dtd_is_a_warning_and_the_standard_one_is_not() {
        let text = format!("<!DOCTYPE svg SYSTEM 'local.dtd'>{SVG}");
        let checked = read_default(&text).unwrap();
        assert_eq!(
            checked.warnings,
            [SvgWarning::ExternalDtdNotRead {
                system_id: "local.dtd".into()
            }]
        );
        let text = format!(
            "<!DOCTYPE svg PUBLIC '-//W3C//DTD SVG 1.1//EN' \
             'http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd'>{SVG}"
        );
        let checked = read_default(&text).unwrap();
        assert!(checked.warnings.is_empty());
    }

    /// The entity expansion checked for `subset` and the document `body`.
    fn expansion(subset: &str, body: &str) -> Result<(), SvgError> {
        let text = format!("<!DOCTYPE svg [{subset}]>{body}");
        let prolog = Prolog::read(&text)?;
        prolog.check_expansion(&text)
    }

    #[test]
    fn expansion_counts_references_and_text() {
        // Exactly at the limits, then one over.
        let refs = |n: usize| "&a;".repeat(n);
        assert!(expansion("<!ENTITY a 'x'>", &refs(10_000)).is_ok());
        assert!(matches!(
            expansion("<!ENTITY a 'x'>", &refs(10_001)),
            Err(SvgError::LimitExceeded {
                limit: SvgLimit::EntityReferences,
                ..
            })
        ));
        let big = "y".repeat(1024);
        let subset = format!("<!ENTITY a '{big}'>");
        assert!(expansion(&subset, &refs(1024)).is_ok());
        assert!(matches!(
            expansion(&subset, &refs(1025)),
            Err(SvgError::LimitExceeded {
                limit: SvgLimit::EntityBytes,
                ..
            })
        ));
        // References inside entities count each time they are expanded.
        assert!(matches!(
            expansion(
                "<!ENTITY a 'xxxx'><!ENTITY b '&a;&a;&a;&a;'><!ENTITY c '&b;&b;&b;&b;'>",
                &"&c;".repeat(500)
            ),
            Err(SvgError::LimitExceeded {
                limit: SvgLimit::EntityReferences,
                ..
            })
        ));
        // Undeclared names, character references and text without references cost nothing.
        assert!(expansion("<!ENTITY a 'x'>", &"&#38;&#x26;&b;&amp; a".repeat(5_000)).is_ok());
        assert!(expansion("", &"&a;".repeat(20_000)).is_ok());
    }

    #[test]
    fn references_are_found_in_one_pass() {
        let found = |text| references(text).map(|(_, name)| name).collect::<Vec<_>>();
        assert_eq!(found("&a;x&b;&#38;&#x26;&c"), ["a", "b"]);
        // A candidate stops at the first character that cannot be in a name.
        assert_eq!(found("&a&b;& c;&d e;&-f;&g:h;"), ["b", "g:h"]);
        assert_eq!(found("&;&&&"), Vec::<&str>::new());
        assert_eq!(found("&é;"), ["é"]);
    }

    #[test]
    fn a_scan_that_finds_no_reference_still_stops_at_the_deadline() {
        use rustyprint_dom::budget::{Budget, Exceeded, run};
        // Ampersands with no semicolon after them: no reference anywhere, and once a scan
        // of the rest of the text for each of them.
        let text = format!(
            "<!DOCTYPE svg [<!ENTITY a 'x'>]><svg>{}</svg>",
            "&a".repeat(200_000)
        );
        let prolog = Prolog::read(&text).unwrap();
        let passed = Budget {
            deadline: Some(std::time::Instant::now()),
            max_nodes: usize::MAX,
            max_depth: usize::MAX,
            max_pages: usize::MAX,
        };
        assert_eq!(
            run(passed, || prolog.check_expansion(&text).is_ok()),
            Err(Exceeded::Deadline)
        );
    }

    #[test]
    fn entity_declarations_are_bounded_before_they_are_looked_up() {
        // The parser looks up each reference in the list of every declaration, first to
        // last: the names it holds are bounded.
        let declarations = |count: usize| {
            (0..count)
                .map(|i| format!("<!ENTITY e{i} 'x'>"))
                .collect::<String>()
        };
        assert!(expansion(&declarations(10), "&e9;").is_ok());
        assert!(matches!(
            expansion(&declarations(10_000), ""),
            Err(SvgError::LimitExceeded {
                limit: SvgLimit::EntityNames,
                ..
            })
        ));
        // A name declared again is in the list again.
        let again = "<!ENTITY e 'x'>".repeat(5_000);
        assert!(matches!(
            expansion(&again, ""),
            Err(SvgError::LimitExceeded {
                limit: SvgLimit::EntityNames,
                ..
            })
        ));
    }

    #[test]
    fn entities_that_refer_to_themselves_are_refused() {
        for subset in [
            "<!ENTITY a '&a;'>",
            "<!ENTITY a '&b;'><!ENTITY b '&c;'><!ENTITY c '&a;'>",
        ] {
            assert!(
                matches!(expansion(subset, "&a;"), Err(SvgError::EntityLoop { name }) if name == "a"),
                "{subset}"
            );
        }
        // Unreferenced, they expand to nothing.
        assert!(expansion("<!ENTITY a '&a;'>", "").is_ok());
    }

    #[test]
    fn a_chain_deeper_than_the_parser_follows_is_refused() {
        let mut subset = String::new();
        for i in 0..40 {
            subset.push_str(&format!("<!ENTITY e{i} '&e{};'>", i + 1));
        }
        assert!(matches!(
            expansion(&subset, "&e0;"),
            Err(SvgError::LimitExceeded {
                limit: SvgLimit::EntityReferences,
                ..
            })
        ));
    }

    #[test]
    fn the_parser_stops_at_the_node_limit() {
        let limits = SvgLimits {
            elements: 2,
            ..SvgLimits::DEFAULT
        };
        // Four nodes for each element allowed, and 64 more: 72.
        let body = |nodes: usize| {
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg'>{}</svg>",
                "<!---->".repeat(nodes)
            )
        };
        assert!(read(body(60).as_bytes(), &limits).is_ok());
        assert!(matches!(
            read(body(80).as_bytes(), &limits),
            Err(SvgError::LimitExceeded {
                limit: SvgLimit::Nodes,
                max: 72
            })
        ));
        // Arithmetic on the largest limits does not overflow.
        let unlimited = SvgLimits {
            elements: usize::MAX,
            ..SvgLimits::DEFAULT
        };
        assert_eq!(unlimited.nodes(), usize::MAX);
        assert!(read(body(80).as_bytes(), &unlimited).is_ok());
    }

    fn tree(text: &str, limits: &SvgLimits) -> Result<SvgUsage, SvgError> {
        let checked = read(text.as_bytes(), &SvgLimits::DEFAULT)?;
        check_tree(&checked.xml, limits)
    }

    #[test]
    fn depth_and_elements_are_checked_at_their_limits() {
        let text = "<svg xmlns='http://www.w3.org/2000/svg'><g><g/><rect/></g></svg>";
        let usage = tree(text, &SvgLimits::DEFAULT).unwrap();
        assert_eq!((usage.depth, usage.elements), (3, 4));
        let exact = SvgLimits {
            depth: 3,
            elements: 4,
            ..SvgLimits::DEFAULT
        };
        assert!(tree(text, &exact).is_ok());
        for (limits, limit) in [
            (SvgLimits { depth: 2, ..exact }, SvgLimit::Depth),
            (
                SvgLimits {
                    elements: 3,
                    ..exact
                },
                SvgLimit::Elements,
            ),
        ] {
            assert!(
                matches!(tree(text, &limits), Err(SvgError::LimitExceeded { limit: found, .. }) if found == limit),
                "{limit:?}"
            );
        }
    }

    #[test]
    fn path_segments_are_checked_at_their_limit() {
        // A move and three lines.
        let text = "<svg xmlns='http://www.w3.org/2000/svg'><path d='M0 0 L1 1 2 2 h3'/></svg>";
        assert_eq!(tree(text, &SvgLimits::DEFAULT).unwrap().path_segments, 4);
        let at = SvgLimits {
            path_segments: 4,
            ..SvgLimits::DEFAULT
        };
        assert!(tree(text, &at).is_ok());
        let under = SvgLimits {
            path_segments: 3,
            ..SvgLimits::DEFAULT
        };
        assert!(matches!(
            tree(text, &under),
            Err(SvgError::LimitExceeded {
                limit: SvgLimit::PathSegments,
                max: 3
            })
        ));
    }

    /// The path segments the SVG library reads `text` into.
    fn segments_read(text: &str) -> u64 {
        use resvg::usvg;
        fn count(group: &usvg::Group) -> u64 {
            group
                .children()
                .iter()
                .map(|child| match child {
                    usvg::Node::Group(group) => count(group),
                    usvg::Node::Path(path) => path.data().verbs().len() as u64,
                    usvg::Node::Image(_) | usvg::Node::Text(_) => 0,
                })
                .sum()
        }
        count(
            usvg::Tree::from_str(text, &usvg::Options::default())
                .unwrap()
                .root(),
        )
    }

    #[test]
    fn segments_in_another_namespace_are_refused_at_their_limit() {
        let text = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' xmlns:f='urn:foreign' width='10' \
             height='10' stroke='black'>{}</svg>",
            "<circle f:r='1' r='1e12'/><path d='M0 0L10 0ZL10 10Z'/>".repeat(10)
        );
        let counted = tree(&text, &SvgLimits::DEFAULT).unwrap().path_segments;
        let read = segments_read(&text);
        assert!(counted >= read, "counted {counted}, read {read}");
        // At the limit it passes; one under it, it is refused before it is read.
        let at = SvgLimits {
            path_segments: counted,
            ..SvgLimits::DEFAULT
        };
        assert!(tree(&text, &at).is_ok());
        let under = SvgLimits {
            path_segments: counted - 1,
            ..SvgLimits::DEFAULT
        };
        assert!(matches!(
            tree(&text, &under),
            Err(SvgError::LimitExceeded {
                limit: SvgLimit::PathSegments,
                ..
            })
        ));
    }

    fn style_text(sheet: &str, groups: usize) -> String {
        format!(
            "<svg xmlns='http://www.w3.org/2000/svg'><style><![CDATA[{sheet}]]></style>{}</svg>",
            "<g/>".repeat(groups)
        )
    }

    fn style_refused(text: &str) -> bool {
        matches!(
            tree(text, &SvgLimits::DEFAULT),
            Err(SvgError::LimitExceeded {
                limit: SvgLimit::StyleChecks,
                ..
            })
        )
    }

    #[test]
    fn style_sheet_work_is_entries_times_elements() {
        // 500 entries of one declaration, each tested and applied: 1,000 for each of 10,000
        // elements, the svg, the style and 9,998 groups.
        let sheet = "a{fill:red}".repeat(500);
        assert!(tree(&style_text(&sheet, 9_998), &SvgLimits::DEFAULT).is_ok());
        assert!(style_refused(&style_text(&sheet, 9_999)));
    }

    #[test]
    fn each_selector_of_a_list_counts_as_an_entry() {
        // One block, but 500 entries: the same work as 500 blocks.
        let list = vec!["a"; 500].join(",") + "{fill:red}";
        assert!(tree(&style_text(&list, 9_998), &SvgLimits::DEFAULT).is_ok());
        assert!(style_refused(&style_text(&list, 9_999)));
    }

    #[test]
    fn descendant_steps_count_every_way_to_try_them() {
        // Ten descendant steps among elements 100 deep: more ways to try than any budget,
        // for a handful of elements. Refused before anything is matched.
        let deep = format!(
            "<svg xmlns='http://www.w3.org/2000/svg'><style>q g g g g g g g g g g{{fill:red}}\
             </style>{}{}</svg>",
            "<g>".repeat(98),
            "</g>".repeat(98)
        );
        assert!(style_refused(&deep));
        // A few descendant steps in a drawing of ordinary depth are well within it.
        let drawing = format!(
            "<svg xmlns='http://www.w3.org/2000/svg'><style>.a{{fill:red}} g path{{stroke:blue}}\
             svg g .b{{fill:green}} g > rect{{fill:none}}</style>{}</svg>",
            "<g><g><g><path class='b'/><rect class='a'/></g></g></g>".repeat(1_000)
        );
        assert!(tree(&drawing, &SvgLimits::DEFAULT).is_ok());
    }

    fn style_cost_of(text: &str) -> StyleCost {
        let checked = read_default(text).unwrap();
        let usage = check_tree(&checked.xml, &SvgLimits::DEFAULT).unwrap();
        let sheets: Vec<_> = checked
            .xml
            .descendants()
            .filter(|node| node.has_tag_name("style"))
            .collect();
        style_cost(&checked.xml, &sheets, usage.depth, usage.elements as u64).unwrap()
    }

    /// The style cost of `text`, whatever its limits say.
    fn style_cost_of_unchecked(text: &str) -> StyleCost {
        let checked = read_default(text).unwrap();
        let mut usage = SvgUsage::default();
        for (node, depth) in segments::walk(&checked.xml) {
            if node.is_element() {
                usage.depth = usage.depth.max(depth);
                usage.elements += 1;
            }
        }
        let sheets: Vec<_> = checked
            .xml
            .descendants()
            .filter(|node| node.has_tag_name("style"))
            .collect();
        style_cost(&checked.xml, &sheets, usage.depth, usage.elements as u64).unwrap()
    }

    fn refused_for(text: &str, limit: SvgLimit) -> bool {
        matches!(
            tree(text, &SvgLimits::DEFAULT),
            Err(SvgError::LimitExceeded { limit: found, .. }) if found == limit
        )
    }

    #[test]
    fn a_drawing_with_class_rules_is_far_within_the_operation_budget() {
        // 10,000 elements: the svg, the style and 9,998 paths, styled by 50 class rules.
        let rules: String = (0..50).map(|i| format!(".st{i}{{fill:#1F4E9C}}")).collect();
        let paths: String = (0..9_998)
            .map(|i| {
                format!(
                    "<path class='st{}' fill-rule='evenodd' d='M{i} 0L{i} 10L0 10Z \
                     M1 1L2 2L3 1Z'/>",
                    i % 50
                )
            })
            .collect();
        let text =
            format!("<svg xmlns='http://www.w3.org/2000/svg'><style>{rules}</style>{paths}</svg>");
        assert!(tree(&text, &SvgLimits::DEFAULT).is_ok());
        let cost = style_cost_of(&text);
        assert!(
            cost.operations.saturating_mul(20) < MAX_STYLE_OPERATIONS,
            "{cost:?}"
        );
    }

    #[test]
    fn attribute_look_ups_through_a_crowded_element_are_refused_before_matching() {
        // 5,000 class rules, some 15,000 tests, but each one looks `class` up through the
        // 1,000 attributes, with names of 100 bytes, of one element: within the limit on
        // attributes, past the one on operations.
        let rules = ".x{fill:red}".repeat(5_000);
        let attributes: String = (0..1_000).map(|i| format!(" a{i:099}=''")).collect();
        let text = format!(
            "<svg xmlns='http://www.w3.org/2000/svg'><style>{rules}</style>\
             <g{attributes}/></svg>"
        );
        assert!(text.len() < SvgLimits::DEFAULT.bytes);
        assert!(refused_for(&text, SvgLimit::StyleOperations));
    }

    #[test]
    fn sibling_steps_over_long_runs_of_comments_are_refused_before_matching() {
        // 4,000 `:first-child` rules, each stepping back over 300,000 comments.
        let rules = "g:first-child{fill:red}".repeat(4_000);
        let text = format!(
            "<svg xmlns='http://www.w3.org/2000/svg'><style>{rules}</style>{}<g/></svg>",
            "<!---->".repeat(300_000)
        );
        assert!(refused_for(&text, SvgLimit::StyleOperations));
        // The same rules over a few comments are fine.
        let few = format!(
            "<svg xmlns='http://www.w3.org/2000/svg'><style>{rules}</style><!----><g/></svg>"
        );
        assert!(tree(&few, &SvgLimits::DEFAULT).is_ok());
    }

    /// Properties of the SVG library that inherit, none of which the ancestors below set.
    const INHERITED: [&str; 40] = [
        "fill",
        "stroke",
        "fill-opacity",
        "stroke-opacity",
        "stroke-width",
        "stroke-linecap",
        "stroke-linejoin",
        "stroke-miterlimit",
        "stroke-dasharray",
        "stroke-dashoffset",
        "fill-rule",
        "clip-rule",
        "color",
        "color-interpolation",
        "color-interpolation-filters",
        "color-rendering",
        "direction",
        "font-family",
        "font-size",
        "font-size-adjust",
        "font-stretch",
        "font-style",
        "font-variant",
        "font-weight",
        "image-rendering",
        "letter-spacing",
        "marker-start",
        "marker-mid",
        "marker-end",
        "paint-order",
        "shape-rendering",
        "text-anchor",
        "text-rendering",
        "visibility",
        "word-spacing",
        "writing-mode",
        "dominant-baseline",
        "kerning",
        "text-decoration",
        "baseline-shift",
    ];

    /// Attributes the SVG library keeps on an element, written in three namespaces it reads.
    const KEPT: [&str; 49] = [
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
        "x2",
        "y1",
        "y2",
        "opacity",
        "transform",
        "viewBox",
        "preserveAspectRatio",
        "dx",
        "dy",
        "rotate",
        "offset",
        "points",
        "d",
        "pathLength",
        "filter",
        "mask",
        "clip-path",
        "stop-color",
        "stop-opacity",
        "flood-color",
        "flood-opacity",
        "lighting-color",
        "overflow",
        "display",
        "fx",
        "fy",
        "fr",
        "gradientUnits",
        "gradientTransform",
        "spreadMethod",
        "patternUnits",
        "patternContentUnits",
        "patternTransform",
        "markerUnits",
        "markerWidth",
        "markerHeight",
        "refX",
        "refY",
        "orient",
    ];

    #[test]
    fn inherited_values_searched_through_deep_ancestors_are_refused_before_matching() {
        // Every rect takes `inherit` for 40 properties that none of its 250 ancestors has:
        // each is looked for in every ancestor, through the 147 attributes each keeps.
        // Measured, the SVG library takes 9 seconds over this 632 kB with 20,000 rects.
        let ancestor: String = KEPT
            .iter()
            .flat_map(|name| ["", "s:", "l:"].map(|prefix| format!(" {prefix}{name}='1'")))
            .collect();
        let declarations: String = INHERITED
            .iter()
            .map(|name| format!("{name}:inherit;"))
            .collect();
        let text = |rects: usize| {
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' xmlns:s='http://www.w3.org/2000/svg' \
                 xmlns:l='http://www.w3.org/1999/xlink'><style>rect{{{declarations}}}</style>\
                 {}{}{}</svg>",
                format!("<g{ancestor}>").repeat(250),
                "<rect/>".repeat(rects),
                "</g>".repeat(250)
            )
        };
        let crowded = text(20_000);
        let cost = style_cost_of_unchecked(&crowded);
        assert!(cost.checks <= MAX_STYLE_CHECKS, "{cost:?}");
        assert!(refused_for(&crowded, SvgLimit::StyleOperations));
        // A few such rects are fine.
        assert!(tree(&text(10), &SvgLimits::DEFAULT).is_ok());
    }

    /// Presentation properties the SVG library keeps on an element when its inline `style`
    /// attribute declares them, other than `fill`.
    const PRESENTATION: [&str; 64] = [
        "alignment-baseline",
        "baseline-shift",
        "background-color",
        "clip-path",
        "clip-rule",
        "color",
        "color-interpolation",
        "color-interpolation-filters",
        "color-rendering",
        "direction",
        "display",
        "dominant-baseline",
        "fill-opacity",
        "fill-rule",
        "filter",
        "flood-color",
        "flood-opacity",
        "font-family",
        "font-kerning",
        "font-optical-sizing",
        "font-size",
        "font-size-adjust",
        "font-stretch",
        "font-style",
        "font-variant",
        "font-weight",
        "font-variation-settings",
        "glyph-orientation-horizontal",
        "glyph-orientation-vertical",
        "image-rendering",
        "isolation",
        "letter-spacing",
        "lighting-color",
        "marker-end",
        "marker-mid",
        "marker-start",
        "mask",
        "mask-type",
        "mix-blend-mode",
        "opacity",
        "overflow",
        "paint-order",
        "shape-rendering",
        "stop-color",
        "stop-opacity",
        "stroke",
        "stroke-dasharray",
        "stroke-dashoffset",
        "stroke-linecap",
        "stroke-linejoin",
        "stroke-miterlimit",
        "stroke-opacity",
        "stroke-width",
        "text-anchor",
        "text-decoration",
        "text-overflow",
        "text-rendering",
        "transform",
        "transform-origin",
        "unicode-bidi",
        "vector-effect",
        "visibility",
        "white-space",
        "word-spacing",
    ];

    /// An SVG of `rects` rects inside 250 nested groups, each group declaring every one of
    /// [`PRESENTATION`] but those in `omitted` in its inline `style` attribute, with the
    /// style sheet `sheet`.
    fn inline_styled(sheet: &str, omitted: &[&str], rects: usize) -> String {
        let style: String = PRESENTATION
            .iter()
            .filter(|name| !omitted.contains(name))
            .map(|name| format!("{name}:1;"))
            .collect();
        format!(
            "<svg xmlns='http://www.w3.org/2000/svg'><style>{sheet}</style>{}{}{}</svg>",
            format!("<g style='{style}'>").repeat(250),
            "<rect/>".repeat(rects),
            "</g>".repeat(250)
        )
    }

    #[test]
    fn attributes_written_from_inline_styles_count_towards_those_searched() {
        // The SVG library writes each declaration of an inline `style` attribute as an
        // attribute of its element, so each of the 250 groups keeps 64 attributes, though
        // it has one in the markup. Each `inherit` of each rect searches all of them in
        // every group: measured, the library takes 8 seconds over these 574 kB.
        let sheet = format!("rect{{{}}}", "fill:inherit;".repeat(40));
        let crowded = inline_styled(&sheet, &[], 45_000);
        let searched: u64 = 45_000 * 40 * 250 * 64;
        let cost = style_cost_of_unchecked(&crowded);
        assert!(cost.operations >= searched, "{cost:?} for {searched}");
        assert!(refused_for(&crowded, SvgLimit::StyleOperations));
        // A few such rects are fine.
        assert!(tree(&inline_styled(&sheet, &[], 10), &SvgLimits::DEFAULT).is_ok());
    }

    #[test]
    fn inherit_in_the_font_shorthand_counts_as_a_search_through_the_ancestors() {
        // `font: 12px inherit` sets the font family to `inherit`, which the SVG library
        // looks for in every ancestor. Measured, it takes 4 seconds over these 631 kB.
        let ancestor: String = KEPT
            .iter()
            .flat_map(|name| ["", "s:", "l:"].map(|prefix| format!(" {prefix}{name}='1'")))
            .collect();
        let sheet = format!("rect{{{}}}", "font:12px inherit;".repeat(15));
        let text = |rects: usize| {
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' xmlns:s='http://www.w3.org/2000/svg' \
                 xmlns:l='http://www.w3.org/1999/xlink'><style>{sheet}</style>{}{}{}</svg>",
                format!("<g{ancestor}>").repeat(250),
                "<rect/>".repeat(rects),
                "</g>".repeat(250)
            )
        };
        let crowded = text(20_000);
        let searched: u64 = 20_000 * 15 * 250 * 147;
        let cost = style_cost_of_unchecked(&crowded);
        assert!(cost.operations >= searched, "{cost:?} for {searched}");
        assert!(refused_for(&crowded, SvgLimit::StyleOperations));
        assert!(tree(&text(10), &SvgLimits::DEFAULT).is_ok());
        // With the attributes of inline styles, none of them the font family, so that each
        // search goes through all 250 groups and the 63 attributes each keeps.
        let sheet = format!("rect{{{}}}", "font:12px inherit;".repeat(100));
        let crowded = inline_styled(&sheet, &["font-family"], 25_000);
        assert!(!crowded.contains("font-family"));
        let searched: u64 = 25_000 * 100 * 250 * 63;
        let cost = style_cost_of_unchecked(&crowded);
        assert!(cost.operations >= searched, "{cost:?} for {searched}");
        assert!(refused_for(&crowded, SvgLimit::StyleOperations));
    }

    #[test]
    fn font_sizes_hidden_by_comments_or_signs_are_refused_before_conversion() {
        // Each circle is read into 3,220,802 segments by the SVG library, as its font size
        // is 10^30: written with a comment or a sign, the size must still count.
        for style in [
            "<style>g{font-size/*x*/:1e30px}</style><g>",
            "<style>g{font-size:/*;*/1e30px}</style><g>",
            "<style>g{font-size:+1e30px}</style><g>",
            "<g style='font-size/*x*/:1e30px'>",
            "<g style='font-size:/*;*/1e30px'>",
            "<g style='font-size:+1e30px'>",
        ] {
            let text = format!(
                "<svg xmlns='http://www.w3.org/2000/svg'>{style}{}</g></svg>",
                "<circle r='1e8em' fill='none'/>".repeat(10)
            );
            assert!(refused_for(&text, SvgLimit::PathSegments), "{style}");
        }
    }

    #[test]
    fn a_drawing_with_inline_font_styles_on_many_elements_is_accepted() {
        let text = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 800 600'>\
             <style>.label{{fill:#333}} g text{{font-family:sans-serif}}</style>{}</svg>",
            "<g style='font: italic bold 12px/1.4 serif; stroke: none'>\
             <text class='label' x='10' y='20' style='font-size: 14px; fill: red'>A</text>\
             <text x='10' y='40' style='font: 10pt sans-serif; font-weight: bold'>B</text>\
             <circle r='1.5em' style='font-size: 1.2em'/></g>"
                .repeat(2_000)
        );
        let usage = tree(&text, &SvgLimits::DEFAULT).unwrap();
        assert!(usage.path_segments < 100_000, "{}", usage.path_segments);
    }

    #[test]
    fn comments_chained_in_a_selector_are_refused_before_the_sheet_is_parsed() {
        let text = |n: usize| {
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg'><style>a{}b{{fill:red}}</style></svg>",
                "/**/".repeat(n)
            )
        };
        assert!(tree(&text(10), &SvgLimits::DEFAULT).is_ok());
        assert!(refused_for(&text(100_000), SvgLimit::StyleComments));
    }

    #[test]
    fn namespaces_copied_into_every_element_are_refused_before_parsing() {
        // 100 nested groups each declaring 100 prefixes, then 2,000 groups each declaring
        // one: the parser copies the 10,000 in scope into each, checking each copy against
        // the ones before it. Some 145 seconds of parsing for 200 kB, measured.
        let mut open = String::new();
        for depth in 0..100 {
            open.push_str("<g");
            for prefix in 0..100 {
                open.push_str(&format!(" xmlns:p{depth}x{prefix}='u'"));
            }
            open.push('>');
        }
        let text = format!(
            "<svg xmlns='http://www.w3.org/2000/svg'>{open}{}{}</svg>",
            "<g xmlns:z='u'/>".repeat(2_000),
            "</g>".repeat(100)
        );
        assert!(matches!(
            read_default(&text),
            Err(SvgError::LimitExceeded {
                limit: SvgLimit::Namespaces,
                ..
            })
        ));
    }

    #[test]
    fn limit_errors_name_their_limits() {
        for (limit, max, text) in [
            (
                SvgLimit::Bytes,
                8,
                "the SVG is larger than the limit `max_svg_bytes` of 8 bytes",
            ),
            (
                SvgLimit::Depth,
                3,
                "the SVG nests elements deeper than the limit `max_svg_depth` of 3",
            ),
            (
                SvgLimit::Elements,
                4,
                "the SVG has more elements than the limit `max_svg_elements` of 4",
            ),
            (
                SvgLimit::Nodes,
                72,
                "the SVG has more nodes (elements, text and comments) than the limit of 72, \
                 set by `max_svg_elements`",
            ),
            (
                SvgLimit::PathSegments,
                5,
                "the SVG has more path segments than the limit `max_svg_path_segments` of 5",
            ),
            (
                SvgLimit::EntityReferences,
                6,
                "the SVG's entities expand to more references than the limit of 6",
            ),
            (
                SvgLimit::EntityBytes,
                7,
                "the SVG's entities expand to more text than the limit of 7 bytes",
            ),
            (
                SvgLimit::EntityNames,
                8,
                "the SVG's entity declarations take more than the limit of 8 bytes of names",
            ),
            (
                SvgLimit::Namespaces,
                13,
                "the SVG declares more namespace prefixes than the limit of 13",
            ),
            (
                SvgLimit::Attributes,
                12,
                "the SVG has an element with more attributes than the limit of 12",
            ),
            (
                SvgLimit::StyleOperations,
                10,
                "the SVG's style sheets would take more operations to match against its \
                 elements than the limit of 10",
            ),
            (
                SvgLimit::StyleComments,
                11,
                "a selector in the SVG's style sheets chains more comments than the limit of 11",
            ),
            (
                SvgLimit::StyleChecks,
                9,
                "the SVG's style sheets would be checked against its elements more times \
                 than the limit of 9",
            ),
        ] {
            assert_eq!(SvgError::LimitExceeded { limit, max }.to_string(), text);
        }
        assert_eq!(
            SvgError::UnsupportedEncoding(Encoding::Utf32).to_string(),
            "the SVG is in UTF-32; only UTF-8 SVG files are read"
        );
        assert_eq!(
            SvgWarning::InvalidImage {
                reason: "bad".into()
            }
            .to_string(),
            "could not decode an image in an SVG: bad"
        );
        assert_eq!(
            SvgWarning::NestedSvgNotDrawn {
                reason: "why".into()
            }
            .to_string(),
            "an SVG in an SVG was not drawn: why"
        );
    }
}
