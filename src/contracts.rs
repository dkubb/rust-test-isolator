//! Test inventory and contract mapping (ARCHITECTURE Section 8).
//!
//! The tool never guesses which tests belong to a function. It asks
//! the pinned runner for its machine-readable inventory, applies the
//! adopted naming convention structurally, and checks every rendered
//! selection back against that inventory before a test runs.
//!
//! The module is split into path-declared submodules along the
//! mapping lifecycle, so the error-per-module convention gives each
//! phase its own refusal set.

/// The pinned nextest inventory (ARCHITECTURE Section 8.1).
#[path = "contracts/inventory.rs"]
pub mod inventory;
