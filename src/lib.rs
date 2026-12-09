//! Decision rules for Rust Test Isolator.

pub mod artifacts;
pub mod checkout;
pub mod discovery;
pub mod driver;
pub mod equivalent;
mod events;
pub mod execution;
pub mod foundation;
pub mod mutation;
pub mod nominal;
mod parser;

/// Source and named test selection.
pub mod selection;

/// Cargo target ownership for Rust source files.
pub mod workspace;

use core::ops::Range;

/// A single run's append-only JSON Lines journal.
#[derive(Clone)]
pub struct Journal {
    /// Identity validated when the journal is created or opened.
    identity: events::Identity,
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
#[expect(
    clippy::exhaustive_enums,
    reason = "the verifier exhaustively checks the accepted evidence"
)]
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

vs::record! {
    /// Half-open byte range replaced by a mutation in its source file.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct EditSpan {
        /// First byte replaced by the mutation.
        start: usize,
        /// First byte after the mutation.
        end: usize,
    }

    rule(start, end) {
        if *start < *end {
            Ok(())
        } else {
            Err(EditSpanError::EmptyOrInverted)
        }
    }

    verified(Clone, Eq, Ord)

    /// Rejection when an edit span does not name at least one byte (`start < end`).
    #[derive(Clone, Copy)]
    #[expect(
        clippy::exhaustive_enums,
        reason = "an edit span fails only when start >= end"
    )]
    error EditSpanError {
        /// Start offset is greater than or equal to end offset.
        EmptyOrInverted => "edit span must satisfy start < end",
    }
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

vs::record! {
    /// Non-empty, non-trivial byte substitution (`end - start == original.len()` and `original != replacement`).
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct SourceSubstitution {
        /// Half-open byte range replaced in the source file.
        span: EditSpan,
        /// Exact original bytes expected across `span`.
        original: Vec<u8>,
        /// Replacement bytes differing from `original`.
        replacement: Vec<u8>,
    }

    exec_rule(span, original, replacement) {
        if vs::VerifiedEq::verified_eq(original, replacement) {
            Err(SourceSubstitutionError::Unchanged)
        } else if span.end().checked_sub(*span.start()) == Some(original.len()) {
            Ok(())
        } else {
            Err(SourceSubstitutionError::WidthMismatch)
        }
    }

    spec_rule(span, original, replacement) {
        if original == replacement {
            Err(SourceSubstitutionError::Unchanged)
        } else if span.1 - span.0 == original.len() as vstd::prelude::int {
            Ok(())
        } else {
            Err(SourceSubstitutionError::WidthMismatch)
        }
    }

    proof_equiv(span, original, replacement) {
        span.lemma_wf();
        let _ = (original, replacement);
    }

    verified(Clone, Eq)

    /// Rejection when a byte substitution leaves source unchanged or disagrees with its span width.
    #[derive(Clone, Copy)]
    #[expect(
        clippy::exhaustive_enums,
        reason = "a source substitution fails only on unchanged bytes or span width mismatch"
    )]
    error SourceSubstitutionError {
        /// Original and replacement bytes are identical.
        Unchanged => "substitution leaves source unchanged",
        /// Original byte length does not equal `span.end - span.start`.
        WidthMismatch => "substitution original byte length disagrees with edit span width",
    }
}

verin::verus! {
    impl FunctionSpan {
        /// Specification predicate enforcing `start < end`.
        pub open spec fn spec_nonempty(start: usize, end: usize) -> bool {
            vstd::prelude::SpecOrd::spec_lt(start, end)
        }

        /// Enforce `start < end`.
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
    impl EditSpan {
        /// Byte offsets of the range, in inclusive-start, exclusive-end order.
        pub open spec fn bounds(self) -> (vstd::prelude::int, vstd::prelude::int) {
            vs::Model::model(&self)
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

        /// Accept exactly a nonempty edit whose advertised original has the same byte length.
        #[inline]
        #[expect(clippy::single_call_fn, reason = "the mutation validator enters a verified byte-range contract here")]
        pub(crate) fn new_for_original(start: usize, end: usize, width: usize) -> (result: Option<Self>)
            ensures
                match result {
                    Some(span) => span.bounds() == (start as vstd::prelude::int, end as vstd::prelude::int)
                        && vstd::prelude::SpecOrd::spec_lt(start, end)
                        && vstd::prelude::SpecSub::spec_sub(end as vstd::prelude::int, start as vstd::prelude::int) == width as vstd::prelude::int,
                    None => !(vstd::prelude::SpecOrd::spec_lt(start, end) && vstd::prelude::SpecSub::spec_sub(end as vstd::prelude::int, start as vstd::prelude::int) == width as vstd::prelude::int),
                },
        {
            if matches!(end.checked_sub(start), Some(actual) if actual == width) {
                Self::new(start, end)
            } else {
                None
            }
        }

        /// Return the half-open byte range covered by this edit.
        #[inline]
        #[must_use]
        pub const fn range(self) -> Range<usize> {
            *self.start()..*self.end()
        }
    }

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
    pub(crate) const fn diagnostic_overlaps(lo: u64, hi: u64, start: u64, end: u64) -> (matches: bool)
        ensures
            matches == (vstd::prelude::SpecOrd::spec_lt(lo, hi) && if start == end {
                vstd::prelude::SpecOrd::spec_le(lo, start) && vstd::prelude::SpecOrd::spec_lt(start, hi)
            } else {
                vstd::prelude::SpecOrd::spec_lt(start, end) && vstd::prelude::SpecOrd::spec_lt(lo, end)
                    && vstd::prelude::SpecOrd::spec_lt(start, hi)
            }),
    {
        start <= end && lo < hi && start < hi && (lo < end || lo == start)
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
