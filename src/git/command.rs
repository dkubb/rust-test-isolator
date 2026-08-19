//! The argument-vector Git runner seam (ARCHITECTURE Section 6.1).
//!
//! The seam exists so the pure resolution mechanics can be exercised
//! without a subprocess and so no selector text can ever reach a
//! shell: a call is a slice of already validated arguments, and the
//! runner hands that slice to the operating system unchanged.
//!
//! A completed call is one of three outcomes rather than a status
//! integer a caller might forget to check. Success carries the
//! captured output; a non-zero exit carries its code, because
//! ARCHITECTURE Section 6.2 requires `merge-base --is-ancestor` to
//! distinguish exit one (not an ancestor, a refusal) from any greater
//! exit (an operational error); and a call killed by a signal carries
//! no code at all, so it can never be mistaken for a refusal.
//!
//! The process runner neutralizes inherited repository overrides and
//! global and system configuration. Removing `GIT_DIR`,
//! `GIT_WORK_TREE`, and `GIT_INDEX_FILE` keeps an inherited value from
//! redirecting the tool at another repository or corrupting the real
//! index. Neutralizing global and system configuration keeps the
//! recorded inputs a property of the repository rather than of the
//! developer's machine: a per-developer global ignore rule must not
//! decide whether a file on disk is executed source. The repository's
//! own configuration and its committed ignore rules still apply.

#![expect(
    clippy::implicit_return,
    reason = "the adapter uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible running is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the call lifecycle from outcome to runner to helper"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]
use crate::failure::FailureClass;
#[cfg(unix)]
use crate::model::repository::{Error as RepositoryError, RepositoryPath};
#[cfg(unix)]
use crate::model::task::FailedExit;
#[cfg(all(test, unix))]
use crate::process::CONFIGURED_ARTIFACT_LIMIT_BYTES;
use crate::process::{
    ArtifactCancellation, ArtifactCause, ArtifactRequest, Cancellation, CancellationCause,
    CancellationSnapshot, ChildExecution, ChildRequest, ChildResult,
    Completion as ProcessCompletion, Error as ProcessError, OwnedRootIdentity,
};
#[cfg(unix)]
use crate::process::{ArtifactResult, StdoutCapture};
use alloc::sync::Arc;
use core::cell::RefCell;
use core::error;
use core::fmt;
use core::num::NonZeroI32;
use std::io;
#[cfg(unix)]
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// The environment overrides removed from every spawned `git` so an
/// inherited value can never redirect the adapter at another
/// repository or at the repository's real index.
pub const REMOVED_VARIABLES: [&str; 3] = ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"];

/// The path handed to `GIT_CONFIG_GLOBAL` to neutralize the
/// developer's global configuration.
pub const NEUTRAL_CONFIG: &str = "/dev/null";

/// The largest complete output one Git child may produce.
#[cfg(all(test, unix))]
const OUTPUT_LIMIT_BYTES: u64 = CONFIGURED_ARTIFACT_LIMIT_BYTES;

/// The leaf receiving one Git child's complete standard output.
#[cfg(unix)]
const OUTPUT_ARTIFACT: &str = "stdout";

/// One failure while running a Git command.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the runner refusal set is closed by this module's contract: adding a refusal must break every match"
)]
#[derive(Debug, Clone)]
pub enum Error {
    /// Caller-owned cancellation closed one exact Git dispatch.
    Cancelled {
        /// The privately constructed shared lifecycle evidence.
        failure: GitCancellationFailure,
    },
    /// The command could not be started.
    Spawn {
        /// The argument vector that could not run.
        arguments: Vec<String>,
        /// The rendered operating-system failure.
        detail: String,
    },
    /// A command that had to succeed did not.
    Failed {
        /// The argument vector that failed.
        arguments: Vec<String>,
        /// The rendered completion.
        completion: String,
    },
    /// A command produced output outside UTF-8, which no Git value
    /// this adapter reads is allowed to be.
    Encoding {
        /// The argument vector whose output could not be decoded.
        arguments: Vec<String>,
    },
    /// The retained complete-output descriptor could not be read.
    DescriptorRead {
        /// The argument vector whose output could not be read.
        arguments: Vec<String>,
        /// The exact retained-descriptor refusal.
        source: Arc<io::Error>,
    },
    /// The invocation-owned artifact root could not be established.
    ArtifactRoot {
        /// The argument vector that could not run.
        arguments: Vec<String>,
        /// The exact descriptor-confinement refusal.
        source: Box<ArtifactCause>,
    },
    /// The owned child boundary could not complete.
    Process {
        /// The argument vector that could not complete.
        arguments: Vec<String>,
        /// The exact process or artifact refusal.
        source: Box<ProcessError>,
    },
    /// A Git child completed before its output projection refused.
    Observed {
        /// The inseparable logical invocation, request, child, artifact, and
        /// later projection refusal.
        failure: Box<GitCompletedFailure>,
    },
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the default inequality is exactly the negation of this closed equality"
)]
impl PartialEq for Error {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Cancelled {
                    failure: left_failure,
                },
                Self::Cancelled {
                    failure: right_failure,
                },
            ) => left_failure == right_failure,
            (
                Self::Spawn {
                    arguments: left_arguments,
                    detail: left_detail,
                },
                Self::Spawn {
                    arguments: right_arguments,
                    detail: right_detail,
                },
            ) => left_arguments == right_arguments && left_detail == right_detail,
            (
                Self::Failed {
                    arguments: left_arguments,
                    completion: left_completion,
                },
                Self::Failed {
                    arguments: right_arguments,
                    completion: right_completion,
                },
            ) => left_arguments == right_arguments && left_completion == right_completion,
            (
                Self::Encoding {
                    arguments: left_arguments,
                },
                Self::Encoding {
                    arguments: right_arguments,
                },
            ) => left_arguments == right_arguments,
            (
                Self::DescriptorRead {
                    arguments: left_arguments,
                    source: left_source,
                },
                Self::DescriptorRead {
                    arguments: right_arguments,
                    source: right_source,
                },
            ) => left_arguments == right_arguments && Arc::ptr_eq(left_source, right_source),
            (
                Self::ArtifactRoot {
                    arguments: left_arguments,
                    source: left_source,
                },
                Self::ArtifactRoot {
                    arguments: right_arguments,
                    source: right_source,
                },
            ) => left_arguments == right_arguments && left_source == right_source,
            (
                Self::Process {
                    arguments: left_arguments,
                    source: left_source,
                },
                Self::Process {
                    arguments: right_arguments,
                    source: right_source,
                },
            ) => left_arguments == right_arguments && left_source == right_source,
            (
                Self::Observed {
                    failure: left_failure,
                },
                Self::Observed {
                    failure: right_failure,
                },
            ) => left_failure == right_failure,
            _ => false,
        }
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the closed equality above is total over every error variant"
)]
impl Eq for Error {}

impl Error {
    /// The broad failure class this refusal belongs to.
    ///
    /// Every runner failure is an external-tool failure: the adapter
    /// asked Git a question and did not receive an answer it can use.
    #[inline]
    #[must_use]
    pub const fn class(&self) -> FailureClass {
        FailureClass::Tooling
    }
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled { failure } => write!(
                f,
                "git {} was cancelled after {}",
                rendered(failure.arguments()),
                failure.cause()
            ),
            Self::Spawn { arguments, detail } => {
                write!(f, "git {} could not run: {detail}", rendered(arguments))
            }
            Self::Failed {
                arguments,
                completion,
            } => write!(f, "git {} {completion}", rendered(arguments)),
            Self::Encoding { arguments } => write!(
                f,
                "git {} produced output outside UTF-8",
                rendered(arguments)
            ),
            Self::DescriptorRead { arguments, .. } => write!(
                f,
                "git {} could not read its complete output",
                rendered(arguments)
            ),
            Self::ArtifactRoot { arguments, .. } => write!(
                f,
                "git {} could not establish its artifact root",
                rendered(arguments)
            ),
            Self::Process { arguments, .. } => write!(
                f,
                "git {} could not complete its owned child",
                rendered(arguments)
            ),
            Self::Observed { failure } => write!(f, "{failure}"),
        }
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the provided defaults for the remaining methods are correct for this error"
)]
impl error::Error for Error {
    #[inline]
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::DescriptorRead { source, .. } => Some(source.as_ref()),
            Self::Observed { failure } => Some(failure),
            Self::Process { source, .. } => Some(source.as_ref()),
            Self::Cancelled { .. }
            | Self::ArtifactRoot { .. }
            | Self::Spawn { .. }
            | Self::Failed { .. }
            | Self::Encoding { .. } => None,
        }
    }
}

/// The Git-side projection that rejected one naturally completed child.
///
/// This is deliberately a closed, typed domain rather than an arbitrary
/// string label. The ordinary module error still travels through its normal
/// typed return path; this value tells terminal evidence which projection
/// owned the exact child observation.
#[expect(
    clippy::exhaustive_enums,
    reason = "the pre-plan Git projections are a closed architectural set"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitProjectionCause {
    /// The command boundary could not project a completed child or artifact.
    Command {
        /// The exact ordinary command refusal.
        source: Box<Error>,
    },
    /// Repository snapshot acquisition rejected completed Git output.
    Snapshot {
        /// The exact class of the typed snapshot refusal.
        class: FailureClass,
        /// The exact typed snapshot refusal rendered at its owner boundary.
        detail: String,
    },
    /// Selector dispatch rejected completed Git output.
    Resolve {
        /// The exact class of the typed resolution refusal.
        class: FailureClass,
        /// The exact typed resolution refusal rendered at its owner boundary.
        detail: String,
    },
    /// Diff normalization rejected completed Git output.
    Normalize {
        /// The exact class of the typed normalization refusal.
        class: FailureClass,
        /// The exact typed normalization refusal rendered at its owner boundary.
        detail: String,
    },
    /// Source lookup or reading rejected completed Git output.
    SourceRead {
        /// The exact class of the typed source-read refusal.
        class: FailureClass,
        /// The exact typed source-read refusal rendered at its owner boundary.
        detail: String,
    },
}

impl GitProjectionCause {
    /// The broad failure class owned by this projection.
    #[inline]
    #[must_use]
    pub const fn class(&self) -> FailureClass {
        match self {
            Self::Command { source } => source.class(),
            Self::Snapshot { class, .. }
            | Self::Resolve { class, .. }
            | Self::Normalize { class, .. }
            | Self::SourceRead { class, .. } => *class,
        }
    }

    /// The stable projection name used by evidence presentation.
    #[inline]
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Command { .. } => "command",
            Self::Snapshot { .. } => "snapshot",
            Self::Resolve { .. } => "resolve",
            Self::Normalize { .. } => "normalize",
            Self::SourceRead { .. } => "source_read",
        }
    }
}

impl fmt::Display for GitProjectionCause {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Command { source } => write!(f, "{source}"),
            Self::Snapshot { detail, .. }
            | Self::Resolve { detail, .. }
            | Self::Normalize { detail, .. }
            | Self::SourceRead { detail, .. } => f.write_str(detail),
        }
    }
}

/// Exact evidence for a refusal projected after one Git child completed.
///
/// Every field and the constructor are private. Public callers can inspect a
/// carrier authored by the Git boundary but cannot manufacture a request,
/// child, or artifact association of their own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitCompletedFailure {
    /// The exact logical invocation before process-runner decoration.
    invocation: GitInvocation,
    /// The exact bounded artifact request admitted to the process boundary.
    request: ArtifactRequest,
    /// The naturally completed child's unchanged bounded observation.
    child: ChildResult,
    /// The proven-complete standard-output artifact size.
    artifact_total_bytes: u64,
    /// The later source-owned projection refusal.
    cause: GitProjectionCause,
}

/// Exact source-authored evidence for one naturally successful Git child.
///
/// Fields and production construction remain private, so callers can carry
/// the observation attached by the Git boundary but cannot associate an
/// arbitrary request or child with source bytes of their own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitCompletedSuccess {
    /// The exact logical invocation before process-runner decoration.
    invocation: GitInvocation,
    /// The exact bounded artifact request admitted to the process boundary.
    request: ArtifactRequest,
    /// The naturally successful child's unchanged bounded observation.
    child: ChildResult,
    /// The proven-complete standard-output artifact size.
    artifact_total_bytes: u64,
}

impl GitCompletedSuccess {
    /// Builds one deterministic successful carrier for owner-local tests.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn for_test(
        index_file: Option<PathBuf>,
        arguments: Vec<String>,
        request: ArtifactRequest,
        child: ChildResult,
        artifact_total_bytes: u64,
    ) -> Self {
        let invocation = match index_file {
            None => GitInvocation::Repository { arguments },
            Some(owned_index) => GitInvocation::Indexed {
                index_file: owned_index,
                arguments,
            },
        };
        Self {
            invocation,
            request,
            child,
            artifact_total_bytes,
        }
    }

    /// The exact logical Git argument vector.
    #[inline]
    #[must_use]
    pub fn arguments(&self) -> &[String] {
        self.invocation.arguments()
    }

    /// The invocation-owned index path, only for indexed dispatch.
    #[inline]
    #[must_use]
    pub fn index_file(&self) -> Option<&Path> {
        self.invocation.index_file()
    }

    /// The exact bounded artifact request admitted for this Git child.
    #[inline]
    #[must_use]
    pub const fn request(&self) -> &ArtifactRequest {
        &self.request
    }

    /// The naturally successful child's bounded result.
    #[inline]
    #[must_use]
    pub const fn child(&self) -> &ChildResult {
        &self.child
    }

    /// The complete standard-output byte count proven by the artifact seam.
    #[inline]
    #[must_use]
    pub const fn artifact_total_bytes(&self) -> u64 {
        self.artifact_total_bytes
    }
}

impl GitCompletedFailure {
    /// Builds one deterministic completed-projection carrier for pipeline
    /// presentation tests without exposing production construction authority.
    #[cfg(test)]
    #[expect(
        clippy::single_call_fn,
        reason = "one pipeline presentation fixture constructs exact completed Git evidence"
    )]
    #[inline]
    #[must_use]
    pub(crate) fn for_test(
        index_file: Option<PathBuf>,
        arguments: Vec<String>,
        request: ArtifactRequest,
        child: ChildResult,
        artifact_total_bytes: u64,
        cause: GitProjectionCause,
    ) -> Self {
        let invocation = match index_file {
            None => GitInvocation::Repository { arguments },
            Some(owned_index) => GitInvocation::Indexed {
                index_file: owned_index,
                arguments,
            },
        };
        Self {
            invocation,
            request,
            child,
            artifact_total_bytes,
            cause,
        }
    }

    /// The exact logical Git argument vector.
    #[inline]
    #[must_use]
    pub fn arguments(&self) -> &[String] {
        self.invocation.arguments()
    }

    /// The invocation-owned index path, only for indexed dispatch.
    #[inline]
    #[must_use]
    pub fn index_file(&self) -> Option<&Path> {
        self.invocation.index_file()
    }

    /// The exact bounded artifact request admitted for this Git child.
    #[inline]
    #[must_use]
    pub const fn request(&self) -> &ArtifactRequest {
        &self.request
    }

    /// The naturally completed child's bounded result.
    #[inline]
    #[must_use]
    pub const fn child(&self) -> &ChildResult {
        &self.child
    }

    /// The complete standard-output byte count proven by the artifact seam.
    #[inline]
    #[must_use]
    pub const fn artifact_total_bytes(&self) -> u64 {
        self.artifact_total_bytes
    }

    /// The exact typed Git projection that rejected the completed result.
    #[inline]
    #[must_use]
    pub const fn projection_cause(&self) -> &GitProjectionCause {
        &self.cause
    }
}

impl fmt::Display for GitCompletedFailure {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "git {} completed before {} projection refused: {}",
            rendered(self.arguments()),
            self.cause.name(),
            self.cause
        )
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the provided source is the exact later Git projection refusal"
)]
impl error::Error for GitCompletedFailure {
    #[inline]
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match &self.cause {
            GitProjectionCause::Command { source } => Some(source.as_ref()),
            GitProjectionCause::Snapshot { .. }
            | GitProjectionCause::Resolve { .. }
            | GitProjectionCause::Normalize { .. }
            | GitProjectionCause::SourceRead { .. } => None,
        }
    }
}

/// The rendered argument vector used in diagnostics.
fn rendered(arguments: &[String]) -> String {
    arguments.join(" ")
}

/// One completed Git call.
///
/// The three outcomes are distinct because ARCHITECTURE Section 6.2
/// gives them distinct meanings: a refusal carries the exit code the
/// ancestry probe reads, and a signalled call carries none, so it can
/// never be read as a refusal.
#[expect(
    clippy::exhaustive_enums,
    reason = "a completed call succeeded, exited non-zero, or was signalled: a fourth case must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Completion {
    /// The call exited zero; the captured standard output follows
    /// exactly as Git wrote it, because a blob's trailing newline is
    /// part of the source the parser and the line table read.
    Succeeded {
        /// The verbatim standard output.
        stdout: String,
    },
    /// The call exited non-zero.
    Refused {
        /// The exit code, which is never zero.
        code: NonZeroI32,
        /// The captured standard error, with trailing newlines
        /// removed.
        stderr: String,
    },
    /// The call was terminated by a signal, so it carries no exit
    /// code. This is always an operational failure.
    Signalled,
}

impl fmt::Display for Completion {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Succeeded { .. } => f.write_str("succeeded"),
            Self::Refused { code, stderr } => write!(f, "exited {code}: {stderr}"),
            Self::Signalled => f.write_str("was terminated by a signal"),
        }
    }
}

/// One affine result from the cancellable Git dispatch boundary.
///
/// Construction and exact cancellation evidence stay private. Public callers
/// can distinguish completion from cancellation and borrow the completed Git
/// outcome without gaining authority to fabricate cancellation evidence.
///
/// The carrier is affine and cannot be duplicated:
///
/// ```compile_fail
/// use rust_test_isolator::git::command::CancellableGitExecution;
///
/// fn duplicate(execution: CancellableGitExecution) {
///     let _duplicate = execution.clone();
/// }
/// ```
///
/// Its private representation cannot be destructured by callers:
///
/// ```compile_fail
/// use rust_test_isolator::git::command::CancellableGitExecution;
///
/// fn unwrap(execution: CancellableGitExecution) {
///     let CancellableGitExecution(_private) = execution;
/// }
/// ```
#[derive(Debug)]
pub struct CancellableGitExecution(ChildExecution<CompletedGit, GitCancellation>);

impl CancellableGitExecution {
    /// Whether cancellation prevented this exact Git dispatch.
    #[inline]
    #[must_use]
    pub const fn is_cancelled(&self) -> bool {
        matches!(self.0, ChildExecution::Cancelled(_))
    }

    /// The completed Git outcome, absent only when cancellation won.
    #[inline]
    #[must_use]
    pub const fn completed(&self) -> Option<&Completion> {
        match &self.0 {
            ChildExecution::Completed(completed) => Some(&completed.completion),
            ChildExecution::Cancelled(_cancelled) => None,
        }
    }

    /// Consumes the affine boundary into its exact owner-local state.
    #[inline]
    fn into_inner(self) -> ChildExecution<CompletedGit, GitCancellation> {
        self.0
    }
}

/// One completed Git outcome and its optional source-authored artifact proof.
#[derive(Debug)]
struct CompletedGit {
    /// The ordinary Git completion returned to existing callers.
    completion: Completion,
    /// Exact bounded evidence, present only for the owned artifact boundary.
    evidence: Option<CompletedGitEvidence>,
}

impl CompletedGit {
    /// Wraps a completion from a runner that does not own artifact evidence.
    #[inline]
    #[must_use]
    const fn unobserved(completion: Completion) -> Self {
        Self {
            completion,
            evidence: None,
        }
    }
}

/// Exact completed-child evidence before a later projection has a cause.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CompletedGitEvidence {
    /// The logical invocation without process-runner decoration.
    invocation: GitInvocation,
    /// The exact bounded artifact request.
    request: ArtifactRequest,
    /// The naturally completed bounded child result.
    child: ChildResult,
    /// The proven-complete output size.
    artifact_total_bytes: u64,
}

impl CompletedGitEvidence {
    /// Projects one cloneable successful carrier without exposing its
    /// constructor.
    #[inline]
    #[must_use]
    #[expect(
        clippy::single_call_fn,
        reason = "the named projection makes successful-child construction auditable at its sole owner"
    )]
    fn succeeded(&self) -> Option<GitCompletedSuccess> {
        match self.child.completion {
            ProcessCompletion::Succeeded => Some(GitCompletedSuccess {
                invocation: self.invocation.clone(),
                request: self.request.clone(),
                child: self.child.clone(),
                artifact_total_bytes: self.artifact_total_bytes,
            }),
            ProcessCompletion::Failed { .. } => None,
        }
    }

    /// Attaches the exact later refusal without exposing a public constructor.
    #[inline]
    #[must_use]
    fn refused(self, cause: GitProjectionCause) -> GitCompletedFailure {
        GitCompletedFailure {
            invocation: self.invocation,
            request: self.request,
            child: self.child,
            artifact_total_bytes: self.artifact_total_bytes,
            cause,
        }
    }
}

/// Shared exact evidence for one Git dispatch closed by cancellation.
///
/// Construction remains private. Clones retain one source identity, so a
/// public error can preserve the evidence without duplicating its affine
/// descriptor-backed state.
#[derive(Debug, Clone)]
pub struct GitCancellationFailure(Arc<GitCancellation>);

impl GitCancellationFailure {
    /// Builds one deterministic source carrier for direct pipeline-owner tests.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn for_test(
        index_file: Option<PathBuf>,
        arguments: Vec<String>,
        snapshot: CancellationSnapshot,
        artifact: Option<ArtifactCancellation>,
    ) -> Self {
        let invocation = match index_file {
            None => GitInvocation::Repository { arguments },
            Some(owned_index) => GitInvocation::Indexed {
                index_file: owned_index,
                arguments,
            },
        };
        let cancellation = match artifact {
            None => GitCancellation::BoundaryBeforeStart {
                invocation,
                snapshot,
            },
            Some(evidence) => GitCancellation::ProcessBacked {
                invocation,
                snapshot,
                evidence: Box::new(evidence),
            },
        };
        Self(Arc::new(cancellation))
    }

    /// The exact logical Git argument vector.
    #[inline]
    #[must_use]
    pub fn arguments(&self) -> &[String] {
        self.0.invocation().arguments()
    }

    /// The invocation-owned index path, only for indexed dispatch.
    #[inline]
    #[must_use]
    pub fn index_file(&self) -> Option<&Path> {
        self.0.invocation().index_file()
    }

    /// The stable cancellation wording for the outer Git error.
    #[expect(
        clippy::unreachable,
        reason = "private construction admits only closed cancellation evidence"
    )]
    #[inline]
    #[must_use]
    fn cause(&self) -> &'static str {
        match self.snapshot() {
            CancellationSnapshot::Requested(CancellationCause::FailFast) => {
                "fail-fast cancellation"
            }
            CancellationSnapshot::Requested(CancellationCause::Interrupt) => "interruption",
            CancellationSnapshot::Poisoned => "poisoned cancellation authority",
            CancellationSnapshot::Open => {
                unreachable!("Git cancellation evidence requires a closed snapshot")
            }
        }
    }

    /// The exact cancellation snapshot authored by the dispatch boundary.
    #[inline]
    #[must_use]
    pub(crate) fn snapshot(&self) -> CancellationSnapshot {
        self.0.snapshot()
    }

    /// Process-backed artifact evidence, absent only at the outer boundary.
    #[inline]
    #[must_use]
    pub(crate) fn artifact(&self) -> Option<&ArtifactCancellation> {
        self.0.artifact()
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "shared cancellation failures are equal only when they retain one source"
)]
impl PartialEq for GitCancellationFailure {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the marker adds no behavior to shared cancellation identity"
)]
impl Eq for GitCancellationFailure {}

/// The exact Git invocation whose admission cancellation closed.
#[derive(Debug, Clone, PartialEq, Eq)]
enum GitInvocation {
    /// One call using the repository's ordinary index.
    Repository {
        /// The exact argument vector.
        arguments: Vec<String>,
    },
    /// One call using the invocation-owned index.
    Indexed {
        /// The exact invocation-owned index path.
        index_file: PathBuf,
        /// The exact argument vector.
        arguments: Vec<String>,
    },
}

impl GitInvocation {
    /// The exact logical argument vector.
    #[inline]
    #[must_use]
    fn arguments(&self) -> &[String] {
        match self {
            Self::Repository { arguments } | Self::Indexed { arguments, .. } => arguments,
        }
    }

    /// The invocation-owned index path, only for indexed dispatch.
    #[inline]
    #[must_use]
    fn index_file(&self) -> Option<&Path> {
        match self {
            Self::Repository { .. } => None,
            Self::Indexed { index_file, .. } => Some(index_file),
        }
    }
}

/// Exact private evidence for one Git dispatch closed by cancellation.
#[derive(Debug)]
enum GitCancellation {
    /// Cancellation closed the generic runner boundary before dispatch.
    BoundaryBeforeStart {
        /// The exact dispatch inputs.
        invocation: GitInvocation,
        /// The one atomic cause observation that closed admission.
        snapshot: CancellationSnapshot,
    },
    /// Cancellation was constructively returned by the owned process.
    ProcessBacked {
        /// The exact dispatch inputs.
        invocation: GitInvocation,
        /// The one atomic cause observation after lifecycle return.
        snapshot: CancellationSnapshot,
        /// The unchanged root, child, partial, and budget evidence.
        evidence: Box<ArtifactCancellation>,
    },
}

impl GitCancellation {
    /// The exact logical dispatch inputs.
    #[inline]
    #[must_use]
    const fn invocation(&self) -> &GitInvocation {
        match self {
            Self::BoundaryBeforeStart { invocation, .. }
            | Self::ProcessBacked { invocation, .. } => invocation,
        }
    }

    /// The source-authored cancellation snapshot.
    #[inline]
    #[must_use]
    const fn snapshot(&self) -> CancellationSnapshot {
        match self {
            Self::BoundaryBeforeStart { snapshot, .. } | Self::ProcessBacked { snapshot, .. } => {
                *snapshot
            }
        }
    }

    /// Process-backed evidence, absent only before the configured boundary.
    #[inline]
    #[must_use]
    fn artifact(&self) -> Option<&ArtifactCancellation> {
        match self {
            Self::BoundaryBeforeStart { .. } => None,
            Self::ProcessBacked { evidence, .. } => Some(evidence.as_ref()),
        }
    }
}

/// The Git process boundary.
///
/// Implementations receive already validated argument vectors and
/// return one completed call. Nothing else about the process is
/// exposed, so no caller can add a shell, a working directory, or an
/// environment variable of its own.
pub trait Runner: fmt::Debug {
    /// Runs one argument vector in the repository.
    ///
    /// # Errors
    ///
    /// Returns an error when the command cannot start or its output
    /// lies outside UTF-8.
    fn run(&self, arguments: &[&str]) -> Result<Completion, Error>;

    /// Dispatches one argument vector unless cancellation already closed
    /// admission at this boundary.
    ///
    /// The default takes one atomic cancellation snapshot. An open snapshot
    /// delegates once to [`Self::run`]; a requested or poisoned snapshot
    /// returns exact before-start evidence without calling the runner.
    /// Process-owning interruption of an admitted Git child is a stronger
    /// implementation responsibility and is not claimed by this default.
    ///
    /// # Errors
    ///
    /// Returns an error under the same conditions as [`Self::run`].
    #[inline]
    fn run_cancellable(
        &self,
        arguments: &[&str],
        cancellation: &Cancellation,
    ) -> Result<CancellableGitExecution, Error> {
        let snapshot = cancellation.snapshot();
        if snapshot != CancellationSnapshot::Open {
            return Ok(CancellableGitExecution(ChildExecution::Cancelled(
                GitCancellation::BoundaryBeforeStart {
                    invocation: GitInvocation::Repository {
                        arguments: owned(arguments),
                    },
                    snapshot,
                },
            )));
        }
        self.run(arguments)
            .map(CompletedGit::unobserved)
            .map(ChildExecution::Completed)
            .map(CancellableGitExecution)
    }

    /// Runs one argument vector against an invocation-owned index file
    /// instead of the repository's real index.
    ///
    /// # Errors
    ///
    /// Returns an error under the same conditions as [`Runner::run`].
    fn run_with_index(&self, index_file: &Path, arguments: &[&str]) -> Result<Completion, Error>;

    /// Retains the exact most recent completed child when a later Git
    /// projection rejects it.
    ///
    /// Runners without an owned artifact boundary have no evidence to attach
    /// and deliberately do nothing. The invocation-bound cancellable runner
    /// overrides this hook and authors the non-fabricable carrier.
    #[inline]
    fn observe_completed(&self, _cause: GitProjectionCause) {}

    /// Clones the exact most recent successful owned Git child, when this
    /// runner is bound to source-authored artifact evidence.
    #[inline]
    #[must_use]
    fn completed_success(&self) -> Option<GitCompletedSuccess> {
        None
    }

    /// Discards any completed child before entering an unrelated fallible
    /// boundary that cannot legitimately project that child.
    #[inline]
    fn discard_completed(&self) {}

    /// Dispatches one indexed argument vector unless cancellation already
    /// closed admission at this boundary.
    ///
    /// The default has the same single-snapshot and natural-completion
    /// semantics as [`Self::run_cancellable`].
    ///
    /// # Errors
    ///
    /// Returns an error under the same conditions as [`Self::run_with_index`].
    #[inline]
    fn run_with_index_cancellable(
        &self,
        index_file: &Path,
        arguments: &[&str],
        cancellation: &Cancellation,
    ) -> Result<CancellableGitExecution, Error> {
        let snapshot = cancellation.snapshot();
        if snapshot != CancellationSnapshot::Open {
            return Ok(CancellableGitExecution(ChildExecution::Cancelled(
                GitCancellation::BoundaryBeforeStart {
                    invocation: GitInvocation::Indexed {
                        index_file: index_file.to_path_buf(),
                        arguments: owned(arguments),
                    },
                    snapshot,
                },
            )));
        }
        self.run_with_index(index_file, arguments)
            .map(CompletedGit::unobserved)
            .map(ChildExecution::Completed)
            .map(CancellableGitExecution)
    }
}

/// One private Git seam bound to an invocation's cancellation authority.
///
/// The first exact cancellation remains sticky across the multi-command Git
/// stage. Retaining it here lets the pipeline report the source-authored
/// cancellation even when a caller subsequently attempts another read.
#[derive(Debug)]
pub(crate) struct CancellableRunner<'runner> {
    /// The configured process boundary for every Git call.
    runner: &'runner dyn Runner,
    /// The caller-owned authority shared by the whole invocation.
    cancellation: &'runner Cancellation,
    /// The first exact cancellation, never overwritten by later reads.
    cancelled: RefCell<Option<GitCancellationFailure>>,
    /// The most recent naturally completed owned Git child.
    completed: RefCell<Option<CompletedGitEvidence>>,
    /// The first later refusal paired constructively with that completion.
    observed: RefCell<Option<GitCompletedFailure>>,
}

impl<'runner> CancellableRunner<'runner> {
    /// Binds one configured runner to the exact caller-owned authority.
    #[cfg_attr(
        not(test),
        expect(
            clippy::single_call_fn,
            reason = "the pipeline first use binds its exact configured Git boundary"
        )
    )]
    #[inline]
    #[must_use]
    pub(crate) const fn new(
        runner: &'runner dyn Runner,
        cancellation: &'runner Cancellation,
    ) -> Self {
        Self {
            runner,
            cancellation,
            cancelled: RefCell::new(None),
            completed: RefCell::new(None),
            observed: RefCell::new(None),
        }
    }

    /// Borrows the first exact cancellation as shared immutable evidence.
    #[inline]
    #[must_use]
    pub(crate) fn cancellation_failure(&self) -> Option<GitCancellationFailure> {
        self.cancelled.borrow().clone()
    }

    /// Borrows the first completed-child projection failure.
    #[inline]
    #[must_use]
    pub(crate) fn completed_failure(&self) -> Option<GitCompletedFailure> {
        self.observed.borrow().clone()
    }

    /// Projects one affine cancellable execution through the sticky carrier.
    fn finish(&self, execution: CancellableGitExecution) -> Result<Completion, Error> {
        match execution.into_inner() {
            ChildExecution::Completed(completed) => {
                *self.completed.borrow_mut() = completed.evidence;
                Ok(completed.completion)
            }
            ChildExecution::Cancelled(cancelled) => {
                let failure = GitCancellationFailure(Arc::new(cancelled));
                let mut first = self.cancelled.borrow_mut();
                let retained = first.get_or_insert_with(|| failure.clone()).clone();
                Err(Error::Cancelled { failure: retained })
            }
        }
    }

    /// Projects one runner result while retaining completed-artifact refusal
    /// evidence that arose before the ordinary completion model existed.
    fn finish_result(
        &self,
        result: Result<CancellableGitExecution, Error>,
    ) -> Result<Completion, Error> {
        match result {
            Ok(execution) => self.finish(execution),
            Err(Error::Observed { failure }) => {
                let retained = (*failure).clone();
                if self.observed.borrow().is_none() {
                    *self.observed.borrow_mut() = Some(retained);
                }
                Err(Error::Observed { failure })
            }
            Err(source) => Err(source),
        }
    }

    /// Returns the first cancellation before any later Git dispatch.
    fn sticky_refusal(&self) -> Option<Error> {
        self.cancellation_failure()
            .map(|failure| Error::Cancelled { failure })
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the private adapter exposes only ordinary sticky Git reads to the pipeline"
)]
impl Runner for CancellableRunner<'_> {
    #[inline]
    fn run(&self, arguments: &[&str]) -> Result<Completion, Error> {
        if let Some(refusal) = self.sticky_refusal() {
            return Err(refusal);
        }
        *self.completed.borrow_mut() = None;
        self.finish_result(self.runner.run_cancellable(arguments, self.cancellation))
    }

    #[inline]
    fn run_with_index(&self, index_file: &Path, arguments: &[&str]) -> Result<Completion, Error> {
        if let Some(refusal) = self.sticky_refusal() {
            return Err(refusal);
        }
        *self.completed.borrow_mut() = None;
        self.finish_result(self.runner.run_with_index_cancellable(
            index_file,
            arguments,
            self.cancellation,
        ))
    }

    #[inline]
    fn observe_completed(&self, cause: GitProjectionCause) {
        if self.observed.borrow().is_some() {
            return;
        }
        if let Some(evidence) = self.completed.borrow_mut().take() {
            *self.observed.borrow_mut() = Some(evidence.refused(cause));
        }
    }

    #[inline]
    fn completed_success(&self) -> Option<GitCompletedSuccess> {
        self.completed
            .borrow()
            .as_ref()
            .and_then(CompletedGitEvidence::succeeded)
    }

    #[inline]
    fn discard_completed(&self) {
        *self.completed.borrow_mut() = None;
    }
}

/// The real Git process runner.
#[derive(Debug, Clone)]
pub struct ProcessRunner {
    /// A directory inside the repository every call runs from.
    directory: PathBuf,
    /// The invocation-owned parent for cancellable Git artifacts.
    artifact_root: Option<Arc<OwnedRootIdentity>>,
}

#[expect(
    clippy::missing_trait_methods,
    reason = "runner equality must retain exact root-capability identity"
)]
impl PartialEq for ProcessRunner {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.directory == other.directory
            && match (&self.artifact_root, &other.artifact_root) {
                (Some(left), Some(right)) => Arc::ptr_eq(left, right),
                (None, None) => true,
                (Some(_), None) | (None, Some(_)) => false,
            }
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the marker method adds no behavior to exact capability equality"
)]
impl Eq for ProcessRunner {}

impl ProcessRunner {
    /// Builds a runner that issues every call from `directory`.
    #[inline]
    #[must_use]
    pub const fn new(directory: PathBuf) -> Self {
        Self {
            directory,
            artifact_root: None,
        }
    }

    /// Builds one runner under an invocation-owned artifact root.
    #[cfg_attr(
        not(test),
        expect(
            clippy::single_call_fn,
            reason = "the pipeline first use constructs the sole invocation-owned Git runner"
        )
    )]
    #[inline]
    #[must_use]
    pub(crate) const fn with_artifact_root(
        directory: PathBuf,
        artifact_root: Arc<OwnedRootIdentity>,
    ) -> Self {
        Self {
            directory,
            artifact_root: Some(artifact_root),
        }
    }

    /// The directory every call runs from.
    #[inline]
    #[must_use]
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// Builds the deterministic `git` invocation every call uses.
    fn command(&self, arguments: &[&str]) -> Command {
        let mut command = Command::new("git");
        command.arg("-C").arg(&self.directory).args(arguments);
        for variable in REMOVED_VARIABLES {
            command.env_remove(variable);
        }
        command
            .env("GIT_CONFIG_GLOBAL", NEUTRAL_CONFIG)
            .env("GIT_CONFIG_NOSYSTEM", "1");
        command
    }

    /// Runs one prepared command and classifies its completion.
    fn capture(command: &mut Command, arguments: &[&str]) -> Result<Completion, Error> {
        let output = command.output().map_err(|source| Error::Spawn {
            arguments: owned(arguments),
            detail: source.to_string(),
        })?;
        Self::classify(output, arguments)
    }

    /// Classifies one already captured process output.
    #[cfg_attr(
        not(test),
        expect(
            clippy::single_call_fn,
            reason = "the classifier is a process-result seam exercised without signalling this test process"
        )
    )]
    fn classify(output: Output, arguments: &[&str]) -> Result<Completion, Error> {
        let Some(code) = output.status.code() else {
            return Ok(Completion::Signalled);
        };
        let Some(refused) = NonZeroI32::new(code) else {
            let stdout = String::from_utf8(output.stdout).map_err(|_error| Error::Encoding {
                arguments: owned(arguments),
            })?;
            return Ok(Completion::Succeeded { stdout });
        };
        Ok(Completion::Refused {
            code: refused,
            stderr: trimmed(&String::from_utf8_lossy(&output.stderr)),
        })
    }

    /// Runs one Git child through the bounded owned-process boundary.
    #[cfg(unix)]
    #[expect(
        clippy::return_and_then,
        reason = "the branch-free chain preserves each exact pre-child refusal"
    )]
    fn capture_cancellable(
        &self,
        artifact_root: &OwnedRootIdentity,
        index_file: Option<&Path>,
        arguments: &[&str],
        cancellation: &Cancellation,
    ) -> Result<CancellableGitExecution, Error> {
        artifact_root
            .create_artifact_executor()
            .map_err(|source| Error::ArtifactRoot {
                arguments: owned(arguments),
                source: Box::new(source),
            })
            .and_then(|executor| {
                let limit = executor.aggregate_limit();
                output_artifact(OUTPUT_ARTIFACT, arguments).map(|stdout| (executor, limit, stdout))
            })
            .and_then(|(executor, limit, stdout)| {
                let invocation = git_invocation(index_file, arguments);
                let request =
                    executor.request(self.child_request(index_file, arguments), stdout, limit);
                match executor
                    .execute_artifact_cancellable(&request, cancellation)
                    .map_err(|source| Error::Process {
                        arguments: owned(arguments),
                        source: Box::new(source),
                    })? {
                    ChildExecution::Completed(result) => {
                        complete_artifact(&request, invocation, &result, arguments)
                    }
                    ChildExecution::Cancelled(evidence) => Ok(CancellableGitExecution(
                        ChildExecution::Cancelled(GitCancellation::ProcessBacked {
                            invocation,
                            snapshot: cancellation.snapshot(),
                            evidence: Box::new(evidence),
                        }),
                    )),
                }
            })
    }

    /// Refuses configured artifact execution where confinement is absent.
    #[cfg(not(unix))]
    fn capture_cancellable(
        &self,
        _artifact_root: &OwnedRootIdentity,
        _index_file: Option<&Path>,
        arguments: &[&str],
        _cancellation: &Cancellation,
    ) -> Result<CancellableGitExecution, Error> {
        Err(Error::ArtifactRoot {
            arguments: owned(arguments),
            source: Box::new(ArtifactCause::UnsupportedPlatform {
                operation: "execute complete Git artifact",
            }),
        })
    }

    /// Describes one configured Git child without ambient redirection.
    #[cfg(unix)]
    fn child_request(&self, index_file: Option<&Path>, arguments: &[&str]) -> ChildRequest {
        let mut environment = vec![
            ("GIT_CONFIG_GLOBAL".to_owned(), NEUTRAL_CONFIG.to_owned()),
            ("GIT_CONFIG_NOSYSTEM".to_owned(), "1".to_owned()),
        ];
        if let Some(owned_index) = index_file {
            environment.push((
                "GIT_INDEX_FILE".to_owned(),
                owned_index.to_string_lossy().into_owned(),
            ));
        }
        let mut child_arguments = vec![
            "-C".to_owned(),
            self.directory.to_string_lossy().into_owned(),
        ];
        child_arguments.extend(arguments.iter().map(|argument| (*argument).to_owned()));
        ChildRequest {
            program: "git".to_owned(),
            arguments: child_arguments,
            directory: self.directory.clone(),
            environment,
            stdout_capture: StdoutCapture::Diagnostic,
        }
    }
}

/// Parses the fixed complete-output leaf into its traversal-safe type.
#[cfg(unix)]
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "tests also exercise each pre-child refusal directly"
    )
)]
fn output_artifact(text: &str, arguments: &[&str]) -> Result<RepositoryPath, Error> {
    RepositoryPath::parse(text).map_err(|source: RepositoryError| Error::Spawn {
        arguments: owned(arguments),
        detail: format!("the complete-output leaf is invalid: {source}"),
    })
}

#[expect(
    clippy::missing_trait_methods,
    reason = "a bare process runner intentionally uses the no-evidence defaults; the invocation-bound wrapper owns projection state"
)]
impl Runner for ProcessRunner {
    #[inline]
    fn run(&self, arguments: &[&str]) -> Result<Completion, Error> {
        Self::capture(&mut self.command(arguments), arguments)
    }

    #[inline]
    fn run_cancellable(
        &self,
        arguments: &[&str],
        cancellation: &Cancellation,
    ) -> Result<CancellableGitExecution, Error> {
        let snapshot = cancellation.snapshot();
        if snapshot != CancellationSnapshot::Open {
            return Ok(CancellableGitExecution(ChildExecution::Cancelled(
                GitCancellation::BoundaryBeforeStart {
                    invocation: git_invocation(None, arguments),
                    snapshot,
                },
            )));
        }
        self.artifact_root.as_ref().map_or_else(
            || {
                self.run(arguments)
                    .map(CompletedGit::unobserved)
                    .map(ChildExecution::Completed)
                    .map(CancellableGitExecution)
            },
            |artifact_root| self.capture_cancellable(artifact_root, None, arguments, cancellation),
        )
    }

    #[inline]
    fn run_with_index(&self, index_file: &Path, arguments: &[&str]) -> Result<Completion, Error> {
        let mut command = self.command(arguments);
        command.env("GIT_INDEX_FILE", index_file);
        Self::capture(&mut command, arguments)
    }

    #[inline]
    fn run_with_index_cancellable(
        &self,
        index_file: &Path,
        arguments: &[&str],
        cancellation: &Cancellation,
    ) -> Result<CancellableGitExecution, Error> {
        let snapshot = cancellation.snapshot();
        if snapshot != CancellationSnapshot::Open {
            return Ok(CancellableGitExecution(ChildExecution::Cancelled(
                GitCancellation::BoundaryBeforeStart {
                    invocation: git_invocation(Some(index_file), arguments),
                    snapshot,
                },
            )));
        }
        self.artifact_root.as_ref().map_or_else(
            || {
                self.run_with_index(index_file, arguments)
                    .map(CompletedGit::unobserved)
                    .map(ChildExecution::Completed)
                    .map(CancellableGitExecution)
            },
            |artifact_root| {
                self.capture_cancellable(artifact_root, Some(index_file), arguments, cancellation)
            },
        )
    }
}

/// Reconstructs one exact private Git invocation.
fn git_invocation(index_file: Option<&Path>, arguments: &[&str]) -> GitInvocation {
    index_file.map_or_else(
        || GitInvocation::Repository {
            arguments: owned(arguments),
        },
        |owned_index| GitInvocation::Indexed {
            index_file: owned_index.to_path_buf(),
            arguments: owned(arguments),
        },
    )
}

/// Parses one complete artifact into the existing Git completion model.
#[expect(
    clippy::single_call_fn,
    reason = "one owned-process completion has one descriptor-backed projection"
)]
#[cfg(unix)]
fn complete_artifact(
    request: &ArtifactRequest,
    invocation: GitInvocation,
    result: &ArtifactResult,
    arguments: &[&str],
) -> Result<CancellableGitExecution, Error> {
    let evidence = CompletedGitEvidence {
        invocation,
        request: request.clone(),
        child: result.child().clone(),
        artifact_total_bytes: result.stdout().total_bytes(),
    };
    let mut reader = result.stdout().reader();
    match read_complete_output(&mut reader, arguments) {
        Err(source) => Err(Error::Observed {
            failure: Box::new(evidence.refused(GitProjectionCause::Command {
                source: Box::new(source),
            })),
        }),
        Ok(output) => Ok(complete_child(result.child(), output, evidence)),
    }
}

/// Projects one owned child and its proven-complete output.
#[cfg(unix)]
#[expect(
    clippy::single_call_fn,
    reason = "one owned-process completion has one typed Git projection"
)]
fn complete_child(
    child: &ChildResult,
    output: String,
    evidence: CompletedGitEvidence,
) -> CancellableGitExecution {
    let completion = match child.completion {
        ProcessCompletion::Succeeded => Completion::Succeeded { stdout: output },
        ProcessCompletion::Failed {
            exit: FailedExit::Code { code },
        } => Completion::Refused {
            code: NonZeroI32::from(code),
            stderr: bounded_stderr(child),
        },
        ProcessCompletion::Failed {
            exit: FailedExit::Signal { .. },
        } => Completion::Signalled,
    };
    CancellableGitExecution(ChildExecution::Completed(CompletedGit {
        completion,
        evidence: Some(evidence),
    }))
}

/// Reads one complete output from the retained descriptor authority.
#[cfg(unix)]
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "one owned-process completion has one descriptor-backed reader"
    )
)]
fn read_complete_output<Reader>(reader: &mut Reader, arguments: &[&str]) -> Result<String, Error>
where
    Reader: Read,
{
    let mut output = String::new();
    reader.read_to_string(&mut output).map_err(|source| {
        if source.kind() == io::ErrorKind::InvalidData {
            Error::Encoding {
                arguments: owned(arguments),
            }
        } else {
            Error::DescriptorRead {
                arguments: owned(arguments),
                source: Arc::new(source),
            }
        }
    })?;
    Ok(output)
}

/// Renders bounded stderr without hiding a truncated suffix.
#[expect(
    clippy::single_call_fn,
    reason = "one owned-process completion has one stderr projection"
)]
#[cfg(unix)]
fn bounded_stderr(result: &ChildResult) -> String {
    let capture = result.observation.stderr();
    if capture.is_truncated() {
        format!(
            "{} [truncated; {} bytes total]",
            capture.retained(),
            capture.total_bytes()
        )
    } else {
        trimmed(capture.retained())
    }
}

/// The owned rendering of one argument vector.
fn owned(arguments: &[&str]) -> Vec<String> {
    arguments
        .iter()
        .map(|argument| (*argument).to_owned())
        .collect()
}

/// One text with its trailing newlines removed.
fn trimmed(text: &str) -> String {
    text.trim_end_matches(['\n', '\r']).to_owned()
}

/// Runs one call that must succeed and returns its output.
///
/// # Errors
///
/// Returns an error when the call cannot start, does not exit zero, or
/// produces output outside UTF-8.
#[inline]
pub fn output<Argument>(runner: &dyn Runner, vector: &[Argument]) -> Result<String, Error>
where
    Argument: AsRef<str>,
{
    let arguments: Vec<&str> = vector.iter().map(AsRef::as_ref).collect();
    match runner.run(&arguments)? {
        Completion::Succeeded { stdout } => Ok(trimmed(&stdout)),
        completion @ (Completion::Refused { .. } | Completion::Signalled) => {
            let source = Error::Failed {
                arguments: owned(&arguments),
                completion: completion.to_string(),
            };
            runner.observe_completed(GitProjectionCause::Command {
                source: Box::new(source.clone()),
            });
            Err(source)
        }
    }
}

/// Runs one call whose non-zero exit is a meaningful answer rather
/// than a failure: `Some` output on success and `None` on any
/// non-zero exit.
///
/// A signalled call is not an answer and stays a failure.
///
/// # Errors
///
/// Returns an error when the call cannot start, is signalled, or
/// produces output outside UTF-8.
#[inline]
pub fn probe<Argument>(runner: &dyn Runner, vector: &[Argument]) -> Result<Option<String>, Error>
where
    Argument: AsRef<str>,
{
    let arguments: Vec<&str> = vector.iter().map(AsRef::as_ref).collect();
    match runner.run(&arguments)? {
        Completion::Succeeded { stdout } => Ok(Some(trimmed(&stdout))),
        Completion::Refused { .. } => Ok(None),
        Completion::Signalled => {
            let source = Error::Failed {
                arguments: owned(&arguments),
                completion: Completion::Signalled.to_string(),
            };
            runner.observe_completed(GitProjectionCause::Command {
                source: Box::new(source.clone()),
            });
            Err(source)
        }
    }
}

/// Runs one call whose output must not be trimmed, such as a blob's
/// bytes: `Some` verbatim output on success and `None` on any non-zero
/// exit.
///
/// # Errors
///
/// Returns an error when the call cannot start, is signalled, or
/// produces output outside UTF-8.
#[inline]
pub fn verbatim<Argument>(runner: &dyn Runner, vector: &[Argument]) -> Result<Option<String>, Error>
where
    Argument: AsRef<str>,
{
    let arguments: Vec<&str> = vector.iter().map(AsRef::as_ref).collect();
    match runner.run(&arguments)? {
        Completion::Succeeded { stdout } => Ok(Some(stdout)),
        Completion::Refused { .. } => Ok(None),
        Completion::Signalled => {
            let source = Error::Failed {
                arguments: owned(&arguments),
                completion: Completion::Signalled.to_string(),
            };
            runner.observe_completed(GitProjectionCause::Command {
                source: Box::new(source.clone()),
            });
            Err(source)
        }
    }
}

#[cfg(test)]
/// Runner tests: the three completion outcomes, environment hygiene,
/// and the two helper contracts, grouped by contract function.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "tests group by contract function in the order the module documents them"
)]
#[expect(
    clippy::panic,
    reason = "let-else destructuring in tests refuses with a panic by design"
)]
#[expect(
    clippy::missing_trait_methods,
    reason = "injected runners intentionally exercise the cancellable defaults"
)]
mod tests {
    use super::{Completion, Error, ProcessRunner, Runner};
    use core::cell::RefCell;
    use fixture_harness::scenario::Linear;
    use fixture_harness::scratch::Repo;
    use std::path::{Path, PathBuf};

    /// A runner that repeats one prepared answer.
    #[derive(Debug)]
    struct FixedRunner(Result<Completion, Error>);

    impl Runner for FixedRunner {
        fn run(&self, _arguments: &[&str]) -> Result<Completion, Error> {
            self.0.clone()
        }

        fn run_with_index(
            &self,
            _index_file: &Path,
            _arguments: &[&str],
        ) -> Result<Completion, Error> {
            self.0.clone()
        }
    }

    /// One exact call observed by an injected runner.
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Call {
        /// One ordinary repository call.
        Repository(Vec<String>),
        /// One invocation-owned-index call.
        Indexed(PathBuf, Vec<String>),
    }

    /// An injected ordinary runner with a complete call ledger.
    #[derive(Debug)]
    struct Replay {
        /// The exact result every call returns.
        result: Result<Completion, Error>,
        /// Every ordinary call the cancellable default delegated.
        calls: RefCell<Vec<Call>>,
    }

    impl Replay {
        /// Builds one replay around an exact ordinary result.
        fn new(result: Result<Completion, Error>) -> Self {
            Self {
                result,
                calls: RefCell::new(Vec::new()),
            }
        }
    }

    impl Runner for Replay {
        fn run(&self, arguments: &[&str]) -> Result<Completion, Error> {
            self.calls.borrow_mut().push(Call::Repository(
                arguments
                    .iter()
                    .map(|argument| (*argument).to_owned())
                    .collect(),
            ));
            self.result.clone()
        }

        fn run_with_index(
            &self,
            index_file: &Path,
            arguments: &[&str],
        ) -> Result<Completion, Error> {
            self.calls.borrow_mut().push(Call::Indexed(
                index_file.to_path_buf(),
                arguments
                    .iter()
                    .map(|argument| (*argument).to_owned())
                    .collect(),
            ));
            self.result.clone()
        }
    }

    /// A runner rooted at one scenario repository.
    fn runner(repo: &Repo) -> ProcessRunner {
        ProcessRunner::new(repo.path().to_path_buf())
    }

    /// The command error and completion rendering contracts.
    mod display {
        use super::super::{Completion, Error};
        use core::num::NonZeroI32;

        #[test]
        fn renders_every_command_error() {
            assert_eq!(
                Error::Spawn {
                    arguments: vec!["status".to_owned()],
                    detail: "not executable".to_owned(),
                }
                .to_string(),
                "git status could not run: not executable"
            );
            assert_eq!(
                Error::Failed {
                    arguments: vec!["status".to_owned()],
                    completion: "was terminated".to_owned(),
                }
                .to_string(),
                "git status was terminated"
            );
            assert_eq!(
                Error::Encoding {
                    arguments: vec!["show".to_owned()],
                }
                .to_string(),
                "git show produced output outside UTF-8"
            );
        }

        #[test]
        fn compares_each_ordinary_error_by_value() {
            let errors = [
                Error::Spawn {
                    arguments: vec!["status".to_owned()],
                    detail: "not executable".to_owned(),
                },
                Error::Failed {
                    arguments: vec!["status".to_owned()],
                    completion: "was terminated".to_owned(),
                },
            ];
            for error in &errors {
                assert_eq!((*error).clone(), (*error).clone());
            }
            assert_ne!(errors[0], errors[1]);
        }

        #[test]
        fn renders_every_completion() {
            let one: i32 = 1;
            assert_eq!(
                Completion::Succeeded {
                    stdout: String::new(),
                }
                .to_string(),
                "succeeded"
            );
            assert_eq!(
                Completion::Refused {
                    code: NonZeroI32::new(one).expect("one is non-zero"),
                    stderr: "missing".to_owned(),
                }
                .to_string(),
                "exited 1: missing"
            );
            assert_eq!(
                Completion::Signalled.to_string(),
                "was terminated by a signal"
            );
        }
    }

    #[cfg(unix)]
    mod owned_boundary_setup {
        use super::super::{Error, output_artifact};

        #[test]
        fn retains_invalid_output_leaf_refusal() {
            let leaf = output_artifact("../stdout", &["status"])
                .expect_err("a traversal output leaf must refuse");

            assert!(matches!(leaf, Error::Spawn { .. }));
        }
    }

    mod cancellable_runner {
        use super::super::{CancellableRunner, Error, GitCancellationFailure, Runner as _};
        use super::{Completion, Replay};
        use crate::failure::FailureClass;
        use crate::process::{Cancellation, CancellationSnapshot, materialize_cancellation_poison};
        use std::path::PathBuf;

        #[test]
        fn retains_the_first_exact_cancellation_across_erased_later_reads() {
            let replay = Replay::new(Ok(Completion::Signalled));
            let cancellation = Cancellation::new();
            cancellation.interrupt();
            let runner = CancellableRunner::new(&replay, &cancellation);

            let first = runner
                .run(&["cat-file", "blob", "HEAD:first.rs"])
                .expect_err("the first cancelled read must refuse");
            let second = runner
                .run(&["cat-file", "blob", "HEAD:second.rs"])
                .expect_err("the sticky cancellation must suppress later reads");

            let Error::Cancelled {
                failure: first_failure,
            } = first
            else {
                panic!("the first read must retain exact cancellation")
            };
            let Error::Cancelled {
                failure: second_failure,
            } = second
            else {
                panic!("the second read must return the sticky cancellation")
            };
            assert_eq!(first_failure, second_failure);
            assert_eq!(
                first_failure.arguments(),
                ["cat-file", "blob", "HEAD:first.rs"]
            );
            assert_eq!(runner.cancellation_failure(), Some(first_failure));
            assert!(replay.calls.borrow().is_empty());
        }

        #[test]
        fn renders_and_compares_each_closed_cancellation_cause() {
            for (cancellation, expected) in [
                (
                    {
                        let cancellation = Cancellation::new();
                        cancellation.request();
                        cancellation
                    },
                    "fail-fast cancellation",
                ),
                (
                    {
                        let cancellation = Cancellation::new();
                        cancellation.interrupt();
                        cancellation
                    },
                    "interruption",
                ),
                (
                    {
                        let cancellation = Cancellation::new();
                        materialize_cancellation_poison(&cancellation);
                        cancellation
                    },
                    "poisoned cancellation authority",
                ),
            ] {
                let replay = Replay::new(Ok(Completion::Signalled));
                let runner = CancellableRunner::new(&replay, &cancellation);

                let error = runner
                    .run(&["status"])
                    .expect_err("closed cancellation must refuse Git dispatch");

                assert_eq!(error.class(), FailureClass::Tooling);
                assert_eq!(
                    error.to_string(),
                    format!("git status was cancelled after {expected}")
                );
                assert_eq!(error.clone(), error);
            }
        }

        #[test]
        fn retains_indexed_cancellation_across_sticky_dispatch() {
            let replay = Replay::new(Ok(Completion::Signalled));
            let cancellation = Cancellation::new();
            cancellation.interrupt();
            let runner = CancellableRunner::new(&replay, &cancellation);
            let index = PathBuf::from("/owned/index");

            let first = runner
                .run_with_index(&index, &["write-tree"])
                .expect_err("the first indexed cancellation must refuse");
            let second = runner
                .run_with_index(&index, &["read-tree", "HEAD"])
                .expect_err("sticky indexed cancellation must suppress dispatch");

            let Error::Cancelled { failure } = first else {
                panic!("indexed cancellation must retain exact evidence")
            };
            assert_eq!(failure.index_file(), Some(index.as_path()));
            assert_eq!(failure.arguments(), ["write-tree"]);
            assert_eq!(second, Error::Cancelled { failure });
            assert!(replay.calls.borrow().is_empty());
        }

        #[test]
        fn preserves_an_indexed_runner_refusal_before_sticky_state() {
            let expected = Error::Encoding {
                arguments: vec!["write-tree".to_owned()],
            };
            let replay = Replay::new(Err(expected.clone()));
            let cancellation = Cancellation::new();
            let runner = CancellableRunner::new(&replay, &cancellation);

            let error = runner
                .run_with_index(&PathBuf::from("/owned/index"), &["write-tree"])
                .expect_err("the indexed runner refusal must remain exact");

            assert_eq!(error, expected);
            assert!(runner.cancellation_failure().is_none());
        }

        #[test]
        #[should_panic(expected = "Git cancellation evidence requires a closed snapshot")]
        fn rejects_an_open_snapshot_when_rendering_cancellation() {
            let error = Error::Cancelled {
                failure: GitCancellationFailure::for_test(
                    None,
                    vec!["status".to_owned()],
                    CancellationSnapshot::Open,
                    None,
                ),
            };

            let _invalid = error.to_string();
        }
    }

    #[cfg(unix)]
    mod read_complete_output {
        use super::super::{Error, read_complete_output};
        use crate::failure::FailureClass;
        use alloc::sync::Arc;
        use core::error::Error as _;
        use core::ptr;
        use std::io::{self, Read};

        /// One retained descriptor that refuses without producing bytes.
        struct RefusingReader;

        impl Read for RefusingReader {
            fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "the retained descriptor refused",
                ))
            }
        }

        /// One retained descriptor containing exactly one invalid UTF-8 byte.
        struct InvalidUtf8Reader {
            emitted: bool,
        }

        impl Read for InvalidUtf8Reader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.emitted {
                    return Ok(0);
                }
                let Some(first) = buf.first_mut() else {
                    return Ok(0);
                };
                *first = 0xff;
                self.emitted = true;
                Ok(1)
            }
        }

        #[test]
        fn preserves_a_non_encoding_descriptor_refusal() {
            let error = read_complete_output(&mut RefusingReader, &["show", "HEAD:artifact"])
                .expect_err("a non-encoding refusal must remain typed");

            let Error::DescriptorRead { arguments, source } = &error else {
                panic!("a descriptor refusal must not become encoding: {error}")
            };
            assert_eq!(arguments, &["show".to_owned(), "HEAD:artifact".to_owned()]);
            assert_eq!(source.kind(), io::ErrorKind::BrokenPipe);
            assert_eq!(source.to_string(), "the retained descriptor refused");
            assert_eq!(error.class(), FailureClass::Tooling);
            assert_eq!(
                error.to_string(),
                "git show HEAD:artifact could not read its complete output"
            );
            let reported_source = error
                .source()
                .expect("the exact descriptor refusal must remain the source");
            let reported_error = reported_source
                .downcast_ref::<io::Error>()
                .expect("the reported source must remain the exact I/O error");
            assert!(ptr::eq(reported_error, source.as_ref()));
        }

        #[test]
        fn maps_only_invalid_utf8_to_encoding() {
            let error = read_complete_output(
                &mut InvalidUtf8Reader { emitted: false },
                &["show", "HEAD:artifact"],
            )
            .expect_err("invalid UTF-8 must remain an encoding refusal");

            assert_eq!(
                error,
                Error::Encoding {
                    arguments: vec!["show".to_owned(), "HEAD:artifact".to_owned()]
                }
            );
            assert!(error.source().is_none());
        }

        #[test]
        fn equality_retains_the_exact_descriptor_source_identity() {
            let source = Arc::new(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "the retained descriptor refused",
            ));
            let original = Error::DescriptorRead {
                arguments: vec!["show".to_owned(), "HEAD:artifact".to_owned()],
                source: Arc::clone(&source),
            };

            assert_eq!(original.clone(), original);
            assert_ne!(
                Error::DescriptorRead {
                    arguments: vec!["show".to_owned(), "HEAD:artifact".to_owned()],
                    source: Arc::new(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "the retained descriptor refused",
                    )),
                },
                original
            );
        }
    }

    mod run {
        use super::super::{Completion, ProcessRunner, Runner as _};
        use super::{Linear, runner};

        /// The exit code Git uses for an unresolvable revision.
        const UNRESOLVABLE_CODE: i32 = 1;

        /// The exit code Git uses for a fatal usage failure.
        const FATAL_CODE: i32 = 128;

        #[test]
        fn captures_the_verbatim_output_of_a_successful_call() {
            let linear = Linear::build().expect("the scenario must build");
            let git = runner(&linear.repo);
            assert_eq!(git.directory(), linear.repo.path());
            let completion = git.run(&["rev-parse", "HEAD"]).expect("the call must run");
            assert_eq!(
                completion,
                Completion::Succeeded {
                    stdout: format!("{}\n", linear.second)
                }
            );
        }

        #[test]
        fn reports_the_exit_code_of_a_refused_call() {
            let linear = Linear::build().expect("the scenario must build");
            let completion = runner(&linear.repo)
                .run(&["rev-parse", "--verify", "--quiet", "refs/heads/absent"])
                .expect("the call must run");
            let Completion::Refused { code, .. } = completion else {
                panic!("an unresolvable revision must exit non-zero: {completion:?}");
            };
            assert_eq!(code.get(), UNRESOLVABLE_CODE);
        }

        #[test]
        fn reports_a_missing_working_directory_as_a_refusal() {
            let linear = Linear::build().expect("the scenario must build");
            let absent = linear.repo.path().join("absent-directory");
            let completion = ProcessRunner::new(absent)
                .run(&["rev-parse", "HEAD"])
                .expect("the call must run");
            let Completion::Refused { code, .. } = completion else {
                panic!("a missing working directory must exit non-zero: {completion:?}");
            };
            assert_eq!(code.get(), FATAL_CODE);
        }

        #[test]
        fn reports_an_invalid_working_path_as_a_spawn_failure() {
            use std::ffi::OsString;
            use std::os::unix::ffi::OsStringExt as _;
            use std::path::PathBuf;

            let invalid = PathBuf::from(OsString::from_vec(b"invalid\0path".to_vec()));
            let error = ProcessRunner::new(invalid)
                .run(&["status"])
                .expect_err("a path containing NUL cannot reach a child process");
            assert!(matches!(error, super::super::Error::Spawn { .. }));
        }

        #[test]
        fn refuses_successful_output_outside_utf8() {
            let linear = Linear::build().expect("the scenario must build");
            let error = runner(&linear.repo)
                .run(&["-c", "alias.invalid=!printf '\\377'", "invalid"])
                .expect_err("invalid UTF-8 output must refuse");
            assert!(matches!(error, super::super::Error::Encoding { .. }));
        }

        #[test]
        fn classifies_a_signalled_process() {
            use std::os::unix::process::ExitStatusExt as _;
            use std::process::{ExitStatus, Output};

            let output = Output {
                status: ExitStatus::from_raw(9),
                stdout: Vec::new(),
                stderr: Vec::new(),
            };
            assert_eq!(
                ProcessRunner::classify(output, &["status"]),
                Ok(Completion::Signalled)
            );
        }
    }

    mod run_cancellable {
        use super::super::{
            CancellableRunner, GitCancellation, GitCancellationFailure, GitCompletedFailure,
            GitCompletedSuccess, GitInvocation, GitProjectionCause, Runner, output,
        };
        #[cfg(unix)]
        use super::super::{OUTPUT_LIMIT_BYTES, OwnedRootIdentity, ProcessRunner};
        use super::{Call, Completion, Error, Replay};
        #[cfg(unix)]
        use super::{Linear, runner};
        #[cfg(unix)]
        use crate::failure::FailureClass;
        #[cfg(unix)]
        use crate::model::repository::AbsolutePath;
        #[cfg(unix)]
        use crate::model::task::{FailedExit, MAX_CAPTURE_BYTES};
        #[cfg(unix)]
        use crate::process::{ArtifactCause, Completion as ChildCompletion, Error as ProcessError};
        use crate::process::{
            Cancellation, CancellationCause, CancellationSnapshot, ChildExecution,
            materialize_cancellation_poison,
        };
        #[cfg(unix)]
        use alloc::sync::Arc;
        #[cfg(unix)]
        use core::error::Error as _;
        #[cfg(unix)]
        use core::num::{NonZeroI32, NonZeroU8};
        #[cfg(unix)]
        use core::ptr;
        #[cfg(unix)]
        use core::time::Duration;
        #[cfg(unix)]
        use fixture_harness::scenario::modify_tracked;
        #[cfg(unix)]
        use rustix::fs::OFlags;
        #[cfg(unix)]
        use std::fs::{self, OpenOptions};
        #[cfg(unix)]
        use std::io::Seek as _;
        #[cfg(unix)]
        use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _, symlink};
        use std::path::Path;
        #[cfg(unix)]
        use std::path::PathBuf;
        #[cfg(unix)]
        use std::process::Command;
        #[cfg(unix)]
        use std::sync::mpsc::{self, RecvTimeoutError};
        #[cfg(unix)]
        use std::thread;
        #[cfg(unix)]
        use tempfile::{TempDir, tempdir};

        #[cfg(unix)]
        fn configured_runner(linear: &Linear) -> (TempDir, ProcessRunner) {
            let artifact_root = tempdir().expect("the artifact root must exist");
            fs::set_permissions(artifact_root.path(), fs::Permissions::from_mode(0o700))
                .expect("the artifact root must be owner-only");
            let absolute_root = AbsolutePath::parse(
                artifact_root
                    .path()
                    .to_str()
                    .expect("the artifact root must be UTF-8"),
            )
            .expect("the artifact root must parse");
            let capability = OwnedRootIdentity::capture(absolute_root)
                .map(Arc::new)
                .expect("the artifact root capability must open");
            (
                artifact_root,
                ProcessRunner::with_artifact_root(linear.repo.path().to_path_buf(), capability),
            )
        }

        #[cfg(unix)]
        #[test]
        fn compares_process_runners_by_directory_and_exact_root_capability() {
            let linear = Linear::build().expect("the scenario must build");
            let plain = runner(&linear.repo);
            let other_directory = ProcessRunner::new(linear.repo.path().join("other"));
            let (_root, configured) = configured_runner(&linear);
            let (_other_root, other_capability) = configured_runner(&linear);

            assert_eq!(plain, plain.clone());
            assert_ne!(plain, other_directory);
            assert_eq!(configured, configured.clone());
            assert_ne!(configured, other_capability);
            assert_ne!(configured, runner(&linear.repo));
            assert_ne!(runner(&linear.repo), configured);
        }

        #[cfg(unix)]
        #[test]
        fn preserves_unconfigured_process_runner_completion() {
            let linear = Linear::build().expect("the scenario must build");

            let execution = runner(&linear.repo)
                .run_cancellable(&["rev-parse", "HEAD"], &Cancellation::new())
                .expect("an unconfigured runner must retain ordinary dispatch");

            assert_eq!(
                execution.completed(),
                Some(&Completion::Succeeded {
                    stdout: format!("{}\n", linear.second),
                })
            );
        }

        #[cfg(unix)]
        #[test]
        fn lexical_root_replacement_cannot_redirect_complete_output() {
            let linear = Linear::build().expect("the scenario must build");
            let fixture = tempdir().expect("the root fixture must exist");
            let lexical = fixture.path().join("invocation");
            let retained = fixture.path().join("retained");
            let outside = fixture.path().join("outside");
            fs::DirBuilder::new()
                .recursive(false)
                .create(&lexical)
                .expect("the invocation root must exist");
            fs::DirBuilder::new()
                .recursive(false)
                .create(&outside)
                .expect("the outside directory must exist");
            fs::set_permissions(&lexical, fs::Permissions::from_mode(0o700))
                .expect("the invocation root must be owner-only");
            fs::set_permissions(&outside, fs::Permissions::from_mode(0o700))
                .expect("the outside directory must be owner-only");
            let absolute_root =
                AbsolutePath::parse(lexical.to_str().expect("the invocation root must be UTF-8"))
                    .expect("the invocation root must parse");
            let capability = OwnedRootIdentity::capture(absolute_root)
                .map(Arc::new)
                .expect("the invocation root capability must open");
            let runner =
                ProcessRunner::with_artifact_root(linear.repo.path().to_path_buf(), capability);
            fs::rename(&lexical, &retained)
                .expect("the retained invocation root must move atomically");
            symlink(&outside, &lexical)
                .expect("the lexical replacement must point outside the retained root");
            let spawn_sentinel = fixture.path().join("spawned");
            let alias = format!("alias.probe=!printf spawned > {}", spawn_sentinel.display());
            let arguments = ["-c", alias.as_str(), "probe"];
            let cancellation = Cancellation::new();

            let error = runner
                .run_cancellable(&arguments, &cancellation)
                .expect_err("the replaced invocation root must refuse before spawn");

            let Error::ArtifactRoot {
                arguments: actual_arguments,
                source,
            } = error
            else {
                panic!("the lexical replacement must remain an artifact-root refusal")
            };
            assert_eq!(
                actual_arguments,
                arguments.map(str::to_owned).into_iter().collect::<Vec<_>>()
            );
            assert_eq!(*source, ArtifactCause::Symlink { path: lexical });
            assert!(!spawn_sentinel.exists());
            let inventory = |directory: &Path| {
                let mut names = directory
                    .read_dir()
                    .expect("the directory inventory must remain readable")
                    .map(|entry| {
                        entry
                            .expect("every inventory entry must remain readable")
                            .file_name()
                            .into_string()
                            .expect("every inventory name must be UTF-8")
                    })
                    .collect::<Vec<_>>();
                names.sort();
                names
            };
            assert_eq!(inventory(&outside), Vec::<String>::new());
            assert_eq!(inventory(&retained), Vec::<String>::new());
        }

        #[cfg(unix)]
        #[test]
        #[expect(
            clippy::too_many_lines,
            reason = "the real child witness keeps admission, escape, reap, and evidence together"
        )]
        fn interrupts_an_admitted_real_git_child_with_exact_evidence() {
            const ADMISSION_ATTEMPTS: usize = 500;
            const HANG_GUARD: Duration = Duration::from_secs(2);

            let linear = Linear::build().expect("the scenario must build");
            let control = tempdir().expect("the admission fixture must exist");
            let fifo = control.path().join("input.fifo");
            let status = Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .expect("the FIFO creator must run");
            assert!(status.success(), "the FIFO creator must succeed");
            let (artifact_root, runner) = configured_runner(&linear);
            let cancellation = Cancellation::new();
            let (admitted_sender, admitted_receiver) = mpsc::channel();
            let (release_sender, release_receiver) = mpsc::channel();
            let (execution_sender, execution_receiver) = mpsc::channel();

            let execution = thread::scope(|scope| {
                scope.spawn(|| {
                    let result = runner.run_cancellable(
                        &[
                            "hash-object",
                            fifo.to_str().expect("the FIFO path must be UTF-8"),
                        ],
                        &cancellation,
                    );
                    execution_sender
                        .send(result)
                        .expect("the execution result receiver must remain");
                });
                let writer_fifo = fifo.clone();
                scope.spawn(move || {
                    let mut writer = None;
                    let mut detail = None;
                    let nonblock = i32::try_from(OFlags::NONBLOCK.bits())
                        .expect("the nonblocking flag must fit the platform API");
                    for _attempt in 0..ADMISSION_ATTEMPTS {
                        match OpenOptions::new()
                            .write(true)
                            .custom_flags(nonblock)
                            .open(&writer_fifo)
                        {
                            Ok(opened) => {
                                writer = Some(opened);
                                break;
                            }
                            Err(source) => {
                                detail = Some(source.to_string());
                                thread::sleep(Duration::from_millis(1));
                            }
                        }
                    }
                    admitted_sender
                        .send(detail.filter(|_detail| writer.is_none()))
                        .expect("the admission receiver must remain");
                    let Some(opened_writer) = writer else {
                        return;
                    };
                    release_receiver
                        .recv()
                        .expect("the writer must receive its release");
                    drop(opened_writer);
                });
                let admission = admitted_receiver
                    .recv_timeout(HANG_GUARD)
                    .expect("the real Git child must be admitted");
                if let Some(detail) = admission {
                    let result = execution_receiver
                        .recv_timeout(HANG_GUARD)
                        .expect("the refused execution must still return");
                    panic!("Git did not open the FIFO reader: {detail}; {result:?}")
                }
                cancellation.interrupt();
                let result = match execution_receiver.recv_timeout(HANG_GUARD) {
                    Ok(result) => result,
                    Err(RecvTimeoutError::Timeout) => {
                        release_sender
                            .send(())
                            .expect("the Red escape must release the FIFO writer");
                        execution_receiver
                            .recv_timeout(HANG_GUARD)
                            .expect("the released Red execution must join")
                    }
                    Err(RecvTimeoutError::Disconnected) => {
                        panic!("the execution result sender disconnected")
                    }
                };
                let _released = release_sender.send(());
                result
            })
            .expect("the admitted cancellation boundary must not refuse");

            assert_eq!(cancellation.cause(), Some(CancellationCause::Interrupt));
            assert!(execution.is_cancelled());
            assert!(execution.completed().is_none());
            let ChildExecution::Cancelled(GitCancellation::ProcessBacked {
                invocation,
                snapshot,
                evidence: process_evidence,
            }) = execution.0
            else {
                panic!("the admitted Git child must retain process evidence")
            };
            let failure = GitCancellationFailure(Arc::new(GitCancellation::ProcessBacked {
                invocation,
                snapshot,
                evidence: process_evidence,
            }));
            assert_eq!(
                failure.arguments(),
                [
                    "hash-object".to_owned(),
                    fifo.to_string_lossy().into_owned()
                ]
            );
            assert_eq!(
                failure.snapshot(),
                CancellationSnapshot::Requested(CancellationCause::Interrupt)
            );
            assert_eq!(failure.cause(), "interruption");
            assert!(failure.index_file().is_none());
            let evidence = failure
                .artifact()
                .expect("admitted cancellation must retain artifact evidence");
            assert!(evidence.child().is_some());
            assert_eq!(
                evidence
                    .partial()
                    .expect("the stopped stdout prefix must remain")
                    .total_bytes(),
                0
            );
            assert_eq!(evidence.aggregate_used_bytes(), 0);
            let mut reader = evidence
                .partial_reader()
                .expect("the stopped stdout descriptor must remain");
            assert_eq!(
                reader
                    .stream_position()
                    .expect("the stopped stdout descriptor must remain readable"),
                0
            );
            assert!(
                evidence
                    .request()
                    .stdout()
                    .path()
                    .starts_with(artifact_root.path())
            );
            assert_eq!(
                artifact_root
                    .path()
                    .read_dir()
                    .expect("the invocation root must remain readable")
                    .count(),
                1
            );
        }

        #[cfg(unix)]
        #[test]
        fn refuses_prestart_without_artifact_or_budget_mutation() {
            let linear = Linear::build().expect("the scenario must build");
            let (artifact_root, runner) = configured_runner(&linear);
            let cancellation = Cancellation::new();
            cancellation.request();

            let execution = runner
                .run_cancellable(&["status"], &cancellation)
                .expect("prestart cancellation must remain an owned outcome");

            assert!(execution.is_cancelled());
            assert!(execution.completed().is_none());
            assert_eq!(
                artifact_root
                    .path()
                    .read_dir()
                    .expect("the invocation root must remain readable")
                    .count(),
                0
            );
        }

        #[cfg(unix)]
        #[test]
        fn retains_complete_output_beyond_the_diagnostic_prefix() {
            let linear = Linear::build().expect("the scenario must build");
            let output = "x".repeat(MAX_CAPTURE_BYTES + 1);
            linear
                .repo
                .write_file("large.txt", &output)
                .expect("the large blob must write");
            linear
                .repo
                .commit_all("Add a large blob")
                .expect("the large blob must commit");
            let (artifact_root, runner) = configured_runner(&linear);

            let execution = runner
                .run_cancellable(&["show", "HEAD:large.txt"], &Cancellation::new())
                .expect("the complete blob must run");

            assert_eq!(
                execution.completed(),
                Some(&Completion::Succeeded { stdout: output })
            );
            assert_eq!(
                artifact_root
                    .path()
                    .read_dir()
                    .expect("the invocation root must remain readable")
                    .count(),
                1
            );
        }

        #[cfg(unix)]
        #[test]
        fn projects_the_exact_successful_completed_child_without_construction_authority() {
            let linear = Linear::build().expect("the scenario must build");
            let (_artifact_root, process) = configured_runner(&linear);
            let cancellation = Cancellation::new();
            let runner = CancellableRunner::new(&process, &cancellation);

            let completion = runner
                .run(&["status", "--short"])
                .expect("the successful Git child must complete");
            let acquisition = runner
                .completed_success()
                .expect("the runner must project its exact successful child");

            assert_eq!(
                completion,
                Completion::Succeeded {
                    stdout: String::new()
                }
            );
            assert_eq!(acquisition.arguments(), ["status", "--short"]);
            assert!(acquisition.index_file().is_none());
            assert_eq!(acquisition.request().child().program, "git");
            let expected_child_arguments = [
                "-C".to_owned(),
                linear.repo.path().to_string_lossy().into_owned(),
                "status".to_owned(),
                "--short".to_owned(),
            ];
            assert_eq!(
                acquisition.request().child().arguments,
                expected_child_arguments
            );
            assert_eq!(acquisition.child().completion, ChildCompletion::Succeeded);
            assert_eq!(acquisition.artifact_total_bytes(), 0);
        }

        #[cfg(unix)]
        #[test]
        fn success_carrier_retains_an_indexed_invocation() {
            let linear = Linear::build().expect("the scenario must build");
            let (_artifact_root, process) = configured_runner(&linear);
            let cancellation = Cancellation::new();
            let runner = CancellableRunner::new(&process, &cancellation);
            runner
                .run(&["status", "--short"])
                .expect("the successful fixture child must complete");
            let observed = runner
                .completed_success()
                .expect("the successful fixture child must retain evidence");
            let index_file = PathBuf::from("/owned/index");

            let indexed = GitCompletedSuccess::for_test(
                Some(index_file.clone()),
                observed.arguments().to_vec(),
                observed.request().clone(),
                observed.child().clone(),
                observed.artifact_total_bytes(),
            );

            assert_eq!(indexed.index_file(), Some(index_file.as_path()));
            assert_eq!(indexed.arguments(), observed.arguments());
            assert_eq!(indexed.request(), observed.request());
            assert_eq!(indexed.child(), observed.child());
            assert_eq!(
                indexed.artifact_total_bytes(),
                observed.artifact_total_bytes()
            );
        }

        #[cfg(unix)]
        #[test]
        fn does_not_project_an_unsuccessful_completed_child_as_success() {
            let linear = Linear::build().expect("the scenario must build");
            let (_artifact_root, process) = configured_runner(&linear);
            let cancellation = Cancellation::new();
            let runner = CancellableRunner::new(&process, &cancellation);

            let completion = runner
                .run(&["-c", "alias.refuse=!exit 23", "refuse"])
                .expect("the unsuccessful Git child must complete naturally");
            let acquisition = runner.completed_success();

            assert!(matches!(completion, Completion::Refused { .. }));
            assert_eq!(acquisition, None);
        }

        #[cfg(unix)]
        #[test]
        fn projects_a_controlled_nonzero_exit_with_exact_stderr() {
            const CONTROLLED_REFUSAL_CODE: i32 = 23;

            let linear = Linear::build().expect("the scenario must build");
            let (_artifact_root, runner) = configured_runner(&linear);

            let execution = runner
                .run_cancellable(
                    &[
                        "-c",
                        "alias.refuse=!printf 'fixed git refusal\\n' >&2; exit 23",
                        "refuse",
                    ],
                    &Cancellation::new(),
                )
                .expect("the refused Git child must retain a completion");

            assert_eq!(
                execution.completed(),
                Some(&Completion::Refused {
                    code: NonZeroI32::new(CONTROLLED_REFUSAL_CODE)
                        .expect("the controlled refusal code is nonzero"),
                    stderr: "fixed git refusal".to_owned(),
                })
            );
        }

        #[cfg(unix)]
        #[test]
        fn retains_the_exact_completed_request_child_and_artifact_on_projection_failure() {
            let linear = Linear::build().expect("the scenario must build");
            let (_artifact_root, process) = configured_runner(&linear);
            let cancellation = Cancellation::new();
            let runner = CancellableRunner::new(&process, &cancellation);

            let error = output(&runner, &["-c", "alias.refuse=!exit 23", "refuse"])
                .expect_err("a required successful output must refuse non-zero exit");
            let failure = runner
                .completed_failure()
                .expect("the completed child must stay paired with the refusal");

            assert_eq!(
                failure.arguments(),
                ["-c", "alias.refuse=!exit 23", "refuse"]
            );
            assert!(failure.index_file().is_none());
            assert_eq!(failure.request().child().program, "git");
            assert_eq!(
                failure
                    .request()
                    .child()
                    .arguments
                    .last()
                    .map(String::as_str),
                Some("refuse")
            );
            assert_eq!(
                failure.child().completion,
                ChildCompletion::Failed {
                    exit: FailedExit::Code {
                        code: NonZeroU8::new(23).expect("the fixture code is non-zero")
                    }
                }
            );
            assert_eq!(failure.artifact_total_bytes(), 0);
            assert!(matches!(
                failure.projection_cause(),
                GitProjectionCause::Command { .. }
            ));
            assert_eq!(failure.projection_cause().class(), FailureClass::Tooling);
            assert_eq!(failure.projection_cause().name(), "command");
            assert_eq!(failure.projection_cause().to_string(), error.to_string());
            assert!(failure.source().is_some());
            let observed = Error::Observed {
                failure: Box::new(failure.clone()),
            };
            assert_eq!(observed.clone(), observed);
            assert_eq!(observed.to_string(), failure.to_string());
            assert!(observed.source().is_some());
            assert_eq!(error.class(), FailureClass::Tooling);

            for (cause, class, name, detail) in [
                (
                    GitProjectionCause::Snapshot {
                        class: FailureClass::Repository,
                        detail: "snapshot detail".to_owned(),
                    },
                    FailureClass::Repository,
                    "snapshot",
                    "snapshot detail",
                ),
                (
                    GitProjectionCause::Resolve {
                        class: FailureClass::Selector,
                        detail: "resolve detail".to_owned(),
                    },
                    FailureClass::Selector,
                    "resolve",
                    "resolve detail",
                ),
                (
                    GitProjectionCause::Normalize {
                        class: FailureClass::Tooling,
                        detail: "normalize detail".to_owned(),
                    },
                    FailureClass::Tooling,
                    "normalize",
                    "normalize detail",
                ),
                (
                    GitProjectionCause::SourceRead {
                        class: FailureClass::Tooling,
                        detail: "source detail".to_owned(),
                    },
                    FailureClass::Tooling,
                    "source_read",
                    "source detail",
                ),
            ] {
                assert_eq!(cause.class(), class);
                assert_eq!(cause.name(), name);
                assert_eq!(cause.to_string(), detail);
                let projected = GitCompletedFailure {
                    cause,
                    ..failure.clone()
                };
                assert!(projected.source().is_none());
                assert!(projected.to_string().contains(detail));
            }
        }

        #[cfg(unix)]
        #[test]
        fn retains_a_completed_artifact_when_utf8_projection_refuses() {
            let linear = Linear::build().expect("the scenario must build");
            let (_artifact_root, process) = configured_runner(&linear);
            let cancellation = Cancellation::new();
            let runner = CancellableRunner::new(&process, &cancellation);

            let error = runner
                .run(&["-c", "alias.invalid=!printf '\\377'", "invalid"])
                .expect_err("invalid UTF-8 must refuse after the child completes");
            let failure = runner
                .completed_failure()
                .expect("the descriptor projection must retain its completed child");

            assert!(matches!(error, Error::Observed { .. }));
            assert!(matches!(
                failure.projection_cause(),
                GitProjectionCause::Command {
                    source
                } if matches!(source.as_ref(), Error::Encoding { .. })
            ));
            assert_eq!(failure.child().completion, ChildCompletion::Succeeded);
            assert_eq!(failure.artifact_total_bytes(), 1);
        }

        #[cfg(unix)]
        #[test]
        fn projects_a_real_signal_without_fabricating_an_exit_code() {
            let linear = Linear::build().expect("the scenario must build");
            let (_artifact_root, runner) = configured_runner(&linear);

            let execution = runner
                .run_cancellable(
                    &["-c", "alias.signal=!kill -TERM $PPID", "signal"],
                    &Cancellation::new(),
                )
                .expect("the signalled Git child must retain a completion");

            assert_eq!(execution.completed(), Some(&Completion::Signalled));
        }

        #[cfg(unix)]
        #[test]
        fn marks_the_exact_bounded_stderr_prefix_and_total() {
            const ALIAS_REFUSAL_CODE: i32 = 1;

            let linear = Linear::build().expect("the scenario must build");
            let total = MAX_CAPTURE_BYTES + 3;
            let prefix = "x".repeat(MAX_CAPTURE_BYTES);
            linear
                .repo
                .write_file("noisy.stderr", &"x".repeat(total))
                .expect("the stderr fixture must write");
            let (_artifact_root, runner) = configured_runner(&linear);

            let execution = runner
                .run_cancellable(
                    &["-c", "alias.noisy=!cat noisy.stderr >&2; exit 1", "noisy"],
                    &Cancellation::new(),
                )
                .expect("the noisy Git child must retain a completion");

            assert_eq!(
                execution.completed(),
                Some(&Completion::Refused {
                    code: NonZeroI32::new(ALIAS_REFUSAL_CODE)
                        .expect("the alias refusal code is nonzero"),
                    stderr: format!("{prefix} [truncated; {total} bytes total]"),
                })
            );
        }

        #[cfg(unix)]
        #[test]
        fn pins_artifact_root_class_display_and_source_contract() {
            let path = PathBuf::from("/owned/artifact-root");
            let error = Error::ArtifactRoot {
                arguments: vec!["status".to_owned()],
                source: Box::new(ArtifactCause::Symlink { path: path.clone() }),
            };

            assert_eq!(error.clone(), error);
            let Error::ArtifactRoot { arguments, source } = &error else {
                panic!("the root refusal must retain artifact evidence: {error}")
            };
            assert_eq!(arguments, &["status".to_owned()]);
            assert_eq!(source.as_ref(), &ArtifactCause::Symlink { path });
            assert_eq!(error.class(), FailureClass::Tooling);
            assert_eq!(
                error.to_string(),
                "git status could not establish its artifact root"
            );
            assert!(error.source().is_none());
        }

        #[cfg(unix)]
        #[test]
        fn preserves_the_exact_per_call_output_limit_refusal() {
            let linear = Linear::build().expect("the scenario must build");
            let length = usize::try_from(OUTPUT_LIMIT_BYTES + 1)
                .expect("the output limit must fit the test platform");
            fs::write(linear.repo.path().join("too-large.txt"), vec![b'x'; length])
                .expect("the oversized blob must write");
            linear
                .repo
                .commit_all("Add an oversized blob")
                .expect("the oversized blob must commit");
            let (artifact_root, runner) = configured_runner(&linear);

            let error = runner
                .run_cancellable(&["show", "HEAD:too-large.txt"], &Cancellation::new())
                .expect_err("the one-over output must refuse");

            let Error::Process { source, .. } = &error else {
                panic!("the output limit must retain process evidence: {error}")
            };
            assert_eq!(error.clone(), error);
            let ProcessError::ArtifactExecution { failure } = source.as_ref() else {
                panic!("the output limit must retain artifact evidence")
            };
            assert_eq!(error.class(), FailureClass::Tooling);
            assert_eq!(
                error.to_string(),
                "git show HEAD:too-large.txt could not complete its owned child"
            );
            let reported_source = error
                .source()
                .expect("the exact process refusal must remain the source");
            let reported_error = reported_source
                .downcast_ref::<ProcessError>()
                .expect("the reported source must remain the process error");
            assert!(ptr::eq(reported_error, source.as_ref()));
            assert_eq!(
                failure.cause(),
                &ArtifactCause::Limit {
                    limit: OUTPUT_LIMIT_BYTES,
                    observed: Some(OUTPUT_LIMIT_BYTES + 1),
                }
            );
            assert_eq!(failure.partial().total_bytes(), OUTPUT_LIMIT_BYTES);
            assert_eq!(
                artifact_root
                    .path()
                    .read_dir()
                    .expect("the invocation root must remain readable")
                    .count(),
                1
            );
        }

        #[cfg(unix)]
        #[test]
        fn preserves_the_configured_index_without_mutating_the_real_index() {
            let linear = Linear::build().expect("the scenario must build");
            modify_tracked(&linear.repo).expect("the mutation must apply");
            let index_root = tempdir().expect("the index root must exist");
            let index_file = index_root.path().join("owned-index");
            linear
                .repo
                .git_with_index(&index_file, &["read-tree", "HEAD"])
                .expect("the owned index must initialize");
            let (artifact_root, runner) = configured_runner(&linear);

            let execution = runner
                .run_with_index_cancellable(&index_file, &["write-tree"], &Cancellation::new())
                .expect("the owned index must remain usable");

            assert!(matches!(
                execution.completed(),
                Some(Completion::Succeeded { .. })
            ));
            assert_eq!(
                linear
                    .repo
                    .git(&["status", "--porcelain=v1"])
                    .expect("the real index must remain readable"),
                " M alpha.txt"
            );
            assert_eq!(
                artifact_root
                    .path()
                    .read_dir()
                    .expect("the invocation root must remain readable")
                    .count(),
                1
            );
        }

        #[test]
        fn refuses_a_prestart_interruption_without_running_git() {
            let runner = Replay::new(Ok(Completion::Signalled));
            let cancellation = Cancellation::new();
            cancellation.interrupt();

            let execution = runner
                .run_cancellable(&["rev-parse", "HEAD"], &cancellation)
                .expect("prestart interruption must be an owned outcome");

            assert!(execution.is_cancelled());
            assert!(execution.completed().is_none());
            let ChildExecution::Cancelled(evidence) = execution.0 else {
                panic!("prestart interruption must not complete Git")
            };
            let GitCancellation::BoundaryBeforeStart {
                invocation,
                snapshot,
            } = evidence
            else {
                panic!("prestart interruption must retain boundary evidence")
            };
            assert_eq!(
                invocation,
                GitInvocation::Repository {
                    arguments: vec!["rev-parse".to_owned(), "HEAD".to_owned()],
                }
            );
            assert_eq!(
                snapshot,
                CancellationSnapshot::Requested(CancellationCause::Interrupt)
            );
            assert!(runner.calls.borrow().is_empty());
        }

        #[test]
        fn retains_each_prestart_snapshot_and_repeated_interrupt_is_idempotent() {
            for (cancellation, expected) in [
                (
                    {
                        let cancellation = Cancellation::new();
                        cancellation.request();
                        cancellation
                    },
                    CancellationSnapshot::Requested(CancellationCause::FailFast),
                ),
                (
                    {
                        let cancellation = Cancellation::new();
                        cancellation.interrupt();
                        cancellation.interrupt();
                        cancellation
                    },
                    CancellationSnapshot::Requested(CancellationCause::Interrupt),
                ),
                (
                    {
                        let cancellation = Cancellation::new();
                        materialize_cancellation_poison(&cancellation);
                        cancellation
                    },
                    CancellationSnapshot::Poisoned,
                ),
            ] {
                let runner = Replay::new(Ok(Completion::Signalled));

                let execution = runner
                    .run_cancellable(&["status"], &cancellation)
                    .expect("closed admission must retain exact evidence");

                let ChildExecution::Cancelled(evidence) = execution.0 else {
                    panic!("closed admission must not complete Git")
                };
                let GitCancellation::BoundaryBeforeStart {
                    invocation,
                    snapshot,
                } = evidence
                else {
                    panic!("closed admission must retain boundary evidence")
                };
                assert_eq!(
                    invocation,
                    GitInvocation::Repository {
                        arguments: vec!["status".to_owned()],
                    }
                );
                assert_eq!(snapshot, expected);
                assert!(runner.calls.borrow().is_empty());
            }
        }

        #[test]
        fn preserves_one_natural_completion_from_an_open_snapshot() {
            let expected = Completion::Succeeded {
                stdout: "exact stdout\n".to_owned(),
            };
            let runner = Replay::new(Ok(expected.clone()));

            let execution = runner
                .run_cancellable(&["show", "HEAD:file"], &Cancellation::new())
                .expect("the ordinary completion must remain exact");

            assert!(!execution.is_cancelled());
            assert_eq!(execution.completed(), Some(&expected));
            assert_eq!(
                runner.calls.borrow().as_slice(),
                [Call::Repository(vec![
                    "show".to_owned(),
                    "HEAD:file".to_owned()
                ])]
            );
        }

        #[test]
        fn preserves_an_exact_ordinary_refusal() {
            let expected = Error::Encoding {
                arguments: vec!["show".to_owned(), "HEAD:file".to_owned()],
            };
            let runner = Replay::new(Err(expected.clone()));

            let error = runner
                .run_cancellable(&["show", "HEAD:file"], &Cancellation::new())
                .expect_err("the ordinary refusal must remain authoritative");

            assert_eq!(error, expected);
            assert_eq!(runner.calls.borrow().len(), 1);
        }

        #[test]
        fn a_request_after_default_dispatch_does_not_relabel_completion() {
            /// One injected ordinary call that interrupts after admission.
            #[derive(Debug)]
            struct Interrupting<'cancellation>(&'cancellation Cancellation);

            impl Runner for Interrupting<'_> {
                fn run(&self, _arguments: &[&str]) -> Result<Completion, Error> {
                    self.0.interrupt();
                    Ok(Completion::Succeeded {
                        stdout: "natural".to_owned(),
                    })
                }

                fn run_with_index(
                    &self,
                    _index_file: &Path,
                    arguments: &[&str],
                ) -> Result<Completion, Error> {
                    self.run(arguments)
                }
            }

            let cancellation = Cancellation::new();

            let execution = Interrupting(&cancellation)
                .run_cancellable(&["status"], &cancellation)
                .expect("the natural completion must remain authoritative");

            assert_eq!(
                execution.completed(),
                Some(&Completion::Succeeded {
                    stdout: "natural".to_owned(),
                })
            );
            assert_eq!(cancellation.cause(), Some(CancellationCause::Interrupt));
        }
    }

    mod run_with_index {
        use super::super::Runner as _;
        use super::{Linear, runner};
        use fixture_harness::scenario::modify_tracked;
        use tempfile::TempDir;

        #[test]
        fn stages_into_the_supplied_index_and_leaves_the_real_index_alone() {
            let linear = Linear::build().expect("the scenario must build");
            modify_tracked(&linear.repo).expect("the mutation must apply");
            let index_root = TempDir::new().expect("the index root must be created");
            let index_file = index_root.path().join("owned-index");
            let git = runner(&linear.repo);
            for arguments in [
                ["read-tree", "HEAD"].as_slice(),
                ["add", "--all"].as_slice(),
            ] {
                git.run_with_index(&index_file, arguments)
                    .expect("the snapshot step must run");
            }
            assert_eq!(
                linear
                    .repo
                    .git(&["status", "--porcelain=v1"])
                    .expect("the status must run"),
                " M alpha.txt",
                "the real index must stay untouched"
            );
        }
    }

    mod run_with_index_cancellable {
        use super::super::{GitCancellation, GitInvocation, Runner as _};
        use super::{Call, Completion, Linear, Replay, runner};
        use crate::process::{
            Cancellation, CancellationCause, CancellationSnapshot, ChildExecution,
        };
        use std::path::PathBuf;

        #[test]
        fn retains_the_exact_indexed_invocation_without_running_git() {
            let runner = Replay::new(Ok(Completion::Signalled));
            let index_file = PathBuf::from("/owned/index");
            let cancellation = Cancellation::new();
            cancellation.request();

            let execution = runner
                .run_with_index_cancellable(&index_file, &["read-tree", "HEAD"], &cancellation)
                .expect("prestart cancellation must be an owned outcome");

            let ChildExecution::Cancelled(evidence) = execution.0 else {
                panic!("prestart cancellation must not complete Git")
            };
            let GitCancellation::BoundaryBeforeStart {
                invocation,
                snapshot,
            } = evidence
            else {
                panic!("prestart cancellation must retain boundary evidence")
            };
            assert_eq!(
                invocation,
                GitInvocation::Indexed {
                    index_file,
                    arguments: vec!["read-tree".to_owned(), "HEAD".to_owned()],
                }
            );
            assert_eq!(
                snapshot,
                CancellationSnapshot::Requested(CancellationCause::FailFast)
            );
            assert!(runner.calls.borrow().is_empty());
        }

        #[test]
        fn preserves_one_natural_indexed_completion() {
            let expected = Completion::Succeeded {
                stdout: "tree\n".to_owned(),
            };
            let runner = Replay::new(Ok(expected.clone()));
            let index_file = PathBuf::from("/owned/index");

            let execution = runner
                .run_with_index_cancellable(&index_file, &["write-tree"], &Cancellation::new())
                .expect("the ordinary completion must remain exact");

            assert_eq!(execution.completed(), Some(&expected));
            assert_eq!(
                runner.calls.borrow().as_slice(),
                [Call::Indexed(index_file, vec!["write-tree".to_owned()])]
            );
        }

        #[test]
        fn process_runner_preserves_open_and_closed_indexed_admission() {
            let linear = Linear::build().expect("the scenario must build");
            let git = runner(&linear.repo);
            let index_file = linear.repo.path().join("owned-index");

            let completed = git
                .run_with_index_cancellable(
                    &index_file,
                    &["rev-parse", "HEAD"],
                    &Cancellation::new(),
                )
                .expect("an unconfigured runner must retain ordinary indexed dispatch");
            let cancellation = Cancellation::new();
            cancellation.request();
            let cancelled = git
                .run_with_index_cancellable(&index_file, &["status"], &cancellation)
                .expect("closed indexed admission must remain an owned outcome");

            assert_eq!(
                completed.completed(),
                Some(&Completion::Succeeded {
                    stdout: format!("{}\n", linear.second),
                })
            );
            assert!(cancelled.is_cancelled());
            assert!(cancelled.completed().is_none());
        }
    }

    #[cfg(not(unix))]
    mod non_unix_cancellable_shape {
        use super::super::Runner as _;
        use super::{Completion, Replay};
        use crate::process::Cancellation;

        #[test]
        fn refuses_before_start_without_a_platform_specific_branch() {
            let runner = Replay::new(Ok(Completion::Signalled));
            let cancellation = Cancellation::new();
            cancellation.interrupt();

            let execution = runner
                .run_cancellable(&["status"], &cancellation)
                .expect("the platform-neutral default must retain cancellation");

            assert!(execution.is_cancelled());
            assert!(execution.completed().is_none());
            assert!(runner.calls.borrow().is_empty());
        }
    }

    mod output {
        use super::super::output;
        use super::{Error, FixedRunner, Linear, runner};

        #[test]
        fn returns_the_output_of_a_successful_call() {
            let linear = Linear::build().expect("the scenario must build");
            let text = output(&runner(&linear.repo), &["rev-parse", "HEAD"])
                .expect("the call must succeed");
            assert_eq!(text, linear.second);
        }

        #[test]
        fn refuses_a_non_zero_exit() {
            let linear = Linear::build().expect("the scenario must build");
            let error = output(
                &runner(&linear.repo),
                &["rev-parse", "--verify", "--quiet", "refs/heads/absent"],
            )
            .expect_err("an unresolvable revision must refuse");
            assert!(
                error.to_string().contains("exited 1"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_a_signalled_call() {
            let error = output(
                &FixedRunner(Ok(super::super::Completion::Signalled)),
                &["status"],
            )
            .expect_err("a signal is not successful output");
            assert!(matches!(error, Error::Failed { .. }));
        }

        #[test]
        fn retains_a_runner_error() {
            let expected = Error::Encoding {
                arguments: vec!["show".to_owned()],
            };
            assert_eq!(
                output(&FixedRunner(Err(expected.clone())), &["show"]),
                Err(expected)
            );
        }
    }

    mod probe {
        use super::super::probe;
        use super::{Error, FixedRunner, Linear, runner};

        #[test]
        fn returns_the_output_of_a_successful_call() {
            let linear = Linear::build().expect("the scenario must build");
            let answer = probe(&runner(&linear.repo), &["rev-parse", "HEAD"])
                .expect("the call must run")
                .expect("the revision must resolve");
            assert_eq!(answer, linear.second);
        }

        #[test]
        fn reports_a_non_zero_exit_as_an_answer() {
            let linear = Linear::build().expect("the scenario must build");
            let answer = probe(
                &runner(&linear.repo),
                &["rev-parse", "--verify", "--quiet", "refs/heads/absent"],
            )
            .expect("the call must run");
            assert_eq!(answer, None);
        }

        #[test]
        fn refuses_a_signalled_call() {
            let error = probe(
                &FixedRunner(Ok(super::super::Completion::Signalled)),
                &["status"],
            )
            .expect_err("a signal is not a probe answer");
            assert!(matches!(error, Error::Failed { .. }));
        }

        #[test]
        fn retains_a_runner_error() {
            let expected = Error::Encoding {
                arguments: vec!["show".to_owned()],
            };
            assert_eq!(
                probe(&FixedRunner(Err(expected.clone())), &["show"]),
                Err(expected)
            );
        }
    }

    mod verbatim {
        use super::super::{Completion, verbatim};
        use super::{Error, FixedRunner};
        use core::num::NonZeroI32;

        #[test]
        fn preserves_success_and_classifies_every_refusal() {
            let text = "source with a trailing newline\n";
            let success = verbatim(
                &FixedRunner(Ok(Completion::Succeeded {
                    stdout: text.to_owned(),
                })),
                &["show"],
            )
            .expect("the call must run");
            assert_eq!(success.as_deref(), Some(text));

            let code: i32 = 1;
            let refused = verbatim(
                &FixedRunner(Ok(Completion::Refused {
                    code: NonZeroI32::new(code).expect("one is non-zero"),
                    stderr: "absent".to_owned(),
                })),
                &["show"],
            )
            .expect("a non-zero exit is a verbatim answer");
            assert_eq!(refused, None);

            let signal = verbatim(&FixedRunner(Ok(Completion::Signalled)), &["show"])
                .expect_err("a signal is not a verbatim answer");
            assert!(matches!(signal, Error::Failed { .. }));
        }

        #[test]
        fn retains_a_runner_error() {
            let expected = Error::Encoding {
                arguments: vec!["show".to_owned()],
            };
            assert_eq!(
                verbatim(&FixedRunner(Err(expected.clone())), &["show"]),
                Err(expected)
            );
        }
    }

    mod class {
        use super::super::Error;
        use crate::failure::FailureClass;

        #[test]
        fn reports_every_runner_failure_as_an_external_tool_failure() {
            let error = Error::Encoding {
                arguments: vec!["rev-parse".to_owned()],
            };
            assert_eq!(error.class(), FailureClass::Tooling);
        }
    }
}
