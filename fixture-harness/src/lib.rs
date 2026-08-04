//! Deterministic fixture harness for `rust-test-isolator` tests.
//!
//! The harness creates scratch Git repositories with fixed author
//! identity, timestamps, and branch names so fixtures reproduce stable
//! object IDs and output ordering across machines and runs
//! (ARCHITECTURE Section 13.2). It is test support, never product
//! code: the product crate does not depend on it at runtime, and the
//! proof-spike stages extend it with process and filesystem fakes as
//! they need them.

#![forbid(unsafe_code)]

/// Deterministic scratch Git repositories.
pub mod scratch;
