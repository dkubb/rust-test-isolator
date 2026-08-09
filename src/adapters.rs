//! The verification adapters of ARCHITECTURE Section 10.
//!
//! Each adapter turns one validated task into child processes and
//! turns their bounded output back into a terminal state. Adapters own
//! no policy: what counts as a pass is decided by the model types they
//! return, and every child they compose runs through the owned
//! process boundary with invocation-owned output paths.

/// The isolated coverage adapter (ARCHITECTURE Section 10.2).
#[path = "adapters/coverage.rs"]
pub mod coverage;

/// The cargo-mutants adapter (ARCHITECTURE Section 10.3).
#[path = "adapters/mutation.rs"]
pub mod mutation;

/// The default test adapter (ARCHITECTURE Section 10.1).
#[path = "adapters/nextest.rs"]
pub mod nextest;
