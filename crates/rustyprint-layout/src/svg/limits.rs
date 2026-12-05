//! Limits on SVGs: what one SVG may hold before it is parsed and read into shapes, and what
//! the SVGs of one document share: bytes, elements, `<use>` expansion, path segments, glyphs,
//! and pixels where they cannot be drawn as shapes.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use super::error::{SvgError, SvgWarning};

/// Hard implementation ceiling on effective SVG nesting depth (`max_svg_depth`), applied even
/// if a caller configures a larger value, so recursive conversion and drawing stay well within
/// stack bounds.
pub const HARD_MAX_SVG_DEPTH: usize = 256;

/// Resource limits for SVG images and inline `<svg>` elements in a document.
///
/// Bytes, elements, `<use>` expansion, path segments and glyphs are cumulative across the
/// document; depth is per SVG and capped at [`HARD_MAX_SVG_DEPTH`]. Past any limit that SVG is
/// not drawn, with a warning that names the limit, and the rest of the document still renders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SvgLimits {
    /// Cumulative SVG bytes across distinct SVGs in a document (`max_svg_bytes`).
    pub bytes: usize,
    /// Per-SVG nesting depth, the outermost `<svg>` being 1 (`max_svg_depth`).
    pub depth: usize,
    /// Cumulative XML elements across distinct SVGs in a document (`max_svg_elements`).
    pub elements: usize,
    /// Cumulative elements instantiated by `<use>` expansion (`max_svg_use_elements`).
    pub use_elements: u64,
    /// Cumulative path segments across SVGs in a document (`max_svg_path_segments`).
    pub path_segments: u64,
    /// Cumulative glyphs across SVGs in a document (`max_svg_glyphs`).
    pub glyphs: u64,
}

impl SvgLimits {
    /// The limits a document has unless it says otherwise.
    pub const DEFAULT: Self = Self {
        bytes: 8 * 1024 * 1024,
        depth: HARD_MAX_SVG_DEPTH,
        elements: 100_000,
        use_elements: 100_000,
        path_segments: 2_000_000,
        glyphs: 500_000,
    };

    /// The effective per-SVG depth cap, clamped at [`HARD_MAX_SVG_DEPTH`].
    pub const fn effective_depth(&self) -> usize {
        if self.depth < HARD_MAX_SVG_DEPTH {
            self.depth
        } else {
            HARD_MAX_SVG_DEPTH
        }
    }

    /// The XML nodes the parser keeps at most, elements, text and comments together: four
    /// for each element allowed, and 64 more. The parser stops at it, so a file of short
    /// text nodes and comments takes no more memory than one of as many elements.
    pub fn nodes(&self) -> usize {
        self.elements.saturating_mul(4).saturating_add(64)
    }

    /// The largest allowed value of `limit` among these, for the limits that are options.
    pub(crate) fn max_of(&self, limit: SvgLimit) -> Option<u64> {
        let max = match limit {
            SvgLimit::Bytes => self.bytes,
            SvgLimit::Depth => self.effective_depth(),
            SvgLimit::Elements => self.elements,
            SvgLimit::Nodes => self.nodes(),
            SvgLimit::UseElements => return Some(self.use_elements),
            SvgLimit::PathSegments => return Some(self.path_segments),
            SvgLimit::Glyphs => return Some(self.glyphs),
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
    pub(crate) fn after(&self, used: &SvgUsage) -> Self {
        Self {
            bytes: self.bytes.saturating_sub(used.bytes),
            depth: self.effective_depth().saturating_sub(used.depth),
            elements: self.elements.saturating_sub(used.elements),
            use_elements: self.use_elements.saturating_sub(used.use_elements),
            path_segments: self.path_segments.saturating_sub(used.path_segments),
            glyphs: self.glyphs.saturating_sub(used.glyphs),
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
    pub glyphs: u64,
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
            glyphs: self.glyphs.saturating_add(other.glyphs),
        }
    }
}

/// Document-wide cumulative SVG resource counters, shared across all SVGs in one render.
///
/// Counters advance atomically only when a whole SVG commits (or when an additional vector
/// placement is emitted). A refused SVG rolls back any tentative reservation so unrelated
/// later SVGs that fit within the remaining budget still draw.
#[derive(Debug)]
pub(crate) struct SvgBudget {
    limits: SvgLimits,
    used_bytes: AtomicUsize,
    used_elements: AtomicUsize,
    used_use_elements: AtomicU64,
    used_path_segments: AtomicU64,
    used_glyphs: AtomicU64,
    refused_path_segments: AtomicU64,
    refused_glyphs: AtomicU64,
    /// Path segments and glyphs of every vector placement painted so far, charged or not:
    /// what a recording of painted items holds, for CSS `element()` to charge per copy.
    painted_path_segments: AtomicU64,
    painted_glyphs: AtomicU64,
}

impl SvgBudget {
    pub fn new(limits: SvgLimits) -> Self {
        Self {
            limits: SvgLimits {
                depth: limits.effective_depth(),
                ..limits
            },
            used_bytes: AtomicUsize::new(0),
            used_elements: AtomicUsize::new(0),
            used_use_elements: AtomicU64::new(0),
            used_path_segments: AtomicU64::new(0),
            used_glyphs: AtomicU64::new(0),
            refused_path_segments: AtomicU64::new(0),
            refused_glyphs: AtomicU64::new(0),
            painted_path_segments: AtomicU64::new(0),
            painted_glyphs: AtomicU64::new(0),
        }
    }

    /// The configured document limits (with depth clamped at [`HARD_MAX_SVG_DEPTH`]).
    pub fn configured(&self) -> SvgLimits {
        self.limits
    }

    /// What remains of each cumulative limit, alongside the per-SVG depth cap.
    pub fn remaining(&self) -> SvgLimits {
        SvgLimits {
            bytes: self
                .limits
                .bytes
                .saturating_sub(self.used_bytes.load(Ordering::Acquire)),
            depth: self.limits.effective_depth(),
            elements: self
                .limits
                .elements
                .saturating_sub(self.used_elements.load(Ordering::Acquire)),
            use_elements: self
                .limits
                .use_elements
                .saturating_sub(self.used_use_elements.load(Ordering::Acquire)),
            path_segments: self
                .limits
                .path_segments
                .saturating_sub(self.used_path_segments.load(Ordering::Acquire)),
            glyphs: self
                .limits
                .glyphs
                .saturating_sub(self.used_glyphs.load(Ordering::Acquire)),
        }
    }

    /// Remaining byte allowance for new distinct SVGs in the document.
    pub fn remaining_bytes(&self) -> usize {
        self.limits
            .bytes
            .saturating_sub(self.used_bytes.load(Ordering::Acquire))
    }

    /// Atomically charges `usage` against all cumulative limits. On failure, rolls back every
    /// counter touched for this call and returns [`SvgError::LimitExceeded`] naming the
    /// configured limit.
    pub fn commit(&self, usage: &SvgUsage) -> Result<(), SvgError> {
        let exceeded = |limit: SvgLimit| SvgError::LimitExceeded {
            limit,
            max: self.limits.max_of(limit).unwrap_or(u64::MAX),
        };
        if !take_usize(&self.used_bytes, self.limits.bytes, usage.bytes) {
            return Err(exceeded(SvgLimit::Bytes));
        }
        if !take_usize(&self.used_elements, self.limits.elements, usage.elements) {
            self.used_bytes.fetch_sub(usage.bytes, Ordering::Release);
            return Err(exceeded(SvgLimit::Elements));
        }
        if !take_u64(
            &self.used_use_elements,
            self.limits.use_elements,
            usage.use_elements,
        ) {
            self.used_elements
                .fetch_sub(usage.elements, Ordering::Release);
            self.used_bytes.fetch_sub(usage.bytes, Ordering::Release);
            return Err(exceeded(SvgLimit::UseElements));
        }
        if !take_u64(
            &self.used_path_segments,
            self.limits.path_segments,
            usage.path_segments,
        ) {
            self.used_use_elements
                .fetch_sub(usage.use_elements, Ordering::Release);
            self.used_elements
                .fetch_sub(usage.elements, Ordering::Release);
            self.used_bytes.fetch_sub(usage.bytes, Ordering::Release);
            return Err(exceeded(SvgLimit::PathSegments));
        }
        if !take_u64(&self.used_glyphs, self.limits.glyphs, usage.glyphs) {
            self.used_path_segments
                .fetch_sub(usage.path_segments, Ordering::Release);
            self.used_use_elements
                .fetch_sub(usage.use_elements, Ordering::Release);
            self.used_elements
                .fetch_sub(usage.elements, Ordering::Release);
            self.used_bytes.fetch_sub(usage.bytes, Ordering::Release);
            return Err(exceeded(SvgLimit::Glyphs));
        }
        Ok(())
    }

    /// Gives back `usage`, which [`SvgBudget::commit`] charged earlier.
    pub fn give_back(&self, usage: &SvgUsage) {
        self.used_bytes.fetch_sub(usage.bytes, Ordering::Release);
        self.used_elements
            .fetch_sub(usage.elements, Ordering::Release);
        self.used_use_elements
            .fetch_sub(usage.use_elements, Ordering::Release);
        self.used_path_segments
            .fetch_sub(usage.path_segments, Ordering::Release);
        self.used_glyphs.fetch_sub(usage.glyphs, Ordering::Release);
    }

    /// Charges an additional vector placement's emitted path segments and glyphs. On failure,
    /// leaves counters unchanged, records the refusal, and returns `false`.
    pub fn take_placement(&self, path_segments: u64, glyphs: u64) -> bool {
        if !take_u64(
            &self.used_path_segments,
            self.limits.path_segments,
            path_segments,
        ) {
            self.refused_path_segments.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        if !take_u64(&self.used_glyphs, self.limits.glyphs, glyphs) {
            self.used_path_segments
                .fetch_sub(path_segments, Ordering::Release);
            self.refused_glyphs.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        true
    }

    /// Charges glyphs for an additional distinct rasterisation of an SVG. On failure, leaves
    /// counters unchanged and returns `false` so the caller can warn with the image's URL.
    pub fn take_raster_glyphs(&self, glyphs: u64) -> bool {
        take_u64(&self.used_glyphs, self.limits.glyphs, glyphs)
    }

    /// Counts a vector placement's path segments and glyphs as painted.
    pub fn note_painted(&self, path_segments: u64, glyphs: u64) {
        add_saturating(&self.painted_path_segments, path_segments);
        add_saturating(&self.painted_glyphs, glyphs);
    }

    /// The path segments and glyphs of all vector placements painted so far.
    pub fn painted(&self) -> (u64, u64) {
        (
            self.painted_path_segments.load(Ordering::Acquire),
            self.painted_glyphs.load(Ordering::Acquire),
        )
    }

    /// Warnings for any vector placements refused at paint time.
    pub fn warnings(&self) -> Vec<SvgWarning> {
        let mut out = Vec::new();
        if self.refused_path_segments.load(Ordering::Relaxed) > 0 {
            out.push(SvgWarning::PathSegmentsUsedUp {
                max_segments: self.limits.path_segments,
            });
        }
        if self.refused_glyphs.load(Ordering::Relaxed) > 0 {
            out.push(SvgWarning::GlyphsUsedUp {
                max_glyphs: self.limits.glyphs,
            });
        }
        out
    }
}

/// The preparation charges of an SVG drawn to pixels. They are taken when it is prepared,
/// so the SVGs prepared after it see them, and given back if it is left blank for want of
/// pixels before it is ever drawn, so that a refused SVG takes nothing from the SVGs after
/// it. One given back is charged again if it is drawn after all.
#[derive(Debug)]
pub(crate) struct FallbackCharge {
    usage: SvgUsage,
    budget: Arc<SvgBudget>,
    state: Mutex<Charge>,
    /// The URLs it was refused at for that, each once; `None` for an `<svg>` element.
    refused_at: Mutex<Vec<Option<Arc<str>>>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Charge {
    /// Not charged: not prepared yet, or given back.
    Uncharged,
    /// Charged, and not drawn yet.
    Charged,
    /// Charged, and drawn.
    Drawn,
    /// Not charged (given back, or not taken for want of pixels), and its charges did not
    /// fit when it was to be drawn after all: why, to warn of.
    Refused(String),
}

impl FallbackCharge {
    pub fn new(usage: SvgUsage, budget: Arc<SvgBudget>) -> Self {
        Self {
            usage,
            budget,
            state: Mutex::new(Charge::Uncharged),
            refused_at: Mutex::new(Vec::new()),
        }
    }

    fn state(&self) -> MutexGuard<'_, Charge> {
        // The state is only ever replaced whole, so a holder that panicked left it valid.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Charges what preparing the SVG used, as it is prepared. `Err` naming the limit, with
    /// nothing charged, if it does not fit.
    pub fn prepare(&self) -> Result<(), SvgError> {
        let mut state = self.state();
        match &*state {
            Charge::Uncharged => {
                self.budget.commit(&self.usage)?;
                *state = Charge::Charged;
                Ok(())
            }
            Charge::Charged | Charge::Drawn | Charge::Refused(_) => Ok(()),
        }
    }

    /// Gives the charges back, when the SVG is left blank for want of pixels and has not
    /// been drawn at any size.
    pub fn give_back(&self) {
        let mut state = self.state();
        if *state == Charge::Charged {
            self.budget.give_back(&self.usage);
            *state = Charge::Uncharged;
        }
    }

    /// Notes that the SVG is to be drawn, charging it now if it is not charged: its charges
    /// were given back, or not taken for want of pixels.
    /// `Err` with the reason, the same each time, if they no longer fit.
    pub fn draw(&self) -> Result<(), String> {
        let mut state = self.state();
        match &*state {
            Charge::Drawn => Ok(()),
            Charge::Charged => {
                *state = Charge::Drawn;
                Ok(())
            }
            Charge::Refused(reason) => Err(reason.clone()),
            Charge::Uncharged => match self.budget.commit(&self.usage) {
                Ok(()) => {
                    *state = Charge::Drawn;
                    Ok(())
                }
                Err(error) => {
                    let reason = error.to_string();
                    *state = Charge::Refused(reason.clone());
                    Err(reason)
                }
            },
        }
    }

    /// Whether the SVG was drawn.
    pub fn drawn(&self) -> bool {
        *self.state() == Charge::Drawn
    }

    /// Why the SVG was not drawn, if its charges did not fit when it was to be.
    pub fn refused(&self) -> Option<String> {
        match &*self.state() {
            Charge::Refused(reason) => Some(reason.clone()),
            Charge::Uncharged | Charge::Charged | Charge::Drawn => None,
        }
    }

    /// Notes that a placement of the SVG at `url` was refused because its charges did not
    /// fit, to warn of once for each URL.
    pub fn refuse_at(&self, url: Option<Arc<str>>) {
        // Only ever pushed to, so a holder that panicked left it valid.
        let mut refused = self
            .refused_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !refused.contains(&url) {
            refused.push(url);
        }
    }

    /// The URLs placements of the SVG were refused at, in the order they were.
    pub fn refused_urls(&self) -> Vec<Option<Arc<str>>> {
        self.refused_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

/// What a counter at `used` becomes after reserving `amount` more within `max`, or `None` if
/// that would pass `max`. The sum is formed only once it is known to fit, and checked even
/// then, so no value of the counter or the amount can overflow it.
fn reserve_u64(used: u64, amount: u64, max: u64) -> Option<u64> {
    if amount <= max.saturating_sub(used) {
        used.checked_add(amount)
    } else {
        None
    }
}

/// [`reserve_u64`] for a counter of `usize`.
fn reserve_usize(used: usize, amount: usize, max: usize) -> Option<usize> {
    if amount <= max.saturating_sub(used) {
        used.checked_add(amount)
    } else {
        None
    }
}

/// Adds `amount` to `counter`, stopping at the largest count.
fn add_saturating(counter: &AtomicU64, amount: u64) {
    if amount == 0 {
        return;
    }
    // The closure always gives a value, so the update cannot fail.
    let _ = counter.fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
        Some(used.saturating_add(amount))
    });
}

fn take_usize(counter: &AtomicUsize, max: usize, amount: usize) -> bool {
    if amount == 0 {
        return true;
    }
    counter
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
            reserve_usize(used, amount, max)
        })
        .is_ok()
}

fn take_u64(counter: &AtomicU64, max: u64, amount: u64) -> bool {
    if amount == 0 {
        return true;
    }
    counter
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
            reserve_u64(used, amount, max)
        })
        .is_ok()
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
    /// Glyphs in SVG `<text>` (`max_svg_glyphs`).
    Glyphs,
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
    /// The URLs refused for want of pixels, each once in refusal order (`None` for `<svg>`).
    refused_at: Mutex<Vec<Option<Arc<str>>>>,
}

impl PixelBudget {
    pub fn new(max: u64) -> Self {
        Self {
            max,
            used: AtomicU64::new(0),
            refused: AtomicU64::new(0),
            refused_at: Mutex::new(Vec::new()),
        }
    }

    /// Configured maximum cumulative pixel budget for SVGs in this document.
    pub(crate) fn max(&self) -> u64 {
        self.max
    }

    /// How many pixels have been drawn.
    pub fn used(&self) -> u64 {
        self.used.load(Ordering::Acquire)
    }

    /// Whether no pixels are left, so that any drawing, of one pixel at least, is refused.
    pub(crate) fn used_up(&self) -> bool {
        self.used() >= self.max
    }

    /// How many drawings were left blank so far.
    pub(crate) fn refused(&self) -> u64 {
        self.refused.load(Ordering::Relaxed)
    }

    /// Records that a drawing at `url` (`None` for an inline `<svg>`) was refused for want of
    /// pixels, once per URL in refusal order.
    pub(crate) fn note_refused_at(&self, url: Option<Arc<str>>) {
        // Only ever pushed to, so a holder that panicked left it valid.
        let mut refused = self
            .refused_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !refused.contains(&url) {
            refused.push(url);
        }
    }

    /// The URLs refused for want of pixels, each once in refusal order.
    pub(crate) fn refused_urls(&self) -> Vec<Option<Arc<str>>> {
        self.refused_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// What to warn of when a drawing was left blank.
    pub(crate) fn warning(&self) -> SvgWarning {
        SvgWarning::PixelsUsedUp {
            max_pixels: self.max,
        }
    }

    /// Atomically takes `pixels` from what is left, or counts a drawing left blank.
    pub(crate) fn take(&self, pixels: u64) -> bool {
        let taken = self
            .used
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                reserve_u64(used, pixels, self.max)
            })
            .is_ok();
        if !taken {
            self.refused.fetch_add(1, Ordering::Relaxed);
        }
        taken
    }

    /// Atomically takes `pixels` for `url` (`None` for an inline `<svg>`), recording `url` if
    /// the pixel budget cannot admit `pixels`.
    pub(crate) fn take_for(&self, pixels: u64, url: Option<Arc<str>>) -> bool {
        if self.take(pixels) {
            true
        } else {
            self.note_refused_at(url);
            false
        }
    }

    /// Returns previously reserved `pixels` when a rasterisation is rolled back before commit.
    pub(crate) fn release(&self, pixels: u64) {
        if pixels > 0 {
            self.used.fetch_sub(pixels, Ordering::AcqRel);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::thread;

    use super::*;

    #[test]
    fn pixel_budget_take_is_atomic_under_contention() {
        let budget = Arc::new(PixelBudget::new(1_000));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let b = budget.clone();
            handles.push(thread::spawn(move || {
                let mut won = 0u64;
                for _ in 0..200 {
                    if b.take(10) {
                        won += 1;
                    }
                }
                won
            }));
        }
        let total_won: u64 = handles.into_iter().map(|h| h.join().unwrap()).sum();
        assert_eq!(total_won, 100);
        assert_eq!(budget.used(), 1_000);
        assert_eq!(budget.refused(), 8 * 200 - 100);
    }

    #[test]
    fn svg_budget_commit_rolls_back_all_counters_on_failure() {
        let budget = SvgBudget::new(SvgLimits {
            bytes: 100,
            depth: 10,
            elements: 20,
            use_elements: 10,
            path_segments: 50,
            glyphs: 5,
        });
        // Exceeds glyphs (6 > 5) while fitting in all earlier counters.
        let err = budget
            .commit(&SvgUsage {
                bytes: 80,
                depth: 3,
                elements: 15,
                use_elements: 8,
                path_segments: 40,
                glyphs: 6,
            })
            .unwrap_err();
        assert!(matches!(
            err,
            SvgError::LimitExceeded {
                limit: SvgLimit::Glyphs,
                max: 5
            }
        ));
        // Every counter remains untouched.
        assert_eq!(budget.remaining(), budget.configured());
    }

    #[test]
    fn svg_budget_refuses_past_the_largest_count_without_overflow() {
        // PixelBudget overflow boundary
        let pixels = PixelBudget::new(u64::MAX);
        assert!(pixels.take(u64::MAX), "pixel-budget: exact MAX succeeds");
        assert!(!pixels.take(1), "pixel-budget: +1 refuses without overflow");
        assert!(
            !pixels.take(u64::MAX),
            "pixel-budget: +MAX refuses without overflow"
        );
        assert_eq!(pixels.used(), u64::MAX, "pixel-budget: used stays at MAX");
        assert_eq!(pixels.refused(), 2, "pixel-budget: refused count");

        // Individual atomic counters overflow boundaries
        let wide = AtomicU64::new(0);
        assert!(take_u64(&wide, u64::MAX, u64::MAX), "take_u64: exact MAX");
        assert!(!take_u64(&wide, u64::MAX, 1), "take_u64: +1 refuses");
        assert!(
            !take_u64(&wide, u64::MAX, u64::MAX),
            "take_u64: +MAX refuses"
        );
        assert_eq!(
            wide.load(Ordering::Acquire),
            u64::MAX,
            "take_u64: state unchanged after refusal"
        );

        let narrow = AtomicUsize::new(0);
        assert!(
            take_usize(&narrow, usize::MAX, usize::MAX),
            "take_usize: exact MAX"
        );
        assert!(
            !take_usize(&narrow, usize::MAX, 1),
            "take_usize: +1 refuses"
        );
        assert!(
            !take_usize(&narrow, usize::MAX, usize::MAX),
            "take_usize: +MAX refuses"
        );
        assert_eq!(
            narrow.load(Ordering::Acquire),
            usize::MAX,
            "take_usize: state unchanged after refusal"
        );

        // Full SvgBudget commit and placement overflow boundaries
        let budget = SvgBudget::new(SvgLimits {
            bytes: usize::MAX,
            depth: 10,
            elements: usize::MAX,
            use_elements: u64::MAX,
            path_segments: u64::MAX,
            glyphs: u64::MAX,
        });
        let all = SvgUsage {
            bytes: usize::MAX,
            depth: 1,
            elements: usize::MAX,
            use_elements: u64::MAX,
            path_segments: u64::MAX,
            glyphs: u64::MAX,
        };
        assert!(budget.commit(&all).is_ok(), "svg-budget: exact MAX commit");
        assert!(
            budget
                .commit(&SvgUsage {
                    bytes: 1,
                    ..SvgUsage::default()
                })
                .is_err(),
            "svg-budget: +1 byte refuses"
        );
        assert!(
            !budget.take_placement(1, 0),
            "svg-budget: +1 segment refuses"
        );
        assert!(!budget.take_placement(0, 1), "svg-budget: +1 glyph refuses");
        assert_eq!(budget.remaining().path_segments, 0);
        assert_eq!(budget.remaining().glyphs, 0);
        assert_eq!(budget.remaining().bytes, 0);
    }

    #[test]
    fn svg_budget_placement_rolls_back_segments_when_glyphs_fail() {
        let budget = SvgBudget::new(SvgLimits {
            path_segments: 20,
            glyphs: 4,
            ..SvgLimits::DEFAULT
        });
        assert!(!budget.take_placement(15, 5));
        assert_eq!(budget.remaining().path_segments, 20);
        assert_eq!(budget.remaining().glyphs, 4);
        assert!(budget.take_placement(15, 4));
        assert_eq!(budget.remaining().path_segments, 5);
        assert_eq!(budget.remaining().glyphs, 0);
    }

    #[test]
    fn a_fallback_charge_is_taken_when_prepared_and_given_back_until_drawn() {
        let budget = Arc::new(SvgBudget::new(SvgLimits {
            elements: 10,
            ..SvgLimits::DEFAULT
        }));
        let usage = SvgUsage {
            elements: 7,
            ..SvgUsage::default()
        };
        let charge = FallbackCharge::new(usage, budget.clone());
        charge.prepare().unwrap();
        assert_eq!(budget.remaining().elements, 3);
        // Left blank for want of pixels: given back.
        charge.give_back();
        assert_eq!(budget.remaining().elements, 10);
        // Drawn after all: charged again, once.
        assert!(charge.draw().is_ok());
        assert!(charge.draw().is_ok());
        assert!(charge.drawn());
        assert_eq!(budget.remaining().elements, 3);
        // Once drawn, a drawing left blank at another size gives nothing back.
        charge.give_back();
        assert_eq!(budget.remaining().elements, 3);

        // Given back, and no longer fitting when it is to be drawn: refused, the same each time.
        let other = FallbackCharge::new(usage, budget.clone());
        assert!(other.prepare().is_err());
        assert_eq!(budget.remaining().elements, 3);
        let given_back = FallbackCharge::new(
            SvgUsage {
                elements: 3,
                ..SvgUsage::default()
            },
            budget.clone(),
        );
        given_back.prepare().unwrap();
        given_back.give_back();
        assert!(
            budget
                .commit(&SvgUsage {
                    elements: 1,
                    ..SvgUsage::default()
                })
                .is_ok()
        );
        let reason = given_back.draw().unwrap_err();
        assert!(reason.contains("max_svg_elements"), "{reason}");
        assert_eq!(given_back.draw().unwrap_err(), reason);
        assert_eq!(given_back.refused(), Some(reason));
        assert!(!given_back.drawn());
        assert_eq!(budget.remaining().elements, 2);
    }
}
