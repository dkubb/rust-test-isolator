//! Decision rules for Rust Test Isolator.
#![expect(
    clippy::pub_use,
    reason = "re-export ParseError so public module error enums can expose it as a typed source"
)]

pub mod artifacts;
pub mod checkout;
mod coverage;
pub mod discovery;
pub mod driver;
pub mod equivalent;
mod events;
pub mod execution;
pub mod foundation;
#[cfg(test)]
mod hygiene;
pub mod mutation;
pub mod nominal;
mod parser;

/// Source and named test selection.
pub mod selection;

/// Cargo target ownership for Rust source files.
pub mod workspace;

use core::{error::Error, ops::Range};
pub use parser::ParseError;

/// A single run's append-only JSON Lines journal.
#[derive(Clone)]
pub struct Journal {
    /// Identity validated when the journal is created or opened.
    identity: events::Identity,
}

/// Independent test suite class executed against each target or mutant.
#[verin::closed_set]
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) enum SuiteClass {
    /// Property-based test suite.
    #[verin(wire = "property")]
    Property,
    /// Boundary unit test suite.
    #[verin(wire = "unit")]
    Unit,
}

/// The outcome of a completed unit test run against one mutant.
#[verin::closed_set]
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum UnitOutcome {
    /// The suite killed the mutant.
    #[verin(wire = "killed")]
    Killed,
    /// The mutant survived the suite.
    #[verin(wire = "survived")]
    Survived,
}

/// The outcome of a completed property test run against one mutant.
#[verin::closed_set]
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum PropertyOutcome {
    /// The suite killed the mutant.
    #[verin(wire = "killed")]
    Killed,
    /// The mutant survived the suite.
    #[verin(wire = "survived")]
    Survived,
}

/// Evidence collected against one mutation on one source tree.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckEvidence {
    /// A configured lint rejected an equivalent mutation.
    EquivalentByLint,
    /// There is no conclusive evidence for this mutation.
    Open,
    /// Verus rejected a proof obligation introduced by the mutation.
    Proof,
    /// The mutation violates a type constraint.
    Structure,
    /// Independent, completed boundary-unit and property checks.
    Suites(UnitOutcome, PropertyOutcome),
}

/// Non-empty half-open byte span (`lo < hi`) of a compiler diagnostic.
#[verin::model]
#[verin::check(
    EmptyOrInverted,
    "diagnostic span must satisfy lo < hi",
    exec = Self::check_nonempty,
    spec = Self::spec_nonempty
)]
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "span fields stay in (lo, hi) order for derived Ord and try_new"
)]
pub struct DiagnosticSpan {
    /// First byte offset reported by the diagnostic.
    lo: u64,
    /// Exclusive end byte offset reported by the diagnostic.
    hi: u64,
}

/// Ordered half-open byte range (`start <= end`) of an edit or point deletion.
#[verin::model]
#[verin::check(
    Inverted,
    "edit range must satisfy start <= end",
    exec = Self::check_ordered,
    spec = Self::spec_ordered
)]
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "range fields stay in (start, end) order for derived Ord and try_new"
)]
pub struct EditRange {
    /// First byte offset of the edit or point deletion.
    start: u64,
    /// Exclusive end byte offset (`end == start` for a point deletion).
    end: u64,
}

/// Half-open byte range replaced by a mutation in its source file.
#[verin::model]
#[verin::check(
    EmptyOrInverted,
    "edit span must satisfy start < end",
    exec = Self::check_nonempty,
    spec = Self::spec_nonempty
)]
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "span fields stay in (start, end) order for derived Ord and try_new"
)]
pub struct EditSpan {
    /// First byte replaced by the mutation.
    start: usize,
    /// First byte after the mutation.
    end: usize,
}

/// Half-open byte range of a selected function in its source file.
#[verin::model]
#[verin::check(
    EmptyOrInverted,
    "function span must satisfy start < end",
    exec = Self::check_nonempty,
    spec = Self::spec_nonempty
)]
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "span fields stay in (start, end) order for derived Ord and try_new"
)]
pub struct FunctionSpan {
    /// First byte of the function.
    start: usize,
    /// First byte after the function.
    end: usize,
}

/// Non-empty, non-trivial byte substitution (`end - start == original.len()` and `original != replacement`).
#[verin::model]
#[verin::check(
    Unchanged,
    "substitution leaves source unchanged",
    exec = Self::check_changed,
    spec = Self::spec_changed
)]
#[verin::check(
    WidthMismatch,
    "substitution original byte length disagrees with edit span width",
    exec = Self::check_width,
    spec = Self::spec_width
)]
#[derive(Debug, Eq, PartialEq)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "substitution fields stay in (span, original, replacement) order for try_new"
)]
pub struct SourceSubstitution {
    /// Half-open byte range replaced in the source file.
    span: EditSpan,
    /// Exact original bytes expected across `span`.
    original: Vec<u8>,
    /// Replacement bytes differing from `original`.
    replacement: Vec<u8>,
}

verin::verus! {
    impl DiagnosticSpan {
        /// Specification predicate enforcing `lo < hi`.
        pub open spec fn spec_nonempty(lo: u64, hi: u64) -> bool {
            vstd::prelude::SpecOrd::spec_lt(lo, hi)
        }

        /// Enforce `lo < hi`.
        #[expect(
            clippy::trivially_copy_pass_by_ref,
            reason = "verin::model invariant check passes fields by reference"
        )]
        const fn check_nonempty(lo: &u64, hi: &u64) -> (out: bool)
            ensures
                out == Self::spec_nonempty(*lo, *hi),
        {
            *lo < *hi
        }
    }

    impl EditRange {
        /// Specification predicate enforcing `start <= end`.
        pub open spec fn spec_ordered(start: u64, end: u64) -> bool {
            vstd::prelude::SpecOrd::spec_le(start, end)
        }

        /// Enforce `start <= end`.
        #[expect(
            clippy::trivially_copy_pass_by_ref,
            reason = "verin::model invariant check passes fields by reference"
        )]
        const fn check_ordered(start: &u64, end: &u64) -> (out: bool)
            ensures
                out == Self::spec_ordered(*start, *end),
        {
            *start <= *end
        }
    }

    impl SourceSubstitution {
        /// Specification predicate enforcing `original@ != replacement@`.
        pub open spec fn spec_changed(
            _span: EditSpan,
            original: Vec<u8>,
            replacement: Vec<u8>,
        ) -> bool {
            vstd::prelude::View::view(&original) != vstd::prelude::View::view(&replacement)
        }

        /// Enforce `original != replacement` via Verus-verified [`verin::bytes_eq`].
        fn check_changed(
            _span: &EditSpan,
            original: &[u8],
            replacement: &[u8],
        ) -> (out: bool)
            ensures
                out == (vstd::prelude::View::view(original) != vstd::prelude::View::view(replacement)),
        {
            !verin::bytes_eq(original, replacement)
        }

        /// Specification predicate enforcing `span.end - span.start == original.len()`.
        pub open spec fn spec_width(
            span: EditSpan,
            original: Vec<u8>,
            _replacement: Vec<u8>,
        ) -> bool {
            vstd::prelude::SpecSub::spec_sub(span.bounds().1, span.bounds().0)
                == vstd::prelude::View::view(&original).len()
        }

        /// Enforce `span.end - span.start == original.len()`.
        fn check_width(
            span: &EditSpan,
            original: &[u8],
            _replacement: &[u8],
        ) -> (out: bool)
            ensures
                out == (vstd::prelude::SpecSub::spec_sub(span.bounds().1, span.bounds().0)
                    == vstd::prelude::View::view(original).len()),
        {
            span.end().checked_sub(*span.start()) == Some(original.len())
        }
    }

    impl EditSpan {
        /// Specification predicate enforcing `start < end`.
        pub open spec fn spec_nonempty(start: usize, end: usize) -> bool {
            vstd::prelude::SpecOrd::spec_lt(start, end)
        }

        /// Enforce `start < end`.
        #[expect(
            clippy::trivially_copy_pass_by_ref,
            reason = "verin::model invariant check passes fields by reference"
        )]
        const fn check_nonempty(start: &usize, end: &usize) -> (out: bool)
            ensures
                out == Self::spec_nonempty(*start, *end),
        {
            *start < *end
        }

        /// Byte offsets of the range, in inclusive-start, exclusive-end order.
        pub open spec fn bounds(self) -> (vstd::prelude::int, vstd::prelude::int) {
            (self.spec_start() as vstd::prelude::int, self.spec_end() as vstd::prelude::int)
        }

        /// Construct the range only when it names at least one source byte.
        #[inline]
        #[must_use]
        pub fn new(start: usize, end: usize) -> (result: Option<Self>)
            ensures
                match result {
                    Some(span) => span.bounds() == (start as vstd::prelude::int, end as vstd::prelude::int)
                        && vstd::prelude::SpecOrd::spec_lt(start, end),
                    None => !vstd::prelude::SpecOrd::spec_lt(start, end),
                },
        {
            Self::try_new(start, end).ok()
        }

        /// Return the half-open byte range covered by this edit.
        #[inline]
        #[must_use]
        pub const fn range(self) -> Range<usize> {
            *self.start()..*self.end()
        }
    }

    impl FunctionSpan {
        /// Specification predicate enforcing `start < end`.
        pub open spec fn spec_nonempty(start: usize, end: usize) -> bool {
            vstd::prelude::SpecOrd::spec_lt(start, end)
        }

        /// Enforce `start < end`.
        #[expect(
            clippy::trivially_copy_pass_by_ref,
            reason = "verin::model invariant check passes fields by reference"
        )]
        const fn check_nonempty(start: &usize, end: &usize) -> (out: bool)
            ensures
                out == Self::spec_nonempty(*start, *end),
        {
            *start < *end
        }

        /// Byte offsets of the range, in inclusive-start, exclusive-end order.
        pub open spec fn bounds(self) -> (vstd::prelude::int, vstd::prelude::int) {
            (self.spec_start() as vstd::prelude::int, self.spec_end() as vstd::prelude::int)
        }

        /// Construct the range only when it names at least one source byte.
        #[inline]
        #[must_use]
        pub fn new(start: usize, end: usize) -> (result: Option<Self>)
            ensures
                match result {
                    Some(span) => span.bounds() == (start as vstd::prelude::int, end as vstd::prelude::int)
                        && vstd::prelude::SpecOrd::spec_lt(start, end),
                    None => !vstd::prelude::SpecOrd::spec_lt(start, end),
                },
        {
            Self::try_new(start, end).ok()
        }

        /// Return the half-open byte range covered by this function.
        #[inline]
        #[must_use]
        pub const fn range(self) -> Range<usize> {
            *self.start()..*self.end()
        }

        /// Translate both endpoints by `offset` bytes, preserving `start < end` without overflow.
        #[inline]
        #[must_use]
        pub(crate) fn shift(self, offset: usize) -> (result: Option<Self>)
            ensures
                match result {
                    Some(shifted) => shifted.bounds() == (
                        vstd::prelude::SpecAdd::spec_add(self.bounds().0, offset as vstd::prelude::int),
                        vstd::prelude::SpecAdd::spec_add(self.bounds().1, offset as vstd::prelude::int),
                    ),
                    None => vstd::prelude::SpecOrd::spec_gt(
                        vstd::prelude::SpecAdd::spec_add(self.bounds().1, offset as vstd::prelude::int),
                        usize::MAX as vstd::prelude::int,
                    ),
                },
        {
            let lo = *self.start();
            let hi = *self.end();
            match (lo.checked_add(offset), hi.checked_add(offset)) {
                (Some(start), Some(end)) => Self::new(start, end),
                _ => None,
            }
        }
    }
}

::vstd::prelude::verus! {

    /// Exposes the runtime `CheckEvidence` variants to the proof.
    #[expect(dead_code, missing_copy_implementations, missing_debug_implementations, reason = "Verus requires a public proxy and disallows runtime trait implementations on it")]
    #[verifier::external_type_specification]
    #[doc(hidden)]
    pub struct ExCheckEvidence(CheckEvidence);

    impl CheckEvidence {
        /// Whether this evidence closes the mutant after confirmed restoration.
        #[inline]
        #[must_use]
        pub const fn closed(self) -> (closed: bool)
            ensures
                closed == match self {
                    Self::Proof | Self::Structure | Self::EquivalentByLint => true,
                    Self::Suites(unit, property) => unit is Killed && property is Killed,
                    Self::Open => false,
                },
        {
            match self {
                Self::Proof | Self::Structure | Self::EquivalentByLint => true,
                Self::Suites(unit, property) => killed_by_both_suites(unit, property),
                Self::Open => false,
            }
        }

        /// The public outcome name and suite results are projections of the same oracle observation.
        const fn report_labels(self) -> (labels: (&'static str, Option<(UnitOutcome, PropertyOutcome)>))
            ensures
                match self {
                    Self::EquivalentByLint => labels == ("equivalent_by_lint", None),
                    Self::Open => labels == ("open", None),
                    Self::Proof => labels == ("proof", None),
                    Self::Structure => labels == ("structure", None),
                    Self::Suites(unit, property) => labels == ("suites", Some((unit, property))),
                },
        {
            match self {
                Self::EquivalentByLint => ("equivalent_by_lint", None),
                Self::Open => ("open", None),
                Self::Proof => ("proof", None),
                Self::Structure => ("structure", None),
                Self::Suites(unit, property) => ("suites", Some((unit, property))),
            }
        }
    }

    /// Returns whether both suites killed the mutant.
    ///
    /// The caller supplies completed, independent boundary unit and property
    /// test outcomes for the same mutant.
    #[inline]
    #[must_use]
    pub const fn killed_by_both_suites(unit: UnitOutcome, property: PropertyOutcome) -> (killed: bool)
        ensures
            killed == (unit is Killed && property is Killed),
    {
        matches!(unit, UnitOutcome::Killed) && matches!(property, PropertyOutcome::Killed)
    }

    /// Match a nonempty primary diagnostic to changed bytes or to the location of a deletion.
    pub(crate) const fn diagnostic_overlaps(
        diagnostic: DiagnosticSpan,
        edit: EditRange,
    ) -> (matches: bool)
        ensures
            matches == if edit.spec_start() == edit.spec_end() {
                vstd::prelude::SpecOrd::spec_le(diagnostic.spec_lo(), edit.spec_start())
                    && vstd::prelude::SpecOrd::spec_lt(edit.spec_start(), diagnostic.spec_hi())
            } else {
                vstd::prelude::SpecOrd::spec_lt(diagnostic.spec_lo(), edit.spec_end())
                    && vstd::prelude::SpecOrd::spec_lt(edit.spec_start(), diagnostic.spec_hi())
            },
    {
        let lo = *diagnostic.lo();
        let hi = *diagnostic.hi();
        let start = *edit.start();
        let end = *edit.end();
        start < hi && (lo < end || lo == start)
    }

    /// Whether a nonempty mutation span fits entirely within a function.
    ///
    /// All offsets are measured in bytes from the start of the same source file.
    #[inline]
    #[must_use]
    pub const fn contains_edit(
        function: FunctionSpan,
        edit: EditSpan,
    ) -> (inside: bool)
        ensures
            inside == (vstd::prelude::SpecOrd::spec_le(function.bounds().0, edit.bounds().0)
                && vstd::prelude::SpecOrd::spec_le(edit.bounds().1, function.bounds().1)),
    {
        *function.start() <= *edit.start() && *edit.end() <= *function.end()
    }
} // verus!

/// Render an error and its full `.source()` chain as a single `": "`-delimited string.
#[inline]
#[must_use]
pub fn format_error_chain(error: &dyn Error) -> String {
    let mut rendered = error.to_string();
    let mut current = error.source();
    while let Some(source) = current {
        rendered.push_str(": ");
        rendered.push_str(&source.to_string());
        current = source.source();
    }
    rendered
}

#[cfg(test)]
mod format_error_chain_fixture {
    #![expect(
        clippy::question_mark_used,
        reason = "thiserror::Error derive generates `?` when unwrapping Option<Box<Self>> source"
    )]
    #![expect(
        clippy::redundant_pub_crate,
        reason = "fixture shared only between root unit and property test modules"
    )]

    /// Synthetic nested error node used by `format_error_chain` unit and property tests.
    #[derive(Debug, thiserror::Error)]
    #[error("{message}")]
    pub(super) struct ChainNode {
        /// Display text for this node.
        message: String,
        /// Optional nested cause.
        #[source]
        source: Option<Box<Self>>,
    }

    /// Construct a nested error chain from outer-most to inner-most message.
    pub(super) fn build_chain<S>(parts: &[S]) -> ChainNode
    where
        S: AsRef<str>,
    {
        let mut iter = parts.iter().rev();
        let mut node = ChainNode {
            message: iter.next().map_or_default(|part| part.as_ref().to_owned()),
            source: None,
        };
        for part in iter {
            node = ChainNode {
                message: part.as_ref().to_owned(),
                source: Some(Box::new(node)),
            };
        }
        node
    }
}

#[cfg(test)]
mod tests {
    mod diagnostic_overlaps {
        #![expect(
            clippy::expect_used,
            reason = "fixed test spans satisfy ordering bounds"
        )]
        use super::super::{
            DiagnosticSpan, DiagnosticSpanError, EditRange, EditRangeError, diagnostic_overlaps,
        };

        #[test]
        fn rejects_invalid_spans_and_matches_overlap_and_point_deletion() {
            assert_eq!(
                DiagnosticSpan::try_new(5, 5),
                Err(DiagnosticSpanError::EmptyOrInverted)
            );
            assert_eq!(
                DiagnosticSpan::try_new(6, 5),
                Err(DiagnosticSpanError::EmptyOrInverted)
            );
            assert_eq!(EditRange::try_new(6, 5), Err(EditRangeError::Inverted));

            let diag = DiagnosticSpan::try_new(8, 10).expect("8 < 10");
            assert!(diagnostic_overlaps(
                diag,
                EditRange::try_new(8, 8).expect("point deletion")
            ));
            assert!(diagnostic_overlaps(
                diag,
                EditRange::try_new(9, 9).expect("interior deletion")
            ));
            assert!(!diagnostic_overlaps(
                diag,
                EditRange::try_new(10, 10).expect("past-end deletion")
            ));
            assert!(!diagnostic_overlaps(
                diag,
                EditRange::try_new(6, 8).expect("adjacent left")
            ));
            assert!(!diagnostic_overlaps(
                diag,
                EditRange::try_new(10, 12).expect("adjacent right")
            ));
            assert!(diagnostic_overlaps(
                diag,
                EditRange::try_new(7, 9).expect("overlapping")
            ));
        }
    }

    mod format_error_chain {
        use super::super::format_error_chain;
        use super::super::format_error_chain_fixture::build_chain;

        #[test]
        fn formats_zero_one_and_multiple_causes_including_adjacent_identical_text() {
            assert_eq!(format_error_chain(&build_chain(&["leaf"])), "leaf");
            assert_eq!(
                format_error_chain(&build_chain(&["outer", "inner"])),
                "outer: inner"
            );
            assert_eq!(
                format_error_chain(&build_chain(&["same", "same", "leaf"])),
                "same: same: leaf"
            );
        }
    }
}

#[cfg(test)]
mod proptests {
    mod format_error_chain {
        use super::super::format_error_chain;
        use super::super::format_error_chain_fixture::build_chain;
        use proptest::collection::vec as prop_vec;
        use proptest::prelude::*;
        use proptest::test_runner::Config;

        proptest! {
            #![proptest_config(Config::with_cases(32))]
            #[test]
            fn matches_colon_space_join_of_messages(parts in prop_vec("[a-z0-9 ]{0,12}", 1..6)) {
                assert_eq!(format_error_chain(&build_chain(&parts)), parts.join(": "));
            }
        }
    }
}
