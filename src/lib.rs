//! Decision rules for Rust Test Isolator.

#![expect(
    unused_crate_dependencies,
    reason = "vs dependency is integrated in the next commit"
)]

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

/// A single run's append-only JSON Lines journal.
#[derive(Clone)]
pub struct Journal {
    /// Identity validated when the journal is created or opened.
    identity: events::Identity,
}

/// The outcome of a completed unit test run against one mutant.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
#[expect(
    clippy::exhaustive_enums,
    reason = "completed runs have two possible outcomes"
)]
pub enum UnitOutcome {
    /// The suite killed the mutant.
    Killed,
    /// The mutant survived the suite.
    Survived,
}

/// The outcome of a completed property test run against one mutant.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
#[expect(
    clippy::exhaustive_enums,
    reason = "completed runs have two possible outcomes"
)]
pub enum PropertyOutcome {
    /// The suite killed the mutant.
    Killed,
    /// The mutant survived the suite.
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

vstd::prelude::verus! {


    /// Half-open byte range replaced by a mutation in its source file.
    #[derive(Clone, Copy, Debug)]
    pub struct EditSpan {
        /// First byte after the mutation.
        end: usize,
        /// First byte replaced by the mutation.
        start: usize,
    }

    /// Half-open byte range of a selected function in its source file.
    #[derive(Clone, Copy, Debug)]
    pub struct FunctionSpan {
        /// First byte after the function.
        end: usize,
        /// First byte of the function.
        start: usize,
    }

    impl EditSpan {
        /// Byte offsets of the range, in inclusive-start, exclusive-end order.
        pub closed spec fn bounds(self) -> (usize, usize) {
            (self.start, self.end)
        }

        /// Construct the range only when it names at least one source byte.
        #[inline]
        #[must_use]
        pub const fn new(start: usize, end: usize) -> (result: Option<Self>)
            ensures
                match result {
                    Some(span) => span.bounds() == (start, end)
                        && vstd::prelude::SpecOrd::spec_lt(start, end),
                    None => !vstd::prelude::SpecOrd::spec_lt(start, end),
                },
        {
            if start < end { Some(Self { end, start }) } else { None }
        }

        /// Accept exactly a nonempty edit whose advertised original has the same byte length.
        #[inline]
        #[expect(clippy::single_call_fn, reason = "the mutation validator enters a verified byte-range contract here")]
        pub(crate) const fn new_for_original(start: usize, end: usize, width: usize) -> (result: Option<Self>)
            ensures
                match result {
                    Some(span) => span.bounds() == (start, end) && vstd::prelude::SpecOrd::spec_lt(start, end)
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

        /// Empty and inverted ranges cannot denote source that RTI may mutate.
        #[verifier::type_invariant]
        spec fn nonempty(self) -> bool {
            vstd::prelude::SpecOrd::spec_lt(self.start, self.end)
        }
    }

    impl FunctionSpan {
        /// Byte offsets of the range, in inclusive-start, exclusive-end order.
        pub closed spec fn bounds(self) -> (usize, usize) {
            (self.start, self.end)
        }

        /// Construct the range only when it names at least one source byte.
        #[inline]
        #[must_use]
        pub const fn new(start: usize, end: usize) -> (result: Option<Self>)
            ensures
                match result {
                    Some(span) => span.bounds() == (start, end)
                        && vstd::prelude::SpecOrd::spec_lt(start, end),
                    None => !vstd::prelude::SpecOrd::spec_lt(start, end),
                },
        {
            if start < end { Some(Self { end, start }) } else { None }
        }

        /// Empty and inverted ranges cannot denote source that RTI may mutate.
        #[verifier::type_invariant]
        spec fn nonempty(self) -> bool {
            vstd::prelude::SpecOrd::spec_lt(self.start, self.end)
        }
    }

    /// Exposes the runtime `UnitOutcome` variants to the proof.
    #[expect(dead_code, missing_copy_implementations, missing_debug_implementations, reason = "Verus requires a public proxy and disallows runtime trait implementations on it")]
    #[verifier::external_type_specification]
    #[doc(hidden)]
    pub struct ExUnitOutcome(UnitOutcome);
    /// Exposes the runtime `PropertyOutcome` variants to the proof.
    #[expect(dead_code, missing_copy_implementations, missing_debug_implementations, reason = "Verus requires a public proxy and disallows runtime trait implementations on it")]
    #[verifier::external_type_specification]
    #[doc(hidden)]
    pub struct ExPropertyOutcome(PropertyOutcome);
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
        function.start <= edit.start && edit.end <= function.end
    }
} // verus!
