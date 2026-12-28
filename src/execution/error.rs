//! Typed error hierarchy for mutation campaign execution, harness, and verification.

use core::num::TryFromIntError;
use std::env::VarError;
use std::io;

/// Failure running the Verus Cargo proxy, campaign runner, oracle callback, or test harness.
#[derive(Debug, thiserror::Error)]
pub enum ExecutionError {
    /// Proxied `cargo-verus` inner Cargo invocation terminated without an exit code.
    #[error("Cargo was interrupted")]
    CargoInterrupted,
    /// Filesystem or subprocess I/O failure.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// Proxied `cargo-verus` invocation omitted its inner Cargo subcommand argument.
    #[error("missing inner Cargo command")]
    MissingInnerCargoCommand,
    /// Narrowing an integer exit status or count failed.
    #[error(transparent)]
    TryFromInt(#[from] TryFromIntError),
    /// Proxied `cargo-verus` invoked an unsupported inner Cargo subcommand.
    #[error("unexpected cargo-verus operation {operation}")]
    UnexpectedCargoVerusOperation {
        /// Lossy Cargo subcommand string.
        operation: String,
    },
    /// Proxied `cargo-verus` received an unsupported target kind string.
    #[error("unsupported Verus target {target}")]
    UnsupportedVerusTarget {
        /// Target kind string read from `RTI_VERUS_CARGO_PROXY`.
        target: String,
    },
    /// Required environment variable was missing or not valid UTF-8.
    #[error(transparent)]
    Var(#[from] VarError),
}
