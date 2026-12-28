//! Structured error types for checkout attestation, Git snapshots, watching, and campaign supervision.

use std::io;

/// Failure capturing a checkout, running Git operations, watching filesystem writes, or supervising a campaign.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum CheckoutError {
    /// Filesystem or process I/O failure.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// JSON serialization or deserialization failure.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    /// Lifecycle callback invocation omitted its mutant ID argument.
    #[error("missing lifecycle mutant ID")]
    LifecycleMissingMutantId,
    /// Lifecycle supervisor returned a non-`"ok"` acknowledgement.
    #[error("lifecycle supervisor did not acknowledge: {response}")]
    LifecycleNotAcknowledged {
        /// Response text returned by the supervising process.
        response: String,
    },
    /// Lifecycle callback invocation received unexpected trailing arguments.
    #[error("unexpected lifecycle arguments")]
    LifecycleUnexpectedArgs,
}
