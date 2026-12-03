//! Limits on SVGs: what one SVG may hold before it is parsed and read into shapes, and what
//! the SVGs of one document share: the path segments and glyphs they are drawn with as
//! shapes, and the pixels they are drawn to where they cannot be.

use std::sync::atomic::{AtomicU64, Ordering};

use super::error::SvgWarning;

/// What one SVG may hold. Each is checked before the work it bounds: the bytes before the
/// file is read in full, decoded or parsed, the entities before they are expanded, and the
/// nodes as the XML is parsed; the depth, elements, path segments and style sheet work
/// before the XML is read into shapes. Past any of them the SVG is not drawn, with a
/// warning that names the limit, and the rest of the document is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SvgLimits {
    /// The size of the SVG file or markup in bytes (`max_svg_bytes`).
    pub bytes: usize,
    /// How deeply its elements nest, the outermost `<svg>` being 1 (`max_svg_depth`).
    pub depth: usize,
    /// How many elements it has (`max_svg_elements`).
    pub elements: usize,
    /// How many elements `<use>` expansion may instantiate (`max_svg_use_elements`).
    pub use_elements: u64,
    /// How many path segments its shapes are made of (`max_svg_path_segments`).
    pub path_segments: u64,
}

impl SvgLimits {
    /// The limits a document has unless it says otherwise.
    pub const DEFAULT: Self = Self {
        bytes: 8 * 1024 * 1024,
        depth: 256,
        elements: 100_000,
        use_elements: 100_000,
        path_segments: 2_000_000,
    };

    /// The XML nodes the parser keeps at most, elements, text and comments together: four
    /// for each element allowed, and 64 more. The parser stops at it, so a file of short
    /// text nodes and comments takes no more memory than one of as many elements.
    pub fn nodes(&self) -> usize {
        self.elements.saturating_mul(4).saturating_add(64)
    }

    /// The largest allowed value of `limit` among these, for the limits that are options.
    pub fn max_of(&self, limit: SvgLimit) -> Option<u64> {
        let max = match limit {
            SvgLimit::Bytes => self.bytes,
            SvgLimit::Depth => self.depth,
            SvgLimit::Elements => self.elements,
            SvgLimit::Nodes => self.nodes(),
            SvgLimit::UseElements => return Some(self.use_elements),
            SvgLimit::PathSegments => return Some(self.path_segments),
            SvgLimit::EffectDepth
            | SvgLimit::EntityReferences
            | SvgLimit::EntityBytes
            | SvgLimit::EntityNames
            | SvgLimit::StyleChecks
            | SvgLimit::StyleOperations
            | SvgLimit::StyleComments
            | SvgLimit::Attributes
            | SvgLimit::Namespaces => {
                return None;
            }
        };
        Some(u64::try_from(max).unwrap_or(u64::MAX))
    }

    /// What is left of these limits for an SVG held in one that has used `used` of them:
    /// an SVG in an `<image>` counts towards the limits of the SVG holding it.
    pub fn after(&self, used: &SvgUsage) -> Self {
        Self {
            bytes: self.bytes.saturating_sub(used.bytes),
            depth: self.depth.saturating_sub(used.depth),
            elements: self.elements.saturating_sub(used.elements),
            use_elements: self.use_elements.saturating_sub(used.use_elements),
            path_segments: self.path_segments.saturating_sub(used.path_segments),
        }
    }
}

impl Default for SvgLimits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// How much of [`SvgLimits`] an SVG uses.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SvgUsage {
    pub bytes: usize,
    pub depth: usize,
    pub elements: usize,
    pub use_elements: u64,
    pub path_segments: u64,
}

impl SvgUsage {
    /// The usage of an SVG together with one it holds.
    pub fn and(&self, other: &Self) -> Self {
        Self {
            bytes: self.bytes.saturating_add(other.bytes),
            depth: self.depth.saturating_add(other.depth),
            elements: self.elements.saturating_add(other.elements),
            use_elements: self.use_elements.saturating_add(other.use_elements),
            path_segments: self.path_segments.saturating_add(other.path_segments),
        }
    }
}

/// How deeply linked resource definitions (`<mask>`, `<clipPath>`, `<pattern>`, `<filter>`,
/// `<marker>`) may chain into one another.
pub(crate) const MAX_EFFECT_CHAIN_DEPTH: usize = 8;

/// The most references to internal entities one SVG may expand, counting the references
/// inside entities each time they are expanded. Not an option: entities are rare in SVG
/// files, and those that drawing programs write are few and short.
pub(crate) const MAX_ENTITY_REFERENCES: u64 = 10_000;

/// The most text, in bytes, the internal entities of one SVG may expand to.
pub(crate) const MAX_ENTITY_BYTES: u64 = 1024 * 1024;

/// The most bytes of names the entity declarations of one SVG may take, counting one more
/// for each declaration, a name declared again included. The XML parser looks up each
/// entity reference it expands by going through every declaration in order, so this and
/// [`MAX_ENTITY_REFERENCES`] bound that work to some 41 million byte comparisons. Drawing
/// programs that declare entities declare a few short names.
pub(crate) const MAX_ENTITY_NAMES: u64 = 4096;

/// The most work the style sheets of an SVG may make before anything is drawn: elements
/// times, for each rule entry (one for each selector of a list), the steps one test of the
/// entry can take, descendant steps tried at every ancestor, and its declarations. Matching
/// every entry against every element is what makes style sheets slow. See [`super::style`].
pub(crate) const MAX_STYLE_CHECKS: u64 = 10_000_000;

/// The most byte comparisons and steps matching an SVG's style sheets against its elements
/// may take inside the tests [`MAX_STYLE_CHECKS`] counts and in applying what matches:
/// attribute look-ups and the values read, steps back over the nodes before an element,
/// and searches through an element's attributes. About a second at most. A drawing of ten
/// thousand elements with fifty class rules takes a few percent of it.
pub(crate) const MAX_STYLE_OPERATIONS: u64 = 1_000_000_000;

/// A limit an SVG went past, named in the warning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SvgLimit {
    Bytes,
    Depth,
    Elements,
    /// The nodes the parser keeps, which [`SvgLimits::nodes`] sets from the elements.
    Nodes,
    /// Elements instantiated by `<use>` expansion (`max_svg_use_elements`).
    UseElements,
    PathSegments,
    /// Linked `<mask>`, `<clipPath>`, `<pattern>`, `<filter>`, or `<marker>` chain depth.
    EffectDepth,
    EntityReferences,
    EntityBytes,
    EntityNames,
    StyleChecks,
    StyleOperations,
    /// Comments chained in a selector, which the style sheet parser recurses for.
    StyleComments,
    /// The attributes of one element, which the XML parser checks against each other.
    Attributes,
    /// The distinct namespace prefixes declared, which the parser copies into the scope of
    /// each element that declares one.
    Namespaces,
}

/// The most path segments and glyphs the SVGs of one document are drawn with as shapes,
/// counting each use of what `<use>` repeats. A segment takes 28 bytes in the display list
/// and about as many in the PDF, so this is some 200 MB at the worst; a document of five
/// thousand charts has well under a tenth of it. Past it an SVG is left blank with a
/// warning, as one past `max_svg_pixels` is.
pub(crate) const MAX_SHAPES: u64 = 4_000_000;

/// The pixels the SVGs of one document may be drawn to, all together, where they cannot be
/// drawn as shapes. The pictures of the document share it.
#[derive(Debug)]
pub(crate) struct PixelBudget {
    max: u64,
    used: AtomicU64,
    /// How many drawings were left blank for want of pixels.
    refused: AtomicU64,
}

impl PixelBudget {
    pub fn new(max: u64) -> Self {
        Self {
            max,
            used: AtomicU64::new(0),
            refused: AtomicU64::new(0),
        }
    }

    /// How many pixels have been drawn.
    pub fn used(&self) -> u64 {
        self.used.load(Ordering::Relaxed)
    }

    /// How many drawings were left blank so far.
    pub(crate) fn refused(&self) -> u64 {
        self.refused.load(Ordering::Relaxed)
    }

    /// What to warn of when a drawing was left blank.
    pub(crate) fn warning(&self) -> SvgWarning {
        SvgWarning::PixelsUsedUp {
            max_pixels: self.max,
        }
    }

    /// Takes `pixels` from what is left, or counts a drawing left blank.
    pub(crate) fn take(&self, pixels: u64) -> bool {
        let used = self.used();
        if pixels > self.max.saturating_sub(used) {
            self.refused.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        self.used.store(used + pixels, Ordering::Relaxed);
        true
    }
}
