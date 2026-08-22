//! The validated domain types of ARCHITECTURE Section 4.
//!
//! Every stage of the pipeline exchanges values from this module
//! rather than strings, integers, and tuples. The governing rule is
//! that an invalid state must not be constructible through a public
//! API: where a representation exists whose inhabitants are exactly
//! the valid values, that representation is used and there is nothing
//! left to check; where one does not, the type keeps its fields
//! private and offers only a fallible constructor. Each fallback to a
//! checked constructor records the reason the constructive shape was
//! rejected.
//!
//! ARCHITECTURE Section 12 sketches this as one `model.rs` file. The
//! model is split into path-declared submodules that follow Section 4's
//! own subsection boundaries, so the error-per-module convention gives
//! each concern its own refusal set.

/// Repository, snapshot, build-configuration, and tool-version
/// identity (ARCHITECTURE Section 4.1).
#[path = "model/repository.rs"]
pub mod repository;

/// Deterministic, injectively framed identity digests shared by the model and
/// its evidence projection.
#[path = "evidence/digest.rs"]
pub mod digest;

/// Selector, snapshot, and change-set identity (ARCHITECTURE
/// Section 4.1).
#[path = "model/selector.rs"]
pub mod selector;

/// Exact current-function query and target-selection identity
/// (ARCHITECTURE Section 4.1).
#[path = "model/selection.rs"]
pub mod selection;

/// Rust function identity (ARCHITECTURE Section 4.2).
#[path = "model/function.rs"]
pub mod function;

/// Test inventory and contract identity (ARCHITECTURE
/// Section 4.3).
#[path = "model/contract.rs"]
pub mod contract;

/// Structured mutant identity shared by planning and task evidence.
#[path = "model/mutation.rs"]
pub mod mutation;

/// Verification tasks, terminal states, and the aggregate verdict
/// (ARCHITECTURE Section 4.4).
#[path = "model/task.rs"]
pub mod task;
