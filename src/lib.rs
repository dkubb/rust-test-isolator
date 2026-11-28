//! Decision rules for Rust Test Isolator.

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

vstd::prelude::verus! {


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
} // verus!
