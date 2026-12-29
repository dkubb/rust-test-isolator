//! Validated Cargo workspace target identities and external test target sets.

/// External integration test targets (`tests/unit.rs` or `tests/property.rs`) declared by a package.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "shared across driver, coverage, and mutation harness modules"
)]
pub(crate) struct ExternalTestTargets {
    /// Active `[[test]]` target named `"property"` (for example `tests/property.rs`).
    pub property: Option<String>,
    /// Active `[[test]]` target named `"unit"` (for example `tests/unit.rs`).
    pub unit: Option<String>,
}
