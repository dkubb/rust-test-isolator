//! Byte-span and diff-hunk intersection arithmetic (ARCHITECTURE
//! Section 7.3).
//!
//! Spans and hunks are half-open byte ranges over one source text. A
//! non-empty hunk selects a span when the ranges share a byte, so a
//! hunk touching only an attribute, only a signature, or only a where
//! clause still selects the owning function, while a hunk starting
//! exactly at a span's end does not. A zero-width hunk is a pure
//! deletion point; it selects any span it touches, including at
//! either boundary, which over-selects rather than under-selects and
//! therefore fails safe. The line table converts one-based diff hunk
//! line coordinates into byte ranges with checked arithmetic.

#![expect(
    clippy::implicit_return,
    reason = "the arithmetic uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible arithmetic is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the pipeline from range predicate to line conversion"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]

use crate::source::index::Function;
use core::error;
use core::fmt;
use core::ops::Range;

/// Whether a hunk selects a span.
///
/// Non-empty ranges overlap exactly when each starts before the other
/// ends. A zero-width hunk at position `p` touches a span when
/// `span.start <= p <= span.end`: boundary touches select, because a
/// deletion point at a function's edge may have removed bytes that
/// belonged to it.
#[inline]
#[must_use]
pub const fn selects(span: &Range<usize>, hunk: &Range<usize>) -> bool {
    if hunk.start == hunk.end {
        let point = hunk.start;
        span.start <= point && point <= span.end
    } else {
        span.start < hunk.end && hunk.start < span.end
    }
}

/// Whether a hunk selects a method body or its enclosing impl header.
///
/// Both ranges retain `selects`' inclusive deletion-point boundary policy.
/// The header is a selection range and never widens the executable span.
#[inline]
#[must_use]
pub(crate) fn selects_function(function: &Function, hunk: &Range<usize>) -> bool {
    selects(&function.span, hunk)
        || function
            .impl_header
            .as_ref()
            .is_some_and(|header| selects(header, hunk))
}

/// One failure while converting line coordinates.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the conversion failure set is closed by this module's contract: adding one must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// A line coordinate lies outside the indexed text.
    OutOfBounds {
        /// The rejected one-based line number.
        line: usize,
    },
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutOfBounds { line } => {
                write!(f, "line {line} lies outside the indexed text")
            }
        }
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the provided defaults for the remaining methods are correct for this error"
)]
impl error::Error for Error {}

/// The line-start table of one source text, for converting one-based
/// diff hunk line coordinates into byte ranges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lines {
    /// The byte offset where each line starts, in order.
    starts: Vec<usize>,
    /// The total text length in bytes.
    length: usize,
}

impl Lines {
    /// Indexes one source text. A line is a maximal run terminated by
    /// a newline or the end of the text; a trailing newline does not
    /// open a phantom final line.
    #[inline]
    #[must_use]
    pub fn new(text: &str) -> Self {
        let mut starts = vec![0];
        for (position, byte) in text.bytes().enumerate() {
            if byte == b'\n'
                && let Some(next) = position.checked_add(1)
                && next < text.len()
            {
                starts.push(next);
            }
        }
        Self {
            starts,
            length: text.len(),
        }
    }

    /// The number of lines in the indexed text.
    #[inline]
    #[must_use]
    pub const fn count(&self) -> usize {
        if self.length == 0 {
            0
        } else {
            self.starts.len()
        }
    }

    /// The byte range a one-based line coordinate pair covers: `count`
    /// full lines starting at `start_line`. A zero `count` names a
    /// pure deletion point at the line's first byte and may address
    /// one line past the end, the end-of-text insertion point.
    ///
    /// # Errors
    ///
    /// Returns an error when the coordinates lie outside the text.
    #[inline]
    pub fn byte_range(&self, start_line: usize, count: usize) -> Result<Range<usize>, Error> {
        let lines = self.count();
        let out_of_bounds = Error::OutOfBounds { line: start_line };
        let first = start_line.checked_sub(1).ok_or(out_of_bounds)?;
        if count == 0 {
            let point = if first == lines {
                self.length
            } else {
                *self.starts.get(first).ok_or(out_of_bounds)?
            };
            return Ok(point..point);
        }
        let start = *self
            .starts
            .get(first)
            .filter(|_| first < lines)
            .ok_or(out_of_bounds)?;
        let last = first.checked_add(count).ok_or(out_of_bounds)?;
        if last > lines {
            return Err(Error::OutOfBounds { line: last });
        }
        // `last <= lines` holds here, and for a non-empty text
        // `lines` equals the start-table length, so a missing entry
        // is exactly the `last == lines` end-of-text case.
        let end = self.starts.get(last).copied().unwrap_or(self.length);
        Ok(start..end)
    }
}

#[cfg(test)]
/// Intersection tests: the boundary matrix of half-open selection
/// and line conversion, grouped by contract function.
mod tests {
    use crate::source::config::Activity;
    use crate::source::index::{ExplicitInputs, Exposure, Function, Identity, Owner};
    use core::ops::Range;

    /// A source report with independently controlled selection ranges.
    pub(super) fn function(span: Range<usize>, impl_header: Option<Range<usize>>) -> Function {
        Function {
            identity: Identity {
                module_path: Vec::new(),
                owner: if impl_header.is_some() {
                    Owner::Inherent {
                        type_name: "Target".to_owned(),
                    }
                } else {
                    Owner::Free
                },
                name: "run".to_owned(),
            },
            span,
            impl_header,
            line: 1,
            activity: Activity::Active,
            evidence: None,
            exposure: Exposure::Exported,
            explicit_inputs: ExplicitInputs::None,
        }
    }

    mod selects_function {
        use super::function;
        use crate::source::intersect::selects_function;

        #[test]
        fn body_and_header_keep_separate_selection_ranges() {
            let method = function(20..30, Some(0..10));
            for (hunk, expected) in [
                (0..1, true),
                (9..10, true),
                (10..11, false),
                (15..16, false),
                (20..21, true),
                (30..31, false),
            ] {
                assert_eq!(selects_function(&method, &hunk), expected);
            }
        }

        #[test]
        fn deletion_points_select_each_range_boundary() {
            let method = function(20..30, Some(0..10));
            for point in [0, 10, 20, 30] {
                assert!(selects_function(&method, &(point..point)));
            }
            assert!(!selects_function(&method, &(15..15)));
            assert!(!selects_function(&method, &(31..31)));
        }

        #[test]
        fn a_function_without_a_header_uses_only_its_body() {
            let free = function(20..30, None);
            assert!(!selects_function(&free, &(0..1)));
            assert!(selects_function(&free, &(20..21)));
        }
    }

    mod selects {
        use super::super::selects;

        #[test]
        fn overlapping_ranges_select() {
            assert!(selects(&(10..20), &(15..25)));
        }

        #[test]
        fn disjoint_ranges_do_not_select() {
            assert!(!selects(&(10..20), &(30..40)));
        }

        #[test]
        fn a_hunk_inside_the_span_selects() {
            assert!(selects(&(10..20), &(12..13)));
        }

        #[test]
        fn adjacent_half_open_ranges_do_not_select() {
            assert!(!selects(&(10..20), &(20..30)));
            assert!(!selects(&(20..30), &(10..20)));
        }

        #[test]
        fn a_one_byte_overlap_at_the_last_byte_selects() {
            assert!(selects(&(10..20), &(19..25)));
        }

        #[test]
        fn a_deletion_point_inside_the_span_selects() {
            assert!(selects(&(10..20), &(15..15)));
        }

        #[test]
        fn a_deletion_point_at_either_boundary_selects() {
            assert!(selects(&(10..20), &(10..10)));
            assert!(selects(&(10..20), &(20..20)));
        }

        #[test]
        fn a_deletion_point_outside_the_span_does_not_select() {
            assert!(!selects(&(10..20), &(9..9)));
            assert!(!selects(&(10..20), &(21..21)));
        }
    }

    mod new {
        use super::super::Lines;

        #[test]
        fn counts_lines_with_and_without_a_trailing_newline() {
            assert_eq!(Lines::new("a\nb\n").count(), 2);
            assert_eq!(Lines::new("a\nb").count(), 2);
            assert_eq!(Lines::new("").count(), 0);
        }
    }

    mod lines {
        mod byte_range {
            use super::super::super::{Error, Lines};

            #[test]
            fn covers_the_first_line_including_its_newline() {
                let lines = Lines::new("ab\ncd\n");
                assert_eq!(lines.byte_range(1, 1), Ok(0..3));
            }

            #[test]
            fn covers_a_multi_line_run() {
                let lines = Lines::new("ab\ncd\nef\n");
                assert_eq!(lines.byte_range(2, 2), Ok(3..9));
            }

            #[test]
            fn covers_the_last_line_without_a_trailing_newline() {
                let lines = Lines::new("ab\ncd");
                assert_eq!(lines.byte_range(2, 1), Ok(3..5));
            }

            #[test]
            fn a_zero_count_names_the_line_start_as_a_point() {
                let lines = Lines::new("ab\ncd\n");
                assert_eq!(lines.byte_range(2, 0), Ok(3..3));
            }

            #[test]
            fn a_zero_count_may_name_the_end_of_text_insertion_point() {
                let lines = Lines::new("ab\ncd\n");
                assert_eq!(lines.byte_range(3, 0), Ok(6..6));
            }

            #[test]
            fn refuses_line_zero() {
                let lines = Lines::new("ab\n");
                assert_eq!(lines.byte_range(0, 1), Err(Error::OutOfBounds { line: 0 }));
            }

            #[test]
            fn refuses_a_start_past_the_end() {
                let lines = Lines::new("ab\n");
                assert_eq!(lines.byte_range(2, 1), Err(Error::OutOfBounds { line: 2 }));
            }

            #[test]
            fn refuses_a_nonzero_range_in_empty_text() {
                let lines = Lines::new("");
                assert_eq!(lines.byte_range(1, 2), Err(Error::OutOfBounds { line: 1 }));
            }

            #[test]
            fn refuses_a_run_past_the_end() {
                let lines = Lines::new("ab\ncd\n");
                assert_eq!(lines.byte_range(2, 2), Err(Error::OutOfBounds { line: 3 }));
            }

            #[test]
            fn refuses_a_zero_count_start_past_the_insertion_point() {
                let lines = Lines::new("ab\ncd\n");
                assert_eq!(lines.byte_range(4, 0), Err(Error::OutOfBounds { line: 4 }));
            }

            #[test]
            fn refuses_a_count_that_overflows_the_line_space() {
                let lines = Lines::new("ab\ncd\n");
                assert_eq!(
                    lines.byte_range(2, usize::MAX),
                    Err(Error::OutOfBounds { line: 2 })
                );
            }
        }
    }

    mod display {
        use super::super::Error;

        #[test]
        fn renders_an_out_of_bounds_refusal() {
            let error = Error::OutOfBounds { line: 7 };
            assert_eq!(error.to_string(), "line 7 lies outside the indexed text");
        }
    }
}

#[cfg(test)]
/// Property tests for span-selection and line-conversion arithmetic,
/// grouped by contract function.
#[expect(
    clippy::expect_used,
    reason = "property tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::arithmetic_side_effects,
    reason = "generated operands are byte-bounded, so fixture arithmetic cannot overflow"
)]
mod proptests {
    mod selects_function {
        use crate::source::intersect::selects_function;
        use crate::source::intersect::tests::function;
        use proptest::prelude::{any, prop_assert, proptest};

        proptest! {
            #[test]
            fn translated_ranges_preserve_body_header_and_gap_selection(offset in any::<u8>()) {
                let start = usize::from(offset);
                let method = function(start + 20..start + 30, Some(start..start + 10));
                let free = function(start + 20..start + 30, None);
                for point in [start, start + 10, start + 20, start + 30] {
                    prop_assert!(selects_function(&method, &(point..point)));
                }
                prop_assert!(selects_function(&method, &(start..start + 1)));
                prop_assert!(!selects_function(&free, &(start..start + 1)));
                prop_assert!(selects_function(&free, &(start + 20..start + 21)));
                prop_assert!(!selects_function(&method, &(start + 10..start + 11)));
                prop_assert!(!selects_function(&method, &(start + 15..start + 15)));
                prop_assert!(!selects_function(&method, &(start + 15..start + 16)));
                prop_assert!(!selects_function(&method, &(start + 31..start + 31)));
            }
        }
    }

    mod selects {
        use super::super::selects;
        use core::ops::Range;
        use proptest::prelude::{Strategy, any, prop_assert, prop_assert_eq, proptest};

        /// A non-empty byte range with byte-bounded coordinates.
        fn nonempty() -> impl Strategy<Value = Range<usize>> {
            (any::<u8>(), any::<u8>()).prop_map(|(start, length)| {
                let begin = usize::from(start);
                begin..begin + usize::from(length) + 1
            })
        }

        proptest! {
            #[test]
            fn selection_is_symmetric_for_nonempty_ranges(left in nonempty(), right in nonempty()) {
                prop_assert_eq!(selects(&left, &right), selects(&right, &left));
            }

            #[test]
            fn adjacent_ranges_never_select(span in nonempty(), length in any::<u8>()) {
                let hunk = span.end..span.end + usize::from(length) + 1;
                prop_assert!(!selects(&span, &hunk));
                prop_assert!(!selects(&hunk, &span));
            }

            #[test]
            fn selection_produces_a_shared_byte_witness(left in nonempty(), right in nonempty()) {
                if selects(&left, &right) {
                    let witness = left.start.max(right.start);
                    prop_assert!(left.contains(&witness));
                    prop_assert!(right.contains(&witness));
                }
            }

            #[test]
            fn widening_a_nonempty_hunk_preserves_selection(
                span in nonempty(),
                hunk in nonempty(),
                earlier_start in any::<u8>(),
                widen_end in any::<u8>(),
            ) {
                if selects(&span, &hunk) {
                    let widened = hunk.start.min(usize::from(earlier_start))
                        ..hunk.end + usize::from(widen_end);
                    prop_assert!(selects(&span, &widened));
                }
            }
        }
    }

    mod lines {
        mod byte_range {
            use super::super::super::{Error, Lines};
            use core::ops::Range;
            use proptest::collection::vec;
            use proptest::prelude::{any, prop_assert_eq, proptest};

            proptest! {
            #[test]
            fn line_ranges_tile_the_text(
                pieces in vec("[a-z]{0,3}", 0..6),
                trailing in any::<bool>(),
            ) {
                let mut text = pieces.join("\n");
                if trailing {
                    text.push('\n');
                }
                let table = Lines::new(&text);
                let mut cursor = 0;
                for line in 1..=table.count() {
                    let range = table.byte_range(line, 1).expect("an indexed line must convert");
                    prop_assert_eq!(range.start, cursor);
                    cursor = range.end;
                }
                prop_assert_eq!(cursor, text.len());
            }

            #[test]
            fn each_line_range_slices_its_inclusive_line(
                pieces in vec("[a-z]{0,3}", 0..6),
                trailing in any::<bool>(),
            ) {
                let mut text = pieces.join("\n");
                if trailing {
                    text.push('\n');
                }
                let table = Lines::new(&text);
                let segments: Vec<&str> = text.split_inclusive('\n').collect();
                prop_assert_eq!(table.count(), segments.len());
                for (position, segment) in segments.iter().enumerate() {
                    let range = table
                        .byte_range(position + 1, 1)
                        .expect("an indexed line must convert");
                    prop_assert_eq!(text.get(range), Some(*segment));
                }
            }

            #[test]
            fn matches_the_coordinate_grid_against_the_line_model(
                pieces in vec("[a-z]{0,3}", 0..6),
                trailing in any::<bool>(),
            ) {
                let mut text = pieces.join("\n");
                if trailing {
                    text.push('\n');
                }
                let table = Lines::new(&text);
                let mut starts = Vec::new();
                let mut cursor = 0;
                for segment in text.split_inclusive('\n') {
                    starts.push(cursor);
                    cursor += segment.len();
                }
                let lines = starts.len();
                let start_lines: Range<usize> = 0..8;
                for start_line in start_lines {
                    for count in (0..8).chain([usize::MAX]) {
                        let expected = match start_line.checked_sub(1) {
                            None => Err(Error::OutOfBounds { line: start_line }),
                            Some(first) if count == 0 && first == lines => {
                                Ok(text.len()..text.len())
                            }
                            Some(first) if count == 0 => starts
                                .get(first)
                                .copied()
                                .map(|point| point..point)
                                .ok_or(Error::OutOfBounds { line: start_line }),
                            Some(first) => starts.get(first).copied().map_or(
                                Err(Error::OutOfBounds { line: start_line }),
                                |start| match first.checked_add(count) {
                                    None => Err(Error::OutOfBounds { line: start_line }),
                                    Some(last) if last > lines => {
                                        Err(Error::OutOfBounds { line: last })
                                    }
                                    Some(last) => {
                                        let end = starts.get(last).copied().unwrap_or(text.len());
                                        Ok(start..end)
                                    }
                                },
                            ),
                        };

                        prop_assert_eq!(table.byte_range(start_line, count), expected);
                    }
                }
            }
            }
        }
    }
}
