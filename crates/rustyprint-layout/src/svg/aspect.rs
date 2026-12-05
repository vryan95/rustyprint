//! The `preserveAspectRatio` attribute: how an SVG with a `viewBox` keeps its shape in a box
//! of another shape.

/// A `preserveAspectRatio` value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PreserveAspectRatio {
    /// `none`: the `viewBox` is stretched to fill the box.
    Stretch,
    /// The `viewBox` keeps its shape, placed at `x` and `y` in the box.
    Align {
        x: Alignment,
        y: Alignment,
        scale: MeetOrSlice,
    },
}

/// Where the `viewBox` sits along one axis of the box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Alignment {
    /// `Min`: at the start.
    Min,
    /// `Mid`: in the middle.
    Mid,
    /// `Max`: at the end.
    Max,
}

/// Whether the `viewBox` fits inside the box or covers it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MeetOrSlice {
    /// `meet`: the whole `viewBox` shows, inside the box.
    Meet,
    /// `slice`: the `viewBox` covers the box, and what falls outside is cut off.
    Slice,
}

impl PreserveAspectRatio {
    /// Reads `value`. An empty value is the default, `xMidYMid meet`; `defer` is skipped
    /// wherever it is written, and anything but `slice` after the alignment is `meet`.
    /// `None` if the alignment is not one SVG names.
    pub(crate) fn parse(value: &str) -> Option<Self> {
        let mut words = value
            .split_ascii_whitespace()
            .filter(|word| *word != "defer");
        let align = words.next().unwrap_or("xMidYMid");
        let scale = if words.next() == Some("slice") {
            MeetOrSlice::Slice
        } else {
            MeetOrSlice::Meet
        };
        if align == "none" {
            return Some(Self::Stretch);
        }
        let (x, y) = align.strip_prefix('x')?.split_once('Y')?;
        Some(Self::Align {
            x: Alignment::parse(x)?,
            y: Alignment::parse(y)?,
            scale,
        })
    }
}

impl Alignment {
    fn parse(word: &str) -> Option<Self> {
        match word {
            "Min" => Some(Self::Min),
            "Mid" => Some(Self::Mid),
            "Max" => Some(Self::Max),
            _ => None,
        }
    }

    /// Where along the room left over the `viewBox` sits: 0 at the start, 0.5 in the middle
    /// and 1 at the end.
    pub(crate) fn fraction(self) -> f32 {
        match self {
            Self::Min => 0.0,
            Self::Mid => 0.5,
            Self::Max => 1.0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn align(x: Alignment, y: Alignment, scale: MeetOrSlice) -> Option<PreserveAspectRatio> {
        Some(PreserveAspectRatio::Align { x, y, scale })
    }

    #[test]
    fn every_alignment() {
        use Alignment::{Max, Mid, Min};
        for (x, xs) in [(Min, "Min"), (Mid, "Mid"), (Max, "Max")] {
            for (y, ys) in [(Min, "Min"), (Mid, "Mid"), (Max, "Max")] {
                let value = format!("x{xs}Y{ys}");
                assert_eq!(
                    PreserveAspectRatio::parse(&value),
                    align(x, y, MeetOrSlice::Meet),
                    "{value}"
                );
                assert_eq!(
                    PreserveAspectRatio::parse(&format!("{value} meet")),
                    align(x, y, MeetOrSlice::Meet),
                    "{value} meet"
                );
                assert_eq!(
                    PreserveAspectRatio::parse(&format!("{value} slice")),
                    align(x, y, MeetOrSlice::Slice),
                    "{value} slice"
                );
            }
        }
    }

    #[test]
    fn default_and_defer() {
        use Alignment::{Max, Mid, Min};
        assert_eq!(
            PreserveAspectRatio::parse(""),
            align(Mid, Mid, MeetOrSlice::Meet)
        );
        assert_eq!(
            PreserveAspectRatio::parse(" \t\n"),
            align(Mid, Mid, MeetOrSlice::Meet)
        );
        assert_eq!(
            PreserveAspectRatio::parse("defer"),
            align(Mid, Mid, MeetOrSlice::Meet)
        );
        assert_eq!(
            PreserveAspectRatio::parse("defer xMinYMax slice"),
            align(Min, Max, MeetOrSlice::Slice)
        );
        assert_eq!(
            PreserveAspectRatio::parse("xMaxYMin defer slice"),
            align(Max, Min, MeetOrSlice::Slice)
        );
        assert_eq!(
            PreserveAspectRatio::parse("  xMaxYMid   slice  "),
            align(Max, Mid, MeetOrSlice::Slice)
        );
        // Any token after the alignment other than lowercase `slice` defaults to `meet`.
        for (label, value, expected) in [
            ("unknown-tail", "xMinYMin bogus", MeetOrSlice::Meet),
            ("capitalized-slice", "xMinYMin Slice", MeetOrSlice::Meet),
            ("meet-then-slice", "xMinYMin meet slice", MeetOrSlice::Meet),
            ("slice-then-meet", "xMinYMin slice meet", MeetOrSlice::Slice),
        ] {
            assert_eq!(
                PreserveAspectRatio::parse(value),
                align(Min, Min, expected),
                "{label}: {value}"
            );
        }
    }

    #[test]
    fn none_stretches() {
        assert_eq!(
            PreserveAspectRatio::parse("none"),
            Some(PreserveAspectRatio::Stretch)
        );
        assert_eq!(
            PreserveAspectRatio::parse("none slice"),
            Some(PreserveAspectRatio::Stretch)
        );
        assert_eq!(
            PreserveAspectRatio::parse("defer none"),
            Some(PreserveAspectRatio::Stretch)
        );
    }

    #[test]
    fn invalid_alignments() {
        for value in [
            "bogus",
            "xMidymid",
            "XMidYMid",
            "xmidYmid",
            "xMid",
            "xMidY",
            "YMidxMid",
            "xMidYMidY",
            "xMinYMaxYMin",
            "xMinYMin,slice",
            "None",
            "slice",
            "meet",
        ] {
            assert_eq!(PreserveAspectRatio::parse(value), None, "{value}");
        }
    }

    #[test]
    fn fractions() {
        assert_eq!(Alignment::Min.fraction(), 0.0);
        assert_eq!(Alignment::Mid.fraction(), 0.5);
        assert_eq!(Alignment::Max.fraction(), 1.0);
    }
}
