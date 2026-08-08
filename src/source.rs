//! Rust source primitives and historical discovery proof of ARCHITECTURE
//! Section 7.
//!
//! Production changed-function discovery lives in [`crate::discover`]. This
//! module retains the Stage 0.4 proof spike: it probes whether
//! `syn` with span locations yields exact owned byte spans, stable
//! module and owner identity, and complete active/inactive/unknown
//! configuration outcomes for the supported source matrix
//! (ARCHITECTURE Section 15, blocker 2). Every capability claim here
//! is backed by an executable test against deterministic fixtures,
//! and the test-only `adapter` module records the historical verdict.

/// The historical source-adapter proof and its executable tests.
#[cfg(test)]
#[path = "source/adapter.rs"]
pub mod adapter;

/// Configuration activity for `cfg` and `cfg_attr` predicates.
#[path = "source/config.rs"]
pub mod config;

/// Owned byte spans, classification, and structured identity.
#[path = "source/index.rs"]
pub mod index;

/// Byte-span and diff-hunk intersection arithmetic.
#[path = "source/intersect.rs"]
pub mod intersect;

/// Historical-to-current identity mapping.
#[path = "source/mapping.rs"]
pub mod mapping;
