//! Limits shared by the SVGs of one document: the path segments and glyphs they are drawn
//! with as shapes, and the pixels they are drawn to where they cannot be.

use std::sync::atomic::{AtomicU64, Ordering};

/// The most path segments and glyphs the SVGs of one document are drawn with as shapes,
/// counting each use of what `<use>` repeats. A segment takes 28 bytes in the display list
/// and about as many in the PDF, so this is some 200 MB at the worst; a document of five
/// thousand charts has well under a tenth of it. Past it an SVG is left blank with a
/// warning, as one past `max_svg_pixels` is.
pub(crate) const MAX_SHAPES: u64 = 4_000_000;

/// What to warn of when an SVG was left blank for having too many shapes.
pub(crate) fn too_many_shapes() -> String {
    format!(
        "an SVG was left blank: the SVGs of the document draw more than {MAX_SHAPES} path \
         segments and glyphs, counting what each `<use>` repeats"
    )
}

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
    pub(crate) fn warning(&self) -> String {
        format!(
            "an SVG was left blank: it has to be drawn to pixels, and the \
             limit of {} pixels for such drawings is used up",
            self.max
        )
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
