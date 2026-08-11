//! Shared library modules for the `rust-test-isolator` binary.
//!
//! The crate exposes the command surface and failure taxonomy so the
//! thin binary entrypoint can call into testable logic. The design is
//! specified in `docs/IDEA.md` and `docs/ARCHITECTURE.md`; the staged
//! build order lives in `docs/PLAN.md`. No product behavior exists yet
//! beyond `--help` and a typed not-implemented exit (PLAN Stage 0.2).

#![forbid(unsafe_code)]

extern crate alloc;

/// The command-line surface of ARCHITECTURE Section 3.
pub mod cli;

/// The workspace and module context of ARCHITECTURE Section 7.1.
pub mod cargo;

/// The verification adapters of ARCHITECTURE Section 10.
pub mod adapters;

/// The test inventory and contract mapping of ARCHITECTURE Section 8.
pub mod contracts;

/// The pinned LLVM coverage export of ARCHITECTURE Section 10.2.
pub mod coverage;

/// The changed-function discovery of ARCHITECTURE Section 7.
pub mod discover;

/// The versioned JSONL evidence of ARCHITECTURE Section 11.1.
pub mod evidence;

/// The failure taxonomy of ARCHITECTURE Section 11.2.
pub mod failure;

/// The repository and selector adapter of ARCHITECTURE Section 6.
pub mod git;

/// The validated domain types of ARCHITECTURE Section 4.
pub mod model;

// The process-lifetime signal adapter is binary-private. The library target
// retains only this dependency acknowledgement because Cargo dependencies are
// package-targeted rather than binary-targeted.
#[cfg(unix)]
use signal_hook as _;

/// Pure task planning and ordering of ARCHITECTURE Section 9.1.
pub mod plan;

/// The phase composition of ARCHITECTURE Section 5.
pub mod pipeline;

/// The owned child-process boundary of ARCHITECTURE Section 9.2.
pub mod process;

/// The bounded execution state machine of ARCHITECTURE Section 9.2.
pub mod scheduler;

/// The Rust source discovery probe of ARCHITECTURE Section 7 (PLAN
/// Stage 0.4).
pub mod source;
