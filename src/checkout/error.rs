//! Structured error types for checkout attestation, Git snapshots, watching, and campaign supervision.

use core::{
    fmt::{self, Display},
    num::{ParseIntError, TryFromIntError},
    str::Utf8Error,
};
use std::{
    fs::TryLockError,
    io,
    path::{PathBuf, StripPrefixError},
    string::FromUtf8Error,
};

use rustix::io::Errno;

use super::{
    CheckoutFailure, GitBlobId, GitBlobIdError, GitTreeId, GitTreeIdError, LifecyclePhase,
};
use crate::mutation::MutantId;

/// Outcome of attempting to restore an active mutated file after a campaign failure.
#[derive(Debug)]
pub enum RecoveryOutcome {
    /// Active-mutant restoration was attempted and failed.
    Failed(Box<CheckoutError>),
    /// Active-mutant restoration was not attempted (no active mutant, un-reaped child, or unrecoverable failure).
    NotAttempted,
    /// Active mutated file was verified and restored to its original bytes.
    Restored,
}

/// Phase during which a filesystem watcher boundary marker timed out.
#[verin::closed_set]
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum WatchBoundaryPhase {
    /// Initial watcher registration barrier before source capture begins.
    #[verin(wire = "registration")]
    Registration,
    /// Source-check barrier draining filesystem events around a check or mutation step.
    #[verin(wire = "source check")]
    SourceCheck,
}

impl Display for RecoveryOutcome {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Failed(err) => {
                write!(f, "; recovery failed: {}", crate::format_error_chain(err))
            }
            Self::NotAttempted => Ok(()),
            Self::Restored => f.write_str("; restored active mutant"),
        }
    }
}

/// Failure capturing a checkout, running Git operations, watching filesystem writes, or supervising a campaign.
#[derive(Debug, thiserror::Error)]
pub enum CheckoutError {
    /// Previous mutation backup file still exists on disk and needs manual recovery.
    #[error(
        "previous mutation backup requires recovery at {}/in-place-original.json",
        state.display()
    )]
    BackupRequiresRecovery {
        /// Directory holding `in-place-original.json`.
        state: PathBuf,
    },
    /// Attempted to read from a closed `git cat-file --batch` reader.
    #[error("closed Git batch reader")]
    BatchReaderClosed,
    /// Internal `git cat-file --batch` reader handle was missing after initialization.
    #[error("missing Git batch reader")]
    BatchReaderMissing,
    /// Spawned `git cat-file --batch` lacked a stdin pipe.
    #[error("missing Git batch stdin")]
    BatchStdinMissing,
    /// Spawned `git cat-file --batch` lacked a stdout pipe.
    #[error("missing Git batch stdout")]
    BatchStdoutMissing,
    /// Runner exited while a mutant was still active without completing restoration.
    #[error(
        "incomplete mutation lifecycle for active mutant {id} ({pending} pending), runner exited {status}: {stderr}"
    )]
    CampaignIncompleteActive {
        /// Active mutant identifier.
        id: MutantId,
        /// Number of unstarted pending mutants remaining.
        pending: usize,
        /// Formatted runner exit status.
        status: String,
        /// Captured runner standard error.
        stderr: String,
    },
    /// Runner exited between edits with pending mutants remaining.
    #[error(
        "incomplete mutation lifecycle between edits ({pending} pending), runner exited {status}: {stderr}"
    )]
    CampaignIncompleteBetweenEdits {
        /// Number of unstarted pending mutants remaining.
        pending: usize,
        /// Formatted runner exit status.
        status: String,
        /// Captured runner standard error.
        stderr: String,
    },
    /// Supervised campaign failed and reported recovery status alongside the backup record path.
    #[error(
        "campaign failed{recovery}; inspect {} if present before continuing",
        record.display()
    )]
    CampaignRecovered {
        /// Underlying supervision or reaping error.
        #[source]
        err: Box<Self>,
        /// Path to `in-place-original.json` to inspect if present.
        record: PathBuf,
        /// Outcome of active-mutant restoration.
        recovery: RecoveryOutcome,
    },
    /// Existing ancestor of the configured Cargo target path was not a directory.
    #[error("Cargo target ancestor is not a directory: {}", path.display())]
    CargoTargetAncestorNotDir {
        /// Canonical ancestor path that was not a directory.
        path: PathBuf,
    },
    /// Configured Cargo target overlapped the checkout root or one of its ancestors.
    #[error("Cargo target must be distinct from the checkout and its ancestors")]
    CargoTargetDistinct,
    /// Configured Cargo target path had no existing filesystem ancestor.
    #[error("Cargo target has no existing ancestor")]
    CargoTargetNoAncestor,
    /// Failed to stat or canonicalize the configured Cargo target directory.
    #[error("cannot resolve Cargo target {}", path.display())]
    CargoTargetResolve {
        /// Cargo target or ancestor path.
        path: PathBuf,
        /// Underlying filesystem error.
        #[source]
        source: io::Error,
    },
    /// Non-existent Cargo target suffix contained a `..` component.
    #[error("Cargo target has an unresolved parent step: {}", path.display())]
    CargoTargetUnresolvedParent {
        /// Requested Cargo target path.
        path: PathBuf,
    },
    /// In-checkout Cargo target was not located under `target/`.
    #[error("checkout target must be under target/")]
    CheckoutTargetNotUnderTarget,
    /// Git range selector was neither `A..B` nor open-ended `A..`.
    #[error("expected an explicit comparison A..B or open-ended A..")]
    ComparisonRangeInvalid,
    /// Rustc or Cargo `.d` file contained multiple dependency rules for the artifact.
    #[error("ambiguous rustc dependency rule for {artifact}")]
    DepfileAmbiguousRule {
        /// Artifact path searched in the `.d` file.
        artifact: String,
    },
    /// Rustc or Cargo `.d` file omitted a dependency rule for the artifact.
    #[error("missing rustc dependency rule for {artifact}")]
    DepfileMissingRule {
        /// Artifact path searched in the `.d` file.
        artifact: String,
    },
    /// Failed to read a rustc or Cargo `.d` dependency file.
    #[error("reading dep-info {}", path.display())]
    DepfileRead {
        /// Dependency file path.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: io::Error,
    },
    /// Rustc `.d` file did not match the expected empty-rule or single-line Cargo format.
    #[error("unsupported rustc dependency listing for {artifact}")]
    DepfileUnsupportedListing {
        /// Artifact path whose dependency listing was rejected.
        artifact: String,
    },
    /// Git `ls-tree` returned a path different from the requested file.
    #[error("Git returned a different path for {}", path.display())]
    DifferentGitPath {
        /// Requested repository-relative path.
        path: PathBuf,
    },
    /// Selected Git diff contained no non-optional changed files.
    #[error("empty diff for {selection} ({before} versus {after})")]
    EmptyDiff {
        /// Resolved right endpoint OID.
        after: String,
        /// Resolved left endpoint OID.
        before: String,
        /// Requested selector string or default description.
        selection: String,
    },
    /// Git diff listed a path absent from both comparison endpoints.
    #[error("Git diff path {} is absent from both endpoints", path.display())]
    EmptyDiffEntry {
        /// Repository-relative path missing from both trees.
        path: PathBuf,
    },
    /// Direct POSIX syscall error returned by `rustix`.
    #[error(transparent)]
    Errno(#[from] Errno),
    /// Path supplied to a Git tree lookup was empty or not strictly normal relative segments.
    #[error("expected a repository-relative file: {}", path.display())]
    ExpectedRelativeFile {
        /// Rejected path.
        path: PathBuf,
    },
    /// Underlying checkout attestation failure (`Superseded` or `Incomplete`).
    #[error(transparent)]
    Failure(#[from] CheckoutFailure),
    /// UTF-8 decoding failed for an owned byte buffer from Git.
    #[error(transparent)]
    FromUtf8(#[from] FromUtf8Error),
    /// Generated build-script test input traversed a symlink.
    #[error("generated test input traverses a symlink: {}", path.display())]
    GeneratedInputSymlink {
        /// Symlink ancestor encountered under `$OUT_DIR`.
        path: PathBuf,
    },
    /// `git cat-file --batch` returned a malformed header line for a blob.
    #[error("unexpected Git blob header for {hash}: {header}")]
    GitBlobHeader {
        /// Requested Git blob OID.
        hash: GitBlobId,
        /// Raw header line returned by Git.
        header: String,
    },
    /// Git blob OID failed domain validation.
    #[error(transparent)]
    GitBlobId(#[from] GitBlobIdError),
    /// `git cat-file --batch` payload was not followed by a newline terminator.
    #[error("unterminated Git blob payload for {hash}")]
    GitBlobUnterminated {
        /// Requested Git blob OID.
        hash: GitBlobId,
    },
    /// Git subprocess exited with a non-zero status.
    #[error("{command}: {stderr}")]
    GitCommandFailed {
        /// Debug rendering of the invoked Git command.
        command: String,
        /// Trimmed standard error from Git.
        stderr: String,
    },
    /// Batched `git hash-object --stdin-paths` returned a different count of OIDs than input files.
    #[error("git hash-object --stdin-paths returned {hashes} hashes for {files} files")]
    GitHashBatchCountMismatch {
        /// Number of input files sent to Git.
        files: usize,
        /// Number of non-empty hashes received from Git.
        hashes: usize,
    },
    /// Batched `git hash-object --stdin-paths` exited with a non-zero status.
    #[error("git hash-object --stdin-paths failed: {stderr}")]
    GitHashBatchFailed {
        /// Captured standard error.
        stderr: String,
    },
    /// Scoped writer thread feeding `git hash-object --stdin-paths` panicked.
    #[error("git hash-object stdin writer panicked")]
    GitHashBatchWriterPanicked,
    /// `git hash-object` returned empty stdout for a regular file.
    #[error("git hash-object returned empty hash for {}", path.display())]
    GitHashEmpty {
        /// File hashed.
        path: PathBuf,
    },
    /// Chunked `git hash-object -w` returned fewer hashes than files.
    #[error("incomplete Git hash inventory")]
    GitHashInventoryIncomplete,
    /// `git ls-tree -z` output was missing its trailing NUL byte.
    #[error("unterminated Git tree entry")]
    GitTreeEntryUnterminated,
    /// Git tree OID failed domain validation.
    #[error(transparent)]
    GitTreeId(#[from] GitTreeIdError),
    /// `git ls-tree -z` record lacked its tab-delimited path.
    #[error("missing Git tree path")]
    GitTreePathMissing,
    /// Source bytes matched the alternate known image rather than the expected lifecycle phase.
    #[error("incomplete: {detail}")]
    IncompleteSourceBytes {
        /// Phase and path diagnostic.
        detail: String,
    },
    /// Signal handler registration failed.
    #[error("{0}")]
    InterruptHandler(String),
    /// Process received an OS termination or interrupt signal.
    #[error("incomplete: RTI interrupted")]
    Interrupted,
    /// Edit byte range or expected original bytes disagreed with the captured source file.
    #[error("invalid edit span or bytes for {id}")]
    InvalidEditSpanOrBytes {
        /// Mutant identifier whose edit disagreed with captured bytes.
        id: MutantId,
    },
    /// Campaign included a duplicate mutant ID or a mutation targeting an optional path.
    #[error("invalid or duplicate mutation {id}")]
    InvalidOrDuplicateMutation {
        /// Mutant identifier rejected before campaign start.
        id: MutantId,
    },
    /// Regression seed path had no valid parent crate directory.
    #[error("invalid seed path")]
    InvalidSeedPath,
    /// Standard I/O failure.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// JSON serialization or deserialization failure in lifecycle or recovery protocols.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    /// Reading a lifecycle callback message from the Unix socket failed.
    #[error("reading lifecycle callback")]
    LifecycleCallbackRead {
        /// Underlying socket read error.
        #[source]
        source: io::Error,
    },
    /// Lifecycle callback did not complete within the request deadline.
    #[error("incomplete: lifecycle request deadline elapsed")]
    LifecycleDeadlineElapsed,
    /// Lifecycle callback invocation omitted its mutant ID argument.
    #[error("missing lifecycle mutant ID")]
    LifecycleMissingMutantId,
    /// Lifecycle supervisor returned a rejection instead of `"ok"`.
    #[error("lifecycle supervisor did not acknowledge: {response}")]
    LifecycleNotAcknowledged {
        /// Supervisor response payload.
        response: String,
    },
    /// Lifecycle callback invocation received unexpected extra arguments.
    #[error("unexpected lifecycle arguments")]
    LifecycleUnexpectedArgs,
    /// Single-commit selector pointed to a merge commit with multiple parents.
    #[error("{reference} is a merge; choose an explicit parent using A..B")]
    MergeCommitRequiresRange {
        /// User-supplied Git revision string.
        reference: String,
    },
    /// Source file named by a mutation edit was absent from the captured Git tree.
    #[error("missing captured source for mutation")]
    MissingCapturedMutationSource,
    /// `/bin/ps` output line lacked a process-group column.
    #[error("missing process group")]
    MissingProcessGroup,
    /// `/bin/ps` output line lacked a process-state column.
    #[error("missing process state")]
    MissingProcessState,
    /// `target/verus-mutants` traversed a symlink.
    #[error("mutation state directory traverses a symlink")]
    MutationStateSymlink,
    /// Test artifact path passed to depfile validation was not valid UTF-8.
    #[error("non-UTF8 test artifact path")]
    NonUtf8TestArtifact,
    /// OS filesystem watcher (`notify`) reported an error.
    #[error(transparent)]
    Notify(#[from] notify::Error),
    /// Lifecycle callback phase arrived out of sequence for the active mutant.
    #[error("out-of-order {phase} for {id}")]
    OutOfOrderLifecycle {
        /// Mutant identifier reported by the callback.
        id: MutantId,
        /// Lifecycle callback phase.
        phase: LifecyclePhase,
    },
    /// Unrecognized lifecycle phase arrived for the currently active mutant.
    #[error("out-of-order {phase} for {id}")]
    OutOfOrderUnknownLifecyclePhase {
        /// Mutant identifier reported by the callback.
        id: MutantId,
        /// Unrecognized raw lifecycle phase name.
        phase: String,
    },
    /// Integer parsing failed on Git blob length or `/bin/ps` output.
    #[error(transparent)]
    ParseInt(#[from] ParseIntError),
    /// Reaping the runner process group failed after a supervision failure.
    #[error("process cleanup failed: {}", crate::format_error_chain(cleanup))]
    ProcessCleanupFailed {
        /// Error from reaping the process group.
        cleanup: Box<Self>,
        /// Original supervision error.
        #[source]
        err: Box<Self>,
    },
    /// `/bin/ps` failed while inspecting whether a process group contained only zombies.
    #[error("could not inspect runner process group: {status}")]
    ProcessGroupInspectFailed {
        /// Formatted exit status of `/bin/ps`.
        status: String,
    },
    /// Signaling the runner process group failed.
    #[error("could not signal runner process group")]
    ProcessGroupSignalFailed {
        /// Underlying `rustix` error number.
        #[source]
        source: Errno,
    },
    /// Recovery state file inode changed between open and verification.
    #[error("recovery entry {name} changed")]
    RecoveryEntryChanged {
        /// Recovery state filename.
        name: String,
    },
    /// Runner recovery backup JSON was not a JSON object.
    #[error("expected a recovery record object")]
    RecoveryRecordExpectedObject,
    /// Computing the recovery record size bound overflowed arithmetic.
    #[error("recovery record length overflow")]
    RecoveryRecordLengthOverflow,
    /// Runner recovery backup did not match the restored file path or original bytes.
    #[error("recovery record does not match the restored source")]
    RecoveryRecordMismatch,
    /// Runner recovery backup exceeded its bounded size.
    #[error("recovery record exceeds its size bound")]
    RecoveryRecordTooLarge,
    /// Active mutated source file was modified externally before recovery could restore it.
    #[error("source changed before recovery at {}", path.display())]
    RecoverySourceChanged {
        /// Path to the mutated source file.
        path: PathBuf,
    },
    /// Computing the recovery source size bound overflowed `u64`.
    #[error("recovery source length overflow")]
    RecoverySourceLengthOverflow,
    /// Canonical path of the active source file changed before recovery.
    #[error("recovery source path changed")]
    RecoverySourcePathChanged,
    /// Regression seed path had no enclosing `Cargo.toml` manifest.
    #[error("seed path has no crate manifest: {}", path.display())]
    SeedMissingManifest {
        /// Regression seed path.
        path: PathBuf,
    },
    /// `.proptest-regressions` seed lacked a corresponding physical `.rs` source file.
    #[error("regression seed has no physical Rust source: {}", path.display())]
    SeedMissingSource {
        /// Regression seed path.
        path: PathBuf,
    },
    /// Parent directory of a regression seed was not a physical directory.
    #[error("regression seed parent is not a physical directory: {}", path.display())]
    SeedParentNotDir {
        /// Parent directory path.
        path: PathBuf,
    },
    /// Selected single commit had a parent header missing from a shallow checkout.
    #[error("parent of {reference} is missing from this shallow checkout")]
    ShallowParentMissing {
        /// User-supplied Git revision string.
        reference: String,
    },
    /// Watcher already bound a captured Git tree ID.
    #[error("source already captured as {previous}")]
    SourceAlreadyCaptured {
        /// Previously bound Git tree ID.
        previous: GitTreeId,
    },
    /// Stripping a checkout root prefix from a path failed.
    #[error(transparent)]
    StripPrefix(#[from] StripPrefixError),
    /// Compiler or test input was missing from or differed from the captured Git tree.
    #[error(
        "test input {} is absent from or differs from the captured working tree {tree}",
        path.display()
    )]
    TestInputAbsentOrChanged {
        /// Input file path.
        path: PathBuf,
        /// Captured Git tree ID.
        tree: GitTreeId,
    },
    /// Compiler or test input resolved outside the captured checkout root.
    #[error("test input {} is outside the captured checkout", path.display())]
    TestInputOutsideCheckout {
        /// Input file path.
        path: PathBuf,
        /// Underlying prefix-strip error.
        #[source]
        source: StripPrefixError,
    },
    /// Compiler or test input traversed a symlink.
    #[error("test input traverses a symlink: {}", path.display())]
    TestInputSymlink {
        /// Symlink ancestor encountered.
        path: PathBuf,
    },
    /// Multi-hop symlink expansion exceeded the maximum hop bound.
    #[error("test input exceeded symlink depth limit: {}", path.display())]
    TestInputSymlinkDepth {
        /// Input path whose symlink chain exceeded the limit.
        path: PathBuf,
    },
    /// Symlink test input resolved outside the captured checkout root.
    #[error(
        "test input traverses a symlink outside checkout {}",
        path.display()
    )]
    TestInputSymlinkOutsideCheckout {
        /// Symlink path.
        path: PathBuf,
        /// Underlying prefix-strip error.
        #[source]
        source: StripPrefixError,
    },
    /// Test input traversed a symlink inside the checkout not captured in the Git tree.
    #[error("test input traverses an uncaptured symlink: {}", path.display())]
    TestInputUncapturedSymlink {
        /// Uncaptured symlink path.
        path: PathBuf,
    },
    /// Internal `OnceCell` for tree cache entries was empty after initialization.
    #[error("tree cache initialization failed")]
    TreeCacheInitFailed,
    /// Numeric conversion overflowed target integer bounds.
    #[error(transparent)]
    TryFromInt(#[from] TryFromIntError),
    /// Acquiring the non-blocking recovery file lock failed.
    #[error(transparent)]
    TryLock(#[from] TryLockError),
    /// `git cat-file --batch` reached EOF before returning the requested blob header.
    #[error("unexpected EOF reading Git blob {hash}")]
    UnexpectedBlobEof {
        /// Requested Git blob OID.
        hash: GitBlobId,
    },
    /// Lifecycle callback arrived for an inactive or non-matching mutant ID.
    #[error("unexpected {phase} for {id}")]
    UnexpectedLifecyclePhase {
        /// Mutant identifier reported by the callback.
        id: MutantId,
        /// Lifecycle callback phase.
        phase: LifecyclePhase,
    },
    /// `prepare` callback named an unknown or already-prepared mutant ID.
    #[error("unexpected or repeated mutant ID {id}")]
    UnexpectedMutantId {
        /// Mutant identifier reported by the callback.
        id: MutantId,
    },
    /// Regression seed path had an invalid extension or non-normal components.
    #[error("unexpected regression seed path {}", path.display())]
    UnexpectedSeedPath {
        /// Rejected seed path.
        path: PathBuf,
    },
    /// Unbounded campaign run unexpectedly returned `TimedOut`.
    #[error("unexpected timeout without deadline")]
    UnexpectedTimeoutWithoutDeadline,
    /// Lifecycle callback reported a phase name outside the closed `LifecyclePhase` set.
    #[error("unexpected {phase} for {id}")]
    UnknownLifecyclePhase {
        /// Mutant identifier reported by the callback.
        id: MutantId,
        /// Unrecognized raw lifecycle phase name.
        phase: String,
    },
    /// Git tree entry was a symlink, directory, or submodule where a regular blob was required.
    #[error("unsupported Git object {} in {oid}", path.display())]
    UnsupportedGitObject {
        /// Tree or commit OID queried.
        oid: String,
        /// Repository-relative path.
        path: PathBuf,
    },
    /// Working tree contained a symlink seed, submodule, or special file.
    #[error(
        "unsupported source path {} (symlink, submodule or special file)",
        path.display()
    )]
    UnsupportedSourcePath {
        /// Repository-relative path rejected during capture.
        path: PathBuf,
    },
    /// UTF-8 decoding failed for a borrowed byte slice.
    #[error(transparent)]
    Utf8(#[from] Utf8Error),
    /// Filesystem watcher queued more events than the per-check limit.
    #[error("incomplete: filesystem watcher event backlog exceeded check limit")]
    WatchBacklogExceeded,
    /// Filesystem watcher boundary exceeded its queued-event backlog after deadline.
    #[error("incomplete: filesystem watcher boundary: event backlog exceeded deadline")]
    WatchBoundaryBacklogExceeded,
    /// Computing the watcher boundary deadline overflowed `Instant`.
    #[error("incomplete: filesystem watcher boundary: deadline overflow")]
    WatchBoundaryDeadlineOverflow,
    /// Filesystem watcher channel disconnected while awaiting a boundary marker.
    #[error("incomplete: filesystem watcher boundary: channel disconnected")]
    WatchBoundaryDisconnected,
    /// Filesystem watcher observed no boundary marker after five attempts.
    #[error(
        "incomplete: filesystem watcher boundary: no marker after five attempts during {phase}"
    )]
    WatchBoundaryNoMarker {
        /// Boundary phase (`registration` or `source check`).
        phase: WatchBoundaryPhase,
    },
    /// Watcher marker directory lacked a valid filesystem change clock.
    #[error("invalid watcher filesystem clock")]
    WatchClockInvalid,
    /// Filesystem watcher channel disconnected during polling.
    #[error("incomplete: filesystem watcher disconnected")]
    WatchDisconnected,
    /// Filesystem watcher delivered an event with an empty path list.
    #[error("incomplete: filesystem watcher delivered an event without a path")]
    WatchEventWithoutPath,
    /// Filesystem watcher flagged event loss (`need_rescan`).
    #[error("incomplete: filesystem watcher lost events")]
    WatchLostEvents,
    /// Checkout root directory did not have a valid device/inode identity.
    #[error("invalid checkout root identity")]
    WatchRootInvalid,
    /// Internal `OnceCell` for working cache entries was empty after initialization.
    #[error("working cache initialization failed")]
    WorkingCacheInitFailed,
}

impl CheckoutError {
    /// Whether this campaign supervision failure permits in-place recovery of an active mutant.
    ///
    /// Campaign supervision terminates on the first error, so a previously latched
    /// `CheckoutFailure::Incomplete` cannot occur while an active mutant is still live;
    /// `ProcessCleanupFailed` only occurs when reaping failed, so recovery is never
    /// attempted for it.
    #[expect(
        clippy::rest_pattern_accessible_field,
        reason = "recovery eligibility depends only on the failure class"
    )]
    pub(super) const fn is_recoverable(&self) -> bool {
        matches!(
            self,
            Self::Failure(CheckoutFailure::Superseded(_))
                | Self::Interrupted
                | Self::WatchBoundaryDeadlineOverflow
                | Self::WatchBoundaryNoMarker { .. }
                | Self::WatchBoundaryBacklogExceeded
                | Self::WatchBoundaryDisconnected
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{CheckoutError, CheckoutFailure, RecoveryOutcome, WatchBoundaryPhase};
    use crate::format_error_chain;
    use std::{io, path::PathBuf};

    #[test]
    fn classifies_every_recoverable_and_non_recoverable_supervision_error() {
        let recoverable = [
            CheckoutError::Failure(CheckoutFailure::Superseded(String::from(
                "superseded: foreign edit",
            ))),
            CheckoutError::Interrupted,
            CheckoutError::WatchBoundaryDeadlineOverflow,
            CheckoutError::WatchBoundaryNoMarker {
                phase: WatchBoundaryPhase::Registration,
            },
            CheckoutError::WatchBoundaryNoMarker {
                phase: WatchBoundaryPhase::SourceCheck,
            },
            CheckoutError::WatchBoundaryBacklogExceeded,
            CheckoutError::WatchBoundaryDisconnected,
        ];
        for error in &recoverable {
            assert!(error.is_recoverable(), "expected recoverable: {error}");
        }

        let non_recoverable = [
            CheckoutError::Failure(CheckoutFailure::Incomplete(String::from("latched"))),
            CheckoutError::IncompleteSourceBytes {
                detail: String::from("applied bytes differ"),
            },
            CheckoutError::WatchDisconnected,
            CheckoutError::WatchBacklogExceeded,
            CheckoutError::ProcessCleanupFailed {
                cleanup: Box::new(CheckoutError::Io(io::Error::other("reap failed"))),
                err: Box::new(CheckoutError::Interrupted),
            },
            CheckoutError::Io(io::Error::other("io failure")),
        ];
        for error in &non_recoverable {
            assert!(!error.is_recoverable(), "expected non-recoverable: {error}");
        }
    }

    #[test]
    fn formats_messages_and_chains_without_duplicating_sources() {
        let backup = CheckoutError::BackupRequiresRecovery {
            state: PathBuf::from("target/verus-mutants"),
        };
        assert_eq!(
            backup.to_string(),
            "previous mutation backup requires recovery at target/verus-mutants/in-place-original.json"
        );

        let resolve = CheckoutError::CargoTargetResolve {
            path: PathBuf::from("target"),
            source: io::Error::other("permission denied"),
        };
        assert_eq!(resolve.to_string(), "cannot resolve Cargo target target");
        let resolve_chain = format_error_chain(&resolve);
        assert_eq!(
            resolve_chain,
            "cannot resolve Cargo target target: permission denied"
        );
        assert_eq!(resolve_chain.matches("permission denied").count(), 1);

        let restored = CheckoutError::CampaignRecovered {
            err: Box::new(CheckoutError::Interrupted),
            record: PathBuf::from("target/verus-mutants/in-place-original.json"),
            recovery: RecoveryOutcome::Restored,
        };
        assert_eq!(
            restored.to_string(),
            "campaign failed; restored active mutant; inspect target/verus-mutants/in-place-original.json if present before continuing"
        );
        let restored_chain = format_error_chain(&restored);
        assert_eq!(
            restored_chain,
            "campaign failed; restored active mutant; inspect target/verus-mutants/in-place-original.json if present before continuing: incomplete: RTI interrupted"
        );
        assert_eq!(restored_chain.matches("RTI interrupted").count(), 1);

        let failed_recovery = CheckoutError::CampaignRecovered {
            err: Box::new(CheckoutError::WatchBoundaryDisconnected),
            record: PathBuf::from("target/verus-mutants/in-place-original.json"),
            recovery: RecoveryOutcome::Failed(Box::new(CheckoutError::RecoveryRecordMismatch)),
        };
        assert_eq!(
            failed_recovery.to_string(),
            "campaign failed; recovery failed: recovery record does not match the restored source; inspect target/verus-mutants/in-place-original.json if present before continuing"
        );
        let not_attempted = CheckoutError::CampaignRecovered {
            err: Box::new(CheckoutError::WatchDisconnected),
            record: PathBuf::from("target/verus-mutants/in-place-original.json"),
            recovery: RecoveryOutcome::NotAttempted,
        };
        assert_eq!(
            not_attempted.to_string(),
            "campaign failed; inspect target/verus-mutants/in-place-original.json if present before continuing"
        );
    }

    mod checkout_error {
        mod is_recoverable {
            use crate::checkout::{CheckoutError, CheckoutFailure, WatchBoundaryPhase};
            use std::io;

            #[test]
            fn returns_true_only_for_recoverable_supervision_variants() {
                assert!(
                    CheckoutError::Failure(CheckoutFailure::Superseded(String::from("edit")))
                        .is_recoverable()
                );
                assert!(CheckoutError::Interrupted.is_recoverable());
                assert!(CheckoutError::WatchBoundaryDeadlineOverflow.is_recoverable());
                let registration_err = CheckoutError::WatchBoundaryNoMarker {
                    phase: WatchBoundaryPhase::Registration,
                };
                let source_check_err = CheckoutError::WatchBoundaryNoMarker {
                    phase: WatchBoundaryPhase::SourceCheck,
                };
                assert!(registration_err.is_recoverable());
                assert!(source_check_err.is_recoverable());
                assert_eq!(
                    registration_err.to_string(),
                    "incomplete: filesystem watcher boundary: no marker after five attempts during registration"
                );
                assert_eq!(
                    source_check_err.to_string(),
                    "incomplete: filesystem watcher boundary: no marker after five attempts during source check"
                );
                assert!(CheckoutError::WatchBoundaryBacklogExceeded.is_recoverable());
                assert!(CheckoutError::WatchBoundaryDisconnected.is_recoverable());

                assert!(
                    !CheckoutError::Failure(CheckoutFailure::Incomplete(String::from("latched")))
                        .is_recoverable()
                );
                assert!(!CheckoutError::WatchDisconnected.is_recoverable());
                assert!(
                    !CheckoutError::ProcessCleanupFailed {
                        cleanup: Box::new(CheckoutError::Io(io::Error::other("reap"))),
                        err: Box::new(CheckoutError::Interrupted),
                    }
                    .is_recoverable()
                );
                assert!(!CheckoutError::Io(io::Error::other("io")).is_recoverable());
            }
        }
    }

    mod recovery_outcome {
        mod display {
            mod fmt {
                use crate::checkout::{CheckoutError, RecoveryOutcome};

                #[test]
                fn renders_restored_not_attempted_and_failed_outcomes() {
                    assert_eq!(
                        RecoveryOutcome::Restored.to_string(),
                        "; restored active mutant"
                    );
                    assert_eq!(RecoveryOutcome::NotAttempted.to_string(), "");
                    let failed =
                        RecoveryOutcome::Failed(Box::new(CheckoutError::RecoveryRecordMismatch));
                    assert_eq!(
                        failed.to_string(),
                        "; recovery failed: recovery record does not match the restored source"
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    mod checkout_error {
        mod is_recoverable {
            use crate::checkout::{
                CheckoutError, CheckoutFailure, WatchBoundaryPhase, test_support::cases,
            };
            use proptest::prelude::*;
            use std::io;

            proptest! {
                #![proptest_config(cases(16))]
                #[test]
                fn distinguishes_all_recoverable_variants_from_non_recoverable_errors(
                    detail in "[a-z0-9 :_-]{1,24}",
                ) {
                    let recoverable = [
                        CheckoutError::Failure(CheckoutFailure::Superseded(detail.clone())),
                        CheckoutError::Interrupted,
                        CheckoutError::WatchBoundaryDeadlineOverflow,
                        CheckoutError::WatchBoundaryNoMarker {
                            phase: WatchBoundaryPhase::Registration,
                        },
                        CheckoutError::WatchBoundaryNoMarker {
                            phase: WatchBoundaryPhase::SourceCheck,
                        },
                        CheckoutError::WatchBoundaryBacklogExceeded,
                        CheckoutError::WatchBoundaryDisconnected,
                    ];
                    for err in &recoverable {
                        prop_assert!(err.is_recoverable(), "expected recoverable: {err}");
                    }
                    let non_recoverable = [
                        CheckoutError::Failure(CheckoutFailure::Incomplete(detail.clone())),
                        CheckoutError::IncompleteSourceBytes {
                            detail: detail.clone(),
                        },
                        CheckoutError::WatchDisconnected,
                        CheckoutError::WatchBacklogExceeded,
                        CheckoutError::ProcessCleanupFailed {
                            cleanup: Box::new(CheckoutError::Io(io::Error::other(detail.clone()))),
                            err: Box::new(CheckoutError::Interrupted),
                        },
                        CheckoutError::Io(io::Error::other(detail)),
                    ];
                    for err in &non_recoverable {
                        prop_assert!(!err.is_recoverable(), "expected non-recoverable: {err}");
                    }
                }
            }
        }
    }

    mod recovery_outcome {
        mod display {
            mod fmt {
                use crate::checkout::{CheckoutError, RecoveryOutcome, test_support::cases};
                use proptest::prelude::*;
                use std::io;

                proptest! {
                    #![proptest_config(cases(16))]
                    #[test]
                    fn prefixes_failed_cause_with_recovery_failed(
                        detail in "[a-z0-9 :_-]{1,24}",
                    ) {
                        let outcome = RecoveryOutcome::Failed(Box::new(CheckoutError::Io(
                            io::Error::other(detail.clone()),
                        )));
                        prop_assert_eq!(
                            outcome.to_string(),
                            format!("; recovery failed: {detail}")
                        );
                        prop_assert_eq!(RecoveryOutcome::NotAttempted.to_string(), "");
                        prop_assert_eq!(
                            RecoveryOutcome::Restored.to_string(),
                            "; restored active mutant"
                        );
                    }
                }
            }
        }
    }
}
