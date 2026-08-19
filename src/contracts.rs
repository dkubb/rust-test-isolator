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

/// Contract mapping for a whole invocation (ARCHITECTURE
/// Section 8.2).
#[path = "contracts/map.rs"]
pub mod map;

/// Exact selection projection and round-trip validation
/// (ARCHITECTURE Sections 8.1 and 10.1).
#[path = "contracts/selection.rs"]
pub mod selection;

/// Private contract mapping (ARCHITECTURE Section 8.3).
#[path = "contracts/private.rs"]
pub mod private;

/// Public contract mapping (ARCHITECTURE Section 8.2).
#[path = "contracts/public.rs"]
pub mod public;

/// The pinned nextest inventory (ARCHITECTURE Section 8.1).
#[path = "contracts/inventory.rs"]
pub mod inventory;

/// The pinned nextest run-result stream (ARCHITECTURE Section 10.1).
#[path = "contracts/nextest_result.rs"]
pub mod nextest_result;
