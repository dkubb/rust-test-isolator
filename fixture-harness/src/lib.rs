//! Deterministic fixture harness for `rust-test-isolator` tests.
//!
//! The harness creates scratch Git repositories and Cargo packages with
//! fixed author identity, timestamps, branch names, and source bytes so
//! fixtures reproduce stable object IDs and output ordering across
//! machines and runs (ARCHITECTURE Section 13.2). It is test support,
//! never product code: the product crate does not depend on it at
//! runtime, and the proof-spike stages extend it with process and
//! filesystem fakes as they need them.

#![forbid(unsafe_code)]

/// Candidate Git probe vectors and their captured behavior.
pub mod capture;

/// The cargo-llvm-cov and LLVM coverage JSON contracts.
pub mod coverage;

/// The cargo-mutants selection and accounting contracts.
pub mod mutants;

/// The cargo-nextest inventory and exact-selection contracts.
pub mod nextest;

/// Deterministic minimal Cargo package fixtures.
pub mod package;

/// Deterministic Git selector scenarios.
pub mod scenario;

/// Deterministic scratch Git repositories.
pub mod scratch;

/// Ratified Git selector mechanics.
pub mod selector;

/// Deterministic Rust source fixtures for the source-mapping spike.
pub mod source;

/// The supported tool-version table and preflight probe.
pub mod versions;

/// Deterministic copies of the external-tool fixture workspace.
pub mod workspace;
