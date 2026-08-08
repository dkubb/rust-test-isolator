//! The repository and selector adapter of ARCHITECTURE Section 6.
//!
//! Every Git call is an argument vector handed to a runner seam: no
//! selector, path, or object ID ever reaches a shell (ARCHITECTURE
//! Section 6.1). The impure part of this adapter is exactly the
//! runner; snapshot choice, range validation, and diff normalization
//! are pure functions over recorded text, so the mechanics ratified by
//! the Stage 0.3 spike are testable without a subprocess.
//!
//! The module is split into path-declared submodules along the
//! resolution lifecycle, so the error-per-module convention gives each
//! phase its own refusal set.

/// Source-side reading from Git objects (ARCHITECTURE Section 7.4).
#[path = "git/blob.rs"]
pub mod blob;

/// The argument-vector Git runner seam (ARCHITECTURE Section 6.1).
#[path = "git/command.rs"]
pub mod command;

/// Diff normalization (ARCHITECTURE Section 6.3).
#[path = "git/normalize.rs"]
pub mod normalize;

/// Postflight input-drift detection (ARCHITECTURE Section 6.1).
#[path = "git/postflight.rs"]
pub mod postflight;

/// Selector dispatch and range validation (ARCHITECTURE
/// Section 6.2).
#[path = "git/resolve.rs"]
pub mod resolve;

/// Repository, `HEAD`, and checkout-snapshot capture (ARCHITECTURE
/// Section 6.1).
#[path = "git/snapshot.rs"]
pub mod snapshot;
