//! Changed-function discovery (ARCHITECTURE Section 7).
//!
//! Discovery turns one normalized change set into the deduplicated
//! verification targets of IDEA Section 5.2, or refuses before any
//! verification command runs. It wires the ratified Stage 0.4 source
//! machinery — the `syn` index, the Kleene configuration evaluator,
//! span intersection, and historical-to-current mapping — to the
//! validated model types, and adds the workspace context that turns a
//! file-local identity into a canonical [`crate::model::function::FunctionKey`].
//!
//! The module is split into path-declared submodules along the
//! discovery lifecycle, so the error-per-module convention gives each
//! phase its own refusal set.

/// Configuration activity with predicate evidence (ARCHITECTURE
/// Section 7.2).
#[path = "discover/activity.rs"]
pub mod activity;

/// Changed-hunk classification (ARCHITECTURE Section 7.3).
#[path = "discover/classify.rs"]
pub mod classify;

/// Current-checkout function inventory and exact query resolution
/// (ARCHITECTURE Section 7.6).
#[path = "discover/current.rs"]
pub mod current;

/// Historical-to-current function mapping (ARCHITECTURE
/// Section 7.4).
#[path = "discover/history.rs"]
pub mod history;

/// Model-typed function spans for one located source file
/// (ARCHITECTURE Section 7.3).
#[path = "discover/spans.rs"]
pub mod spans;

/// Target deduplication and provenance (ARCHITECTURE Section 4.2).
#[path = "discover/targets.rs"]
pub mod targets;
