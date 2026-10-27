//! Phase composition (ARCHITECTURE Section 5).
//!
//! One invocation moves through preflight, resolve, discover,
//! inventory, map, plan, execute, judge, render, and postflight. Every
//! phase takes immutable input and returns either validated output or
//! a typed failure, and planning completes before the first
//! verification task starts, so a late discovery problem cannot leave
//! a misleading partial success.
//!
//! The pipeline owns no policy of its own. It reads the repository
//! through the Git seam, the workspace through the Cargo seam, and the
//! tests through the process seam; everything it decides is decided by
//! the pure stages it calls. What it adds is order, and the guarantee
//! that the recorded inputs are checked again at the end: a drifted
//! invocation reports a repository failure whatever its tasks
//! concluded.
//!
//! Standard output carries JSONL only — one task observation per
//! planned task in canonical order, then one run summary. The human
//! rendering is a separate string the entry point writes to standard
//! error, so an embedding caller can read the stream without filtering
//! prose out of it. Verbose skipped-construct diagnostics join only
//! that human stream (IDEA Section 5.8).

#![expect(
    clippy::implicit_return,
    reason = "the pipeline uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible phases are intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the pipeline phases from preflight to postflight"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]
#![expect(
    clippy::single_call_fn,
    reason = "each pipeline phase is one named single-call helper so the order stays reviewable"
)]
#![expect(
    clippy::std_instead_of_alloc,
    reason = "the crate always links std; declaring an alloc dependency for two imports adds no value"
)]

use crate::adapters::coverage::{
    self as coverage_adapter, CoverageExecution, CoverageRunner, TaskReport,
};
use crate::adapters::mutation::MutationRunFailure;
use crate::adapters::mutation::{
    self as mutation_adapter, MutationRun, MutationRunner, TaskReport as MutationTaskReport,
};
use crate::adapters::nextest::{self, Context};
use crate::cargo::{Error as CargoError, ModuleIndex, SourceTarget, configuration, metadata};
use crate::cli::{Mode, Workflow};
use crate::contracts::inventory::{self, TestInventory};
use crate::contracts::map::{
    self, ContractMap, map_all, preflight as contract_namespace_preflight,
};
use crate::discover::current::{self, intersect_changed, select_current};
use crate::discover::targets::{self, Configurations, Discovery, Sources as _, discover};
#[cfg(test)]
use crate::evidence::GitAcquisitionPresentation;
use crate::evidence::{
    self, CompletedChildPresentation, GitCallPresentation, GitInvocationPresentation,
    GitProjectionPresentation, GitSourceAcquisitionPresentation, InvocationFailure,
    PlanlessCancellationCause, PlanlessChildStage, PlanlessFailure, PlanlessGitStage,
    PlanlessStage, Run, RunOptions, RunSelection, RunTermination, SourceAcquisitionPresentation,
};
use crate::failure::{ExitStatus, FailureClass, InputStability};
use crate::git::blob::{AcquiredSource, AcquiredSourceCalls, AcquiredSources, TreeSources};
use crate::git::command::{
    CancellableRunner, GitCancellationFailure, GitCompletedFailure, GitCompletedSuccess,
    GitProjectionCause, ProcessRunner, Runner,
};
use crate::git::normalize::{self, resolved_change};
use crate::git::postflight;
use crate::git::resolve::{after_tree, snapshot_tree};
use crate::git::snapshot::{self, RecordedInputs};
use crate::model::function::{PackageName, TargetFunction, TargetKind};
use crate::model::repository::{
    AbsolutePath, BuildConfiguration, CargoExecutionInputs, Error as RepositoryError,
    FeatureSelection, ObjectId, Profile, RepositoryPath, RepositorySnapshot, Subdirectory,
    TargetTriple, ToolName, ToolProbe, ToolVersions, Version,
};
use crate::model::selection::{self, FunctionQueries, TargetSelection};
use crate::model::selector::{self, ResolvedChange, Selector};
use crate::model::task::{
    self, Diagnostic, JobLimit, RunSummary, Task, TaskFailure, TaskId, TaskOutcome, TerminalState,
};
use crate::plan::{self, CoveragePlan, Plan, plan_default, task_root_name};
#[cfg(unix)]
use crate::process::artifact_mode_value;
use crate::process::{
    ArtifactCancellation, ArtifactCancellationEvidence, ArtifactCause, Cancellation,
    CancellationCause, CancellationSnapshot, CancelledChild, ChildExecution, ChildRequest,
    ChildResult, Completion, Executor, OwnedRootIdentity, OwnedRootRetentionError, PartialArtifact,
    ProcessArtifactExecutor, ProcessExecutor, REMOVED_VARIABLES, StdoutCapture, cargo_environment,
    execute_cancellable,
};
use crate::scheduler::{RunnerFailure, TaskRunner, run_all_with_cancellation};
use crate::source::config::{BUILTIN_KEYS, BUILTIN_NAMES, Configuration, FEATURE_KEY};
use core::cell::RefCell;
use core::error;
use core::fmt::{self, Write as _};
use core::iter::once;
use core::num::NonZeroU64;
use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::fs;
use std::io;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tempfile::TempDir;

/// The prefix of every invocation-owned output root.
pub const OWNED_ROOT_PREFIX: &str = "rust-test-isolator-";

/// The Cargo workspace selected from the caller's invocation directory.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CargoWorkspace {
    /// The canonical absolute workspace directory used by every Cargo child.
    absolute: AbsolutePath,
    /// The same directory relative to the enclosing Git repository.
    relative: Subdirectory,
}

/// One reason a lexical root cannot be reported as retained.
#[expect(
    clippy::exhaustive_enums,
    reason = "cleanup retention is closed; new mismatches must break every projection"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CleanupRetentionReason {
    /// The lexical root no longer exists.
    Missing,
    /// The lexical root resolves to another filesystem object.
    Replaced,
    /// The lexical root has another filesystem kind.
    WrongType {
        /// The observed filesystem kind.
        actual: &'static str,
    },
    /// The lexical root has another owner.
    WrongOwner {
        /// The expected effective-user owner.
        expected: u32,
        /// The observed owner.
        actual: u32,
    },
    /// The lexical root no longer has exact owner-only permissions.
    WrongMode {
        /// The exact owner-only mode.
        expected: u32,
        /// The observed mode.
        actual: u32,
    },
    /// Revalidating the lexical entry refused.
    Inspection {
        /// The rendered operating-system refusal.
        detail: String,
    },
    /// This platform cannot prove retained lexical-entry identity.
    UnsupportedPlatform,
}

impl From<OwnedRootRetentionError> for CleanupRetentionReason {
    #[inline]
    fn from(source: OwnedRootRetentionError) -> Self {
        match source {
            #[cfg(unix)]
            OwnedRootRetentionError::Missing => Self::Missing,
            #[cfg(unix)]
            OwnedRootRetentionError::Replaced => Self::Replaced,
            #[cfg(unix)]
            OwnedRootRetentionError::WrongType { actual } => Self::WrongType { actual },
            #[cfg(unix)]
            OwnedRootRetentionError::WrongOwner { expected, actual } => {
                Self::WrongOwner { expected, actual }
            }
            #[cfg(unix)]
            OwnedRootRetentionError::WrongMode { expected, actual } => Self::WrongMode {
                expected: artifact_mode_value(expected),
                actual: artifact_mode_value(actual),
            },
            #[cfg(unix)]
            OwnedRootRetentionError::Inspection { detail } => Self::Inspection { detail },
            #[cfg(not(unix))]
            OwnedRootRetentionError::UnsupportedPlatform => Self::UnsupportedPlatform,
        }
    }
}

impl fmt::Display for CleanupRetentionReason {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => write!(f, "the invocation-owned output root is absent"),
            Self::Replaced => write!(f, "the invocation-owned output root was replaced"),
            Self::WrongType { actual } => write!(
                f,
                "the invocation-owned output root is a {actual}, not the retained directory"
            ),
            Self::WrongOwner { expected, actual } => write!(
                f,
                "the invocation-owned output root has owner {actual}, not {expected}"
            ),
            Self::WrongMode { expected, actual } => write!(
                f,
                "the invocation-owned output root has mode {actual:#o}, not {expected:#o}"
            ),
            Self::Inspection { detail } => write!(
                f,
                "the invocation-owned output root could not be revalidated: {detail}"
            ),
            Self::UnsupportedPlatform => write!(
                f,
                "the platform cannot prove the retained invocation-owned output root"
            ),
        }
    }
}

/// One path-free filesystem refusal from explicit root cleanup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CleanupRefusal {
    /// The exact portable category of the cleanup refusal.
    kind: io::ErrorKind,
}

impl CleanupRefusal {
    /// Captures only path-free information after retention classification.
    fn from_error(source: &io::Error) -> Self {
        Self {
            kind: source.kind(),
        }
    }

    /// The exact portable category of the cleanup refusal.
    #[inline]
    #[must_use]
    pub const fn kind(&self) -> io::ErrorKind {
        self.kind
    }
}

impl fmt::Display for CleanupRefusal {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cleanup refused: {}", self.kind)
    }
}

/// Why one pipeline-owned pre-plan child stopped.
#[expect(
    clippy::exhaustive_enums,
    reason = "the pre-plan cancellation cause is closed by the invocation authority"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrePlanCancellationCause {
    /// Fail-fast cancellation closed child admission.
    FailFast,
    /// Caller interruption closed child admission.
    Interrupt,
    /// Cancellation registration poison forced fail-closed admission.
    Poisoned,
}

impl fmt::Display for PrePlanCancellationCause {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FailFast => write!(f, "fail-fast cancellation"),
            Self::Interrupt => write!(f, "interruption"),
            Self::Poisoned => write!(f, "poisoned cancellation authority"),
        }
    }
}

/// Exact shared evidence from one cancelled pipeline-owned pre-plan child.
///
/// Clones share one affine process evidence object. Public callers can inspect
/// its exact request and optional constructively reaped child, but cannot
/// construct or pair cancellation evidence independently.
#[derive(Debug, Clone)]
pub struct PrePlanCancellation {
    /// The exact cause observed immediately after the lifecycle returned.
    cause: PrePlanCancellationCause,
    /// The sole process-owned cancellation evidence object.
    evidence: Arc<CancelledChild>,
}

/// Exact shared evidence from one cancelled pre-plan Git dispatch.
///
/// The underlying configured-process evidence remains private and affine.
/// Public accessors expose only logical inputs and bounded reaped
/// observations, never a descriptor, reader, root token, executor, or budget
/// authority.
#[derive(Debug, Clone)]
pub struct PrePlanGitCancellation {
    /// The exact cause observed at the Git cancellation source.
    cause: PrePlanCancellationCause,
    /// The one privately constructed shared Git lifecycle failure.
    failure: GitCancellationFailure,
}

/// Exact source-authored evidence for one failure before plan construction.
#[derive(Debug)]
struct BeforeReportFailure {
    /// The unchanged typed pipeline refusal.
    primary: Error,
    /// The bounded source evidence or its exact composition refusal.
    evidence: Result<PlanlessFailure, evidence::Error>,
}

/// The two constructively valid phase outcomes before owned-root cleanup.
#[derive(Debug)]
enum RunFailure {
    /// A failure outside the bounded pre-plan evidence domain.
    Ordinary(Error),
    /// A source-proven metadata, probe, or listing failure.
    BeforeReport(Box<BeforeReportFailure>),
}

impl From<Error> for RunFailure {
    #[inline]
    fn from(primary: Error) -> Self {
        Self::Ordinary(primary)
    }
}

impl RunFailure {
    /// The primary refusal, independent of its optional source evidence.
    fn primary(&self) -> &Error {
        match self {
            Self::Ordinary(primary) => primary,
            Self::BeforeReport(failure) => &failure.primary,
        }
    }

    /// Source-authored taskless evidence, when the refusing stage captured it.
    fn source_evidence(&self) -> Option<&BeforeReportFailure> {
        match self {
            Self::Ordinary(_) => None,
            Self::BeforeReport(failure) => Some(failure),
        }
    }

    /// Narrows the refusing phase after its taskless evidence was rendered.
    fn into_primary_failure(self) -> Result<PrimaryFailure, Error> {
        PrimaryFailure::from_error(match self {
            Self::Ordinary(primary) => primary,
            Self::BeforeReport(failure) => failure.primary,
        })
    }

    /// Removes the private source proof for owner-local phase tests.
    #[cfg(test)]
    fn into_primary(self) -> Error {
        match self {
            Self::Ordinary(primary) => primary,
            Self::BeforeReport(failure) => failure.primary,
        }
    }
}

impl PrePlanCancellation {
    /// Binds one cancelled child to the immediate post-lifecycle snapshot.
    #[expect(
        clippy::unreachable,
        reason = "the cancelled lifecycle constructively proves that cancellation is closed"
    )]
    fn new(evidence: CancelledChild, snapshot: CancellationSnapshot) -> Self {
        let cause = match snapshot {
            CancellationSnapshot::Requested(CancellationCause::FailFast) => {
                PrePlanCancellationCause::FailFast
            }
            CancellationSnapshot::Requested(CancellationCause::Interrupt) => {
                PrePlanCancellationCause::Interrupt
            }
            CancellationSnapshot::Poisoned => PrePlanCancellationCause::Poisoned,
            CancellationSnapshot::Open => {
                unreachable!("cancelled child evidence requires closed cancellation")
            }
        };
        Self {
            cause,
            evidence: Arc::new(evidence),
        }
    }

    /// The exact typed cause observed for this cancellation.
    #[inline]
    #[must_use]
    pub const fn cause(&self) -> PrePlanCancellationCause {
        self.cause
    }

    /// The exact request admitted to the cancellable child boundary.
    #[inline]
    #[must_use]
    pub fn request(&self) -> &ChildRequest {
        self.evidence.request()
    }

    /// The constructively reaped child, absent only before start.
    #[inline]
    #[must_use]
    pub fn child(&self) -> Option<&ChildResult> {
        self.evidence.child()
    }
}

impl PrePlanGitCancellation {
    /// Binds one real Git cancellation to its source-authored snapshot.
    #[expect(
        clippy::unreachable,
        reason = "the Git cancellation carrier constructively excludes an open snapshot"
    )]
    fn new(failure: GitCancellationFailure) -> Self {
        let cause = match failure.snapshot() {
            CancellationSnapshot::Requested(CancellationCause::FailFast) => {
                PrePlanCancellationCause::FailFast
            }
            CancellationSnapshot::Requested(CancellationCause::Interrupt) => {
                PrePlanCancellationCause::Interrupt
            }
            CancellationSnapshot::Poisoned => PrePlanCancellationCause::Poisoned,
            CancellationSnapshot::Open => {
                unreachable!("Git cancellation evidence requires closed cancellation")
            }
        };
        Self { cause, failure }
    }

    /// The exact typed cause observed at the Git source boundary.
    #[inline]
    #[must_use]
    pub const fn cause(&self) -> PrePlanCancellationCause {
        self.cause
    }

    /// The exact logical Git argument vector.
    #[inline]
    #[must_use]
    pub fn arguments(&self) -> &[String] {
        self.failure.arguments()
    }

    /// The invocation-owned index path, only for an indexed call.
    #[inline]
    #[must_use]
    pub fn index_file(&self) -> Option<&Path> {
        self.failure.index_file()
    }

    /// The configured process request, absent at the outer boundary.
    #[inline]
    #[must_use]
    pub fn request(&self) -> Option<&ChildRequest> {
        self.failure
            .artifact()
            .map(|artifact| artifact.request().child())
    }

    /// The constructively reaped child, only after admitted cancellation.
    #[inline]
    #[must_use]
    pub fn child(&self) -> Option<&ChildResult> {
        self.failure
            .artifact()
            .and_then(ArtifactCancellation::child)
    }

    /// Descriptor-proven committed bytes, only after admitted cancellation.
    #[inline]
    #[must_use]
    pub fn written_bytes(&self) -> Option<u64> {
        self.failure
            .artifact()
            .and_then(ArtifactCancellation::partial)
            .map(PartialArtifact::total_bytes)
    }

    /// Event-time aggregate use, absent at the outer boundary.
    #[inline]
    #[must_use]
    pub fn aggregate_used_bytes(&self) -> Option<u64> {
        self.failure
            .artifact()
            .map(ArtifactCancellation::aggregate_used_bytes)
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "shared Git cancellation equality retains one source identity"
)]
impl PartialEq for PrePlanGitCancellation {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.cause == other.cause && self.failure == other.failure
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the marker adds no behavior to shared Git cancellation identity"
)]
impl Eq for PrePlanGitCancellation {}

#[expect(
    clippy::missing_trait_methods,
    reason = "inequality is exactly the negation of shared cancellation-evidence identity"
)]
impl PartialEq for PrePlanCancellation {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.cause == other.cause && Arc::ptr_eq(&self.evidence, &other.evidence)
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the marker methods add no behavior to cancellation-evidence identity"
)]
impl Eq for PrePlanCancellation {}

/// One exact completed request paired with its bounded child result.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CompletedChild {
    /// The exact request admitted at the process boundary.
    request: ChildRequest,
    /// The bounded completed child result.
    child: ChildResult,
}

impl CompletedChild {
    /// Binds one admitted request to its exact completed result.
    #[inline]
    #[must_use]
    const fn new(request: ChildRequest, child: ChildResult) -> Self {
        Self { request, child }
    }

    /// Separates the exact request and result.
    #[inline]
    #[must_use]
    fn into_parts(self) -> (ChildRequest, ChildResult) {
        (self.request, self.child)
    }
}

/// A non-empty ordered sequence of exact completed children.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CompletedChildren {
    /// The required first completion.
    first: CompletedChild,
    /// Every later completion in issue order, including duplicates.
    rest: Vec<CompletedChild>,
}

impl CompletedChildren {
    /// Starts one non-empty completed-child sequence.
    #[inline]
    #[must_use]
    const fn one(first: CompletedChild) -> Self {
        Self {
            first,
            rest: Vec::new(),
        }
    }

    /// Binds two completed children in their exact issue order.
    #[inline]
    #[must_use]
    fn pair(first: CompletedChild, second: CompletedChild) -> Self {
        Self {
            first,
            rest: vec![second],
        }
    }

    /// Every completed child in exact issue order.
    #[inline]
    fn iter(&self) -> impl Iterator<Item = &CompletedChild> {
        once(&self.first).chain(self.rest.iter())
    }

    /// Separates the required first completion from every later completion.
    #[inline]
    #[must_use]
    fn into_parts(self) -> (CompletedChild, Vec<CompletedChild>) {
        (self.first, self.rest)
    }
}

/// One ordinary pre-plan refusal that occurred after one or more exact children
/// completed.
///
/// The fields are private so callers cannot pair an arbitrary refusal with an
/// unrelated request or observation. The non-empty sequence preserves every
/// causally relevant completion in issue order, including duplicate requests.
/// The pipeline constructs this carrier only at the completed process boundary
/// and consumes it while composing taskless evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletedChildRefusal {
    /// The unchanged refusal produced while validating the completed children.
    primary: Error,
    /// The exact non-empty completed request/result sequence.
    children: CompletedChildren,
}

impl CompletedChildRefusal {
    /// The unchanged refusal produced after the completed children.
    #[inline]
    #[must_use]
    pub const fn primary(&self) -> &Error {
        &self.primary
    }

    /// Every exact request and bounded child result in issue order.
    #[inline]
    pub fn children(&self) -> impl Iterator<Item = (&ChildRequest, &ChildResult)> {
        self.children
            .iter()
            .map(|completed| (&completed.request, &completed.child))
    }

    /// Separates the refusal from its non-empty completed-child evidence.
    #[inline]
    fn into_parts(self) -> (Error, CompletedChildren) {
        (self.primary, self.children)
    }
}

/// One failure while running the pipeline.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the pipeline refusal set is closed by this module's contract: adding a refusal must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The combined selector and function-query request was invalid.
    Selection {
        /// The underlying selection-model refusal.
        source: selection::Error,
    },
    /// The selector text is outside the initial selector language.
    Selector {
        /// The underlying selector failure.
        source: selector::Error,
    },
    /// The repository state could not be recorded.
    Preflight {
        /// The underlying preflight failure.
        source: snapshot::Error,
    },
    /// The selector could not be resolved into a change set.
    Resolve {
        /// The underlying normalization failure.
        source: normalize::Error,
    },
    /// The workspace context could not be acquired.
    Workspace {
        /// The underlying metadata failure.
        source: metadata::Error,
    },
    /// The changed functions could not be discovered.
    Discovery {
        /// The underlying discovery failure.
        source: Box<targets::Error>,
    },
    /// Current-checkout function inventory or query resolution refused.
    CurrentDiscovery {
        /// The underlying current-function refusal.
        source: Box<current::Error>,
    },
    /// The runner's inventory could not be read.
    Inventory {
        /// The underlying inventory failure.
        source: inventory::Error,
    },
    /// The contracts could not be mapped.
    Contracts {
        /// The underlying mapping failure.
        source: map::Error,
    },
    /// The plan could not be validated.
    Plan {
        /// The underlying planning failure.
        source: plan::Error,
    },
    /// Coverage inputs or execution could not be prepared.
    Coverage {
        /// The underlying coverage-adapter refusal.
        source: coverage_adapter::Error,
    },
    /// Mutation inputs or execution could not be prepared.
    Mutation {
        /// The underlying mutation-adapter refusal.
        source: mutation_adapter::Error,
    },
    /// Completed coverage reports could not be recovered.
    CoverageReports {
        /// The exact bounded runner refusal.
        source: RunnerFailure,
    },
    /// A completed mutation invocation could not be recovered.
    MutationReports {
        /// The exact bounded runner refusal.
        source: RunnerFailure,
    },
    /// The recorded inputs changed during the invocation.
    Postflight {
        /// The underlying drift failure.
        source: postflight::Error,
    },
    /// A tool version could not be probed.
    Tooling {
        /// The rendered probe failure.
        detail: String,
    },
    /// A pipeline-owned pre-plan child was cancelled with exact evidence.
    PrePlanCancelled {
        /// The shared affine cancellation evidence and typed cause.
        failure: PrePlanCancellation,
    },
    /// A pre-plan child completed before its result was refused.
    CompletedChild {
        /// The constructively paired request, result, and projection refusal.
        failure: Box<CompletedChildRefusal>,
    },
    /// A pre-plan Git dispatch was cancelled with exact shared evidence.
    PrePlanGitCancelled {
        /// The logical invocation and optional configured-process evidence.
        failure: PrePlanGitCancellation,
    },
    /// The evidence could not be composed.
    Evidence {
        /// The underlying evidence failure.
        source: evidence::Error,
    },
    /// The invocation-owned output root could not be created.
    OwnedRoot {
        /// The rendered filesystem failure.
        detail: String,
    },
    /// The invocation-owned output root could not be removed.
    Cleanup {
        /// The exact path that cleanup refused.
        path: PathBuf,
        /// The rendered filesystem failure.
        detail: String,
        /// The terminal report finalized from the refused cleanup.
        report: Box<Report>,
    },
    /// Cleanup refused without proving that the original root remains.
    CleanupUnverified {
        /// The exact path-free filesystem cleanup refusal.
        refusal: CleanupRefusal,
        /// Why no retained-root report can be emitted.
        reason: CleanupRetentionReason,
    },
    /// Planned terminal evidence survived a path-free cleanup refusal.
    CleanupUnverifiedReported {
        /// The exact path-free filesystem cleanup refusal.
        refusal: CleanupRefusal,
        /// Why no retained-root report can name a path.
        reason: CleanupRetentionReason,
        /// The complete V4 terminal report.
        report: Box<Report>,
    },
    /// Cleanup and an earlier invocation failed without a retained root.
    CleanupAfterUnverified {
        /// The non-recursive primary, cleanup, and retention evidence.
        failure: Box<UnverifiedCleanupAfterFailure>,
    },
    /// Cleanup failed after an earlier invocation refusal.
    CleanupAfterFailure {
        /// The exact non-recursive primary and cleanup evidence.
        failure: Box<CleanupAfterFailure>,
    },
    /// One pre-plan refusal carrying its complete taskless terminal report.
    ReportedFailure {
        /// The exact primary refusal and terminal evidence.
        failure: Box<ReportedFailure>,
    },
    /// One planned invocation refusal carrying complete V4 terminal evidence.
    ReportedRunFailure {
        /// The additive execution, postflight, and report evidence.
        failure: Box<ReportedRunFailure>,
    },
    /// Cleanup retained a root after one reported pre-plan refusal.
    CleanupAfterReportedFailure {
        /// The exact primary, cleanup, and terminal evidence.
        failure: Box<CleanupAfterReportedFailure>,
    },
    /// Terminal evidence composition refused after one pre-plan failure.
    EvidenceAfterFailure {
        /// The exact primary, evidence refusal, and path-free cleanup state.
        failure: Box<EvidenceAfterFailure>,
    },
    /// The invocation ran in a directory the model cannot name.
    Directory {
        /// The refused directory.
        directory: String,
    },
    /// The process current directory could not be acquired at all.
    CurrentDirectory {
        /// The path-free operating-system failure category.
        detail: String,
    },
}

/// One invocation refusal retained beside a later cleanup refusal.
///
/// The private closed kind excludes cleanup errors, so a combined cleanup
/// failure cannot recursively contain another combined cleanup failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrimaryFailure(PrimaryFailureKind);

/// The closed set of failures that can precede invocation-root cleanup.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PrimaryFailureKind {
    /// The combined target selection was invalid.
    Selection(selection::Error),
    /// The selector text was invalid.
    Selector(selector::Error),
    /// Repository preflight refused.
    Preflight(snapshot::Error),
    /// Change resolution refused.
    Resolve(normalize::Error),
    /// Workspace acquisition refused.
    Workspace(metadata::Error),
    /// Changed-function discovery refused.
    Discovery(Box<targets::Error>),
    /// Current-function discovery refused.
    CurrentDiscovery(Box<current::Error>),
    /// Runner inventory refused.
    Inventory(inventory::Error),
    /// Contract mapping refused.
    Contracts(map::Error),
    /// Plan construction refused.
    Plan(plan::Error),
    /// Coverage preparation or execution refused.
    Coverage(coverage_adapter::Error),
    /// Mutation preparation or execution refused.
    Mutation(mutation_adapter::Error),
    /// Completed coverage reports refused.
    CoverageReports(RunnerFailure),
    /// Completed mutation reports refused.
    MutationReports(RunnerFailure),
    /// Postflight stability refused.
    Postflight(postflight::Error),
    /// Tooling refused without a typed source.
    Tooling(String),
    /// A pipeline-owned pre-plan child was cancelled.
    PrePlanCancelled(PrePlanCancellation),
    /// A pre-plan Git dispatch was cancelled.
    PrePlanGitCancelled(PrePlanGitCancellation),
    /// Evidence composition refused.
    Evidence(evidence::Error),
    /// An invocation-root capability refused after root creation.
    OwnedRoot(String),
    /// The current directory was unusable.
    Directory(String),
    /// The current directory could not be acquired.
    CurrentDirectory(String),
}

/// One cleanup refusal paired with its exact earlier invocation refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupAfterFailure {
    /// The exact root whose explicit close refused.
    path: PathBuf,
    /// The rendered operating-system cleanup refusal.
    detail: String,
    /// The exact non-cleanup invocation refusal.
    primary: PrimaryFailure,
}

/// One earlier invocation refusal beside unverified cleanup retention.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnverifiedCleanupAfterFailure {
    /// The exact path-free filesystem cleanup refusal.
    refusal: CleanupRefusal,
    /// Why the lexical root cannot be reported as retained.
    reason: CleanupRetentionReason,
    /// The exact non-cleanup invocation refusal.
    primary: PrimaryFailure,
}

/// One pre-plan refusal paired with its complete taskless terminal report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportedFailure {
    /// The exact non-cleanup invocation refusal.
    primary: PrimaryFailure,
    /// The sole complete taskless terminal report.
    report: Report,
}

/// Additive failures and terminal evidence for one planned invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportedRunFailure {
    /// An optional setup, execution, or report-collection refusal.
    execution: Option<PrimaryFailure>,
    /// An optional input-stability refusal observed after execution.
    postflight: Option<postflight::Error>,
    /// The sole complete planned terminal report.
    report: Report,
}

/// One verified retained root after a reported pre-plan refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupAfterReportedFailure {
    /// The exact root whose explicit close refused.
    path: PathBuf,
    /// The rendered operating-system cleanup refusal.
    detail: String,
    /// The exact non-cleanup invocation refusal.
    primary: PrimaryFailure,
    /// The sole complete taskless terminal report.
    report: Report,
}

/// Why terminal evidence could not be attached to one pre-plan refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceAfterFailure {
    /// The exact non-cleanup invocation refusal.
    primary: PrimaryFailure,
    /// The exact evidence-composition refusal.
    evidence: evidence::Error,
    /// The exact closed cleanup state after evidence composition refused.
    cleanup: EvidenceFailureCleanup,
}

/// Path-free cleanup state after evidence composition refused.
#[derive(Debug, Clone, PartialEq, Eq)]
enum EvidenceFailureCleanup {
    /// No invocation root existed, so there was nothing to clean.
    NotCreated,
    /// Explicit root removal succeeded.
    Removed,
    /// Cleanup refused; its lexical target is deliberately unavailable.
    Refused(CleanupRefusal),
}

impl Error {
    /// The broad failure class this refusal belongs to.
    #[inline]
    #[must_use]
    pub const fn class(&self) -> FailureClass {
        match self {
            Self::Selection { .. } | Self::Selector { .. } => FailureClass::Selector,
            Self::Preflight { source } => source.class(),
            Self::Resolve { source } => source.class(),
            Self::Workspace { source } => source.class(),
            Self::Discovery { source } => source.class(),
            Self::CurrentDiscovery { source } => source.class(),
            Self::Inventory { source } => source.class(),
            Self::Contracts { source } => source.class(),
            Self::Plan { source } => source.class(),
            Self::Coverage { source } => source.class(),
            Self::Mutation { source } => source.class(),
            Self::CoverageReports { source } | Self::MutationReports { source } => source.class,
            Self::Postflight { source } => source.class(),
            Self::Tooling { .. }
            | Self::PrePlanCancelled { .. }
            | Self::PrePlanGitCancelled { .. }
            | Self::Evidence { .. } => FailureClass::Tooling,
            Self::CompletedChild { failure } => failure.primary.class(),
            Self::ReportedFailure { failure } => failure.primary.class(),
            Self::ReportedRunFailure { failure } => failure.class(),
            Self::OwnedRoot { .. }
            | Self::Cleanup { .. }
            | Self::CleanupUnverified { .. }
            | Self::CleanupUnverifiedReported { .. }
            | Self::CleanupAfterUnverified { .. }
            | Self::CleanupAfterFailure { .. }
            | Self::CleanupAfterReportedFailure { .. }
            | Self::Directory { .. }
            | Self::CurrentDirectory { .. } => FailureClass::Repository,
            Self::EvidenceAfterFailure { failure } => match failure.cleanup {
                EvidenceFailureCleanup::NotCreated | EvidenceFailureCleanup::Removed => {
                    FailureClass::Tooling
                }
                EvidenceFailureCleanup::Refused(_) => FailureClass::Repository,
            },
        }
    }

    /// The exit status this refusal carries.
    #[inline]
    #[must_use]
    pub const fn exit_status(&self) -> ExitStatus {
        ExitStatus::Failed(self.class())
    }

    /// The terminal report retained by a cleanup-only refusal.
    #[inline]
    #[must_use]
    pub const fn terminal_report(&self) -> Option<&Report> {
        match self {
            Self::Cleanup { report, .. } | Self::CleanupUnverifiedReported { report, .. } => {
                Some(report)
            }
            Self::ReportedFailure { failure } => Some(&failure.report),
            Self::ReportedRunFailure { failure } => Some(&failure.report),
            Self::CleanupAfterReportedFailure { failure } => Some(&failure.report),
            Self::Selection { .. }
            | Self::Selector { .. }
            | Self::Preflight { .. }
            | Self::Resolve { .. }
            | Self::Workspace { .. }
            | Self::Discovery { .. }
            | Self::CurrentDiscovery { .. }
            | Self::Inventory { .. }
            | Self::Contracts { .. }
            | Self::Plan { .. }
            | Self::Coverage { .. }
            | Self::Mutation { .. }
            | Self::CoverageReports { .. }
            | Self::MutationReports { .. }
            | Self::Postflight { .. }
            | Self::Tooling { .. }
            | Self::PrePlanCancelled { .. }
            | Self::CompletedChild { .. }
            | Self::PrePlanGitCancelled { .. }
            | Self::Evidence { .. }
            | Self::OwnedRoot { .. }
            | Self::CleanupUnverified { .. }
            | Self::CleanupAfterUnverified { .. }
            | Self::CleanupAfterFailure { .. }
            | Self::EvidenceAfterFailure { .. }
            | Self::Directory { .. }
            | Self::CurrentDirectory { .. } => None,
        }
    }

    /// Returns combined cleanup evidence to owner-local tests.
    #[cfg(test)]
    const fn cleanup_failure(&self) -> Option<&CleanupAfterFailure> {
        match self {
            Self::CleanupAfterFailure { failure } => Some(failure),
            Self::Selection { .. }
            | Self::Selector { .. }
            | Self::Preflight { .. }
            | Self::Resolve { .. }
            | Self::Workspace { .. }
            | Self::Discovery { .. }
            | Self::CurrentDiscovery { .. }
            | Self::Inventory { .. }
            | Self::Contracts { .. }
            | Self::Plan { .. }
            | Self::Coverage { .. }
            | Self::Mutation { .. }
            | Self::CoverageReports { .. }
            | Self::MutationReports { .. }
            | Self::Postflight { .. }
            | Self::Tooling { .. }
            | Self::PrePlanCancelled { .. }
            | Self::CompletedChild { .. }
            | Self::PrePlanGitCancelled { .. }
            | Self::Evidence { .. }
            | Self::OwnedRoot { .. }
            | Self::Cleanup { .. }
            | Self::CleanupUnverified { .. }
            | Self::CleanupUnverifiedReported { .. }
            | Self::CleanupAfterUnverified { .. }
            | Self::ReportedFailure { .. }
            | Self::ReportedRunFailure { .. }
            | Self::CleanupAfterReportedFailure { .. }
            | Self::EvidenceAfterFailure { .. }
            | Self::Directory { .. }
            | Self::CurrentDirectory { .. } => None,
        }
    }
}

impl PrimaryFailure {
    /// Narrows one pre-cleanup pipeline error into the non-recursive carrier.
    fn from_error(error: Error) -> Result<Self, Error> {
        let kind = match error {
            Error::Selection { source } => PrimaryFailureKind::Selection(source),
            Error::Selector { source } => PrimaryFailureKind::Selector(source),
            Error::Preflight { source } => PrimaryFailureKind::Preflight(source),
            Error::Resolve { source } => PrimaryFailureKind::Resolve(source),
            Error::Workspace { source } => PrimaryFailureKind::Workspace(source),
            Error::Discovery { source } => PrimaryFailureKind::Discovery(source),
            Error::CurrentDiscovery { source } => PrimaryFailureKind::CurrentDiscovery(source),
            Error::Inventory { source } => PrimaryFailureKind::Inventory(source),
            Error::Contracts { source } => PrimaryFailureKind::Contracts(source),
            Error::Plan { source } => PrimaryFailureKind::Plan(source),
            Error::Coverage { source } => PrimaryFailureKind::Coverage(source),
            Error::Mutation { source } => PrimaryFailureKind::Mutation(source),
            Error::CoverageReports { source } => PrimaryFailureKind::CoverageReports(source),
            Error::MutationReports { source } => PrimaryFailureKind::MutationReports(source),
            Error::Postflight { source } => PrimaryFailureKind::Postflight(source),
            Error::Tooling { detail } => PrimaryFailureKind::Tooling(detail),
            Error::PrePlanCancelled { failure } => PrimaryFailureKind::PrePlanCancelled(failure),
            Error::CompletedChild { failure } => {
                return Self::from_error(failure.primary);
            }
            Error::PrePlanGitCancelled { failure } => {
                PrimaryFailureKind::PrePlanGitCancelled(failure)
            }
            Error::Evidence { source } => PrimaryFailureKind::Evidence(source),
            Error::OwnedRoot { detail } => PrimaryFailureKind::OwnedRoot(detail),
            Error::Directory { directory } => PrimaryFailureKind::Directory(directory),
            Error::CurrentDirectory { detail } => PrimaryFailureKind::CurrentDirectory(detail),
            Error::Cleanup { .. }
            | Error::CleanupUnverified { .. }
            | Error::CleanupUnverifiedReported { .. }
            | Error::CleanupAfterUnverified { .. }
            | Error::CleanupAfterFailure { .. }
            | Error::ReportedFailure { .. }
            | Error::ReportedRunFailure { .. }
            | Error::CleanupAfterReportedFailure { .. }
            | Error::EvidenceAfterFailure { .. } => return Err(error),
        };
        Ok(Self(kind))
    }

    /// The broad class of the retained primary refusal.
    #[inline]
    #[must_use]
    pub const fn class(&self) -> FailureClass {
        match &self.0 {
            PrimaryFailureKind::Selection(_) | PrimaryFailureKind::Selector(_) => {
                FailureClass::Selector
            }
            PrimaryFailureKind::Preflight(source) => source.class(),
            PrimaryFailureKind::Resolve(source) => source.class(),
            PrimaryFailureKind::Workspace(source) => source.class(),
            PrimaryFailureKind::Discovery(source) => source.class(),
            PrimaryFailureKind::CurrentDiscovery(source) => source.class(),
            PrimaryFailureKind::Inventory(source) => source.class(),
            PrimaryFailureKind::Contracts(source) => source.class(),
            PrimaryFailureKind::Plan(source) => source.class(),
            PrimaryFailureKind::Coverage(source) => source.class(),
            PrimaryFailureKind::Mutation(source) => source.class(),
            PrimaryFailureKind::CoverageReports(source)
            | PrimaryFailureKind::MutationReports(source) => source.class,
            PrimaryFailureKind::Postflight(source) => source.class(),
            PrimaryFailureKind::Tooling(_)
            | PrimaryFailureKind::PrePlanCancelled(_)
            | PrimaryFailureKind::PrePlanGitCancelled(_)
            | PrimaryFailureKind::Evidence(_) => FailureClass::Tooling,
            PrimaryFailureKind::OwnedRoot(_)
            | PrimaryFailureKind::Directory(_)
            | PrimaryFailureKind::CurrentDirectory(_) => FailureClass::Repository,
        }
    }

    /// The exact pre-plan cancellation retained by this primary, if present.
    #[inline]
    #[must_use]
    pub const fn pre_plan_cancellation(&self) -> Option<&PrePlanCancellation> {
        match &self.0 {
            PrimaryFailureKind::PrePlanCancelled(failure) => Some(failure),
            PrimaryFailureKind::Selection(_)
            | PrimaryFailureKind::Selector(_)
            | PrimaryFailureKind::Preflight(_)
            | PrimaryFailureKind::Resolve(_)
            | PrimaryFailureKind::Workspace(_)
            | PrimaryFailureKind::Discovery(_)
            | PrimaryFailureKind::CurrentDiscovery(_)
            | PrimaryFailureKind::Inventory(_)
            | PrimaryFailureKind::Contracts(_)
            | PrimaryFailureKind::Plan(_)
            | PrimaryFailureKind::Coverage(_)
            | PrimaryFailureKind::Mutation(_)
            | PrimaryFailureKind::CoverageReports(_)
            | PrimaryFailureKind::MutationReports(_)
            | PrimaryFailureKind::Postflight(_)
            | PrimaryFailureKind::Tooling(_)
            | PrimaryFailureKind::PrePlanGitCancelled(_)
            | PrimaryFailureKind::Evidence(_)
            | PrimaryFailureKind::OwnedRoot(_)
            | PrimaryFailureKind::Directory(_)
            | PrimaryFailureKind::CurrentDirectory(_) => None,
        }
    }

    /// The exact pre-plan Git cancellation, when this is that primary.
    #[inline]
    #[must_use]
    pub const fn pre_plan_git_cancellation(&self) -> Option<&PrePlanGitCancellation> {
        match &self.0 {
            PrimaryFailureKind::PrePlanGitCancelled(failure) => Some(failure),
            PrimaryFailureKind::Selection(_)
            | PrimaryFailureKind::Selector(_)
            | PrimaryFailureKind::Preflight(_)
            | PrimaryFailureKind::Resolve(_)
            | PrimaryFailureKind::Workspace(_)
            | PrimaryFailureKind::Discovery(_)
            | PrimaryFailureKind::CurrentDiscovery(_)
            | PrimaryFailureKind::Inventory(_)
            | PrimaryFailureKind::Contracts(_)
            | PrimaryFailureKind::Plan(_)
            | PrimaryFailureKind::Coverage(_)
            | PrimaryFailureKind::Mutation(_)
            | PrimaryFailureKind::CoverageReports(_)
            | PrimaryFailureKind::MutationReports(_)
            | PrimaryFailureKind::Postflight(_)
            | PrimaryFailureKind::Tooling(_)
            | PrimaryFailureKind::PrePlanCancelled(_)
            | PrimaryFailureKind::Evidence(_)
            | PrimaryFailureKind::OwnedRoot(_)
            | PrimaryFailureKind::Directory(_)
            | PrimaryFailureKind::CurrentDirectory(_) => None,
        }
    }
}

impl ReportedFailure {
    /// The exact refusal that prevented planning.
    #[inline]
    #[must_use]
    pub const fn primary(&self) -> &PrimaryFailure {
        &self.primary
    }

    /// The sole complete taskless terminal report.
    #[inline]
    #[must_use]
    pub const fn report(&self) -> &Report {
        &self.report
    }
}

impl ReportedRunFailure {
    /// The precedence class: postflight outranks execution.
    #[inline]
    #[must_use]
    pub const fn class(&self) -> FailureClass {
        match (&self.postflight, &self.execution) {
            (Some(source), _) => source.class(),
            (None, Some(primary)) => primary.class(),
            (None, None) => FailureClass::Internal,
        }
    }

    /// The sole complete planned terminal report.
    #[inline]
    #[must_use]
    pub const fn report(&self) -> &Report {
        &self.report
    }
}

impl CleanupAfterReportedFailure {
    /// The exact refusal that prevented planning.
    #[inline]
    #[must_use]
    pub const fn primary(&self) -> &PrimaryFailure {
        &self.primary
    }

    /// The sole complete taskless terminal report.
    #[inline]
    #[must_use]
    pub const fn report(&self) -> &Report {
        &self.report
    }
}

impl CleanupAfterFailure {
    /// The exact root whose explicit close refused.
    #[inline]
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The rendered operating-system cleanup refusal.
    #[inline]
    #[must_use]
    pub fn detail(&self) -> &str {
        &self.detail
    }

    /// The exact non-cleanup invocation refusal.
    #[inline]
    #[must_use]
    pub const fn primary(&self) -> &PrimaryFailure {
        &self.primary
    }
}

impl UnverifiedCleanupAfterFailure {
    /// The exact path-free filesystem cleanup refusal.
    #[inline]
    #[must_use]
    pub const fn refusal(&self) -> &CleanupRefusal {
        &self.refusal
    }

    /// Why the lexical root cannot be reported as retained.
    #[inline]
    #[must_use]
    pub const fn reason(&self) -> &CleanupRetentionReason {
        &self.reason
    }

    /// The exact non-cleanup invocation refusal.
    #[inline]
    #[must_use]
    pub const fn primary(&self) -> &PrimaryFailure {
        &self.primary
    }
}

impl fmt::Display for PrimaryFailure {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            PrimaryFailureKind::Selection(source) => write!(f, "{source}"),
            PrimaryFailureKind::Selector(source) => write!(f, "{source}"),
            PrimaryFailureKind::Preflight(source) => write!(f, "{source}"),
            PrimaryFailureKind::Resolve(source) => write!(f, "{source}"),
            PrimaryFailureKind::Workspace(source) => write!(f, "{source}"),
            PrimaryFailureKind::Discovery(source) => write!(f, "{source}"),
            PrimaryFailureKind::CurrentDiscovery(source) => write!(f, "{source}"),
            PrimaryFailureKind::Inventory(source) => write!(f, "{source}"),
            PrimaryFailureKind::Contracts(source) => write!(f, "{source}"),
            PrimaryFailureKind::Plan(source) => write!(f, "{source}"),
            PrimaryFailureKind::Coverage(source) => write!(f, "{source}"),
            PrimaryFailureKind::Mutation(source) => write!(f, "{source}"),
            PrimaryFailureKind::CoverageReports(source)
            | PrimaryFailureKind::MutationReports(source) => write!(f, "{}", source.detail),
            PrimaryFailureKind::Postflight(source) => write!(f, "{source}"),
            PrimaryFailureKind::Tooling(detail) => write!(f, "{detail}"),
            PrimaryFailureKind::PrePlanCancelled(failure) => write!(
                f,
                "the pre-plan child {} was cancelled after {}",
                failure.request().rendered(),
                failure.cause()
            ),
            PrimaryFailureKind::PrePlanGitCancelled(failure) => write!(
                f,
                "git {} was cancelled after {}",
                failure.arguments().join(" "),
                failure.cause()
            ),
            PrimaryFailureKind::Evidence(source) => write!(f, "{source}"),
            PrimaryFailureKind::OwnedRoot(detail) => write!(
                f,
                "the invocation-owned output root could not be created: {detail}"
            ),
            PrimaryFailureKind::Directory(directory) => {
                write!(f, "the directory {directory} is not a usable absolute path")
            }
            PrimaryFailureKind::CurrentDirectory(detail) => {
                write!(f, "the current directory could not be read: {detail}")
            }
        }
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the provided defaults for the remaining methods are correct for this error"
)]
impl error::Error for PrimaryFailure {}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Selection { source } => write!(f, "{source}"),
            Self::Selector { source } => write!(f, "{source}"),
            Self::Preflight { source } => write!(f, "{source}"),
            Self::Resolve { source } => write!(f, "{source}"),
            Self::Workspace { source } => write!(f, "{source}"),
            Self::Discovery { source } => write!(f, "{source}"),
            Self::CurrentDiscovery { source } => write!(f, "{source}"),
            Self::Inventory { source } => write!(f, "{source}"),
            Self::Contracts { source } => write!(f, "{source}"),
            Self::Plan { source } => write!(f, "{source}"),
            Self::Coverage { source } => write!(f, "{source}"),
            Self::Mutation { source } => write!(f, "{source}"),
            Self::CoverageReports { source } | Self::MutationReports { source } => {
                write!(f, "{}", source.detail)
            }
            Self::Postflight { source } => write!(f, "{source}"),
            Self::Tooling { detail } => write!(f, "{detail}"),
            Self::PrePlanCancelled { failure } => write!(
                f,
                "the pre-plan child {} was cancelled after {}",
                failure.request().rendered(),
                failure.cause()
            ),
            Self::CompletedChild { failure } => write!(f, "{}", failure.primary),
            Self::PrePlanGitCancelled { failure } => write!(
                f,
                "git {} was cancelled after {}",
                failure.arguments().join(" "),
                failure.cause()
            ),
            Self::Evidence { source } => write!(f, "{source}"),
            Self::OwnedRoot { detail } => write!(
                f,
                "the invocation-owned output root could not be created: {detail}"
            ),
            Self::Cleanup { path, detail, .. } => write!(
                f,
                "the invocation-owned output root {} could not be removed: {detail}",
                path.display()
            ),
            Self::CleanupUnverified { refusal, reason } => {
                write!(f, "{refusal}, but {reason}")
            }
            Self::CleanupUnverifiedReported {
                refusal, reason, ..
            } => write!(f, "{refusal}, but {reason}"),
            Self::CleanupAfterUnverified { failure } => write!(
                f,
                "the invocation failed and {}; {}",
                failure.refusal, failure.reason
            ),
            Self::CleanupAfterFailure { failure } => write!(
                f,
                "the invocation failed and its output root {} also could not be removed: {}",
                failure.path.display(),
                failure.detail
            ),
            Self::ReportedFailure { failure } => write!(f, "{}", failure.primary),
            Self::ReportedRunFailure { failure } => match (&failure.postflight, &failure.execution)
            {
                (Some(source), _) => write!(f, "{source}"),
                (None, Some(primary)) => write!(f, "{primary}"),
                (None, None) => write!(f, "the planned invocation failed without a cause"),
            },
            Self::CleanupAfterReportedFailure { failure } => write!(
                f,
                "the invocation failed and its output root {} also could not be removed: {}",
                failure.path.display(),
                failure.detail
            ),
            Self::EvidenceAfterFailure { failure } => match &failure.cleanup {
                EvidenceFailureCleanup::NotCreated => write!(
                    f,
                    "terminal evidence could not be composed before an invocation root existed: {}",
                    failure.evidence
                ),
                EvidenceFailureCleanup::Removed => write!(
                    f,
                    "terminal evidence could not be composed: {}",
                    failure.evidence
                ),
                EvidenceFailureCleanup::Refused(refusal) => write!(
                    f,
                    "the invocation failed and {refusal}; terminal evidence could not be \
                     composed: {}",
                    failure.evidence
                ),
            },
            Self::Directory { directory } => {
                write!(f, "the directory {directory} is not a usable absolute path")
            }
            Self::CurrentDirectory { detail } => {
                write!(f, "the current directory could not be read: {detail}")
            }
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
            Self::CleanupAfterFailure { failure } => Some(&failure.primary),
            Self::CleanupAfterUnverified { failure } => Some(&failure.primary),
            Self::CleanupAfterReportedFailure { failure } => Some(&failure.primary),
            Self::EvidenceAfterFailure { failure } => Some(&failure.primary),
            Self::CompletedChild { failure } => Some(&failure.primary),
            Self::Selection { .. }
            | Self::Selector { .. }
            | Self::Preflight { .. }
            | Self::Resolve { .. }
            | Self::Workspace { .. }
            | Self::Discovery { .. }
            | Self::CurrentDiscovery { .. }
            | Self::Inventory { .. }
            | Self::Contracts { .. }
            | Self::Plan { .. }
            | Self::Coverage { .. }
            | Self::Mutation { .. }
            | Self::CoverageReports { .. }
            | Self::MutationReports { .. }
            | Self::Postflight { .. }
            | Self::Tooling { .. }
            | Self::PrePlanCancelled { .. }
            | Self::PrePlanGitCancelled { .. }
            | Self::Evidence { .. }
            | Self::OwnedRoot { .. }
            | Self::Cleanup { .. }
            | Self::CleanupUnverified { .. }
            | Self::CleanupUnverifiedReported { .. }
            | Self::ReportedFailure { .. }
            | Self::ReportedRunFailure { .. }
            | Self::Directory { .. }
            | Self::CurrentDirectory { .. } => None,
        }
    }
}

/// One rendered invocation result.
#[expect(
    clippy::exhaustive_structs,
    reason = "a report is exactly its stream, its human rendering, and its status: a new component must break every constructor"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// The JSONL document for standard output.
    pub events: String,
    /// The human rendering for standard error.
    pub summary: String,
    /// The process exit status.
    pub status: ExitStatus,
}

/// Coverage outcomes and human reports tied to one captured tree.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CoverageDispatch {
    /// The exact after tree every target span addressed.
    after_tree: ObjectId,
    /// The exact canonical task identities from the sealed plan.
    tasks: Vec<TaskId>,
    /// Every terminal task in canonical plan order.
    outcomes: Vec<TaskOutcome>,
    /// Completed human reports in canonical task order.
    reports: Vec<(TaskId, TaskReport)>,
}

/// One mutation invocation projected without copying its affine authority.
#[derive(Debug)]
pub(crate) enum MutationDispatch {
    /// No mutation task was selected and no executor authority is needed.
    Empty {
        /// The exact after tree the empty selection addressed.
        after_tree: ObjectId,
    },
    /// One completed invocation retains its sole root and budget authority.
    Completed {
        /// The sealed plan, outcomes, analyses, readers, executor, and budget.
        run: Box<MutationRun>,
    },
}

impl MutationDispatch {
    /// Projects one completed invocation into the mode boundary.
    #[inline]
    #[must_use]
    fn completed(run: MutationRun) -> Self {
        Self::Completed { run: Box::new(run) }
    }

    /// The exact after tree every selected mutation task addressed.
    #[inline]
    #[must_use]
    pub(crate) const fn after_tree(&self) -> ObjectId {
        match self {
            Self::Empty { after_tree } => *after_tree,
            Self::Completed { run } => run.plan().selections().source().attributed().after_tree(),
        }
    }

    /// The exact canonical task identities from the sealed plan.
    #[inline]
    #[must_use]
    pub(crate) fn tasks(&self) -> &[Task] {
        match self {
            Self::Empty { .. } => &[],
            Self::Completed { run } => run.plan().plan().tasks(),
        }
    }

    /// Every terminal task in canonical plan order.
    #[inline]
    #[must_use]
    pub(crate) fn outcomes(&self) -> &[TaskOutcome] {
        match self {
            Self::Empty { .. } => &[],
            Self::Completed { run } => run.outcomes(),
        }
    }

    /// Derives completed human reports without consuming retained evidence.
    #[inline]
    #[must_use]
    pub(crate) fn reports(&self) -> Vec<MutationTaskReport> {
        match self {
            Self::Empty { .. } => Vec::new(),
            Self::Completed { run } => run.reports(),
        }
    }

    /// Borrows the completed affine invocation, when one exists.
    #[inline]
    #[must_use]
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "the later cleanup owner borrows the retained run")
    )]
    pub(crate) fn completed_run(&self) -> Option<&MutationRun> {
        match self {
            Self::Empty { .. } => None,
            Self::Completed { run } => Some(run.as_ref()),
        }
    }
}

/// Validates one mutation projection while retaining its affine dispatch.
#[inline]
#[cfg(test)]
pub(crate) fn summarize_mutation(
    snapshot: RepositorySnapshot,
    dispatch: MutationDispatch,
) -> Result<ModeSummary, Error> {
    ModeSummary::new(snapshot, ModeDispatch::Mutation(dispatch))
}

/// The complete terminal evidence produced by one verification mode.
#[derive(Debug)]
enum ModeDispatch {
    /// Default isolated nextest outcomes.
    Test(Vec<TaskOutcome>),
    /// Coverage outcomes with their exact reports and captured tree.
    Coverage(CoverageDispatch),
    /// Mutation outcomes retaining their sole invocation authority.
    Mutation(MutationDispatch),
    /// A plan existed, but a later execution boundary refused.
    Refused {
        /// The verification mode the sealed plan belongs to.
        mode: Mode,
        /// Every exact planned task and its retained terminal state.
        outcomes: Vec<TaskOutcome>,
    },
}

impl ModeDispatch {
    /// Every terminal task in canonical plan order.
    #[inline]
    #[must_use]
    #[cfg(test)]
    fn outcomes(&self) -> &[TaskOutcome] {
        match self {
            Self::Coverage(dispatch) => &dispatch.outcomes,
            Self::Mutation(dispatch) => dispatch.outcomes(),
            Self::Test(outcomes) | Self::Refused { outcomes, .. } => outcomes,
        }
    }
}

/// One mode dispatch with an optional post-plan execution refusal.
#[derive(Debug)]
struct DispatchAttempt {
    /// The exact outcomes and any retained mode authority.
    dispatch: ModeDispatch,
    /// The post-plan setup, execution, or collection refusal.
    failure: Option<Error>,
}

impl DispatchAttempt {
    /// Records one completed mode dispatch.
    #[inline]
    #[must_use]
    const fn completed(dispatch: ModeDispatch) -> Self {
        Self {
            dispatch,
            failure: None,
        }
    }

    /// Records one post-plan refusal and its exact task states.
    #[inline]
    #[must_use]
    const fn refused(mode: Mode, outcomes: Vec<TaskOutcome>, failure: Error) -> Self {
        Self {
            dispatch: ModeDispatch::Refused { mode, outcomes },
            failure: Some(failure),
        }
    }
}

/// A canonical run summary with any mode-specific human evidence.
#[derive(Debug)]
pub(crate) enum ModeSummary {
    /// Default test evidence needs no additional human report.
    Test(RunSummary),
    /// Coverage evidence retains its captured tree and task reports.
    Coverage {
        /// The canonical structured summary used for JSONL.
        summary: RunSummary,
        /// The exact after tree every report addressed.
        after_tree: ObjectId,
        /// The exact canonical task identities from the sealed plan.
        tasks: Vec<TaskId>,
        /// Completed human reports in canonical task order.
        reports: Vec<(TaskId, TaskReport)>,
    },
    /// Mutation evidence retains its sole affine dispatch authority.
    Mutation {
        /// The validated structured summary used for JSONL and status.
        summary: RunSummary,
        /// The exact invocation authority from which projection is derived.
        dispatch: MutationDispatch,
    },
    /// A post-plan refusal retains task outcomes but has no completed reports.
    Refused {
        /// The validated structured summary used for JSONL and status.
        summary: RunSummary,
    },
}

impl ModeSummary {
    #[expect(
        non_upper_case_globals,
        reason = "the compatibility projection preserves unchanged call sites while the contract function has a unique name"
    )]
    /// Compatibility alias preserving constructor-shaped call sites.
    const new: fn(RepositorySnapshot, ModeDispatch) -> Result<Self, Error> = Self::from_dispatch;

    /// Composes one canonical summary without discarding human evidence.
    fn from_dispatch(
        snapshot: RepositorySnapshot,
        mode_dispatch: ModeDispatch,
    ) -> Result<Self, Error> {
        match mode_dispatch {
            ModeDispatch::Test(outcomes) => {
                RunSummary::from_outcomes(snapshot, Mode::Test, outcomes)
                    .map(Self::Test)
                    .map_err(|source| Error::Plan {
                        source: plan::Error::Model { source },
                    })
            }
            ModeDispatch::Coverage(CoverageDispatch {
                after_tree,
                tasks,
                outcomes,
                reports,
            }) => RunSummary::from_outcomes(snapshot, Mode::Coverage, outcomes)
                .map(|summary| Self::Coverage {
                    summary,
                    after_tree,
                    tasks,
                    reports,
                })
                .map_err(|source| Error::Plan {
                    source: plan::Error::Model { source },
                }),
            ModeDispatch::Mutation(dispatch) => {
                let summary = RunSummary::from_outcomes(
                    snapshot,
                    Mode::Mutation,
                    dispatch.outcomes().to_vec(),
                );
                mutation_mode_summary(dispatch, summary)
            }
            ModeDispatch::Refused { mode, outcomes } => {
                RunSummary::from_outcomes(snapshot, mode, outcomes)
                    .map(|summary| Self::Refused { summary })
                    .map_err(|source| Error::Plan {
                        source: plan::Error::Model { source },
                    })
            }
        }
    }

    /// Separates deterministic JSONL input from human standard error.
    pub(crate) fn into_render_parts(self) -> (RunSummary, String) {
        match self {
            Self::Coverage {
                summary,
                after_tree,
                tasks,
                reports,
            } => {
                let mut human = format!(
                    "rust-test-isolator: coverage after tree {after_tree} produced {} report(s) \
                     for {} task(s)\n",
                    reports.len(),
                    tasks.len()
                );
                for (task, report) in reports {
                    human.push_str(&report.human(&task));
                }
                (summary, human)
            }
            Self::Mutation { summary, dispatch } => {
                let reports = dispatch.reports();
                let mut human = format!(
                    "rust-test-isolator: mutation after tree {} produced {} report(s) for {} task(s)\n",
                    dispatch.after_tree(),
                    reports.len(),
                    dispatch.tasks().len()
                );
                for report in reports {
                    human.push_str(&report.human());
                }
                (summary, human)
            }
            Self::Test(summary) | Self::Refused { summary } => (summary, String::new()),
        }
    }

    /// The canonical summary shared by every mode-specific presentation.
    #[inline]
    #[must_use]
    const fn summary(&self) -> &RunSummary {
        match self {
            Self::Test(summary)
            | Self::Coverage { summary, .. }
            | Self::Mutation { summary, .. }
            | Self::Refused { summary } => summary,
        }
    }
}

/// One validated planned summary with an optional execution refusal.
#[derive(Debug)]
struct ModeAttempt {
    /// The exact task summary and any retained mode authority.
    summary: ModeSummary,
    /// The closed non-cleanup failure when execution refused.
    failure: Option<PrimaryFailure>,
}

impl ModeAttempt {
    /// Validates one dispatch attempt without discarding its refusal.
    fn new(snapshot: RepositorySnapshot, attempt: DispatchAttempt) -> Result<Self, Error> {
        let failure = match attempt.failure {
            Some(primary) => Some(PrimaryFailure::from_error(primary)?),
            None => None,
        };
        ModeSummary::new(snapshot, attempt.dispatch).map(|summary| Self { summary, failure })
    }

    /// Whether this phase completed with a successful aggregate verdict.
    #[inline]
    #[must_use]
    fn passed(&self) -> bool {
        self.failure.is_none() && self.summary.summary().verdict() != task::AggregateVerdict::Failed
    }
}

/// Why a combined invocation did not start its mutation phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MutationSkip {
    /// Coverage did not complete successfully.
    CoverageFailed,
    /// Caller interruption closed child admission after coverage.
    Interrupted,
    /// Recorded inputs changed between phases.
    InputDrift,
    /// Mutation setup refused after Coverage completed.
    SetupRefused,
}

impl MutationSkip {
    /// The stable machine-readable reason.
    #[inline]
    #[must_use]
    const fn name(self) -> &'static str {
        match self {
            Self::CoverageFailed => "coverage_failed",
            Self::Interrupted => "interrupted",
            Self::InputDrift => "input_drift",
            Self::SetupRefused => "mutation_refused",
        }
    }
}

/// The execution evidence for one invocation workflow.
#[derive(Debug)]
enum InvocationAttempt {
    /// One existing standalone verification mode.
    Single(ModeAttempt),
    /// Coverage followed conditionally by Mutation.
    Combined {
        /// The always-attempted Coverage phase.
        coverage: ModeAttempt,
        /// Mutation evidence when the phase was admitted.
        mutation: Option<Box<ModeAttempt>>,
        /// A pre-plan Mutation refusal after successful Coverage.
        mutation_failure: Option<RunFailure>,
        /// The exact reason Mutation was not admitted.
        skipped: Option<MutationSkip>,
    },
}

/// Retains one mutation dispatch beside its independently validated summary.
fn mutation_mode_summary(
    dispatch: MutationDispatch,
    summary_result: Result<RunSummary, task::Error>,
) -> Result<ModeSummary, Error> {
    summary_result
        .map(|summary| ModeSummary::Mutation { summary, dispatch })
        .map_err(|source| Error::Plan {
            source: plan::Error::Model { source },
        })
}

/// The command-line inputs one invocation runs under.
#[expect(
    clippy::exhaustive_structs,
    reason = "the request is exactly the surface of ARCHITECTURE Section 3: a new option must break every constructor"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    /// The caller's optional selector text.
    pub selector: Option<String>,
    /// The caller's repeatable exact function queries.
    pub functions: Vec<String>,
    /// Whether every active current production function is selected.
    pub all_functions: bool,
    /// The requested verification workflow.
    pub mode: Workflow,
    /// The maximum number of outer tasks in flight.
    pub jobs: JobLimit,
    /// Whether scheduling stops after the first decisive failure.
    pub fail_fast: bool,
    /// Whether skipped constructs are rendered to standard error.
    pub verbose: bool,
}

/// The exact request and cancellation authority governing one schedule.
#[derive(Debug, Clone, Copy)]
struct RunControl<'invocation> {
    /// The immutable public invocation request.
    request: &'invocation Request,
    /// The caller-owned authority shared by every scheduled task.
    cancellation: &'invocation Cancellation,
}

impl<'invocation> RunControl<'invocation> {
    /// Binds one request to the cancellation authority that governs it.
    #[inline]
    #[must_use]
    const fn new(request: &'invocation Request, cancellation: &'invocation Cancellation) -> Self {
        Self {
            request,
            cancellation,
        }
    }
}

/// The pinned tools and effective Cargo axes shared by one run.
#[derive(Debug, Clone, Copy)]
struct CargoExecutionContext<'invocation> {
    /// Exact tool identities admitted by preflight.
    versions: &'invocation ToolVersions,
    /// The effective Cargo axes every child reproduces.
    configuration: &'invocation BuildConfiguration,
}

/// The exact ignored, external, and ambient Cargo inputs captured for one run.
#[derive(Debug)]
struct CapturedCargoInputs {
    /// Filesystem inputs retained for lock seeding and postflight verification.
    configuration: configuration::ConfigurationInputs,
    /// Ambient inputs retained for Cargo-home resolution and postflight.
    environment: configuration::InheritedEnvironment,
    /// Non-secret identity stored in the repository snapshot.
    identity: CargoExecutionInputs,
}

impl<'invocation> CargoExecutionContext<'invocation> {
    /// Binds admitted tools to the effective Cargo axes they must reproduce.
    #[inline]
    #[must_use]
    const fn new(
        versions: &'invocation ToolVersions,
        configuration: &'invocation BuildConfiguration,
    ) -> Self {
        Self {
            versions,
            configuration,
        }
    }
}

/// Runs one invocation from the given directory.
///
/// # Errors
///
/// Returns a typed refusal for every phase that cannot complete,
/// including postflight input drift.
#[inline]
pub fn run(request: &Request, directory: &Path) -> Result<Report, Error> {
    run_cancellable(request, directory, &Cancellation::new())
}

/// Runs one invocation under caller-owned cancellation authority.
///
/// # Errors
///
/// Returns a typed refusal for every phase that cannot complete, including
/// poisoned cancellation and postflight input drift.
#[inline]
pub fn run_cancellable(
    request: &Request,
    directory: &Path,
    cancellation: &Cancellation,
) -> Result<Report, Error> {
    run_with_cancellation(ProcessExecutor, request, directory, cancellation)
}

/// Builds the one taskless terminal refusal for a current-directory lookup
/// that failed before an invocation root could exist.
#[inline]
#[must_use]
pub fn current_directory_failure(request: &Request, kind: io::ErrorKind) -> Error {
    if let Err(source) = selection::validate_query_bounds(&request.functions) {
        return selection_error(source);
    }
    report_without_owned_root(
        request,
        Error::CurrentDirectory {
            detail: kind.to_string(),
        },
    )
}

/// Runs one invocation through an injected child-process boundary.
#[cfg(test)]
fn run_with<E>(executor: E, request: &Request, directory: &Path) -> Result<Report, Error>
where
    E: Executor + Sync,
{
    run_with_cancellation(executor, request, directory, &Cancellation::new())
}

/// Runs one injected invocation under caller-owned cancellation authority.
fn run_with_cancellation<E>(
    executor: E,
    request: &Request,
    directory: &Path,
    cancellation: &Cancellation,
) -> Result<Report, Error>
where
    E: Executor + Sync,
{
    run_with_cleanup(
        executor,
        request,
        directory,
        cancellation,
        Box::new(TempDir::close),
    )
}

/// Runs one injected invocation through one explicit cleanup operation.
fn run_with_cleanup<E>(
    initial_executor: E,
    request: &Request,
    directory: &Path,
    cancellation: &Cancellation,
    cleanup_fn: Box<dyn FnOnce(TempDir) -> io::Result<()> + '_>,
) -> Result<Report, Error>
where
    E: Executor + Sync,
{
    selection::validate_query_bounds(&request.functions).map_err(selection_error)?;
    let root = owned_root();
    run_with_cleanup_and_root(
        initial_executor,
        request,
        directory,
        cancellation,
        cleanup_fn,
        root,
    )
}

/// Runs one invocation from an explicitly acquired or refused root capability.
#[expect(
    clippy::too_many_lines,
    clippy::return_and_then,
    reason = "the flat result chain makes every phase transition explicit and branch-free"
)]
fn run_with_cleanup_and_root<E>(
    initial_executor: E,
    request: &Request,
    directory: &Path,
    cancellation: &Cancellation,
    cleanup_fn: Box<dyn FnOnce(TempDir) -> io::Result<()> + '_>,
    owned_root_result: Result<OwnedRoot, Error>,
) -> Result<Report, Error>
where
    E: Executor + Sync,
{
    let owned_directory = match owned_root_result {
        Ok(owned_directory) => owned_directory,
        Err(primary) => return Err(report_without_owned_root(request, primary)),
    };
    let process_git =
        ProcessRunner::with_artifact_root(directory.to_path_buf(), owned_directory.identity());
    let git = CancellableRunner::new(&process_git, cancellation);
    let parsed_selection = TargetSelection::parse_selection(
        request.selector.as_deref(),
        &request.functions,
        request.all_functions,
    );
    let result = parsed_selection
        .map_err(selection_error)
        .map_err(|primary| before_report_refusal(PlanlessStage::Selector, primary))
        .map(|selection| (initial_executor, selection))
        .and_then(|(executor, selection)| {
            git_stage(
                PlanlessGitStage::Preflight,
                &git,
                snapshot::root(&git)
                    .map_err(preflight_error)
                    .map_err(RunFailure::from),
            )
            .map(|root| (executor, selection, root))
        })
        .and_then(|(executor, selection, root)| {
            git_stage(
                PlanlessGitStage::Preflight,
                &git,
                snapshot::read(&git)
                    .map_err(preflight_error)
                    .map_err(RunFailure::from),
            )
            .map(|inputs| (executor, selection, root, inputs))
        })
        .and_then(|(executor, selection, root, inputs)| {
            let owned_root = owned_directory.absolute().clone();
            configuration::InheritedEnvironment::capture(&REMOVED_VARIABLES)
                .map_err(configuration_snapshot_error)
                .map_err(preflight_error)
                .map_err(before_report_preflight)
                .and_then(|environment| {
                    exact_cargo_version(&executor, directory, cancellation)
                        .map_err(before_report_probe)
                        .map(|()| environment)
                })
                .and_then(|environment| {
                    cargo_workspace(&executor, directory, &root, &owned_root, cancellation)
                        .map_err(before_report_probe)
                        .map(|workspace| (workspace, environment))
                })
                .and_then(|(workspace, environment)| {
                    let workspace_path = PathBuf::from(workspace.absolute.to_string());
                    cargo_configuration_inputs(&workspace_path, &workspace.absolute, environment)
                        .map_err(preflight_error)
                        .map_err(before_report_preflight)
                        .map(|cargo_inputs| (workspace, cargo_inputs))
                })
                .and_then(|(workspace, cargo_inputs)| {
                    let workspace_path = PathBuf::from(workspace.absolute.to_string());
                    prepare_cargo_lockfile(
                        &executor,
                        &workspace_path,
                        &owned_root,
                        &cargo_inputs.configuration,
                        cancellation,
                    )
                    .map_err(before_report_probe)
                    .and_then(|()| {
                        nextest::prepare_isolated_configuration(Path::new(&owned_root.to_string()))
                            .map(|_path| ())
                            .map_err(nextest_configuration_error)
                    })
                    .map(|()| (workspace, cargo_inputs))
                })
                .and_then(|(workspace, cargo_inputs)| {
                    let workspace_path = PathBuf::from(workspace.absolute.to_string());
                    let owned_path = PathBuf::from(owned_root.to_string());
                    let environment = cargo_environment(
                        &owned_path.join("probe-target"),
                        &owned_path.join("Cargo.lock"),
                    );
                    preflight_tool_versions(
                        request.mode,
                        &executor,
                        &workspace_path,
                        &environment,
                        cancellation,
                    )
                    .map_err(before_report_probe)
                    .map(|versions| (workspace, cargo_inputs, versions))
                })
                .and_then(|(workspace, cargo_inputs, tool_versions)| {
                    prepared_run_inputs(Ok(tool_versions), Ok(owned_root))
                        .map_err(before_report_preflight)
                        .map(|(prepared_versions, prepared_root)| {
                            (workspace, cargo_inputs, prepared_versions, prepared_root)
                        })
                })
                .map(|(workspace, cargo_inputs, versions, prepared_owned_root)| {
                    (
                        executor,
                        selection,
                        root,
                        workspace,
                        cargo_inputs,
                        inputs,
                        versions,
                        prepared_owned_root,
                    )
                })
        })
        .and_then(
            |(executor, selection, root, workspace, cargo_inputs, inputs, versions, owned_root)| {
                let workspace_path = PathBuf::from(workspace.absolute.to_string());
                build_configuration(&executor, &workspace_path, cancellation)
                    .map_err(before_report_probe)
                    .map(|configuration| {
                        (
                            executor,
                            selection,
                            root,
                            workspace,
                            cargo_inputs,
                            inputs,
                            versions,
                            owned_root,
                            configuration,
                        )
                    })
            },
        )
        .and_then(
            |(
                executor,
                selection,
                root,
                workspace,
                cargo_inputs,
                inputs,
                versions,
                owned_root,
                configuration,
            )| {
                inputs
                    .into_snapshot(
                        root.clone(),
                        workspace.relative.clone(),
                        configuration,
                        cargo_inputs.identity,
                        BTreeSet::from([owned_root.clone()]),
                        versions.clone(),
                    )
                    .map_err(preflight_error)
                    .map_err(before_report_preflight)
                    .map(|snapshot| {
                        (
                            executor,
                            selection,
                            root,
                            workspace,
                            cargo_inputs,
                            inputs,
                            versions,
                            owned_root,
                            snapshot,
                        )
                    })
            },
        )
        .and_then(
            |(
                executor,
                selection,
                root,
                workspace,
                cargo_inputs,
                inputs,
                versions,
                owned_root,
                snapshot,
            )| {
                resolve_target_selection(&git, selection, inputs).map(|resolved_selection| {
                    (
                        executor,
                        resolved_selection,
                        root,
                        workspace,
                        cargo_inputs,
                        inputs,
                        versions,
                        owned_root,
                        snapshot,
                    )
                })
            },
        )
        .and_then(
            |(
                executor,
                selection,
                root,
                workspace,
                cargo_inputs,
                inputs,
                versions,
                owned_root,
                snapshot,
            )| {
                let workspace_path = PathBuf::from(workspace.absolute.to_string());
                git_stage(
                    PlanlessGitStage::Discovery,
                    &git,
                    selected_discovery_for_run(
                        &git,
                        &executor,
                        &workspace_path,
                        DiscoveryContext::new(&root, &owned_root, snapshot.build_configuration()),
                        inputs.checkout(),
                        selection,
                        cancellation,
                    ),
                )
                .and_then(|(discovery, run_selection)| {
                    let configuration = snapshot.build_configuration().clone();
                    let cargo = CargoExecutionContext::new(&versions, &configuration);
                    invocation_attempt_for_run(
                        executor,
                        &discovery,
                        cargo,
                        &workspace.absolute,
                        &owned_root,
                        snapshot,
                        request,
                        cancellation,
                        &git,
                        inputs,
                        &cargo_inputs,
                    )
                    .map(|(attempt, boundary_refusal)| {
                        let stability = boundary_refusal.map_or_else(
                            || {
                                stability_for_run(
                                    &git,
                                    inputs,
                                    &cargo_inputs.configuration,
                                    &cargo_inputs.environment,
                                )
                            },
                            Err,
                        );
                        (run_selection, discovery, attempt, stability)
                    })
                })
            },
        );
    finalize_owned_run_result_with(owned_directory, result, request, cleanup_fn)
        .map(|finalized| terminalize(finalized, cancellation))
        .and_then(|terminalized| {
            let Terminalized {
                value: (selection, discovery, attempt, stability),
                cleanup,
                termination,
            } = terminalized;
            let report = match attempt {
                InvocationAttempt::Single(single_attempt) => render(
                    &selection,
                    request,
                    discovery.discovery(),
                    single_attempt,
                    stability,
                    &cleanup,
                    termination,
                ),
                InvocationAttempt::Combined {
                    coverage,
                    mutation,
                    mutation_failure,
                    skipped,
                } => render_combined(
                    &selection,
                    request,
                    discovery.discovery(),
                    coverage,
                    mutation,
                    mutation_failure,
                    skipped,
                    stability,
                    &cleanup,
                    termination,
                ),
            };
            finalize_terminal_report(cleanup, report)
        })
}

/// Adapts one invocation-owned directory creation failure.
#[expect(
    clippy::needless_pass_by_value,
    reason = "Result::map_err passes its owned filesystem error to the adapter"
)]
fn owned_root_error(source: io::Error) -> Error {
    Error::OwnedRoot {
        detail: source.to_string(),
    }
}

/// Adapts one invocation-owned nextest configuration refusal.
#[expect(
    clippy::needless_pass_by_value,
    reason = "Result::map_err passes its owned filesystem error to the adapter"
)]
fn nextest_configuration_error(source: io::Error) -> RunFailure {
    before_report_probe(Error::Tooling {
        detail: format!("could not prepare isolated nextest configuration: {source}"),
    })
}

/// Adapts one combined selector/function-query parse failure.
const fn selection_error(source: selection::Error) -> Error {
    Error::Selection { source }
}

/// Adapts one repository snapshot refusal.
const fn preflight_error(source: snapshot::Error) -> Error {
    Error::Preflight { source }
}

/// Adapts one Cargo execution-input capture refusal to repository preflight.
const fn configuration_snapshot_error(source: configuration::Error) -> snapshot::Error {
    snapshot::Error::Configuration { source }
}

/// Adapts one selector resolution refusal.
const fn resolve_error(source: normalize::Error) -> Error {
    Error::Resolve { source }
}

/// Attaches a source-proven child-stage presentation before error erasure.
fn before_report_child(stage: PlanlessChildStage, failure_source: Error) -> RunFailure {
    before_report_child_after(stage, failure_source, None)
}

/// Retains prior ordinary completions without erasing a later cancellation.
fn before_report_child_after(
    stage: PlanlessChildStage,
    failure_source: Error,
    prior: Option<&CompletedChildren>,
) -> RunFailure {
    if let Error::CompletedChild { failure } = failure_source {
        let (primary, children) = failure.into_parts();
        let class = primary.class();
        let detail = primary.to_string();
        let (first, rest) = children.into_parts();
        let (leading, following) = if let Some(earlier) = prior {
            let mut remaining = earlier.rest.clone();
            remaining.push(first);
            remaining.extend(rest);
            (earlier.first.clone(), remaining)
        } else {
            (first, rest)
        };
        let present = |completed: CompletedChild| {
            let (request, child) = completed.into_parts();
            CompletedChildPresentation::new(request, child)
        };
        let evidence = PlanlessFailure::causal_child_refusal(
            stage,
            present(leading),
            following.into_iter().map(present).collect(),
            class,
            &detail,
        );
        return RunFailure::BeforeReport(Box::new(BeforeReportFailure {
            primary,
            evidence: Ok(evidence),
        }));
    }
    if let Some(earlier) = prior
        && !matches!(&failure_source, Error::PrePlanCancelled { .. })
    {
        return before_report_child(
            stage,
            completed_children_refusal(failure_source, earlier.clone()),
        );
    }
    let class = failure_source.class();
    let detail = failure_source.to_string();
    let evidence = match &failure_source {
        Error::PrePlanCancelled { failure } => {
            child_cancellation_presentation(stage, failure, class, &detail, prior)
        }
        Error::Selection { .. }
        | Error::Selector { .. }
        | Error::Preflight { .. }
        | Error::Resolve { .. }
        | Error::Workspace { .. }
        | Error::Discovery { .. }
        | Error::CurrentDiscovery { .. }
        | Error::Inventory { .. }
        | Error::Contracts { .. }
        | Error::Plan { .. }
        | Error::Coverage { .. }
        | Error::Mutation { .. }
        | Error::CoverageReports { .. }
        | Error::MutationReports { .. }
        | Error::Postflight { .. }
        | Error::Tooling { .. }
        | Error::CompletedChild { .. }
        | Error::PrePlanGitCancelled { .. }
        | Error::Evidence { .. }
        | Error::OwnedRoot { .. }
        | Error::Cleanup { .. }
        | Error::CleanupUnverified { .. }
        | Error::CleanupUnverifiedReported { .. }
        | Error::CleanupAfterUnverified { .. }
        | Error::CleanupAfterFailure { .. }
        | Error::ReportedFailure { .. }
        | Error::ReportedRunFailure { .. }
        | Error::CleanupAfterReportedFailure { .. }
        | Error::EvidenceAfterFailure { .. }
        | Error::Directory { .. }
        | Error::CurrentDirectory { .. } => PlanlessFailure::refusal(
            match stage {
                PlanlessChildStage::Metadata => PlanlessStage::Metadata,
                PlanlessChildStage::Probe => PlanlessStage::Probe,
                PlanlessChildStage::ContractMapping => PlanlessStage::ContractMapping,
            },
            class,
            &detail,
        ),
    };
    RunFailure::BeforeReport(Box::new(BeforeReportFailure {
        primary: failure_source,
        evidence: Ok(evidence),
    }))
}

/// Projects the exact cancellation state beside earlier ordinary completions.
fn child_cancellation_presentation(
    stage: PlanlessChildStage,
    failure: &PrePlanCancellation,
    class: FailureClass,
    detail: &str,
    prior: Option<&CompletedChildren>,
) -> PlanlessFailure {
    let cause = match failure.cause() {
        PrePlanCancellationCause::FailFast => PlanlessCancellationCause::FailFast,
        PrePlanCancellationCause::Interrupt => PlanlessCancellationCause::Interrupt,
        PrePlanCancellationCause::Poisoned => PlanlessCancellationCause::Poisoned,
    };
    let request = failure.request().clone();
    let children = prior
        .into_iter()
        .flat_map(CompletedChildren::iter)
        .map(|completed| {
            CompletedChildPresentation::new(completed.request.clone(), completed.child.clone())
        })
        .collect();
    match failure.child() {
        None => PlanlessFailure::child_before_start(stage, request, cause, class, detail, children),
        Some(child) => PlanlessFailure::child_started(
            stage,
            request,
            cause,
            class,
            detail,
            child.clone(),
            children,
        ),
    }
}

/// Attaches source-proven evidence to one required pre-plan probe refusal.
fn before_report_probe(primary: Error) -> RunFailure {
    before_report_child(PlanlessChildStage::Probe, primary)
}

/// Attaches one bounded refusal at its exact pre-plan stage.
fn before_report_refusal(stage: PlanlessStage, primary: Error) -> RunFailure {
    RunFailure::BeforeReport(Box::new(before_report_failure(stage, primary)))
}

/// Binds one ordinary pre-plan refusal to its exact taskless evidence.
fn before_report_failure(stage: PlanlessStage, primary: Error) -> BeforeReportFailure {
    let evidence = PlanlessFailure::refusal(stage, primary.class(), &primary.to_string());
    BeforeReportFailure {
        primary,
        evidence: Ok(evidence),
    }
}

/// Attaches one ordinary preflight refusal without a child observation.
fn before_report_preflight(primary: Error) -> RunFailure {
    before_report_refusal(PlanlessStage::Preflight, primary)
}

/// Attaches one ordinary discovery refusal without a child observation.
fn before_report_discovery(primary: Error) -> RunFailure {
    before_report_refusal(PlanlessStage::Discovery, primary)
}

/// Attaches one completed ordinary child to a later pre-plan refusal.
fn before_report_observed_child(
    stage: PlanlessChildStage,
    primary: Error,
    request: ChildRequest,
    child: ChildResult,
) -> RunFailure {
    let evidence = PlanlessFailure::causal_child_refusal(
        stage,
        CompletedChildPresentation::new(request, child),
        Vec::new(),
        primary.class(),
        &primary.to_string(),
    );
    RunFailure::BeforeReport(Box::new(BeforeReportFailure {
        primary,
        evidence: Ok(evidence),
    }))
}

/// Classifies a mode-construction refusal before any task plan exists.
fn before_report_mode(primary: Error) -> RunFailure {
    let stage = if matches!(&primary, Error::Contracts { .. }) {
        PlanlessStage::ContractMapping
    } else if matches!(&primary, Error::Plan { .. }) {
        PlanlessStage::Planning
    } else {
        PlanlessStage::Preflight
    };
    before_report_refusal(stage, primary)
}

/// Preserves the first exact Git cancellation before accepting one stage.
fn git_stage<T>(
    stage: PlanlessGitStage,
    git: &CancellableRunner<'_>,
    result: Result<T, RunFailure>,
) -> Result<T, RunFailure> {
    if let Some(source) = git.completed_failure() {
        let primary = match result {
            Ok(_value) => Error::Tooling {
                detail: source.to_string(),
            },
            Err(RunFailure::Ordinary(primary)) => primary,
            Err(RunFailure::BeforeReport(failure)) => failure.primary,
        };
        return Err(before_report_git_completed(stage, &source, primary));
    }
    git.cancellation_failure().map_or_else(
        || match result {
            Err(RunFailure::Ordinary(primary)) => {
                Err(before_report_refusal(stage.planless(), primary))
            }
            other => other,
        },
        |failure| Err(before_report_git(stage, failure)),
    )
}

/// Attaches one completed Git child to its later source-owned refusal.
fn before_report_git_completed(
    stage: PlanlessGitStage,
    source: &GitCompletedFailure,
    primary: Error,
) -> RunFailure {
    before_report_git_completed_with(stage, source, primary, AbsolutePath::join)
}

/// Attaches completed Git evidence through one bounded artifact projection.
fn before_report_git_completed_with(
    stage: PlanlessGitStage,
    source: &GitCompletedFailure,
    primary: Error,
    project: fn(&AbsolutePath, &RepositoryPath) -> Result<AbsolutePath, RepositoryError>,
) -> RunFailure {
    let class = primary.class();
    let detail = primary.to_string();
    let invocation = source.index_file().map_or_else(
        || GitInvocationPresentation::Repository {
            arguments: source.arguments().to_vec(),
        },
        |index_file| GitInvocationPresentation::Indexed {
            index_file: index_file.to_path_buf(),
            arguments: source.arguments().to_vec(),
        },
    );
    let projection = match source.projection_cause() {
        GitProjectionCause::Command { .. } => GitProjectionPresentation::Command,
        GitProjectionCause::Snapshot { .. } => GitProjectionPresentation::Snapshot,
        GitProjectionCause::Resolve { .. } => GitProjectionPresentation::Resolve,
        GitProjectionCause::Normalize { .. } => GitProjectionPresentation::Normalize,
        GitProjectionCause::SourceRead { .. } => GitProjectionPresentation::SourceRead,
    };
    let request = source.request();
    let evidence = project(request.stdout().root(), request.stdout().relative())
        .map_err(|path_source| evidence::Error::ArtifactPath {
            source: path_source,
        })
        .map(|output| {
            PlanlessFailure::git_refusal(
                stage,
                invocation,
                projection,
                evidence::ArtifactRequestPresentation::new(
                    request.child().clone(),
                    output,
                    request.limit(),
                ),
                class,
                &detail,
                source.child().clone(),
                source.artifact_total_bytes(),
            )
        });
    RunFailure::BeforeReport(Box::new(BeforeReportFailure { primary, evidence }))
}

/// Attaches one path-specific successful Git child to a later source
/// projection refusal.
#[cfg(test)]
fn before_report_git_source_projection(source: &GitCompletedSuccess, primary: Error) -> RunFailure {
    before_report_git_source_projection_with(source, primary, AbsolutePath::join)
}

/// Attaches one path-specific Git acquisition through a bounded artifact
/// projection.
#[cfg(test)]
fn before_report_git_source_projection_with(
    source: &GitCompletedSuccess,
    primary: Error,
    project: fn(&AbsolutePath, &RepositoryPath) -> Result<AbsolutePath, RepositoryError>,
) -> RunFailure {
    let class = primary.class();
    let detail = primary.to_string();
    let invocation = source.index_file().map_or_else(
        || GitInvocationPresentation::Repository {
            arguments: source.arguments().to_vec(),
        },
        |index_file| GitInvocationPresentation::Indexed {
            index_file: index_file.to_path_buf(),
            arguments: source.arguments().to_vec(),
        },
    );
    let request = source.request();
    let evidence = project(request.stdout().root(), request.stdout().relative())
        .map_err(|path_source| evidence::Error::ArtifactPath {
            source: path_source,
        })
        .map(|output| {
            PlanlessFailure::git_refusal(
                PlanlessGitStage::Discovery,
                invocation,
                GitProjectionPresentation::SourceRead,
                evidence::ArtifactRequestPresentation::new(
                    request.child().clone(),
                    output,
                    request.limit(),
                ),
                class,
                &detail,
                source.child().clone(),
                source.artifact_total_bytes(),
            )
        });
    RunFailure::BeforeReport(Box::new(BeforeReportFailure { primary, evidence }))
}

/// Attaches every observed acquisition that jointly caused one later source
/// projection refusal, without fabricating evidence for unobserved seams.
fn before_report_git_source_projections(
    acquisitions: &AcquiredSources,
    primary: Error,
    fallback: PlanlessStage,
) -> RunFailure {
    before_report_git_source_projections_projecting(
        acquisitions,
        primary,
        fallback,
        AbsolutePath::join,
    )
}

/// Attaches causal source acquisitions through an injectable bounded artifact
/// projection so every presentation refusal remains directly testable.
fn before_report_git_source_projections_projecting(
    acquisitions: &AcquiredSources,
    primary: Error,
    fallback: PlanlessStage,
    project: fn(&AbsolutePath, &RepositoryPath) -> Result<AbsolutePath, RepositoryError>,
) -> RunFailure {
    let projected = acquisitions
        .iter()
        .map(|acquisition| git_source_acquisition_presentation(acquisition, project))
        .filter_map(Result::transpose)
        .collect::<Result<Vec<_>, _>>();
    let collected = match projected {
        Ok(value) => value,
        Err(source) => {
            return RunFailure::BeforeReport(Box::new(BeforeReportFailure {
                primary,
                evidence: Err(source),
            }));
        }
    };
    let mut ordered = collected.into_iter();
    let Some(first) = ordered.next() else {
        return before_report_refusal(fallback, primary);
    };
    let evidence = PlanlessFailure::causal_git_source_refusal(
        PlanlessGitStage::Discovery,
        GitProjectionPresentation::SourceRead,
        first,
        ordered.collect(),
        primary.class(),
        &primary.to_string(),
    );
    RunFailure::BeforeReport(Box::new(BeforeReportFailure {
        primary,
        evidence: Ok(evidence),
    }))
}

/// Projects one observed source acquisition and every causal Git call without
/// runner authority; unobserved seams produce no fabricated presentation.
fn git_source_acquisition_presentation(
    acquisition: &AcquiredSource,
    project: fn(&AbsolutePath, &RepositoryPath) -> Result<AbsolutePath, RepositoryError>,
) -> Result<Option<GitSourceAcquisitionPresentation>, evidence::Error> {
    let presentation = match acquisition.calls() {
        AcquiredSourceCalls::Unobserved => return Ok(None),
        AcquiredSourceCalls::ObservedAbsent { listing } => GitSourceAcquisitionPresentation::new(
            acquisition.path().to_string(),
            SourceAcquisitionPresentation::Absent,
            git_call_presentation(listing, project)?,
            Vec::new(),
        ),
        AcquiredSourceCalls::ObservedPresent { listing, blob } => {
            GitSourceAcquisitionPresentation::new(
                acquisition.path().to_string(),
                SourceAcquisitionPresentation::Present,
                git_call_presentation(listing, project)?,
                vec![git_call_presentation(blob, project)?],
            )
        }
    };
    Ok(Some(presentation))
}

/// Projects one exact successful Git call without runner authority.
fn git_call_presentation(
    git: &GitCompletedSuccess,
    project: fn(&AbsolutePath, &RepositoryPath) -> Result<AbsolutePath, RepositoryError>,
) -> Result<GitCallPresentation, evidence::Error> {
    let invocation = git.index_file().map_or_else(
        || GitInvocationPresentation::Repository {
            arguments: git.arguments().to_vec(),
        },
        |index_file| GitInvocationPresentation::Indexed {
            index_file: index_file.to_path_buf(),
            arguments: git.arguments().to_vec(),
        },
    );
    let request = git.request();
    project(request.stdout().root(), request.stdout().relative())
        .map_err(|source| evidence::Error::ArtifactPath { source })
        .map(|output| {
            GitCallPresentation::new(
                invocation,
                evidence::ArtifactRequestPresentation::new(
                    request.child().clone(),
                    output,
                    request.limit(),
                ),
                git.child().clone(),
                git.artifact_total_bytes(),
            )
        })
}

/// Projects several exact successful Git source acquisitions into one bounded
/// taskless refusal.
#[cfg(test)]
fn before_report_git_source_projections_with(
    first: (&AcquiredSource, &GitCompletedSuccess),
    second: (&AcquiredSource, &GitCompletedSuccess),
    rest: &[(&AcquiredSource, &GitCompletedSuccess)],
    primary: Error,
    project: fn(&AbsolutePath, &RepositoryPath) -> Result<AbsolutePath, RepositoryError>,
) -> RunFailure {
    let class = primary.class();
    let detail = primary.to_string();
    let evidence = (|| {
        let first_presentation = git_acquisition_presentation(first, project)?;
        let second_presentation = git_acquisition_presentation(second, project)?;
        let later_presentations = rest
            .iter()
            .copied()
            .map(|source| git_acquisition_presentation(source, project))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(PlanlessFailure::git_source_refusal(
            PlanlessGitStage::Discovery,
            GitProjectionPresentation::SourceRead,
            first_presentation,
            second_presentation,
            later_presentations,
            class,
            &detail,
        ))
    })();
    RunFailure::BeforeReport(Box::new(BeforeReportFailure { primary, evidence }))
}

/// Projects one exact successful Git source acquisition without runner
/// authority.
#[cfg(test)]
fn git_acquisition_presentation(
    (acquisition, git): (&AcquiredSource, &GitCompletedSuccess),
    project: fn(&AbsolutePath, &RepositoryPath) -> Result<AbsolutePath, RepositoryError>,
) -> Result<GitAcquisitionPresentation, evidence::Error> {
    let invocation = git.index_file().map_or_else(
        || GitInvocationPresentation::Repository {
            arguments: git.arguments().to_vec(),
        },
        |index_file| GitInvocationPresentation::Indexed {
            index_file: index_file.to_path_buf(),
            arguments: git.arguments().to_vec(),
        },
    );
    let request = git.request();
    project(request.stdout().root(), request.stdout().relative())
        .map_err(|source| evidence::Error::ArtifactPath { source })
        .map(|output| {
            GitAcquisitionPresentation::new(
                acquisition.path().to_string(),
                if acquisition.text().is_some() {
                    SourceAcquisitionPresentation::Present
                } else {
                    SourceAcquisitionPresentation::Absent
                },
                invocation,
                evidence::ArtifactRequestPresentation::new(
                    request.child().clone(),
                    output,
                    request.limit(),
                ),
                git.child().clone(),
                git.artifact_total_bytes(),
            )
        })
}

/// Attaches capability-free pre-plan evidence from one exact Git source carrier.
fn before_report_git(stage: PlanlessGitStage, source: GitCancellationFailure) -> RunFailure {
    before_report_git_with(stage, source, AbsolutePath::join)
}

/// Attaches Git evidence through one bounded artifact-path projection.
fn before_report_git_with(
    stage: PlanlessGitStage,
    source: GitCancellationFailure,
    project: fn(&AbsolutePath, &RepositoryPath) -> Result<AbsolutePath, RepositoryError>,
) -> RunFailure {
    let failure = PrePlanGitCancellation::new(source);
    let primary = Error::PrePlanGitCancelled {
        failure: failure.clone(),
    };
    let class = primary.class();
    let detail = primary.to_string();
    let invocation = failure.index_file().map_or_else(
        || GitInvocationPresentation::Repository {
            arguments: failure.arguments().to_vec(),
        },
        |index_file| GitInvocationPresentation::Indexed {
            index_file: index_file.to_path_buf(),
            arguments: failure.arguments().to_vec(),
        },
    );
    let cause = match failure.cause() {
        PrePlanCancellationCause::FailFast => PlanlessCancellationCause::FailFast,
        PrePlanCancellationCause::Interrupt => PlanlessCancellationCause::Interrupt,
        PrePlanCancellationCause::Poisoned => PlanlessCancellationCause::Poisoned,
    };
    let evidence = failure.failure.artifact().map_or_else(
        || {
            Ok(PlanlessFailure::git_boundary_before_start(
                stage,
                invocation.clone(),
                cause,
                class,
                &detail,
            ))
        },
        |artifact| {
            let request = artifact.request();
            project(request.stdout().root(), request.stdout().relative())
                .map_err(|path_source| evidence::Error::ArtifactPath {
                    source: path_source,
                })
                .map(|output| {
                    let presentation = evidence::ArtifactRequestPresentation::new(
                        request.child().clone(),
                        output,
                        request.limit(),
                    );
                    match artifact.evidence() {
                        ArtifactCancellationEvidence::BeforeStart => {
                            PlanlessFailure::git_process_before_start(
                                stage,
                                invocation.clone(),
                                cause,
                                class,
                                &detail,
                                presentation,
                                artifact.aggregate_used_bytes(),
                            )
                        }
                        ArtifactCancellationEvidence::StartedAndReaped { child, partial } => {
                            PlanlessFailure::git_process_started(
                                stage,
                                invocation.clone(),
                                cause,
                                class,
                                &detail,
                                presentation,
                                child.clone(),
                                partial.total_bytes(),
                                artifact.aggregate_used_bytes(),
                            )
                        }
                    }
                })
        },
    );
    RunFailure::BeforeReport(Box::new(BeforeReportFailure { primary, evidence }))
}

/// Attaches exact listing cancellation evidence at the acquisition boundary.
fn before_report_listing(source: mutation_adapter::Error) -> RunFailure {
    before_report_listing_with(source, AbsolutePath::join)
}

/// Attaches listing evidence through one bounded path projection.
#[expect(
    clippy::too_many_lines,
    reason = "one exhaustive source match keeps every listing lifecycle projection visible"
)]
fn before_report_listing_with(
    source: mutation_adapter::Error,
    project: fn(&AbsolutePath, &RepositoryPath) -> Result<AbsolutePath, RepositoryError>,
) -> RunFailure {
    let class = source.class();
    let detail = source.to_string();
    let evidence = match &source {
        mutation_adapter::Error::Cancelled { failure } => {
            let listing = listing_presentation(failure.kind());
            let request = failure.request();
            let cause = match failure.cause() {
                mutation_adapter::ListingCancellationCause::FailFast => {
                    PlanlessCancellationCause::FailFast
                }
                mutation_adapter::ListingCancellationCause::Interrupt => {
                    PlanlessCancellationCause::Interrupt
                }
                mutation_adapter::ListingCancellationCause::Poisoned => {
                    PlanlessCancellationCause::Poisoned
                }
            };
            project(request.stdout().root(), request.stdout().relative())
                .map_err(|path_source| evidence::Error::ArtifactPath {
                    source: path_source,
                })
                .map(|output| {
                    let presentation = evidence::ArtifactRequestPresentation::new(
                        request.child().clone(),
                        output,
                        request.limit(),
                    );
                    match failure.state() {
                        mutation_adapter::ListingCancellationState::StartedAndReaped {
                            child,
                            partial,
                        } => PlanlessFailure::listing_started(
                            listing,
                            presentation,
                            cause,
                            class,
                            &detail,
                            child.clone(),
                            partial.total_bytes(),
                            failure.aggregate_used_bytes(),
                        ),
                        mutation_adapter::ListingCancellationState::BeforeStart => {
                            PlanlessFailure::listing_before_start(
                                listing,
                                presentation,
                                cause,
                                class,
                                &detail,
                                failure.aggregate_used_bytes(),
                            )
                        }
                    }
                })
        }
        mutation_adapter::Error::CompletedListing { failure } => {
            let request = failure.request();
            project(request.stdout().root(), request.stdout().relative())
                .map_err(|path_source| evidence::Error::ArtifactPath {
                    source: path_source,
                })
                .map(|output| {
                    PlanlessFailure::listing_refusal(
                        listing_presentation(failure.kind()),
                        evidence::ArtifactRequestPresentation::new(
                            request.child().clone(),
                            output,
                            request.limit(),
                        ),
                        class,
                        &detail,
                        failure.result().child().clone(),
                        failure.result().stdout().total_bytes(),
                    )
                })
        }
        mutation_adapter::Error::Ambiguous { .. }
        | mutation_adapter::Error::ArtifactBudget { .. }
        | mutation_adapter::Error::ArtifactPath { .. }
        | mutation_adapter::Error::Candidate { .. }
        | mutation_adapter::Error::ContractSelection { .. }
        | mutation_adapter::Error::DuplicateSelection { .. }
        | mutation_adapter::Error::DuplicateTarget { .. }
        | mutation_adapter::Error::EmptySelection
        | mutation_adapter::Error::Failed { .. }
        | mutation_adapter::Error::InvalidTopology { .. }
        | mutation_adapter::Error::OutcomeAccounting { .. }
        | mutation_adapter::Error::OutcomeParse { .. }
        | mutation_adapter::Error::OutcomeTask { .. }
        | mutation_adapter::Error::OutcomeVersion { .. }
        | mutation_adapter::Error::ObservedOutcome { .. }
        | mutation_adapter::Error::Parse { .. }
        | mutation_adapter::Error::Process { .. }
        | mutation_adapter::Error::Projection { .. }
        | mutation_adapter::Error::ProjectionArtifact { .. }
        | mutation_adapter::Error::ProjectionInput { .. }
        | mutation_adapter::Error::Source { .. }
        | mutation_adapter::Error::SourceRead { .. }
        | mutation_adapter::Error::Target { .. }
        | mutation_adapter::Error::TargetProjection { .. }
        | mutation_adapter::Error::Unattributed { .. }
        | mutation_adapter::Error::UnplannedTask { .. }
        | mutation_adapter::Error::UnrequestedTarget { .. } => Ok(PlanlessFailure::refusal(
            PlanlessStage::MutationListing,
            class,
            &detail,
        )),
    };
    let primary = Error::Mutation { source };
    RunFailure::BeforeReport(Box::new(BeforeReportFailure { primary, evidence }))
}

/// Projects one mutation-listing phase into the taskless wire vocabulary.
const fn listing_presentation(
    kind: mutation_adapter::ListingKind,
) -> evidence::ListingKindPresentation {
    match kind {
        mutation_adapter::ListingKind::Initial => evidence::ListingKindPresentation::Initial,
        mutation_adapter::ListingKind::Global => evidence::ListingKindPresentation::Global,
        mutation_adapter::ListingKind::Target { index } => {
            evidence::ListingKindPresentation::Target { index }
        }
    }
}

/// One completed cleanup attempt paired with its immutable cancellation
/// snapshot.
#[derive(Debug)]
struct Terminalized<T> {
    /// The unchanged successful phase result.
    value: T,
    /// The exact terminal cleanup state.
    cleanup: CleanupEvidence,
    /// The terminal cause observed after cleanup and before rendering.
    termination: RunTermination,
}

/// Snapshots cancellation only after explicit cleanup succeeded.
fn terminalize<T>(finalized: Finalized<T>, cancellation: &Cancellation) -> Terminalized<T> {
    let Finalized { value, cleanup } = finalized;
    Terminalized {
        value,
        cleanup,
        termination: terminal_termination(cancellation),
    }
}

/// Projects one atomic post-cleanup cancellation snapshot.
fn terminal_termination(cancellation: &Cancellation) -> RunTermination {
    match cancellation.snapshot() {
        CancellationSnapshot::Open
        | CancellationSnapshot::Requested(CancellationCause::FailFast) => RunTermination::Completed,
        CancellationSnapshot::Requested(CancellationCause::Interrupt) => {
            RunTermination::Interrupted
        }
        CancellationSnapshot::Poisoned => RunTermination::Indeterminate,
    }
}

/// Creates one owner-only invocation root before any child can observe it.
fn owned_root() -> Result<OwnedRoot, Error> {
    TempDir::with_prefix(OWNED_ROOT_PREFIX)
        .map_err(owned_root_error)
        .and_then(owner_only)
        .and_then(OwnedRoot::capture)
}

/// Restricts one created invocation root to its owner.
#[cfg(unix)]
fn owner_only(owned: TempDir) -> Result<TempDir, Error> {
    fs::set_permissions(owned.path(), fs::Permissions::from_mode(0o700))
        .map_err(owned_root_error)
        .map(|()| owned)
}

/// Retains the created invocation root on platforms without Unix modes.
#[cfg(not(unix))]
const fn owner_only(owned: TempDir) -> Result<TempDir, Error> {
    Ok(owned)
}

/// Preserves preflight ordering before snapshot construction.
fn prepared_run_inputs(
    versions: Result<ToolVersions, Error>,
    owned_root: Result<AbsolutePath, Error>,
) -> Result<(ToolVersions, AbsolutePath), Error> {
    Ok((versions?, owned_root?))
}

/// One invocation-owned root with its pre-cleanup identity authority.
#[derive(Debug)]
struct OwnedRoot {
    /// The lexical cleanup owner consumed by the one close attempt.
    directory: TempDir,
    /// The descriptor-pinned root shared with configured child executors.
    identity: Arc<OwnedRootIdentity>,
}

impl OwnedRoot {
    /// Captures immutable root authority before cleanup can consume it.
    fn capture(directory: TempDir) -> Result<Self, Error> {
        let identity = absolute_directory(directory.path()).and_then(|absolute| {
            OwnedRootIdentity::capture(absolute).map_err(artifact_executor_error)
        })?;
        if identity.path().to_string().contains(['{', '}']) {
            return Err(Error::OwnedRoot {
                detail: "the temporary directory path contains Cargo build-directory template braces; use a temporary directory without { or }".to_owned(),
            });
        }
        Ok(Self {
            directory,
            identity: Arc::new(identity),
        })
    }

    /// The invocation root's lexical path.
    #[cfg(test)]
    fn path(&self) -> &Path {
        self.directory.path()
    }

    /// The canonical invocation root bound to every configured child.
    #[inline]
    #[must_use]
    fn absolute(&self) -> &AbsolutePath {
        self.identity.path()
    }

    /// The exact configured-child creation authority.
    #[inline]
    #[must_use]
    fn identity(&self) -> Arc<OwnedRootIdentity> {
        Arc::clone(&self.identity)
    }
}

/// One cleanup refusal after a successful invocation phase.
#[derive(Debug)]
struct RetainedCleanupRefusal {
    /// The exact lexical root whose cleanup refused.
    path: PathBuf,
    /// The canonical presentation of the retained root.
    retained: AbsolutePath,
    /// The rendered operating-system refusal.
    detail: String,
}

/// The closed outcomes of one completed cleanup attempt.
#[derive(Debug)]
enum CleanupEvidence {
    /// The exact former path after successful explicit cleanup.
    Removed {
        /// The removed root's former lexical path.
        path: PathBuf,
    },
    /// The exact retained root after cleanup refused.
    Retained(RetainedCleanupRefusal),
    /// Cleanup refused without proving that the lexical root is retained.
    Unverified {
        /// The exact path-free filesystem refusal.
        refusal: CleanupRefusal,
        /// Why no retained-root path is safe to publish.
        reason: CleanupRetentionReason,
    },
}

/// The closed outcomes of the sole explicit cleanup attempt.
#[derive(Debug)]
enum CleanupAttempt {
    /// Explicit cleanup removed the invocation root.
    Removed,
    /// Explicit cleanup refused and root retention was revalidated.
    Refused {
        /// The structured filesystem refusal awaiting classification.
        source: io::Error,
        /// Whether the exact descriptor-pinned root remains.
        retention: Result<(), OwnedRootRetentionError>,
    },
}

#[cfg(test)]
impl CleanupEvidence {
    /// Consumes successful cleanup evidence into its removed path.
    fn into_removed(self) -> Result<PathBuf, Self> {
        match self {
            Self::Removed { path } => Ok(path),
            other @ (Self::Retained(_) | Self::Unverified { .. }) => Err(other),
        }
    }

    /// Consumes refused cleanup evidence into its retained refusal.
    fn into_retained(self) -> Result<RetainedCleanupRefusal, Self> {
        match self {
            Self::Retained(refusal) => Ok(refusal),
            other @ (Self::Removed { .. } | Self::Unverified { .. }) => Err(other),
        }
    }

    /// Borrows the removed path when cleanup succeeded.
    fn removed_path(&self) -> Option<&Path> {
        match self {
            Self::Removed { path } => Some(path),
            Self::Retained(_) | Self::Unverified { .. } => None,
        }
    }
}

/// One successful phase result paired with its completed cleanup attempt.
#[derive(Debug)]
struct Finalized<T> {
    /// The unchanged successful phase result.
    value: T,
    /// The exact terminal cleanup evidence.
    cleanup: CleanupEvidence,
}

/// Explicitly removes one invocation root after any phase result.
#[cfg(test)]
fn finalize_owned_result<T>(
    owned: OwnedRoot,
    result: Result<T, Error>,
) -> Result<Finalized<T>, Error> {
    finalize_owned_result_with(owned, result, Box::new(TempDir::close))
}

/// Applies one deterministic cleanup operation after any phase result.
#[cfg(test)]
fn finalize_owned_result_with<T>(
    owned: OwnedRoot,
    result: Result<T, Error>,
    cleanup_fn: Box<dyn FnOnce(TempDir) -> io::Result<()> + '_>,
) -> Result<Finalized<T>, Error> {
    let OwnedRoot {
        directory,
        identity,
    } = owned;
    let path = directory.path().to_path_buf();
    let cleanup = match cleanup_fn(directory) {
        Ok(()) => CleanupAttempt::Removed,
        Err(source) => CleanupAttempt::Refused {
            source,
            retention: identity.revalidate(),
        },
    };
    finalized_result(path, result, cleanup)
}

/// Applies the same one-close transaction to a source-proven run failure.
fn finalize_owned_run_result_with<T>(
    owned: OwnedRoot,
    result: Result<T, RunFailure>,
    request: &Request,
    cleanup_fn: impl FnOnce(TempDir) -> io::Result<()>,
) -> Result<Finalized<T>, Error> {
    finalize_owned_run_result_with_evidence(owned, result, request, cleanup_fn, before_report)
}

/// Applies one cleanup and one injected taskless-evidence composition.
fn finalize_owned_run_result_with_evidence<T>(
    owned: OwnedRoot,
    result: Result<T, RunFailure>,
    request: &Request,
    cleanup_fn: impl FnOnce(TempDir) -> io::Result<()>,
    compose: fn(
        &Request,
        &BeforeReportFailure,
        Vec<AbsolutePath>,
    ) -> Result<Report, evidence::Error>,
) -> Result<Finalized<T>, Error> {
    let OwnedRoot {
        directory,
        identity,
    } = owned;
    let path = directory.path().to_path_buf();
    let cleanup = match cleanup_fn(directory) {
        Ok(()) => CleanupAttempt::Removed,
        Err(source) => CleanupAttempt::Refused {
            source,
            retention: identity.revalidate(),
        },
    };
    match result {
        Ok(value) => finalized_planned_result(path, value, cleanup),
        Err(RunFailure::Ordinary(primary)) => finalized_result(path, Err(primary), cleanup),
        Err(RunFailure::BeforeReport(failure)) => {
            finalize_before_report_failure(path, *failure, request, cleanup, compose)
        }
    }
}

/// Finalizes a planned carrier without discarding an unverified cleanup state.
fn finalized_planned_result<T>(
    path: PathBuf,
    value: T,
    cleanup: CleanupAttempt,
) -> Result<Finalized<T>, Error> {
    match cleanup {
        CleanupAttempt::Removed => Ok(Finalized {
            value,
            cleanup: CleanupEvidence::Removed { path },
        }),
        CleanupAttempt::Refused {
            source,
            retention: Ok(()),
        } => {
            let detail = source.to_string();
            absolute_directory(&path).map(|retained| Finalized {
                value,
                cleanup: CleanupEvidence::Retained(RetainedCleanupRefusal {
                    path,
                    retained,
                    detail,
                }),
            })
        }
        CleanupAttempt::Refused {
            source,
            retention: Err(reason),
        } => Ok(Finalized {
            value,
            cleanup: CleanupEvidence::Unverified {
                refusal: CleanupRefusal::from_error(&source),
                reason: reason.into(),
            },
        }),
    }
}

/// Finalizes one source-proven taskless report after the sole cleanup attempt.
fn finalize_before_report_failure<T>(
    path: PathBuf,
    failure: BeforeReportFailure,
    request: &Request,
    cleanup: CleanupAttempt,
    compose: fn(
        &Request,
        &BeforeReportFailure,
        Vec<AbsolutePath>,
    ) -> Result<Report, evidence::Error>,
) -> Result<Finalized<T>, Error> {
    finalize_before_report_failure_with(
        path,
        failure,
        request,
        cleanup,
        compose,
        absolute_directory,
    )
}

/// Finalizes taskless evidence through one injected retained-path projection.
fn finalize_before_report_failure_with<T>(
    path: PathBuf,
    failure: BeforeReportFailure,
    request: &Request,
    cleanup: CleanupAttempt,
    compose: fn(
        &Request,
        &BeforeReportFailure,
        Vec<AbsolutePath>,
    ) -> Result<Report, evidence::Error>,
    project: fn(&Path) -> Result<AbsolutePath, Error>,
) -> Result<Finalized<T>, Error> {
    match cleanup {
        CleanupAttempt::Removed => Err(reported_before_report_failure(
            failure,
            request,
            Vec::new(),
            EvidenceFailureCleanup::Removed,
            compose,
        )),
        CleanupAttempt::Refused {
            source,
            retention: Ok(()),
        } => {
            let retained = match project(&path) {
                Ok(retained) => retained,
                Err(primary) => {
                    return Err(cleanup_after_failure(path, source.to_string(), primary));
                }
            };
            let detail = source.to_string();
            let refusal = CleanupRefusal::from_error(&source);
            Err(reported_before_report_cleanup_failure(
                path, detail, failure, request, retained, refusal, compose,
            ))
        }
        CleanupAttempt::Refused {
            source,
            retention: Err(reason),
        } => Err(cleanup_after_unverified_failure(
            CleanupRefusal::from_error(&source),
            reason.into(),
            failure.primary,
        )),
    }
}

/// Composes one removed-root terminal report or its exact refusal.
fn reported_before_report_failure(
    failure: BeforeReportFailure,
    request: &Request,
    retained: Vec<AbsolutePath>,
    cleanup: EvidenceFailureCleanup,
    compose: fn(
        &Request,
        &BeforeReportFailure,
        Vec<AbsolutePath>,
    ) -> Result<Report, evidence::Error>,
) -> Error {
    let composed = compose(request, &failure, retained);
    let primary = match PrimaryFailure::from_error(failure.primary) {
        Ok(primary) => primary,
        Err(original) => return original,
    };
    match composed {
        Ok(report) => Error::ReportedFailure {
            failure: Box::new(ReportedFailure { primary, report }),
        },
        Err(evidence) => Error::EvidenceAfterFailure {
            failure: Box::new(EvidenceAfterFailure {
                primary,
                evidence,
                cleanup,
            }),
        },
    }
}

/// Composes one retained-root terminal report or a path-free refusal.
fn reported_before_report_cleanup_failure(
    path: PathBuf,
    detail: String,
    failure: BeforeReportFailure,
    request: &Request,
    retained: AbsolutePath,
    refusal: CleanupRefusal,
    compose: fn(
        &Request,
        &BeforeReportFailure,
        Vec<AbsolutePath>,
    ) -> Result<Report, evidence::Error>,
) -> Error {
    let composed = compose(request, &failure, vec![retained]);
    let primary = match PrimaryFailure::from_error(failure.primary) {
        Ok(primary) => primary,
        Err(original) => return original,
    };
    match composed {
        Ok(mut report) => {
            report.status = ExitStatus::Failed(FailureClass::Repository);
            Error::CleanupAfterReportedFailure {
                failure: Box::new(CleanupAfterReportedFailure {
                    path,
                    detail,
                    primary,
                    report,
                }),
            }
        }
        Err(evidence) => Error::EvidenceAfterFailure {
            failure: Box::new(EvidenceAfterFailure {
                primary,
                evidence,
                cleanup: EvidenceFailureCleanup::Refused(refusal),
            }),
        },
    }
}

/// Renders only the bounded facts proven at the refusing source stage.
fn before_report(
    request: &Request,
    failure: &BeforeReportFailure,
    retained: Vec<AbsolutePath>,
) -> Result<Report, evidence::Error> {
    InvocationFailure::new_workflow_selection(
        request.selector.as_deref(),
        &request.functions,
        request.all_functions,
        request.mode,
        request.jobs,
        request.fail_fast,
        request.verbose,
        failure.evidence.clone()?,
        retained,
    )
    .render()
    .map(|events| Report {
        events,
        summary: "rust-test-isolator: invocation failed before planning\n".to_owned(),
        status: ExitStatus::Failed(failure.primary.class()),
    })
}

/// Composes one taskless terminal report when no invocation root was created.
fn report_without_owned_root(request: &Request, primary_failure: Error) -> Error {
    let failure = before_report_failure(PlanlessStage::Preflight, primary_failure);
    reported_before_report_failure(
        failure,
        request,
        Vec::new(),
        EvidenceFailureCleanup::NotCreated,
        before_report,
    )
}

/// Combines one primary result with one completed cleanup attempt.
fn finalized_result<T>(
    path: PathBuf,
    result: Result<T, Error>,
    cleanup: CleanupAttempt,
) -> Result<Finalized<T>, Error> {
    match (result, cleanup) {
        (Ok(value), CleanupAttempt::Removed) => Ok(Finalized {
            value,
            cleanup: CleanupEvidence::Removed { path },
        }),
        (Err(primary), CleanupAttempt::Removed) => Err(primary),
        (
            Ok(value),
            CleanupAttempt::Refused {
                source,
                retention: Ok(()),
            },
        ) => {
            let detail = source.to_string();
            match absolute_directory(&path) {
                Ok(retained) => Ok(Finalized {
                    value,
                    cleanup: CleanupEvidence::Retained(RetainedCleanupRefusal {
                        path,
                        retained,
                        detail,
                    }),
                }),
                Err(primary) => Err(cleanup_after_failure(path, detail, primary)),
            }
        }
        (
            Ok(_value),
            CleanupAttempt::Refused {
                source,
                retention: Err(reason),
            },
        ) => Err(Error::CleanupUnverified {
            refusal: CleanupRefusal::from_error(&source),
            reason: reason.into(),
        }),
        (
            Err(primary),
            CleanupAttempt::Refused {
                source,
                retention: Ok(()),
            },
        ) => Err(cleanup_after_failure(path, source.to_string(), primary)),
        (
            Err(primary),
            CleanupAttempt::Refused {
                source,
                retention: Err(reason),
            },
        ) => Err(cleanup_after_unverified_failure(
            CleanupRefusal::from_error(&source),
            reason.into(),
            primary,
        )),
    }
}

/// Preserves one primary refusal beside its exact cleanup sibling.
fn cleanup_after_failure(path: PathBuf, detail: String, primary: Error) -> Error {
    match PrimaryFailure::from_error(primary) {
        Ok(retained) => Error::CleanupAfterFailure {
            failure: Box::new(CleanupAfterFailure {
                path,
                detail,
                primary: retained,
            }),
        },
        Err(original) => original,
    }
}

/// Preserves one primary refusal without naming an unverified root entry.
fn cleanup_after_unverified_failure(
    refusal: CleanupRefusal,
    reason: CleanupRetentionReason,
    primary: Error,
) -> Error {
    match PrimaryFailure::from_error(primary) {
        Ok(retained) => Error::CleanupAfterUnverified {
            failure: Box::new(UnverifiedCleanupAfterFailure {
                refusal,
                reason,
                primary: retained,
            }),
        },
        Err(original) => original,
    }
}

/// One validated target selection after any Git selector has resolved.
enum ResolvedTargetSelection {
    /// Every active supported production function in the current checkout.
    AllFunctions,
    /// One resolved Git change with no function filter.
    Change {
        /// The exact validated selector.
        selector: Selector,
        /// The exact normalized change.
        change: ResolvedChange,
    },
    /// Exact current functions with no Git change.
    Functions {
        /// The non-empty validated query set.
        functions: FunctionQueries,
    },
    /// Exact current functions intersected with one resolved Git change.
    ChangedFunctions {
        /// The exact validated selector.
        selector: Selector,
        /// The non-empty validated query set.
        functions: FunctionQueries,
        /// The exact normalized change.
        change: ResolvedChange,
    },
}

/// Resolves only the selection shapes that carry a Git selector.
fn resolve_target_selection(
    git: &CancellableRunner<'_>,
    selection: TargetSelection,
    inputs: RecordedInputs,
) -> Result<ResolvedTargetSelection, RunFailure> {
    match selection {
        TargetSelection::AllFunctions => Ok(ResolvedTargetSelection::AllFunctions),
        TargetSelection::Change { selector } => git_stage(
            PlanlessGitStage::Resolve,
            git,
            resolved_change(git, &selector, inputs)
                .map_err(resolve_error)
                .map_err(RunFailure::from),
        )
        .map(|change| ResolvedTargetSelection::Change { selector, change }),
        TargetSelection::Functions { functions } => {
            Ok(ResolvedTargetSelection::Functions { functions })
        }
        TargetSelection::ChangedFunctions {
            selector,
            functions,
        } => git_stage(
            PlanlessGitStage::Resolve,
            git,
            resolved_change(git, &selector, inputs)
                .map_err(resolve_error)
                .map_err(RunFailure::from),
        )
        .map(|change| ResolvedTargetSelection::ChangedFunctions {
            selector,
            functions,
            change,
        }),
    }
}

/// One discovery result and the exact after snapshot it read.
#[derive(Debug)]
struct CapturedDiscovery<'runner> {
    /// The pure target and module-function model.
    discovery: Discovery,
    /// The same identity-coupled source reader used by discovery.
    snapshot: TreeSources<'runner>,
}

impl CapturedDiscovery<'_> {
    /// The pure discovered model.
    #[inline]
    #[must_use]
    const fn discovery(&self) -> &Discovery {
        &self.discovery
    }

    /// The exact after snapshot whose bytes produced the model.
    #[inline]
    #[must_use]
    const fn snapshot(&self) -> &TreeSources<'_> {
        &self.snapshot
    }
}

/// Repository and Cargo authorities shared by discovery acquisition.
#[derive(Debug, Clone, Copy)]
struct DiscoveryContext<'invocation> {
    /// The enclosing Git repository root used for metadata paths.
    repository: &'invocation AbsolutePath,
    /// The invocation-owned root used for Cargo artifacts and lock state.
    owned: &'invocation AbsolutePath,
    /// The effective Cargo axes whose compiler cfg is discovered.
    build: &'invocation BuildConfiguration,
}

/// Returns one source while retaining the first source-reader refusal.
fn source_or_record(
    result: Result<AcquiredSource, targets::SourceReadError>,
    first: &RefCell<Option<targets::SourceReadError>>,
) -> Option<AcquiredSource> {
    match result {
        Ok(source) => Some(source),
        Err(source) => {
            let mut retained = first.borrow_mut();
            if retained.is_none() {
                *retained = Some(source);
            }
            None
        }
    }
}

impl<'invocation> DiscoveryContext<'invocation> {
    /// Binds the three immutable discovery authorities.
    #[inline]
    #[must_use]
    const fn new(
        repository: &'invocation AbsolutePath,
        owned: &'invocation AbsolutePath,
        build: &'invocation BuildConfiguration,
    ) -> Self {
        Self {
            repository,
            owned,
            build,
        }
    }
}

/// Acquires discovery while retaining exact metadata and probe source stages.
#[cfg(test)]
#[expect(
    clippy::return_and_then,
    reason = "the result chain preserves probe and metadata source boundaries without uncovered propagation branches"
)]
fn discovered_for_run<'runner>(
    git: &'runner dyn Runner,
    executor: &dyn Executor,
    directory: &Path,
    context: DiscoveryContext<'_>,
    change: &ResolvedChange,
    cancellation: &Cancellation,
) -> Result<CapturedDiscovery<'runner>, RunFailure> {
    acquire_discovery_inputs(executor, directory, context, cancellation).and_then(|inputs| {
        changed_discovery_from_inputs(git, change, &inputs.targets, &inputs.configurations)
    })
}

/// Cargo-owned inputs shared by current and changed source discovery.
struct AcquiredDiscoveryInputs {
    /// Every supported production Cargo target in metadata order.
    targets: Vec<SourceTarget>,
    /// Exact package compiler configurations under the run axes.
    configurations: Configurations,
}

/// Acquires metadata and compiler configuration exactly once per invocation.
fn acquire_discovery_inputs(
    executor: &dyn Executor,
    directory: &Path,
    context: DiscoveryContext<'_>,
    cancellation: &Cancellation,
) -> Result<AcquiredDiscoveryInputs, RunFailure> {
    let metadata = metadata::acquire_cancellable(
        executor,
        directory,
        Path::new(&context.repository.to_string()),
        cargo_environment(
            &PathBuf::from(context.owned.to_string()).join("metadata-target"),
            &PathBuf::from(context.owned.to_string()).join("Cargo.lock"),
        ),
        cancellation,
    )
    .map_err(|metadata_error| match metadata_error.into_observed() {
        Ok(observed) => {
            let (request, child, underlying) = observed.into_parts();
            before_report_observed_child(
                PlanlessChildStage::Metadata,
                Error::Workspace { source: underlying },
                request,
                child,
            )
        }
        Err(ordinary_error) => before_report_child(
            PlanlessChildStage::Metadata,
            Error::Workspace {
                source: ordinary_error,
            },
        ),
    })?;
    let workspace_context = match metadata {
        ChildExecution::Completed(completed) => completed,
        ChildExecution::Cancelled(cancelled) => {
            return Err(before_report_child(
                PlanlessChildStage::Metadata,
                Error::PrePlanCancelled {
                    failure: PrePlanCancellation::new(cancelled, cancellation.snapshot()),
                },
            ));
        }
    };
    let targets: Vec<SourceTarget> = workspace_context.index.targets().cloned().collect();
    configurations(
        executor,
        directory,
        context.owned,
        context.build,
        &targets,
        cancellation,
    )
    .map_err(before_report_probe)
    .map(|configurations| AcquiredDiscoveryInputs {
        targets,
        configurations,
    })
}

/// Discovers one resolved Git change from already captured Cargo inputs.
fn changed_discovery_from_inputs<'runner>(
    git: &'runner dyn Runner,
    change: &ResolvedChange,
    targets: &[SourceTarget],
    configurations: &Configurations,
) -> Result<CapturedDiscovery<'runner>, RunFailure> {
    let dispatch = change.dispatch();
    let before = snapshot_tree(dispatch.before_snapshot());
    let after = after_tree(dispatch.after_snapshot());
    let snapshot = TreeSources::new(git, before, after);
    let source_refusal = RefCell::new(None);
    let indexed = ModuleIndex::from_acquired_sources(
        targets.to_vec(),
        &|path| source_or_record(snapshot.acquire_before(path), &source_refusal),
        &|path| source_or_record(snapshot.acquire_after(path), &source_refusal),
        &|package| configurations.get(package),
    );
    if let Some(source) = source_refusal.into_inner() {
        return Err(before_report_discovery(discovery_error(
            targets::Error::SourceRead { source },
        )));
    }
    let index = indexed.map_err(before_report_module_projection)?;
    discover(change.changes(), &index, &snapshot, configurations)
        .map(|discovery| CapturedDiscovery {
            discovery,
            snapshot,
        })
        .map_err(before_report_target_projection)
}

/// Resolves exact current queries from already captured Cargo inputs.
fn current_functions_from_inputs<'runner>(
    git: &'runner dyn Runner,
    tree: ObjectId,
    targets: &[SourceTarget],
    configurations: &Configurations,
    functions: &FunctionQueries,
) -> Result<
    (
        current::CurrentFunctions,
        current::ResolvedFunctions,
        TreeSources<'runner>,
    ),
    RunFailure,
> {
    let (current, snapshot) = current_inventory_from_inputs(git, tree, targets, configurations)?;
    let resolved = current
        .resolve(functions)
        .map_err(before_report_current_projection)?;
    Ok((current, resolved, snapshot))
}

/// Inventories the complete current checkout from already captured Cargo
/// inputs without narrowing it through caller queries.
fn current_inventory_from_inputs<'runner>(
    git: &'runner dyn Runner,
    tree: ObjectId,
    targets: &[SourceTarget],
    configurations: &Configurations,
) -> Result<(current::CurrentFunctions, TreeSources<'runner>), RunFailure> {
    let snapshot = TreeSources::new(git, tree, tree);
    let source_refusal = RefCell::new(None);
    let indexed = ModuleIndex::from_current_acquired_sources(
        targets.to_vec(),
        &|path| source_or_record(snapshot.acquire_after(path), &source_refusal),
        &|package| configurations.get(package),
    );
    if let Some(source) = source_refusal.into_inner() {
        return Err(before_report_current_projection(
            current::Error::SourceRead { source },
        ));
    }
    let index = indexed.map_err(before_report_module_projection)?;
    let current = current::inventory(&index, &snapshot, configurations)
        .map_err(before_report_current_projection)?;
    Ok((current, snapshot))
}

/// Acquires one final discovery and its normalized schema-V9 selection.
#[expect(
    clippy::return_and_then,
    reason = "selection arms compose their own fallible discovery without an intermediate partial state"
)]
fn selected_discovery_for_run<'runner>(
    git: &'runner dyn Runner,
    executor: &dyn Executor,
    directory: &Path,
    context: DiscoveryContext<'_>,
    checkout: ObjectId,
    resolved_selection: ResolvedTargetSelection,
    cancellation: &Cancellation,
) -> Result<(CapturedDiscovery<'runner>, RunSelection), RunFailure> {
    let inputs = acquire_discovery_inputs(executor, directory, context, cancellation)?;
    match resolved_selection {
        ResolvedTargetSelection::AllFunctions => {
            current_inventory_from_inputs(git, checkout, &inputs.targets, &inputs.configurations)
                .and_then(|(current, snapshot)| {
                    current
                        .select_all()
                        .map_err(before_report_current_projection)
                        .map(|all| {
                            let evidence = RunSelection::AllFunctions {
                                selected: all.selected.clone(),
                                excluded: all.excluded.clone(),
                            };
                            (
                                CapturedDiscovery {
                                    discovery: all.discovery,
                                    snapshot,
                                },
                                evidence,
                            )
                        })
                })
        }
        ResolvedTargetSelection::Change { selector, change } => {
            changed_discovery_from_inputs(git, &change, &inputs.targets, &inputs.configurations)
                .map(|captured| (captured, RunSelection::change(selector)))
        }
        ResolvedTargetSelection::Functions { functions } => current_functions_from_inputs(
            git,
            checkout,
            &inputs.targets,
            &inputs.configurations,
            &functions,
        )
        .map(|(current, resolved, snapshot)| {
            let function_selection = select_current(&current, resolved);
            let evidence = RunSelection::functions(&function_selection);
            (
                CapturedDiscovery {
                    discovery: function_selection.discovery().clone(),
                    snapshot,
                },
                evidence,
            )
        }),
        ResolvedTargetSelection::ChangedFunctions {
            selector,
            functions,
            change,
        } => current_functions_from_inputs(
            git,
            checkout,
            &inputs.targets,
            &inputs.configurations,
            &functions,
        )
        .and_then(|(_current, resolved, _current_snapshot)| {
            changed_discovery_from_inputs(git, &change, &inputs.targets, &inputs.configurations)
                .map(|changed| {
                    let function_selection = intersect_changed(changed.discovery(), resolved);
                    let evidence = RunSelection::changed_functions(selector, &function_selection);
                    (
                        CapturedDiscovery {
                            discovery: function_selection.discovery().clone(),
                            snapshot: changed.snapshot,
                        },
                        evidence,
                    )
                })
        }),
    }
}

/// Preserves one module-graph refusal with its path-specific Git acquisition.
fn before_report_module_projection(source: CargoError) -> RunFailure {
    match source.into_source_projection() {
        Ok(projection) => {
            let (acquisitions, cause) = projection.into_parts();
            let primary = Error::Workspace {
                source: metadata::Error::Index { source: cause },
            };
            before_report_git_source_projections(&acquisitions, primary, PlanlessStage::Metadata)
        }
        Err(ordinary) => before_report_child(
            PlanlessChildStage::Metadata,
            Error::Workspace {
                source: metadata::Error::Index { source: ordinary },
            },
        ),
    }
}

/// Preserves one changed-source refusal with its path-specific Git acquisition.
fn before_report_target_projection(source: targets::Error) -> RunFailure {
    match source.into_source_projection() {
        Ok(projection) => {
            let (acquisitions, cause) = projection.into_parts();
            let primary = discovery_error(cause);
            before_report_git_source_projections(&acquisitions, primary, PlanlessStage::Discovery)
        }
        Err(ordinary) => before_report_discovery(discovery_error(ordinary)),
    }
}

/// Preserves one current-function refusal with every causal source acquisition.
fn before_report_current_projection(source: current::Error) -> RunFailure {
    match source.into_source_projection() {
        Ok(projection) => {
            let (acquisitions, cause) = projection.into_parts();
            let primary = current_discovery_error(cause);
            before_report_git_source_projections(&acquisitions, primary, PlanlessStage::Discovery)
        }
        Err(ordinary) => before_report_discovery(current_discovery_error(ordinary)),
    }
}

/// Adapts one changed-target discovery refusal.
fn discovery_error(source: targets::Error) -> Error {
    Error::Discovery {
        source: Box::new(source),
    }
}

/// Adapts one current-function inventory or query-resolution refusal.
fn current_discovery_error(source: current::Error) -> Error {
    Error::CurrentDiscovery {
        source: Box::new(source),
    }
}

/// Adapts one coverage-input preparation refusal.
const fn coverage_error(source: coverage_adapter::Error) -> Error {
    Error::Coverage { source }
}

/// Projects one sealed plan into no-observation task refusals.
fn refused_outcomes(tasks: &[Task], primary: &Error) -> Vec<TaskOutcome> {
    let class = primary.class();
    let detail = Diagnostic::bounded(&primary.to_string());
    tasks
        .iter()
        .map(|task| TaskOutcome {
            task: task.clone(),
            state: TerminalState::Refused {
                class,
                detail: detail.clone(),
            },
        })
        .collect()
}

/// Executes one coverage plan while retaining every post-plan refusal.
fn coverage_dispatch_for_run<E>(
    executor: E,
    snapshot: &TreeSources<'_>,
    workspace: &AbsolutePath,
    owned: &AbsolutePath,
    configuration: &BuildConfiguration,
    plan: CoveragePlan,
    cancellation: &Cancellation,
) -> DispatchAttempt
where
    E: Executor + Sync,
{
    let planned = plan.plan().tasks().to_vec();
    let tasks = planned.iter().map(|task| task.id().clone()).collect();
    let execution =
        match CoverageExecution::from_snapshot(plan, snapshot, workspace, owned, configuration) {
            Ok(execution) => execution,
            Err(source) => {
                let primary = coverage_error(source);
                return DispatchAttempt::refused(
                    Mode::Coverage,
                    refused_outcomes(&planned, &primary),
                    primary,
                );
            }
        };
    let after_tree = execution.after_tree();
    let runner = CoverageRunner::new(execution, executor);
    let outcomes = runner.run_all_with_cancellation(cancellation);
    finish_coverage_attempt(after_tree, tasks, outcomes, runner.reports())
}

/// Seals one coverage attempt without discarding report-collection outcomes.
fn finish_coverage_attempt(
    after_tree: ObjectId,
    tasks: Vec<TaskId>,
    outcomes: Vec<TaskOutcome>,
    collected: Result<Vec<(TaskId, TaskReport)>, RunnerFailure>,
) -> DispatchAttempt {
    match collected {
        Ok(reports) => DispatchAttempt::completed(ModeDispatch::Coverage(CoverageDispatch {
            after_tree,
            tasks,
            outcomes,
            reports,
        })),
        Err(source) => {
            DispatchAttempt::refused(Mode::Coverage, outcomes, Error::CoverageReports { source })
        }
    }
}

/// Executes one pre-probed coverage plan against its captured after
/// snapshot without probing tools or rendering evidence.
#[cfg(test)]
fn coverage_dispatch<E>(
    executor: E,
    snapshot: &TreeSources<'_>,
    workspace: &AbsolutePath,
    owned: &AbsolutePath,
    configuration: &BuildConfiguration,
    plan: CoveragePlan,
    cancellation: &Cancellation,
) -> Result<CoverageDispatch, Error>
where
    E: Executor + Sync,
{
    let tasks = plan.plan().tasks().iter().map(Task::id).cloned().collect();
    prepared_coverage_dispatch(
        executor,
        tasks,
        CoverageExecution::from_snapshot(plan, snapshot, workspace, owned, configuration),
        cancellation,
    )
}

/// Dispatches one already-attempted coverage-input preparation.
#[cfg(test)]
fn prepared_coverage_dispatch<E>(
    executor: E,
    tasks: Vec<TaskId>,
    prepared: Result<CoverageExecution, coverage_adapter::Error>,
    cancellation: &Cancellation,
) -> Result<CoverageDispatch, Error>
where
    E: Executor + Sync,
{
    let execution = prepared.map_err(coverage_error)?;
    let after_tree = execution.after_tree();
    let runner = CoverageRunner::new(execution, executor);
    let outcomes = runner.run_all_with_cancellation(cancellation);
    finish_coverage_dispatch(after_tree, tasks, outcomes, runner.reports())
}

/// Completes one coverage dispatch only when its report collection is usable.
#[cfg(test)]
fn finish_coverage_dispatch(
    after_tree: ObjectId,
    tasks: Vec<TaskId>,
    outcomes: Vec<TaskOutcome>,
    collected: Result<Vec<(TaskId, TaskReport)>, RunnerFailure>,
) -> Result<CoverageDispatch, Error> {
    let reports = collected.map_err(|source| Error::CoverageReports { source })?;
    Ok(CoverageDispatch {
        after_tree,
        tasks,
        outcomes,
        reports,
    })
}

/// Maps contracts, seals one coverage plan from pre-probed versions,
/// and dispatches it against the exact snapshot used by discovery.
#[cfg(test)]
fn verified_coverage<E>(
    executor: E,
    captured: &CapturedDiscovery<'_>,
    inventory: &TestInventory,
    cargo: CargoExecutionContext<'_>,
    workspace: &AbsolutePath,
    owned: &AbsolutePath,
    control: RunControl<'_>,
) -> Result<CoverageDispatch, Error>
where
    E: Executor + Sync,
{
    let attempt = verified_coverage_for_run(
        executor, captured, inventory, cargo, workspace, owned, control,
    )?;
    coverage_from_attempt(attempt)
}

/// Recovers the legacy coverage projection from one constructive attempt.
#[cfg(test)]
fn coverage_from_attempt(attempt: DispatchAttempt) -> Result<CoverageDispatch, Error> {
    match (attempt.dispatch, attempt.failure) {
        (ModeDispatch::Coverage(dispatch), None) => Ok(dispatch),
        (_dispatch, Some(primary)) => Err(primary),
        (_dispatch, None) => Err(Error::Tooling {
            detail: "a completed coverage attempt carried the wrong mode".to_owned(),
        }),
    }
}

/// Maps, seals, and executes coverage without discarding post-plan evidence.
fn verified_coverage_for_run<E>(
    executor: E,
    captured: &CapturedDiscovery<'_>,
    inventory: &TestInventory,
    cargo: CargoExecutionContext<'_>,
    workspace: &AbsolutePath,
    owned: &AbsolutePath,
    control: RunControl<'_>,
) -> Result<DispatchAttempt, Error>
where
    E: Executor + Sync,
{
    let targets: Vec<TargetFunction> = captured.discovery().targets().targets().cloned().collect();
    let contracts = map_all(&targets, captured.discovery().module_functions(), inventory)
        .map_err(|source| Error::Contracts { source })?;
    let plan = plan::plan_coverage(
        &targets,
        &contracts,
        cargo.versions,
        control.request.jobs,
        control.request.fail_fast,
    )
    .map_err(|source| Error::Plan { source })?;
    Ok(coverage_dispatch_for_run(
        executor,
        captured.snapshot(),
        workspace,
        owned,
        cargo.configuration,
        plan,
        control.cancellation,
    ))
}

/// Composes one captured mutation selection through one affine executor.
#[cfg(test)]
fn compose_mutation_dispatch(
    executor: ProcessArtifactExecutor,
    captured: &CapturedDiscovery<'_>,
    inventory: &TestInventory,
    cargo: CargoExecutionContext<'_>,
    workspace: &AbsolutePath,
    request: &Request,
    cancellation: &Cancellation,
) -> Result<MutationDispatch, Error> {
    compose_mutation_dispatch_for_run(
        executor,
        captured,
        inventory,
        cargo,
        workspace,
        request,
        cancellation,
    )
    .map_err(RunFailure::into_primary)
}

/// Composes mutation dispatch while retaining listing-source evidence.
#[cfg(test)]
fn compose_mutation_dispatch_for_run(
    executor: ProcessArtifactExecutor,
    captured: &CapturedDiscovery<'_>,
    inventory: &TestInventory,
    cargo: CargoExecutionContext<'_>,
    workspace: &AbsolutePath,
    request: &Request,
    cancellation: &Cancellation,
) -> Result<MutationDispatch, RunFailure> {
    compose_mutation_attempt_for_run(
        executor,
        captured,
        inventory,
        None,
        cargo,
        workspace,
        request,
        cancellation,
    )
    .and_then(mutation_from_attempt)
}

/// Recovers the legacy mutation projection from one constructive attempt.
#[cfg(test)]
fn mutation_from_attempt(attempt: DispatchAttempt) -> Result<MutationDispatch, RunFailure> {
    match (attempt.dispatch, attempt.failure) {
        (ModeDispatch::Mutation(dispatch), None) => Ok(dispatch),
        (_dispatch, Some(primary)) => Err(RunFailure::from(primary)),
        (_dispatch, None) => Err(RunFailure::from(Error::Tooling {
            detail: "a completed mutation attempt carried the wrong mode".to_owned(),
        })),
    }
}

/// Composes mutation while retaining every refusal after plan construction.
#[expect(
    clippy::too_many_arguments,
    reason = "the mutation composition retains both parsed inventory and its optional completed-child authority"
)]
fn compose_mutation_attempt_for_run(
    executor: ProcessArtifactExecutor,
    captured: &CapturedDiscovery<'_>,
    inventory: &TestInventory,
    completed_inventory: Option<&CompletedInventory>,
    cargo: CargoExecutionContext<'_>,
    workspace: &AbsolutePath,
    request: &Request,
    cancellation: &Cancellation,
) -> Result<DispatchAttempt, RunFailure> {
    let targets = captured
        .discovery()
        .targets()
        .targets()
        .cloned()
        .collect::<Vec<_>>();
    if targets.is_empty() {
        return Ok(DispatchAttempt::completed(ModeDispatch::Mutation(
            MutationDispatch::Empty {
                after_tree: captured.snapshot().after_tree(),
            },
        )));
    }
    let contracts = map_all(&targets, captured.discovery().module_functions(), inventory)
        .map_err(|source| Error::Contracts { source })
        .map_err(|primary| match completed_inventory {
            Some(completed) => completed.contract_refusal(primary),
            None => before_report_refusal(PlanlessStage::ContractMapping, primary),
        })?;
    let workspace_text = workspace.to_string();
    let selections = mutation_adapter::acquire_selections_cancellable(
        &executor,
        Path::new(&workspace_text),
        &targets,
        captured.snapshot(),
        cargo.configuration,
        cancellation,
    )
    .map_err(before_report_listing)?;
    let plan = plan::plan_mutation(
        &targets,
        &contracts,
        cargo.versions,
        selections,
        request.jobs,
        request.fail_fast,
    )
    .map_err(|source| Error::Plan { source })
    .map_err(|primary| before_report_refusal(PlanlessStage::Planning, primary))?;
    let planned = plan.plan().tasks().to_vec();
    Ok(
        prepared_mutation_runner(&planned, MutationRunner::new(plan, executor))
            .execute(cancellation),
    )
}

/// One mutation runner or its already-constructive setup refusal.
enum PreparedMutationRunner {
    /// Setup retained the runnable sealed plan.
    Ready(Box<MutationRunner>),
    /// Setup refused after planning and sealed every task.
    Refused(Box<DispatchAttempt>),
}

impl PreparedMutationRunner {
    /// Executes a ready runner or returns its already-sealed refusal.
    fn execute(self, cancellation: &Cancellation) -> DispatchAttempt {
        match self {
            Self::Ready(runner) => {
                finish_mutation_attempt(runner.execute_with_cancellation(cancellation))
            }
            Self::Refused(attempt) => *attempt,
        }
    }
}

/// Converts mutation-runner setup into a constructive planned refusal.
fn prepared_mutation_runner(
    planned: &[Task],
    prepared: Result<MutationRunner, mutation_adapter::Error>,
) -> PreparedMutationRunner {
    match prepared {
        Ok(runner) => PreparedMutationRunner::Ready(Box::new(runner)),
        Err(source) => {
            let primary = mutation_error(source);
            PreparedMutationRunner::Refused(Box::new(DispatchAttempt::refused(
                Mode::Mutation,
                refused_outcomes(planned, &primary),
                primary,
            )))
        }
    }
}

/// Seals one completed mutation attempt without discarding collected outcomes.
fn finish_mutation_attempt(result: Result<MutationRun, MutationRunFailure>) -> DispatchAttempt {
    match result {
        Ok(completed) => DispatchAttempt::completed(ModeDispatch::Mutation(
            MutationDispatch::completed(completed),
        )),
        Err(failure) => {
            let (outcomes, source) = failure.into_parts();
            DispatchAttempt::refused(Mode::Mutation, outcomes, mutation_reports_error(source))
        }
    }
}

/// Adapts one completed-mutation report refusal.
const fn mutation_reports_error(source: RunnerFailure) -> Error {
    Error::MutationReports { source }
}

/// Adapts one mutation-input or runner-construction refusal.
const fn mutation_error(source: mutation_adapter::Error) -> Error {
    Error::Mutation { source }
}

/// Completes one attempted mutation run as a dispatch.
#[cfg(test)]
fn mutation_run(run: Result<MutationRun, MutationRunFailure>) -> Result<MutationDispatch, Error> {
    run.map(MutationDispatch::completed).map_err(|failure| {
        let (_outcomes, source) = failure.into_parts();
        mutation_reports_error(source)
    })
}

/// Dispatches one mode from already captured and preflighted inputs.
#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "the private test seam is called only with a standalone task mode"
)]
fn dispatch_mode<E>(
    executor: E,
    captured: &CapturedDiscovery<'_>,
    inventory: &TestInventory,
    cargo: CargoExecutionContext<'_>,
    workspace: &AbsolutePath,
    owned: &AbsolutePath,
    control: RunControl<'_>,
) -> Result<ModeDispatch, Error>
where
    E: Executor + Sync,
{
    match control
        .request
        .mode
        .single_mode()
        .expect("single-mode test dispatch cannot receive the combined workflow")
    {
        Mode::Test => verified_test(
            executor,
            Path::new(&workspace.to_string()),
            Path::new(&owned.to_string()),
            captured.discovery(),
            inventory,
            cargo,
            control,
        )
        .map(ModeDispatch::Test),
        Mode::Coverage => verified_coverage(
            executor, captured, inventory, cargo, workspace, owned, control,
        )
        .map(ModeDispatch::Coverage),
        Mode::Mutation => Err(Error::Mutation {
            source: mutation_adapter::Error::ArtifactPath {
                detail: "mutation inventory must share its artifact executor".to_owned(),
            },
        }),
    }
}

/// Acquires and executes mutation while retaining post-plan refusals.
fn mutation_attempt_for_run(
    captured: &CapturedDiscovery<'_>,
    cargo: CargoExecutionContext<'_>,
    workspace: &AbsolutePath,
    owned: &AbsolutePath,
    snapshot: RepositorySnapshot,
    request: &Request,
    cancellation: &Cancellation,
) -> Result<ModeAttempt, RunFailure> {
    let workspace_text = workspace.to_string();
    let executor = mutation_executor(owned)
        .map_err(|primary| before_report_refusal(PlanlessStage::Preflight, primary))?;
    let inventory = inventory_for_run(
        &executor,
        Path::new(&workspace_text),
        Path::new(&owned.to_string()),
        cargo.versions,
        cargo.configuration,
        cancellation,
        captured
            .discovery()
            .targets()
            .targets()
            .map(|target| &target.key().target.package)
            .collect(),
    )?;
    mutation_mode_attempt(
        snapshot,
        compose_mutation_attempt_for_run(
            executor,
            captured,
            inventory.inventory(),
            Some(&inventory),
            cargo,
            workspace,
            request,
            cancellation,
        ),
    )
}

/// Validates one mutation attempt while preserving its pre-summary refusal.
fn mutation_mode_attempt(
    snapshot: RepositorySnapshot,
    attempted: Result<DispatchAttempt, RunFailure>,
) -> Result<ModeAttempt, RunFailure> {
    let attempt = attempted?;
    ModeAttempt::new(snapshot, attempt).map_err(RunFailure::from)
}

/// Opens the invocation root as the sole complete-artifact authority.
#[expect(
    clippy::return_and_then,
    reason = "the success closure is the observable artifact-executor opening transition"
)]
fn mutation_executor(owned: &AbsolutePath) -> Result<ProcessArtifactExecutor, Error> {
    NonZeroU64::new(mutation_adapter::LISTING_AGGREGATE_LIMIT_BYTES)
        .ok_or(Error::Mutation {
            source: mutation_adapter::Error::ArtifactBudget {
                expected: mutation_adapter::LISTING_AGGREGATE_LIMIT_BYTES,
                found: 0,
            },
        })
        .and_then(|limit| {
            ProcessArtifactExecutor::new(owned.clone(), limit).map_err(artifact_executor_error)
        })
}

/// Adapts one invocation-root artifact-authority refusal.
#[expect(
    clippy::needless_pass_by_value,
    reason = "Result::map_err passes its owned artifact cause to the adapter"
)]
fn artifact_executor_error(source: ArtifactCause) -> Error {
    Error::OwnedRoot {
        detail: source.to_string(),
    }
}

/// Prepares one mode summary from captured and preflighted inputs.
#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "the mode-summary test seam requires a standalone workflow"
)]
fn mode_summary<E>(
    executor: E,
    captured: &CapturedDiscovery<'_>,
    versions: &ToolVersions,
    workspace: &AbsolutePath,
    owned: &AbsolutePath,
    snapshot: RepositorySnapshot,
    control: RunControl<'_>,
) -> Result<ModeSummary, Error>
where
    E: Executor + Sync,
{
    let mode = control
        .request
        .mode
        .single_mode()
        .expect("mode-summary tests require a standalone workflow");
    let configuration = snapshot.build_configuration().clone();
    mode_attempt_for_run(
        executor,
        captured,
        CargoExecutionContext::new(versions, &configuration),
        workspace,
        owned,
        snapshot,
        mode,
        control,
    )
    .map(|attempt| attempt.summary)
    .map_err(RunFailure::into_primary)
}

/// Prepares one planned attempt while retaining every post-plan refusal.
#[expect(
    clippy::too_many_arguments,
    reason = "the sealed task mode and captured execution inputs are distinct authorities"
)]
fn mode_attempt_for_run<E>(
    executor: E,
    captured: &CapturedDiscovery<'_>,
    cargo: CargoExecutionContext<'_>,
    workspace: &AbsolutePath,
    owned: &AbsolutePath,
    snapshot: RepositorySnapshot,
    mode: Mode,
    control: RunControl<'_>,
) -> Result<ModeAttempt, RunFailure>
where
    E: Executor + Sync,
{
    let preflight_targets = captured
        .discovery()
        .targets()
        .targets()
        .cloned()
        .collect::<Vec<_>>();
    contract_namespace_preflight(&preflight_targets, captured.discovery().module_functions())
        .map_err(|source| Error::Contracts { source })
        .map_err(|primary| before_report_refusal(PlanlessStage::ContractMapping, primary))?;
    let workspace_path = workspace.to_string();
    let workspace_directory = Path::new(&workspace_path);
    let owned_path = owned.to_string();
    let owned_directory = Path::new(&owned_path);
    match mode {
        Mode::Test => {
            let outcomes = verified_for_run(
                executor,
                workspace_directory,
                owned_directory,
                captured.discovery(),
                cargo,
                control.request,
                control.cancellation,
            )?;
            ModeAttempt::new(
                snapshot,
                DispatchAttempt::completed(ModeDispatch::Test(outcomes)),
            )
            .map_err(RunFailure::from)
        }
        Mode::Coverage => {
            let inventory = inventory_for_run(
                &executor,
                workspace_directory,
                owned_directory,
                cargo.versions,
                cargo.configuration,
                control.cancellation,
                preflight_targets
                    .iter()
                    .map(|target| &target.key().target.package)
                    .collect(),
            )?;
            let attempt = verified_coverage_for_run(
                executor,
                captured,
                inventory.inventory(),
                cargo,
                workspace,
                owned,
                control,
            )
            .map_err(|primary| {
                if matches!(&primary, Error::Contracts { .. }) {
                    inventory.contract_refusal(primary)
                } else {
                    before_report_mode(primary)
                }
            })?;
            ModeAttempt::new(snapshot, attempt).map_err(RunFailure::from)
        }
        Mode::Mutation => mutation_attempt_for_run(
            captured,
            cargo,
            workspace,
            owned,
            snapshot,
            control.request,
            control.cancellation,
        ),
    }
}

/// Executes one invocation workflow from a single resolved discovery snapshot.
#[expect(
    clippy::too_many_arguments,
    reason = "the workflow barrier binds one captured repository, Cargo, selection, and cancellation authority"
)]
fn invocation_attempt_for_run<E>(
    executor: E,
    captured: &CapturedDiscovery<'_>,
    cargo: CargoExecutionContext<'_>,
    workspace: &AbsolutePath,
    owned: &AbsolutePath,
    snapshot: RepositorySnapshot,
    request: &Request,
    cancellation: &Cancellation,
    git: &dyn Runner,
    inputs: RecordedInputs,
    cargo_inputs: &CapturedCargoInputs,
) -> Result<(InvocationAttempt, Option<postflight::Error>), RunFailure>
where
    E: Executor + Sync,
{
    if let Some(mode) = request.mode.single_mode() {
        return mode_attempt_for_run(
            executor,
            captured,
            cargo,
            workspace,
            owned,
            snapshot,
            mode,
            RunControl::new(request, cancellation),
        )
        .map(InvocationAttempt::Single)
        .map(|attempt| (attempt, None));
    }

    let coverage = mode_attempt_for_run(
        executor,
        captured,
        cargo,
        workspace,
        owned,
        snapshot.clone(),
        Mode::Coverage,
        RunControl::new(request, cancellation),
    )?;
    if !coverage.passed() {
        return Ok((
            InvocationAttempt::Combined {
                coverage,
                mutation: None,
                mutation_failure: None,
                skipped: Some(MutationSkip::CoverageFailed),
            },
            None,
        ));
    }
    if cancellation.interrupted() {
        return Ok((
            InvocationAttempt::Combined {
                coverage,
                mutation: None,
                mutation_failure: None,
                skipped: Some(MutationSkip::Interrupted),
            },
            None,
        ));
    }
    if let Err(source) = stability_for_run(
        git,
        inputs,
        &cargo_inputs.configuration,
        &cargo_inputs.environment,
    ) {
        return Ok((
            InvocationAttempt::Combined {
                coverage,
                mutation: None,
                mutation_failure: None,
                skipped: Some(MutationSkip::InputDrift),
            },
            Some(source),
        ));
    }

    let mutation_result = mutation_attempt_for_run(
        captured,
        cargo,
        workspace,
        owned,
        snapshot,
        request,
        cancellation,
    );
    let attempt = match mutation_result {
        Ok(mutation) => InvocationAttempt::Combined {
            coverage,
            mutation: Some(Box::new(mutation)),
            mutation_failure: None,
            skipped: None,
        },
        Err(failure) => InvocationAttempt::Combined {
            coverage,
            mutation: None,
            mutation_failure: Some(failure),
            skipped: Some(MutationSkip::SetupRefused),
        },
    };
    Ok((attempt, None))
}

/// The terminal states of every planned task.
#[cfg(test)]
fn verified<E>(
    executor: E,
    directory: &Path,
    owned: &Path,
    discovery: &Discovery,
    cargo: CargoExecutionContext<'_>,
    request: &Request,
    cancellation: &Cancellation,
) -> Result<Vec<TaskOutcome>, Error>
where
    E: Executor + Sync,
{
    verified_for_run(
        executor,
        directory,
        owned,
        discovery,
        cargo,
        request,
        cancellation,
    )
    .map_err(RunFailure::into_primary)
}

/// Builds one default plan while retaining exact inventory-probe evidence.
#[expect(
    clippy::return_and_then,
    reason = "the result chain preserves the probe-source boundary without an uncovered propagation branch"
)]
fn verified_for_run<E>(
    executor: E,
    directory: &Path,
    owned: &Path,
    discovery: &Discovery,
    cargo: CargoExecutionContext<'_>,
    request: &Request,
    cancellation: &Cancellation,
) -> Result<Vec<TaskOutcome>, RunFailure>
where
    E: Executor + Sync,
{
    let preflight_targets = discovery.targets().targets().cloned().collect::<Vec<_>>();
    contract_namespace_preflight(&preflight_targets, discovery.module_functions())
        .map_err(|source| Error::Contracts { source })
        .map_err(|primary| before_report_refusal(PlanlessStage::ContractMapping, primary))?;
    if discovery.targets().targets().next().is_none() {
        return Ok(Vec::new());
    }
    inventory_for_run(
        &executor,
        directory,
        owned,
        cargo.versions,
        cargo.configuration,
        cancellation,
        preflight_targets
            .iter()
            .map(|target| &target.key().target.package)
            .collect(),
    )
    .and_then(|inventory| {
        verified_test(
            executor,
            directory,
            owned,
            discovery,
            inventory.inventory(),
            cargo,
            RunControl::new(request, cancellation),
        )
        .map_err(|primary| {
            if matches!(&primary, Error::Contracts { .. }) {
                inventory.contract_refusal(primary)
            } else {
                before_report_mode(primary)
            }
        })
    })
}

/// The terminal states of a default test plan with captured inventory.
fn verified_test<E>(
    executor: E,
    directory: &Path,
    owned: &Path,
    discovery: &Discovery,
    inventory: &TestInventory,
    cargo: CargoExecutionContext<'_>,
    control: RunControl<'_>,
) -> Result<Vec<TaskOutcome>, Error>
where
    E: Executor + Sync,
{
    let targets: Vec<TargetFunction> = discovery.targets().targets().cloned().collect();
    if targets.is_empty() {
        return Ok(Vec::new());
    }
    let contracts: ContractMap = map_all(&targets, discovery.module_functions(), inventory)
        .map_err(|source| Error::Contracts { source })?;
    default_plan(&targets, &contracts, cargo.versions, control.request).map(|plan| {
        run_all_with_cancellation(
            &plan,
            &tasks(
                executor,
                directory,
                owned,
                &plan,
                cargo.versions,
                cargo.configuration,
            ),
            control.cancellation,
        )
    })
}

/// Composes a default plan from contracts produced by the validated
/// inventory mapping.
fn default_plan(
    targets: &[TargetFunction],
    contracts: &ContractMap,
    versions: &ToolVersions,
    request: &Request,
) -> Result<Plan, Error> {
    plan_default(
        targets,
        contracts,
        versions,
        request.jobs,
        request.fail_fast,
    )
    .map_err(|source| Error::Plan { source })
}

/// The task runner every planned task runs through.
#[expect(
    clippy::expect_used,
    reason = "a validated default plan retains its pinned runner"
)]
fn tasks<E>(
    executor: E,
    directory: &Path,
    owned: &Path,
    plan: &Plan,
    versions: &ToolVersions,
    configuration: &BuildConfiguration,
) -> NextestRunner<E>
where
    E: Executor + Sync,
{
    let runner = versions
        .version(ToolName::CargoNextest)
        .expect("a validated default plan retains its pinned runner");
    let roots: Vec<(String, PathBuf)> = plan
        .tasks()
        .iter()
        .map(|task| {
            let name = task_root_name(task.id());
            let path = owned.join(&name);
            (name, path)
        })
        .collect();
    NextestRunner {
        executor,
        workspace: directory.to_path_buf(),
        owned: owned.to_path_buf(),
        runner: runner.clone(),
        lockfile: owned.join("Cargo.lock"),
        configuration: configuration.clone(),
        roots,
    }
}

/// The runner that turns one planned task into verified child runs.
#[derive(Debug)]
struct NextestRunner<E> {
    /// The child boundary every run goes through.
    executor: E,
    /// The workspace directory the runner is invoked from.
    workspace: PathBuf,
    /// The invocation-owned root used for runner configuration and stores.
    owned: PathBuf,
    /// The pinned runner version.
    runner: Version,
    /// The one dependency resolution shared by every task.
    lockfile: PathBuf,
    /// The effective Cargo axes every task must reproduce.
    configuration: BuildConfiguration,
    /// Each task's invocation-owned target directory, by root name.
    roots: Vec<(String, PathBuf)>,
}

impl<E: Executor + Sync> TaskRunner for NextestRunner<E> {
    #[inline]
    #[expect(
        clippy::return_and_then,
        reason = "the success closure is the observable task-root transition"
    )]
    fn run(
        &self,
        task: &Task,
        cancellation: &Cancellation,
    ) -> Result<TerminalState, RunnerFailure> {
        let name = task_root_name(task.id());
        task_root(&self.roots, &name, &task.id().to_string()).and_then(|directory| {
            match fs::symlink_metadata(&directory) {
                Ok(_existing) => {
                    return Err(RunnerFailure::new(
                        FailureClass::Tooling,
                        "task target already exists",
                    ));
                }
                Err(source) if source.kind() == io::ErrorKind::NotFound => (),
                Err(source) => {
                    return Err(RunnerFailure::new(
                        FailureClass::Tooling,
                        &source.to_string(),
                    ));
                }
            }
            let context = Context {
                package: task.target().key().target.package.clone(),
                workspace: self.workspace.clone(),
                target_directory: directory,
                lockfile: self.lockfile.clone(),
                configuration_file: nextest::isolated_configuration_path(&self.owned),
                configuration: self.configuration.clone(),
                runner: self.runner.clone(),
            };
            nextest::verified_run(&self.executor, &context, task, cancellation)
                .or_else(nextest_runner_failure)
        })
    }
}

/// Finds the invocation-owned output root assigned to one task.
fn task_root(
    roots: &[(String, PathBuf)],
    name: &str,
    task: &str,
) -> Result<PathBuf, RunnerFailure> {
    roots
        .iter()
        .find(|entry| entry.0 == name)
        .map(|entry| entry.1.clone())
        .ok_or_else(|| {
            RunnerFailure::new(
                FailureClass::Internal,
                &format!("task {task} owns no output root"),
            )
        })
}

/// Adapts one nextest execution refusal for the scheduler boundary.
#[expect(
    clippy::needless_pass_by_value,
    reason = "Result::or_else passes its owned nextest error to the adapter"
)]
fn nextest_runner_failure(failure: nextest::Error) -> Result<TerminalState, RunnerFailure> {
    let Some(observation) = failure.observation().cloned() else {
        return Err(RunnerFailure::new(failure.class(), &failure.to_string()));
    };
    Ok(TerminalState::Failed {
        observation,
        failure: TaskFailure::RunnerFailure {
            class: failure.class(),
            detail: Diagnostic::bounded(&failure.to_string()),
        },
    })
}

/// The full inventory the contract mapping reads.
fn inventory(
    executor: &dyn Executor,
    directory: &Path,
    owned: &Path,
    versions: &ToolVersions,
    configuration: &BuildConfiguration,
    cancellation: &Cancellation,
) -> Result<TestInventory, Error> {
    let pinned = versions
        .version(ToolName::CargoNextest)
        .ok_or_else(|| Error::Tooling {
            detail: "cargo-nextest is not pinned".to_owned(),
        })?;
    let configuration_file = nextest::isolated_configuration_path(owned);
    let arguments = vec![
        "nextest".to_owned(),
        "list".to_owned(),
        "--message-format".to_owned(),
        "json".to_owned(),
        "--ignore-default-filter".to_owned(),
        "--config-file".to_owned(),
        configuration_file.to_string_lossy().into_owned(),
        "--target-dir".to_owned(),
        owned.join("inventory").to_string_lossy().into_owned(),
        "--target".to_owned(),
        configuration.target.text().to_owned(),
        "--cargo-profile".to_owned(),
        configuration.profile.name().to_owned(),
        "--locked".to_owned(),
    ];
    let output = completed_probe_with_capture_environment(
        executor,
        directory,
        "cargo",
        arguments,
        cargo_environment(&owned.join("inventory"), &owned.join("Cargo.lock")),
        StdoutCapture::Structured,
        cancellation,
    )?;
    output.project(|stdout| {
        inventory::parse(stdout, pinned).map_err(|source| Error::Inventory { source })
    })
}

/// Keeps the legacy owner-local inventory projection available to tests while
/// production uses the source-proven carrier below.
#[expect(
    clippy::type_complexity,
    reason = "the anchor preserves the exact legacy function signature without another wrapper"
)]
const _: fn(
    &dyn Executor,
    &Path,
    &Path,
    &ToolVersions,
    &BuildConfiguration,
    &Cancellation,
) -> Result<TestInventory, Error> = inventory;

/// The exact nextest inventory request shared by legacy and source-proven paths.
fn inventory_request(
    directory: &Path,
    owned: &Path,
    configuration: &BuildConfiguration,
    package: Option<&PackageName>,
) -> ChildRequest {
    let configuration_file = nextest::isolated_configuration_path(owned);
    let mut arguments = vec![
        "nextest".to_owned(),
        "list".to_owned(),
        "--message-format".to_owned(),
        "json".to_owned(),
        "--ignore-default-filter".to_owned(),
        "--config-file".to_owned(),
        configuration_file.to_string_lossy().into_owned(),
        "--target-dir".to_owned(),
        owned.join("inventory").to_string_lossy().into_owned(),
        "--target".to_owned(),
        configuration.target.text().to_owned(),
        "--cargo-profile".to_owned(),
        configuration.profile.name().to_owned(),
        "--locked".to_owned(),
    ];
    if let Some(owner) = package {
        arguments.extend(["--package".to_owned(), owner.to_string()]);
    } else {
        arguments.insert(2, "--workspace".to_owned());
    }
    ChildRequest {
        program: "cargo".to_owned(),
        arguments,
        directory: directory.to_path_buf(),
        environment: cargo_environment(&owned.join("inventory"), &owned.join("Cargo.lock")),
        stdout_capture: StdoutCapture::Structured,
    }
}

/// Parsed inventory inseparable from the children that supplied it.
#[derive(Debug)]
struct CompletedInventory {
    /// The validated inventory projected from completed listings.
    inventory: TestInventory,
    /// Every exact request and bounded result in issue order.
    children: CompletedChildren,
}

impl CompletedInventory {
    /// The validated inventory used by contract mapping.
    #[inline]
    #[must_use]
    const fn inventory(&self) -> &TestInventory {
        &self.inventory
    }

    /// Attaches every inventory child to one later mapping refusal.
    fn contract_refusal(&self, primary: Error) -> RunFailure {
        before_report_child(
            PlanlessChildStage::ContractMapping,
            completed_children_refusal(primary, self.children.clone()),
        )
    }
}

/// Lists each owner separately so discovery and execution resolve the same features.
fn inventory_for_run(
    executor: &dyn Executor,
    directory: &Path,
    owned: &Path,
    versions: &ToolVersions,
    configuration: &BuildConfiguration,
    cancellation: &Cancellation,
    packages: BTreeSet<&PackageName>,
) -> Result<CompletedInventory, RunFailure> {
    let pinned = versions
        .version(ToolName::CargoNextest)
        .ok_or_else(|| Error::Tooling {
            detail: "cargo-nextest is not pinned".to_owned(),
        })
        .map_err(before_report_probe)?;
    let mut remaining = packages.into_iter();
    let initial_scope = remaining.next();
    let mut completed = inventory_package(
        executor,
        directory,
        owned,
        pinned,
        configuration,
        cancellation,
        initial_scope,
    )
    .map_err(before_report_probe)?;
    for package in remaining {
        let next = inventory_package(
            executor,
            directory,
            owned,
            pinned,
            configuration,
            cancellation,
            Some(package),
        )
        .map_err(|primary| {
            before_report_child_after(
                PlanlessChildStage::Probe,
                primary,
                Some(&completed.children),
            )
        })?;
        let (next_child, rest) = next.children.into_parts();
        completed.children.rest.push(next_child);
        completed.children.rest.extend(rest);
        completed
            .inventory
            .append(next.inventory)
            .map_err(|source| {
                before_report_child(
                    PlanlessChildStage::Probe,
                    completed_children_refusal(
                        Error::Inventory { source },
                        completed.children.clone(),
                    ),
                )
            })?;
    }
    Ok(completed)
}

/// Acquires one package inventory without erasing its completed or cancelled child.
fn inventory_package(
    executor: &dyn Executor,
    directory: &Path,
    owned: &Path,
    pinned: &Version,
    configuration: &BuildConfiguration,
    cancellation: &Cancellation,
    package: Option<&PackageName>,
) -> Result<CompletedInventory, Error> {
    let request = inventory_request(directory, owned, configuration, package);
    let execution =
        execute_cancellable(executor, &request, cancellation).map_err(|source| Error::Tooling {
            detail: source.to_string(),
        })?;
    let result = match execution {
        ChildExecution::Completed(result) => result,
        ChildExecution::Cancelled(cancelled) => {
            return Err(Error::PrePlanCancelled {
                failure: PrePlanCancellation::new(cancelled, cancellation.snapshot()),
            });
        }
    };
    let parsed = match result.completion {
        Completion::Succeeded => {
            let stdout = result.observation.stdout();
            if stdout.is_truncated() {
                Err(Error::Tooling {
                    detail: format!(
                        "{} stdout exceeded its capture bound of {} bytes: produced {} bytes",
                        request.rendered(),
                        request.stdout_capture.limit(),
                        stdout.total_bytes()
                    ),
                })
            } else {
                inventory::parse(stdout.retained(), pinned)
                    .map_err(|source| Error::Inventory { source })
            }
        }
        Completion::Failed { exit } => Err(Error::Tooling {
            detail: format!(
                "{} exited with {exit}: {}",
                request.rendered(),
                result.observation.stderr().retained()
            ),
        }),
    };
    match parsed {
        Ok(inventory) => Ok(CompletedInventory {
            inventory,
            children: CompletedChildren::one(CompletedChild::new(request, result)),
        }),
        Err(primary) => Err(completed_child_refusal(primary, request, result)),
    }
}

/// Resolves the one Cargo workspace every later phase must use.
fn cargo_workspace(
    executor: &dyn Executor,
    directory: &Path,
    repository: &AbsolutePath,
    owned: &AbsolutePath,
    cancellation: &Cancellation,
) -> Result<CargoWorkspace, Error> {
    let owned_path = PathBuf::from(owned.to_string());
    let output = completed_probe_with_capture_environment(
        executor,
        directory,
        "cargo",
        vec![
            "locate-project".to_owned(),
            "--workspace".to_owned(),
            "--message-format".to_owned(),
            "plain".to_owned(),
        ],
        cargo_environment(
            &owned_path.join("workspace-target"),
            &owned_path.join("Cargo.lock"),
        ),
        StdoutCapture::Diagnostic,
        cancellation,
    )?;
    output.project(|stdout| cargo_workspace_from_manifest(repository, stdout.trim()))
}

/// Validates Cargo's workspace manifest path against the Git repository.
fn cargo_workspace_from_manifest(
    repository: &AbsolutePath,
    manifest: &str,
) -> Result<CargoWorkspace, Error> {
    let manifest_path = Path::new(manifest);
    if !manifest_path.is_absolute()
        || manifest_path.file_name().and_then(|name| name.to_str()) != Some("Cargo.toml")
    {
        return Err(Error::Tooling {
            detail: format!("cargo locate-project reported an unusable manifest path {manifest:?}"),
        });
    }
    let parent = manifest_path.with_file_name("");
    let canonical = fs::canonicalize(&parent).map_err(|source| Error::Tooling {
        detail: format!(
            "cannot canonicalize Cargo workspace directory {}: {source}",
            parent.display()
        ),
    })?;
    let repository_path =
        fs::canonicalize(PathBuf::from(repository.to_string())).map_err(|source| {
            Error::Tooling {
                detail: format!("cannot canonicalize Git repository {repository}: {source}"),
            }
        })?;
    let relative_path = canonical
        .strip_prefix(&repository_path)
        .map_err(|_source| Error::Tooling {
            detail: format!(
                "Cargo workspace {} lies outside repository {repository}",
                canonical.display()
            ),
        })?;
    let relative = cargo_workspace_subdirectory(relative_path)?;
    let absolute = cargo_workspace_absolute(&canonical)?;
    Ok(CargoWorkspace { absolute, relative })
}

/// Projects one canonical workspace path into absolute identity.
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "the boundary remains named so filesystem encodings and identity refusals can be exercised directly"
    )
)]
fn cargo_workspace_absolute(canonical: &Path) -> Result<AbsolutePath, Error> {
    let path = canonical.to_str().ok_or_else(|| Error::Tooling {
        detail: "Cargo workspace path is not UTF-8".to_owned(),
    })?;
    AbsolutePath::parse(path).map_err(|source| Error::Tooling {
        detail: format!("Cargo workspace path is unusable: {source}"),
    })
}

/// Projects one canonical workspace suffix into repository identity.
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "the boundary remains named so its otherwise unreachable parser refusal can be exercised directly"
    )
)]
fn cargo_workspace_subdirectory(relative: &Path) -> Result<Subdirectory, Error> {
    if relative.as_os_str().is_empty() {
        return Ok(Subdirectory::Root);
    }
    let mut segments = Vec::new();
    for component in relative.components() {
        segments.push(component.as_os_str().to_string_lossy().into_owned());
    }
    RepositoryPath::parse(&segments.join("/"))
        .map(Subdirectory::Under)
        .map_err(|source| Error::Tooling {
            detail: format!("Cargo workspace subdirectory is unusable: {source}"),
        })
}

/// Captures every Cargo configuration file visible to child invocations.
fn cargo_configuration_inputs(
    directory: &Path,
    workspace_root: &AbsolutePath,
    environment: configuration::InheritedEnvironment,
) -> Result<CapturedCargoInputs, snapshot::Error> {
    let cargo_home = environment
        .cargo_home(directory)
        .map_err(configuration_snapshot_error)?;
    let configuration = configuration::ConfigurationInputs::capture_for_workspace(
        directory,
        &cargo_home,
        Path::new(&workspace_root.to_string()),
    )
    .map_err(configuration_snapshot_error)?;
    captured_cargo_inputs(configuration, environment)
}

/// Joins captured filesystem and ambient Cargo inputs into one snapshot atom.
fn captured_cargo_inputs(
    configuration: configuration::ConfigurationInputs,
    environment: configuration::InheritedEnvironment,
) -> Result<CapturedCargoInputs, snapshot::Error> {
    let identity = configuration
        .execution_inputs(&environment)
        .map_err(configuration_snapshot_error)?;
    Ok(CapturedCargoInputs {
        configuration,
        environment,
        identity,
    })
}

/// Seeds or creates the one dependency resolution every Cargo child shares.
fn prepare_cargo_lockfile(
    executor: &dyn Executor,
    directory: &Path,
    owned: &AbsolutePath,
    inputs: &configuration::ConfigurationInputs,
    cancellation: &Cancellation,
) -> Result<(), Error> {
    let owned_path = PathBuf::from(owned.to_string());
    let lockfile = owned_path.join("Cargo.lock");
    let seeded = inputs
        .seed_lockfile(&lockfile)
        .map_err(|source| Error::Preflight {
            source: snapshot::Error::Configuration { source },
        })?;
    if seeded {
        return Ok(());
    }
    probe_with_capture_environment(
        executor,
        directory,
        "cargo",
        vec!["generate-lockfile".to_owned()],
        cargo_environment(&owned_path.join("lock-target"), &lockfile),
        StdoutCapture::Diagnostic,
        cancellation,
    )
    .map(|_stdout| ())
}

/// Verifies recorded inputs while preserving the exact postflight cause.
fn stability_for_run(
    git: &dyn Runner,
    inputs: RecordedInputs,
    configuration_inputs: &configuration::ConfigurationInputs,
    environment: &configuration::InheritedEnvironment,
) -> Result<InputStability, postflight::Error> {
    postflight::verify_with_cargo_inputs(git, inputs, configuration_inputs, environment)
}

/// Adapts one postflight input-stability refusal.
#[cfg(test)]
const fn postflight_error(source: postflight::Error) -> Error {
    Error::Postflight { source }
}

/// One rendered planned invocation with every non-cleanup failure sibling.
#[derive(Debug)]
struct RenderedRun {
    /// The complete terminal report.
    report: Report,
    /// An optional execution or report-collection refusal.
    execution: Option<PrimaryFailure>,
    /// An optional postflight stability refusal.
    postflight: Option<postflight::Error>,
}

/// Fails closed when the cancellation authority cannot prove a terminal cause.
const fn status_after_termination(status: ExitStatus, termination: RunTermination) -> ExitStatus {
    match termination {
        RunTermination::Completed | RunTermination::Interrupted => status,
        RunTermination::Indeterminate => ExitStatus::Failed(FailureClass::Internal),
    }
}

/// One mode's terminal evidence before stream-specific presentation.
struct ComposedPhase {
    /// The complete structured phase evidence.
    evidence: Run,
    /// Mode-specific actionable human evidence.
    human: String,
    /// The aggregate task verdict.
    verdict: task::AggregateVerdict,
    /// The number of planned tasks.
    count: usize,
    /// The phase's process-status contribution.
    status: ExitStatus,
    /// An optional execution or report-collection refusal.
    execution: Option<PrimaryFailure>,
    /// An optional input-stability refusal.
    postflight: Option<postflight::Error>,
}

/// Composes one existing verification mode under invocation-final evidence.
fn compose_phase(
    selection: &RunSelection,
    request: &Request,
    attempt: ModeAttempt,
    stability: Result<InputStability, postflight::Error>,
    cleanup: &CleanupEvidence,
    termination: RunTermination,
) -> ComposedPhase {
    let ModeAttempt {
        summary: mode_summary,
        failure: execution,
    } = attempt;
    let (summary, human) = mode_summary.into_render_parts();
    let (input_stability, postflight) = match stability {
        Ok(stable) => (stable, None),
        Err(source) => (InputStability::Drifted, Some(source)),
    };
    let verdict = summary.verdict();
    let count = summary.count();
    let base_status = postflight.as_ref().map_or_else(
        || {
            execution.as_ref().map_or_else(
                || ExitStatus::of_summary(&summary, input_stability),
                |primary| ExitStatus::Failed(primary.class()),
            )
        },
        |source| ExitStatus::Failed(source.class()),
    );
    let status = status_after_termination(base_status, termination);
    let mut evidence = Run::selected(
        selection.clone(),
        RunOptions {
            jobs: request.jobs,
            fail_fast: request.fail_fast,
        },
        summary,
    );
    if let Some(primary) = &execution {
        evidence = evidence.after_execution_refusal(primary.class(), &primary.to_string());
    }
    if let Some(source) = &postflight {
        evidence = evidence.after_postflight_refusal(source.class(), &source.to_string());
    }
    evidence = match cleanup {
        CleanupEvidence::Removed { .. } => evidence.after_cleanup(termination),
        CleanupEvidence::Retained(refusal) => {
            evidence.after_cleanup_refusal(termination, refusal.retained.clone())
        }
        CleanupEvidence::Unverified { refusal, reason } => {
            evidence.after_unverified_cleanup(termination, &format!("{refusal}, but {reason}"))
        }
    };
    ComposedPhase {
        evidence,
        human,
        verdict,
        count,
        status,
        execution,
        postflight,
    }
}

/// The rendered report of one planned invocation.
#[expect(
    clippy::expect_used,
    reason = "known evidence keys make JSON document composition infallible"
)]
fn render(
    selection: &RunSelection,
    request: &Request,
    discovery: &Discovery,
    attempt: ModeAttempt,
    stability: Result<InputStability, postflight::Error>,
    cleanup: &CleanupEvidence,
    termination: RunTermination,
) -> RenderedRun {
    let phase = compose_phase(selection, request, attempt, stability, cleanup, termination);
    let events = phase
        .evidence
        .render()
        .expect("known evidence keys compose an infallible JSON document");
    let mode_human = phase.human;
    let verdict = phase.verdict;
    let count = phase.count;
    let status = phase.status;
    let selection_human = if matches!(selection, RunSelection::AllFunctions { .. }) {
        "all current production functions".to_owned()
    } else {
        match selection.selector() {
            Some(selector) if selection.function_count() == 0 => {
                format!("selector {}", selector.original())
            }
            Some(selector) => format!(
                "selector {} intersected with {} function query(s)",
                selector.original(),
                selection.function_count()
            ),
            None => format!("{} function query(s)", selection.function_count()),
        }
    };
    let mut human = format!(
        "{mode_human}rust-test-isolator: {selection_human} resolved to {count} task(s); verdict {}\n",
        verdict.verdict_name(),
    );
    if let CleanupEvidence::Removed { path } = cleanup {
        human.push_str("rust-test-isolator: invocation-owned artifacts removed from ");
        human.push_str(&path.display().to_string());
        human.push('\n');
    }
    if request.verbose {
        append_skipped_diagnostics(&mut human, discovery);
    }
    RenderedRun {
        report: Report {
            events,
            summary: human,
            status,
        },
        execution: phase.execution,
        postflight: phase.postflight,
    }
}

/// Appends the existing deterministic skipped-construct diagnostics.
fn append_skipped_diagnostics(human: &mut String, discovery: &Discovery) {
    for construct in discovery.skipped() {
        human.push_str("rust-test-isolator: skipped ");
        human.push_str(construct.side.name());
        human.push(' ');
        human.push_str(&construct.path.to_string());
        human.push_str(" bytes ");
        human.push_str(&construct.span.start.to_string());
        human.push_str("..");
        human.push_str(&construct.span.end.to_string());
        human.push_str(": ");
        human.push_str(&construct.description);
        human.push('\n');
    }
}

/// Names the raw combined selection in its concise terminal summary.
fn combined_selection_label(request: &Request) -> String {
    request.selector.as_deref().map_or_else(
        || {
            if request.all_functions {
                "all current production functions".to_owned()
            } else {
                format!("{} function query(s)", request.functions.len())
            }
        },
        str::to_owned,
    )
}

/// Renders one Coverage then Mutation workflow with one terminal status.
#[expect(
    clippy::too_many_arguments,
    clippy::expect_used,
    clippy::needless_pass_by_value,
    clippy::too_many_lines,
    reason = "the combined renderer keeps the two ordered phase inputs and one invocation finalization explicit"
)]
fn render_combined(
    selection: &RunSelection,
    request: &Request,
    discovery: &Discovery,
    coverage: ModeAttempt,
    mutation: Option<Box<ModeAttempt>>,
    mutation_failure: Option<RunFailure>,
    skipped: Option<MutationSkip>,
    stability: Result<InputStability, postflight::Error>,
    cleanup: &CleanupEvidence,
    termination: RunTermination,
) -> RenderedRun {
    let refusal_detail = mutation_failure
        .as_ref()
        .map(|failure| failure.primary().to_string());
    let refusal_class = mutation_failure
        .as_ref()
        .map(|failure| failure.primary().class());
    let refusal_event = mutation_failure
        .as_ref()
        .and_then(RunFailure::source_evidence)
        .and_then(|source| before_report(request, source, Vec::new()).ok());
    let coverage_phase = compose_phase(
        selection,
        request,
        coverage,
        stability.clone(),
        cleanup,
        termination,
    );
    let mutation_phase = mutation.map(|attempt| {
        compose_phase(
            selection,
            request,
            *attempt,
            stability.clone(),
            cleanup,
            termination,
        )
    });
    let refusal = refusal_class
        .zip(refusal_detail.as_deref())
        .map(|(class, detail)| {
            evidence::CombinedMutationRefusal::new(
                refusal_event.as_ref().map(|report| report.events.as_str()),
                class,
                detail,
            )
        });
    let events = evidence::combined_document(
        &coverage_phase.evidence,
        mutation_phase.as_ref().map(|phase| &phase.evidence),
        skipped.map(MutationSkip::name),
        refusal.as_ref(),
    )
    .expect("known combined evidence keys compose an infallible JSON document");
    let status = if !matches!(cleanup, CleanupEvidence::Removed { .. }) {
        ExitStatus::Failed(FailureClass::Repository)
    } else if let Some(class) = refusal_class {
        ExitStatus::Failed(class)
    } else if coverage_phase.status == ExitStatus::Success {
        mutation_phase
            .as_ref()
            .map_or(coverage_phase.status, |phase| phase.status)
    } else {
        coverage_phase.status
    };
    let selected_functions = discovery.targets().targets().count();
    let coverage_tasks = coverage_phase.count;
    let mutation_tasks = mutation_phase.as_ref().map_or(0, |phase| phase.count);
    let selected = combined_selection_label(request);
    let mut human = if status == ExitStatus::Success {
        format!(
            "rust-test-isolator: {selected} passed coverage then mutation for \
             {selected_functions} function(s), {coverage_tasks} coverage task(s), and \
             {mutation_tasks} mutation task(s)\n"
        )
    } else {
        let mut detail = coverage_phase.human.clone();
        if let Some(phase) = &mutation_phase {
            detail.push_str(&phase.human);
        }
        if let Some(detail_text) = &refusal_detail {
            detail.push_str("rust-test-isolator: mutation setup refused: ");
            detail.push_str(detail_text);
            detail.push('\n');
        }
        if let Some(reason) = skipped {
            detail.push_str("rust-test-isolator: mutation not run because ");
            detail.push_str(reason.name());
            detail.push('\n');
        }
        writeln!(
            detail,
            "rust-test-isolator: combined workflow for {selected} failed after \
             {coverage_tasks} coverage task(s) and {mutation_tasks} mutation task(s)"
        )
        .expect("writing to a String cannot fail");
        detail
    };
    if status != ExitStatus::Success {
        if let CleanupEvidence::Removed { path } = cleanup {
            human.push_str("rust-test-isolator: invocation-owned artifacts removed from ");
            human.push_str(&path.display().to_string());
            human.push('\n');
        }
        if request.verbose {
            append_skipped_diagnostics(&mut human, discovery);
        }
    }
    RenderedRun {
        report: Report {
            events,
            summary: human,
            status,
        },
        execution: mutation_failure
            .map(|failure| {
                failure
                    .into_primary_failure()
                    .expect("a pre-plan Mutation refusal is a primary failure")
            })
            .or_else(|| {
                let phase = mutation_phase?;
                phase.execution
            })
            .or(coverage_phase.execution),
        postflight: coverage_phase.postflight,
    }
}

/// Projects one rendered report through its exact cleanup result.
fn finalize_terminal_report(
    cleanup: CleanupEvidence,
    rendered: RenderedRun,
) -> Result<Report, Error> {
    let RenderedRun {
        mut report,
        execution,
        postflight,
    } = rendered;
    match cleanup {
        CleanupEvidence::Removed { .. } => {
            if execution.is_none() && postflight.is_none() {
                Ok(report)
            } else {
                Err(Error::ReportedRunFailure {
                    failure: Box::new(ReportedRunFailure {
                        execution,
                        postflight,
                        report,
                    }),
                })
            }
        }
        CleanupEvidence::Retained(refusal) => {
            report.status = ExitStatus::Failed(FailureClass::Repository);
            Err(Error::Cleanup {
                path: refusal.path,
                detail: refusal.detail,
                report: Box::new(report),
            })
        }
        CleanupEvidence::Unverified { refusal, reason } => {
            report.status = ExitStatus::Failed(FailureClass::Repository);
            Err(Error::CleanupUnverifiedReported {
                refusal,
                reason,
                report: Box::new(report),
            })
        }
    }
}

/// One filesystem directory admitted into the absolute path model.
fn absolute_directory(directory: &Path) -> Result<AbsolutePath, Error> {
    let rendered = directory.to_string_lossy().into_owned();
    let path = AbsolutePath::parse(&rendered).map_err(|_error| Error::Directory {
        directory: rendered,
    })?;
    Ok(path)
}

/// The effective build configuration of ARCHITECTURE Section 7.2.
fn build_configuration(
    executor: &dyn Executor,
    directory: &Path,
    cancellation: &Cancellation,
) -> Result<BuildConfiguration, Error> {
    let output = completed_probe_with_capture_environment(
        executor,
        directory,
        "rustc",
        vec!["--print".to_owned(), "host-tuple".to_owned()],
        Vec::new(),
        StdoutCapture::Diagnostic,
        cancellation,
    )?;
    let triple = output.project(|stdout| {
        TargetTriple::parse(stdout.trim()).map_err(|source| Error::Tooling {
            detail: format!("rustc reported an unusable host triple: {source}"),
        })
    })?;
    Ok(BuildConfiguration {
        target: triple,
        profile: Profile::Test,
        features: FeatureSelection::Default,
    })
}

/// The fixed effective Cargo axes used by pipeline fixtures.
#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "the fixed test identity must fail loudly if its grammar changes"
)]
fn fixture_build_configuration() -> BuildConfiguration {
    BuildConfiguration {
        target: TargetTriple::parse("x86_64-unknown-linux-gnu").expect("the target must parse"),
        profile: Profile::Test,
        features: FeatureSelection::Default,
    }
}

/// The fixed production target used by pipeline fixtures.
#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "the fixed test identity must fail loudly if its grammar changes"
)]
fn fixture_source_target() -> SourceTarget {
    use crate::model::function::{CargoTarget, TargetName};

    SourceTarget {
        target: CargoTarget {
            package: PackageName::parse("alpha").expect("the package must parse"),
            name: TargetName::parse("alpha").expect("the target must parse"),
            kind: TargetKind::Library,
        },
        root: RepositoryPath::parse("src/lib.rs").expect("the source path must parse"),
    }
}

/// The compiler-visible evaluation set of every package under discovery.
///
/// Each production target is probed through Cargo with the invocation's
/// exact target, profile, and lock. This observes Cargo-resolved features,
/// profile settings, rustflags, and build-script cfgs rather than trying to
/// reconstruct them from metadata and a direct compiler query. The public
/// configuration carrier is package-scoped, so targets in one package must
/// agree exactly or discovery refuses.
fn configurations(
    executor: &dyn Executor,
    directory: &Path,
    owned: &AbsolutePath,
    build: &BuildConfiguration,
    targets: &[SourceTarget],
    cancellation: &Cancellation,
) -> Result<Configurations, Error> {
    let owned_path = PathBuf::from(owned.to_string());
    let environment = cargo_environment(
        &owned_path.join("configuration-target"),
        &owned_path.join("Cargo.lock"),
    );
    let mut packages: BTreeMap<PackageName, (Configuration, String, CompletedProbe)> =
        BTreeMap::new();
    for target in targets {
        let output = completed_probe_with_capture_environment(
            executor,
            directory,
            "cargo",
            configuration_arguments(target, build),
            environment.clone(),
            StdoutCapture::Diagnostic,
            cancellation,
        )?;
        let configured = configuration_from(output.stdout());
        let rendered = target.target.to_string();
        match packages.entry(target.target.package.clone()) {
            Entry::Vacant(package) => {
                package.insert((configured, rendered, output));
            }
            Entry::Occupied(package) => {
                if package.get().0 != configured {
                    let (_configuration, first, first_probe) = package.remove();
                    return Err(completed_probe_pair_refusal(
                        Error::Tooling {
                            detail: format!(
                                "Cargo targets {first} and {rendered} reported different effective configurations"
                            ),
                        },
                        first_probe,
                        output,
                    ));
                }
            }
        }
    }
    Ok(Configurations::new(
        packages
            .into_iter()
            .map(|(package, (configuration, _target, _probe))| (package, configuration))
            .collect(),
    ))
}

/// The exact Cargo request that prints one production target's cfg set.
fn configuration_arguments(target: &SourceTarget, build: &BuildConfiguration) -> Vec<String> {
    let mut arguments = vec![
        "rustc".to_owned(),
        "--locked".to_owned(),
        "--profile".to_owned(),
        build.profile.name().to_owned(),
        "--target".to_owned(),
        build.target.text().to_owned(),
        "--package".to_owned(),
        target.target.package.text().to_owned(),
    ];
    match target.target.kind {
        TargetKind::Library => arguments.push("--lib".to_owned()),
        TargetKind::Binary => {
            arguments.push("--bin".to_owned());
            arguments.push(target.target.name.text().to_owned());
        }
    }
    arguments.extend(["--".to_owned(), "--print".to_owned(), "cfg".to_owned()]);
    arguments
}

/// Filters one Cargo-driven compiler report into the decidable production
/// universe. The test profile may report `cfg(test)` for contract binaries,
/// but that atom must not turn test-only helpers into production targets.
#[expect(
    clippy::expect_used,
    reason = "only filtered built-in atoms enter the configuration constructor"
)]
fn configuration_from(output: &str) -> Configuration {
    let mut names: Vec<&str> = Vec::new();
    let mut pairs: Vec<(&str, &str)> = Vec::new();
    let mut features: Vec<&str> = Vec::new();
    for line in output.lines() {
        match line.split_once('=') {
            None => {
                if line != "test" && BUILTIN_NAMES.contains(&line) {
                    names.push(line);
                }
            }
            Some((key, quoted)) => {
                let value = quoted.trim_matches('"');
                match (BUILTIN_KEYS.contains(&key), key == FEATURE_KEY) {
                    (true, _) => pairs.push((key, value)),
                    (false, true) => features.push(value),
                    (false, false) => {}
                }
            }
        }
    }
    names.sort_unstable();
    names.dedup();
    pairs.sort_unstable();
    pairs.dedup();
    features.sort_unstable();
    features.dedup();
    Configuration::new(&names, &pairs, &features)
        .expect("only filtered built-in atoms enter an effective configuration")
}

/// The pinned external-tool versions of IDEA Section 7.
fn tool_versions(
    executor: &dyn Executor,
    directory: &Path,
    cargo_environment: &[(String, String)],
    cancellation: &Cancellation,
) -> Result<ToolVersions, Error> {
    exact_tool_versions(
        vec![
            exact_tool_probe(
                executor,
                directory,
                "cargo",
                vec!["--version".to_owned()],
                ToolName::Cargo,
                plan::SUPPORTED_CARGO,
                cargo_environment,
                cancellation,
            )?,
            exact_tool_probe(
                executor,
                directory,
                "rustc",
                vec!["--version".to_owned()],
                ToolName::Rustc,
                plan::SUPPORTED_COMPILER,
                &[],
                cancellation,
            )?,
            exact_tool_probe(
                executor,
                directory,
                "cargo",
                vec!["nextest".to_owned(), "--version".to_owned()],
                ToolName::CargoNextest,
                plan::SUPPORTED_RUNNER_PROBE,
                cargo_environment,
                cancellation,
            )?,
        ],
        "test",
    )
}

/// The exact raw tool evidence coverage planning requires.
fn coverage_tool_versions(
    executor: &dyn Executor,
    directory: &Path,
    cargo_environment: &[(String, String)],
    cancellation: &Cancellation,
) -> Result<ToolVersions, Error> {
    let probes = coverage_tool_probes(executor, directory, cargo_environment, cancellation)?;
    exact_tool_versions(probes, "coverage")
}

/// The shared exact probes required by Coverage alone or before Mutation.
fn coverage_tool_probes(
    executor: &dyn Executor,
    directory: &Path,
    cargo_environment: &[(String, String)],
    cancellation: &Cancellation,
) -> Result<Vec<ToolProbe>, Error> {
    let mut coverage_environment = cargo_environment.to_vec();
    coverage_environment.push((
        coverage_adapter::TOOLCHAIN_VARIABLE.to_owned(),
        coverage_adapter::BRANCH_TOOLCHAIN.to_owned(),
    ));
    let probes = vec![
        exact_tool_probe(
            executor,
            directory,
            "cargo",
            vec!["--version".to_owned()],
            ToolName::Cargo,
            plan::SUPPORTED_CARGO,
            cargo_environment,
            cancellation,
        )?,
        exact_tool_probe(
            executor,
            directory,
            "rustc",
            vec!["--version".to_owned()],
            ToolName::Rustc,
            plan::SUPPORTED_COMPILER,
            &[],
            cancellation,
        )?,
        exact_tool_probe(
            executor,
            directory,
            "cargo",
            vec!["nextest".to_owned(), "--version".to_owned()],
            ToolName::CargoNextest,
            plan::SUPPORTED_RUNNER_PROBE,
            cargo_environment,
            cancellation,
        )?,
        exact_tool_probe(
            executor,
            directory,
            "cargo",
            vec!["llvm-cov".to_owned(), "--version".to_owned()],
            ToolName::CargoLlvmCov,
            plan::SUPPORTED_COVERAGE_DRIVER,
            &coverage_environment,
            cancellation,
        )?,
        exact_tool_probe(
            executor,
            directory,
            "cargo",
            vec!["--version".to_owned()],
            ToolName::CargoBranchCoverage,
            plan::SUPPORTED_BRANCH_CARGO,
            &coverage_environment,
            cancellation,
        )?,
        exact_tool_probe(
            executor,
            directory,
            "rustup",
            vec![
                "run".to_owned(),
                coverage_adapter::BRANCH_TOOLCHAIN.to_owned(),
                "rustc".to_owned(),
                "--version".to_owned(),
            ],
            ToolName::RustcBranchCoverage,
            plan::SUPPORTED_BRANCH_COMPILER,
            &[],
            cancellation,
        )?,
    ];
    Ok(probes)
}

/// Builds one exact tool table while retaining its verification mode.
fn exact_tool_versions(probes: Vec<ToolProbe>, mode: &str) -> Result<ToolVersions, Error> {
    ToolVersions::from_probes(probes).map_err(|source| Error::Tooling {
        detail: format!("the exact {mode} tool table is unusable: {source}"),
    })
}

/// Proves Cargo before trusting its external lockfile interface.
fn exact_cargo_version(
    executor: &dyn Executor,
    directory: &Path,
    cancellation: &Cancellation,
) -> Result<(), Error> {
    let found = completed_probe_with_capture_environment(
        executor,
        directory,
        "cargo",
        vec!["--version".to_owned()],
        Vec::new(),
        StdoutCapture::Diagnostic,
        cancellation,
    )?;
    found.project(|stdout| {
        if stdout.lines().next() == Some(plan::SUPPORTED_CARGO) {
            Ok(())
        } else {
            Err(Error::Tooling {
                detail: format!(
                    "Cargo has an unsupported exact identity; expected {}",
                    plan::SUPPORTED_CARGO
                ),
            })
        }
    })
}

/// The exact raw tool evidence mutation planning will require.
fn mutation_tool_versions(
    executor: &dyn Executor,
    directory: &Path,
    cargo_environment: &[(String, String)],
    cancellation: &Cancellation,
) -> Result<ToolVersions, Error> {
    let probes = vec![
        exact_tool_probe(
            executor,
            directory,
            "cargo",
            vec!["--version".to_owned()],
            ToolName::Cargo,
            plan::SUPPORTED_CARGO,
            cargo_environment,
            cancellation,
        )?,
        exact_tool_probe(
            executor,
            directory,
            "rustc",
            vec!["--version".to_owned()],
            ToolName::Rustc,
            plan::SUPPORTED_COMPILER,
            &[],
            cancellation,
        )?,
        exact_tool_probe(
            executor,
            directory,
            "cargo",
            vec!["nextest".to_owned(), "--version".to_owned()],
            ToolName::CargoNextest,
            plan::SUPPORTED_RUNNER_PROBE,
            cargo_environment,
            cancellation,
        )?,
        exact_tool_probe(
            executor,
            directory,
            "cargo",
            vec!["mutants".to_owned(), "--version".to_owned()],
            ToolName::CargoMutants,
            plan::SUPPORTED_MUTATION_DRIVER,
            cargo_environment,
            cancellation,
        )?,
    ];
    exact_tool_versions(probes, "mutation")
}

/// The exact raw tool evidence a combined coverage-mutation workflow requires.
fn combined_tool_versions(
    executor: &dyn Executor,
    directory: &Path,
    cargo_environment: &[(String, String)],
    cancellation: &Cancellation,
) -> Result<ToolVersions, Error> {
    let mut probes = coverage_tool_probes(executor, directory, cargo_environment, cancellation)?;
    probes.push(exact_tool_probe(
        executor,
        directory,
        "cargo",
        vec!["mutants".to_owned(), "--version".to_owned()],
        ToolName::CargoMutants,
        plan::SUPPORTED_MUTATION_DRIVER,
        cargo_environment,
        cancellation,
    )?);
    exact_tool_versions(probes, "coverage-mutation")
}

/// Selects the complete tool preflight for one verification mode.
fn preflight_tool_versions(
    workflow: Workflow,
    executor: &dyn Executor,
    directory: &Path,
    cargo_environment: &[(String, String)],
    cancellation: &Cancellation,
) -> Result<ToolVersions, Error> {
    match workflow {
        Workflow::Test => tool_versions(executor, directory, cargo_environment, cancellation),
        Workflow::Coverage => {
            coverage_tool_versions(executor, directory, cargo_environment, cancellation)
        }
        Workflow::Mutation => {
            mutation_tool_versions(executor, directory, cargo_environment, cancellation)
        }
        Workflow::CoverageMutation => {
            combined_tool_versions(executor, directory, cargo_environment, cancellation)
        }
    }
}

/// Parses and accepts one mode-supported exact first-line tool identity before
/// releasing its completed child evidence.
#[expect(
    clippy::too_many_arguments,
    reason = "an exact tool probe binds one command, identity, environment, and cancellation boundary"
)]
fn exact_tool_probe(
    executor: &dyn Executor,
    directory: &Path,
    program: &str,
    arguments: Vec<String>,
    tool: ToolName,
    supported: &'static str,
    environment: &[(String, String)],
    cancellation: &Cancellation,
) -> Result<ToolProbe, Error> {
    let output = completed_probe_with_capture_environment(
        executor,
        directory,
        program,
        arguments,
        environment.to_vec(),
        StdoutCapture::Diagnostic,
        cancellation,
    )?;
    output.project(|stdout| {
        let found = ToolProbe::parse(tool, stdout).map_err(|source| Error::Tooling {
            detail: format!("{tool} reported an unusable exact identity: {source}"),
        })?;
        let expected = ToolProbe::parse(tool, supported).map_err(|source| Error::Tooling {
            detail: format!("the supported {tool} probe is unusable: {source}"),
        })?;
        if found == expected {
            return Ok(found);
        }
        Err(Error::Tooling {
            detail: format!(
                "{tool} reported version {} with build {}; expected {supported:?}",
                found.version(),
                found.build().unwrap_or("(no build metadata)")
            ),
        })
    })
}

/// The complete standard output of one child under an explicit
/// bounded retention policy.
#[cfg(test)]
fn probe_with_capture(
    executor: &dyn Executor,
    directory: &Path,
    program: &str,
    arguments: Vec<String>,
    stdout_capture: StdoutCapture,
    cancellation: &Cancellation,
) -> Result<String, Error> {
    probe_with_capture_environment(
        executor,
        directory,
        program,
        arguments,
        Vec::new(),
        stdout_capture,
        cancellation,
    )
}

/// The complete standard output of one child with an explicit environment
/// and bounded retention policy.
fn probe_with_capture_environment(
    executor: &dyn Executor,
    directory: &Path,
    program: &str,
    arguments: Vec<String>,
    environment: Vec<(String, String)>,
    stdout_capture: StdoutCapture,
    cancellation: &Cancellation,
) -> Result<String, Error> {
    completed_probe_with_capture_environment(
        executor,
        directory,
        program,
        arguments,
        environment,
        stdout_capture,
        cancellation,
    )
    .map(CompletedProbe::into_stdout)
}

/// One completed successful probe whose exact lifecycle remains available to
/// every later projection boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CompletedProbe {
    /// The exact admitted request.
    request: ChildRequest,
    /// The bounded successful child result.
    child: ChildResult,
}

impl CompletedProbe {
    /// Borrows the complete retained stdout after exit and truncation checks.
    fn stdout(&self) -> &str {
        self.child.observation.stdout().retained()
    }

    /// Releases accepted output only when no later projection can refuse.
    fn into_stdout(self) -> String {
        self.child.observation.stdout().retained().to_owned()
    }

    /// Converts the accepted successful probe into completed-child evidence.
    #[inline]
    #[must_use]
    fn into_completed(self) -> CompletedChild {
        CompletedChild::new(self.request, self.child)
    }

    /// Projects one completed child without losing its evidence on refusal.
    fn project<T>(self, project: impl FnOnce(&str) -> Result<T, Error>) -> Result<T, Error> {
        let projected = project(self.stdout());
        projected.map_err(|primary| completed_child_refusal(primary, self.request, self.child))
    }
}

/// Runs one probe and retains its exact completed request/result through every
/// later parse or identity projection.
fn completed_probe_with_capture_environment(
    executor: &dyn Executor,
    directory: &Path,
    program: &str,
    arguments: Vec<String>,
    environment: Vec<(String, String)>,
    stdout_capture: StdoutCapture,
    cancellation: &Cancellation,
) -> Result<CompletedProbe, Error> {
    let request = ChildRequest {
        program: program.to_owned(),
        arguments,
        directory: directory.to_path_buf(),
        environment,
        stdout_capture,
    };
    let execution =
        execute_cancellable(executor, &request, cancellation).map_err(|source| Error::Tooling {
            detail: source.to_string(),
        })?;
    let result = match execution {
        ChildExecution::Completed(result) => result,
        ChildExecution::Cancelled(cancelled) => {
            return Err(Error::PrePlanCancelled {
                failure: PrePlanCancellation::new(cancelled, cancellation.snapshot()),
            });
        }
    };
    match result.completion {
        Completion::Succeeded => {
            let stdout = result.observation.stdout();
            if stdout.is_truncated() {
                let primary = Error::Tooling {
                    detail: format!(
                        "{} stdout exceeded its capture bound of {} bytes: produced {} bytes",
                        request.rendered(),
                        stdout_capture.limit(),
                        stdout.total_bytes()
                    ),
                };
                return Err(completed_child_refusal(primary, request, result));
            }
            Ok(CompletedProbe {
                request,
                child: result,
            })
        }
        Completion::Failed { exit } => {
            let primary = Error::Tooling {
                detail: format!(
                    "{} exited with {exit}: {}",
                    request.rendered(),
                    result.observation.stderr().retained()
                ),
            };
            Err(completed_child_refusal(primary, request, result))
        }
    }
}

/// Pairs one post-completion refusal with the exact request and child result.
fn completed_child_refusal(primary: Error, request: ChildRequest, child: ChildResult) -> Error {
    completed_children_refusal(
        primary,
        CompletedChildren::one(CompletedChild::new(request, child)),
    )
}

/// Pairs one joint refusal with two successful probes in exact issue order.
fn completed_probe_pair_refusal(
    primary: Error,
    first: CompletedProbe,
    second: CompletedProbe,
) -> Error {
    completed_children_refusal(
        primary,
        CompletedChildren::pair(first.into_completed(), second.into_completed()),
    )
}

/// Closes one refusal around its exact non-empty completed-child sequence.
fn completed_children_refusal(primary: Error, children: CompletedChildren) -> Error {
    Error::CompletedChild {
        failure: Box::new(CompletedChildRefusal { primary, children }),
    }
}

#[cfg(test)]
/// Pipeline tests: the end-to-end witness of PLAN Stage 5 against a
/// real scratch Git repository and Cargo package, grouped by contract
/// function. The witness runs the real runner, so it proves the whole
/// chain — resolve, discover, map, plan, execute, judge, render,
/// postflight — rather than any one stage in isolation.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::inline_modules,
    reason = "unit tests live inline with the code under test"
)]
mod tests {

    pub(in crate::pipeline) mod nextest_runner {
        pub(in crate::pipeline) mod task_runner {
            pub(in crate::pipeline) mod run {
                use self::freshness_fixture::{RUN, TargetState, file_parent_fixture, fixture};
                use self::scoped_fixture::ScopedCase;
                use crate::failure::FailureClass;
                use crate::model::task::{
                    Capture, ExternalCommand, Observation, TaskFailure, TerminalState, Withheld,
                };
                use crate::scheduler::TaskRunner;
                use std::fs;
                use std::io;
                use std::io::ErrorKind;
                #[cfg(unix)]
                use std::os::unix::fs::symlink;

                #[test]
                #[expect(
                    clippy::panic_in_result_fn,
                    clippy::unwrap_in_result,
                    reason = "the task verdict and child count assertions follow fallible arrangement"
                )]
                fn runs_a_fresh_task_target() -> io::Result<()> {
                    let fixture = fixture(TargetState::Fresh, b"")?;
                    let arguments = vec![
                        "nextest".to_owned(),
                        "run".to_owned(),
                        "--message-format".to_owned(),
                        "libtest-json-plus".to_owned(),
                        "--message-format-version".to_owned(),
                        "0.1".to_owned(),
                        "--ignore-default-filter".to_owned(),
                        "--no-fail-fast".to_owned(),
                        "-E".to_owned(),
                        "package(=alpha) & ((binary_id(=alpha) & test(=tests::double::doubles_two)))".to_owned(),
                        "--package".to_owned(),
                        "alpha".to_owned(),
                        "--config-file".to_owned(),
                        fixture.owned.join("rust-test-isolator-nextest.toml").to_string_lossy().into_owned(),
                        "--target-dir".to_owned(),
                        fixture.target.to_string_lossy().into_owned(),
                        "--target".to_owned(),
                        "x86_64-unknown-linux-gnu".to_owned(),
                        "--cargo-profile".to_owned(),
                        "test".to_owned(),
                        "--locked".to_owned(),
                    ];
                    let expected = TerminalState::Passed {
                        observation: Observation::captured(
                            Capture::new(RUN, 464).expect("fixed run capture"),
                            Capture::empty(),
                        )
                        .with_command(ExternalCommand::new("cargo".to_owned(), arguments)),
                    };
                    assert!(!fixture.target.exists());

                    let result =
                        TaskRunner::run(&fixture.runner, &fixture.selected, &fixture.cancellation);

                    assert_eq!(result.expect("completed task"), expected);
                    assert_eq!(*fixture.runner.executor.calls.lock().expect("calls"), 2);
                    assert!(!fixture.target.exists());
                    Ok(())
                }

                #[test]
                #[expect(
                    clippy::panic_in_result_fn,
                    clippy::unwrap_in_result,
                    reason = "the task result and preservation assertions follow fallible arrangement"
                )]
                fn preserves_existing_directory_without_a_child() -> io::Result<()> {
                    let bytes = b"preserved";
                    let fixture = fixture(TargetState::ExistingDirectory, bytes)?;

                    let result =
                        TaskRunner::run(&fixture.runner, &fixture.selected, &fixture.cancellation);

                    let failure = result.expect_err("existing target refused");
                    assert_eq!(failure.class, FailureClass::Tooling);
                    assert_eq!(failure.detail.to_string(), "task target already exists");
                    assert_eq!(*fixture.runner.executor.calls.lock().expect("calls"), 0);
                    assert_eq!(fs::read(fixture.target.join("unrelated"))?, bytes);
                    Ok(())
                }

                #[test]
                #[expect(
                    clippy::panic_in_result_fn,
                    clippy::unwrap_in_result,
                    reason = "the task result and preservation assertions follow fallible arrangement"
                )]
                fn preserves_empty_existing_directory_payload_without_a_child() -> io::Result<()> {
                    let bytes = b"";
                    let fixture = fixture(TargetState::ExistingDirectory, bytes)?;

                    let result =
                        TaskRunner::run(&fixture.runner, &fixture.selected, &fixture.cancellation);

                    let failure = result.expect_err("existing target refused");
                    assert_eq!(failure.class, FailureClass::Tooling);
                    assert_eq!(failure.detail.to_string(), "task target already exists");
                    assert_eq!(*fixture.runner.executor.calls.lock().expect("calls"), 0);
                    assert_eq!(fs::read(fixture.target.join("unrelated"))?, bytes);
                    Ok(())
                }

                #[test]
                #[expect(
                    clippy::panic_in_result_fn,
                    clippy::unwrap_in_result,
                    reason = "the task result and preservation assertions follow fallible arrangement"
                )]
                fn preserves_an_existing_file_without_a_child() -> io::Result<()> {
                    let bytes = b"foreign file";
                    let fixture = fixture(TargetState::ExistingFile, bytes)?;

                    let result =
                        TaskRunner::run(&fixture.runner, &fixture.selected, &fixture.cancellation);

                    let failure = result.expect_err("existing target refused");
                    assert_eq!(failure.class, FailureClass::Tooling);
                    assert_eq!(failure.detail.to_string(), "task target already exists");
                    assert_eq!(*fixture.runner.executor.calls.lock().expect("calls"), 0);
                    assert_eq!(fs::read(&fixture.target)?, bytes);
                    Ok(())
                }

                #[test]
                #[expect(
                    clippy::panic_in_result_fn,
                    clippy::unwrap_in_result,
                    reason = "the task result and preservation assertions follow fallible arrangement"
                )]
                fn preserves_an_empty_existing_file_without_a_child() -> io::Result<()> {
                    let bytes = b"";
                    let fixture = fixture(TargetState::ExistingFile, bytes)?;

                    let result =
                        TaskRunner::run(&fixture.runner, &fixture.selected, &fixture.cancellation);

                    let failure = result.expect_err("existing target refused");
                    assert_eq!(failure.class, FailureClass::Tooling);
                    assert_eq!(failure.detail.to_string(), "task target already exists");
                    assert_eq!(*fixture.runner.executor.calls.lock().expect("calls"), 0);
                    assert_eq!(fs::read(&fixture.target)?, bytes);
                    Ok(())
                }

                #[test]
                #[expect(
                    clippy::panic_in_result_fn,
                    clippy::unwrap_in_result,
                    reason = "the task refusal and preservation assertions follow fallible arrangement"
                )]
                fn preserves_a_file_parent_without_a_child() -> io::Result<()> {
                    let bytes = b"preserved";
                    let fixture = file_parent_fixture(bytes)?;
                    let source = fs::symlink_metadata(&fixture.target).expect_err("file parent");

                    let failure =
                        TaskRunner::run(&fixture.runner, &fixture.selected, &fixture.cancellation)
                            .expect_err("target lookup refused");

                    assert_eq!(source.kind(), ErrorKind::NotADirectory);
                    assert_eq!(failure.class, FailureClass::Tooling);
                    assert_eq!(failure.detail.to_string(), source.to_string());
                    assert_eq!(*fixture.runner.executor.calls.lock().expect("calls"), 0);
                    assert_eq!(fs::read(fixture.owned)?, bytes);
                    Ok(())
                }

                #[test]
                #[expect(
                    clippy::panic_in_result_fn,
                    clippy::unwrap_in_result,
                    reason = "the task refusal and preservation assertions follow fallible arrangement"
                )]
                fn preserves_an_empty_file_parent_without_a_child() -> io::Result<()> {
                    let bytes = b"";
                    let fixture = file_parent_fixture(bytes)?;
                    let source = fs::symlink_metadata(&fixture.target).expect_err("file parent");

                    let failure =
                        TaskRunner::run(&fixture.runner, &fixture.selected, &fixture.cancellation)
                            .expect_err("target lookup refused");

                    assert_eq!(source.kind(), ErrorKind::NotADirectory);
                    assert_eq!(failure.class, FailureClass::Tooling);
                    assert_eq!(failure.detail.to_string(), source.to_string());
                    assert_eq!(*fixture.runner.executor.calls.lock().expect("calls"), 0);
                    assert_eq!(fs::read(fixture.owned)?, bytes);
                    Ok(())
                }

                #[test]
                #[expect(
                    clippy::panic_in_result_fn,
                    clippy::unwrap_in_result,
                    reason = "the task refusal and preservation assertions follow fallible arrangement"
                )]
                fn refuses_an_occupied_target_before_requested_cancellation() -> io::Result<()> {
                    let bytes = b"preserved";
                    let fixture = fixture(TargetState::ExistingFile, bytes)?;
                    fixture.cancellation.request();

                    let result =
                        TaskRunner::run(&fixture.runner, &fixture.selected, &fixture.cancellation);

                    let failure = result.expect_err("existing target refused");
                    assert_eq!(failure.class, FailureClass::Tooling);
                    assert_eq!(failure.detail.to_string(), "task target already exists");
                    assert_eq!(*fixture.runner.executor.calls.lock().expect("calls"), 0);
                    assert_eq!(fs::read(&fixture.target)?, bytes);
                    Ok(())
                }

                #[cfg(unix)]
                #[test]
                #[expect(
                    clippy::panic_in_result_fn,
                    clippy::unwrap_in_result,
                    reason = "the task refusal and link preservation assertions follow fallible arrangement"
                )]
                fn preserves_a_dangling_symlink_without_a_child() -> io::Result<()> {
                    let fixture = fixture(TargetState::Fresh, b"")?;
                    let target = &fixture.target;
                    let missing = fixture.owned.join("missing");
                    symlink(&missing, target)?;
                    assert!(!missing.exists());
                    assert_eq!(fs::read_link(target)?, missing);

                    let result =
                        TaskRunner::run(&fixture.runner, &fixture.selected, &fixture.cancellation);

                    let failure = result.expect_err("existing target refused");
                    assert_eq!(failure.class, FailureClass::Tooling);
                    assert_eq!(failure.detail.to_string(), "task target already exists");
                    assert_eq!(*fixture.runner.executor.calls.lock().expect("calls"), 0);
                    assert_eq!(fs::read_link(target)?, missing);
                    assert!(!missing.exists());
                    Ok(())
                }

                #[expect(
                    clippy::expect_used,
                    reason = "the fixture's public smart constructors receive fixed valid values"
                )]
                #[expect(
                    clippy::inline_modules,
                    reason = "arrangement-only helpers are shared by inline unit and property contracts"
                )]
                pub(in crate::pipeline) mod freshness_fixture {
                    use crate::contracts::inventory::SUPPORTED_RUNNER;
                    use crate::model::contract::{
                        BinaryKind, ContractPrefix, ContractSet, RunnerBinaryId, TestBinaryId,
                        TestId, TestName, Unit,
                    };
                    use crate::model::function::{
                        CfgActivity, ExplicitInputs, FunctionId, FunctionKey, Identifier,
                        ModulePath, Owner, SourceRange, TargetFunction, Visibility,
                    };
                    use crate::model::repository::{RepositoryPath, Version};
                    use crate::model::task::{Capture, Observation, Task, TaskScope};
                    use crate::pipeline::{
                        NextestRunner, fixture_build_configuration, fixture_source_target,
                    };
                    use crate::plan::task_root_name;
                    use crate::process::{
                        Cancellation, ChildRequest, ChildResult, Completion, Error as ProcessError,
                        Executor,
                    };
                    use std::fs;
                    use std::io;
                    use std::path::PathBuf;
                    use std::sync::Mutex;
                    use tempfile::{TempDir, tempdir};

                    const LIST: &str = r#"{"test-count":1,"rust-suites":{"alpha":{"package-name":"alpha","binary-id":"alpha","binary-name":"alpha","kind":"lib","status":"listed","testcases":{"tests::double::doubles_two":{"ignored":false,"filter-match":{"status":"matches"}}}}}}"#;

                    /// The complete result stream for the selected unit test.
                    pub(in crate::pipeline) const RUN: &str = concat!(
                        r#"{"type":"suite","event":"started","test_count":1,"nextest":{"crate":"alpha","test_binary":"alpha","kind":"lib"}}"#,
                        "\n",
                        r#"{"type":"test","event":"started","name":"alpha::alpha$tests::double::doubles_two"}"#,
                        "\n",
                        r#"{"type":"test","event":"ok","name":"alpha::alpha$tests::double::doubles_two","exec_time":0.01}"#,
                        "\n",
                        r#"{"type":"suite","event":"ok","passed":1,"failed":0,"ignored":0,"measured":0,"filtered_out":0,"exec_time":0.01,"nextest":{"crate":"alpha","test_binary":"alpha","kind":"lib"}}"#,
                    );

                    /// Counts actual child requests and supplies valid cold responses.
                    #[derive(Debug)]
                    #[expect(
                        clippy::field_scoped_visibility_modifiers,
                        reason = "unit and property contracts inspect the arranged child count directly"
                    )]
                    pub(in crate::pipeline) struct ArtifactExecutor {
                        pub(in crate::pipeline) calls: Mutex<usize>,
                    }

                    #[expect(
                        clippy::missing_trait_methods,
                        reason = "the fake inherits the cancellation admission boundary"
                    )]
                    impl Executor for ArtifactExecutor {
                        #[expect(
                            clippy::unwrap_in_result,
                            reason = "the fixture lock, small child count and bounded response cannot overflow"
                        )]
                        fn execute(
                            &self,
                            request: &ChildRequest,
                        ) -> Result<ChildResult, ProcessError> {
                            let mut calls = self.calls.lock().expect("calls");
                            *calls = calls.checked_add(1).expect("small child count");
                            drop(calls);
                            let stdout =
                                if request.arguments.iter().any(|argument| argument == "list") {
                                    LIST
                                } else {
                                    RUN
                                };
                            let count = u64::try_from(stdout.len()).expect("length");
                            Ok(ChildResult {
                                completion: Completion::Succeeded,
                                observation: Observation::captured(
                                    Capture::new(stdout, count).expect("capture"),
                                    Capture::empty(),
                                ),
                            })
                        }
                    }

                    /// The target states arranged by the shared freshness fixture.
                    #[derive(Clone, Copy, Debug)]
                    pub(in crate::pipeline) enum TargetState {
                        Fresh,
                        ExistingFile,
                        ExistingDirectory,
                    }

                    /// Retains the arranged filesystem and public task subject.
                    #[derive(Debug)]
                    #[expect(
                        clippy::field_scoped_visibility_modifiers,
                        reason = "sibling contracts share arrangement and inspect their actual results locally"
                    )]
                    pub(in crate::pipeline) struct RunnerFixture {
                        _root: TempDir,
                        pub(in crate::pipeline) owned: PathBuf,
                        pub(in crate::pipeline) target: PathBuf,
                        pub(in crate::pipeline) runner: NextestRunner<ArtifactExecutor>,
                        pub(in crate::pipeline) selected: Task,
                        pub(in crate::pipeline) cancellation: Cancellation,
                    }

                    /// Arranges one target state without executing or asserting the task.
                    pub(in crate::pipeline) fn fixture(
                        state: TargetState,
                        bytes: &[u8],
                    ) -> io::Result<RunnerFixture> {
                        fixture_in(tempdir()?, state, bytes)
                    }

                    /// Arranges the planned target shape below a caller-owned temporary root.
                    #[expect(
                        clippy::unwrap_in_result,
                        reason = "the pinned runner version is a required fixture value"
                    )]
                    pub(in crate::pipeline) fn fixture_in(
                        root: TempDir,
                        state: TargetState,
                        bytes: &[u8],
                    ) -> io::Result<RunnerFixture> {
                        let owned = root.path().join("owned");
                        let workspace = root.path().join("workspace");
                        fs::create_dir_all(&owned)?;
                        fs::create_dir_all(&workspace)?;
                        let selected = task();
                        let target_directory = owned.join(task_root_name(selected.id()));
                        match state {
                            TargetState::Fresh => (),
                            TargetState::ExistingFile => fs::write(&target_directory, bytes)?,
                            TargetState::ExistingDirectory => {
                                fs::create_dir_all(&target_directory)?;
                                fs::write(target_directory.join("unrelated"), bytes)?;
                            }
                        }
                        let runner = NextestRunner {
                            executor: ArtifactExecutor {
                                calls: Mutex::new(0),
                            },
                            workspace,
                            owned: owned.clone(),
                            runner: Version::parse(SUPPORTED_RUNNER).expect("version"),
                            lockfile: owned.join("Cargo.lock"),
                            configuration: fixture_build_configuration(),
                            roots: vec![(task_root_name(selected.id()), target_directory.clone())],
                        };
                        Ok(RunnerFixture {
                            _root: root,
                            owned,
                            target: target_directory,
                            runner,
                            selected,
                            cancellation: Cancellation::new(),
                        })
                    }

                    /// Arranges a real file parent without executing or asserting the task.
                    #[expect(
                        clippy::unwrap_in_result,
                        reason = "the pinned runner version is a required fixture value"
                    )]
                    pub(in crate::pipeline) fn file_parent_fixture(
                        bytes: &[u8],
                    ) -> io::Result<RunnerFixture> {
                        let root = tempdir()?;
                        let parent = root.path().join("file");
                        fs::write(&parent, bytes)?;
                        let selected = task();
                        let directory = parent.join(task_root_name(selected.id()));
                        let runner = NextestRunner {
                            executor: ArtifactExecutor {
                                calls: Mutex::new(0),
                            },
                            workspace: root.path().to_path_buf(),
                            owned: parent.clone(),
                            runner: Version::parse(SUPPORTED_RUNNER).expect("version"),
                            lockfile: parent.join("Cargo.lock"),
                            configuration: fixture_build_configuration(),
                            roots: vec![(task_root_name(selected.id()), directory.clone())],
                        };
                        Ok(RunnerFixture {
                            _root: root,
                            owned: parent,
                            target: directory,
                            runner,
                            selected,
                            cancellation: Cancellation::new(),
                        })
                    }

                    /// Builds one ordinary unit task through the public contract carriers.
                    fn task() -> Task {
                        let cargo_target = fixture_source_target().target;
                        let key = FunctionKey {
                            target: cargo_target.clone(),
                            module_path: ModulePath::default(),
                            owner: Owner::Free,
                            name: Identifier::parse("double").expect("name"),
                        };
                        let target = TargetFunction::new(
                            FunctionId {
                                key: key.clone(),
                                file: RepositoryPath::parse("src/lib.rs").expect("path"),
                                span: SourceRange::new(0, 32).expect("span"),
                            },
                            Visibility::PublicContract,
                            ExplicitInputs::Present,
                            &CfgActivity::Active,
                        )
                        .expect("target");
                        let test = TestId {
                            binary: TestBinaryId {
                                package: cargo_target.package,
                                target: cargo_target.name,
                                kind: BinaryKind::Library,
                                runner_id: RunnerBinaryId::parse("alpha").expect("runner id"),
                            },
                            name: TestName::parse("tests::double::doubles_two").expect("test"),
                        };
                        let unit = ContractSet::<Unit>::new(
                            key.clone(),
                            ContractPrefix::new(ModulePath::default(), key.name),
                            vec![test],
                        )
                        .expect("contract");
                        Task::new(target, TaskScope::TestUnit { unit }).expect("task")
                    }
                }

                pub(in crate::pipeline) mod scoped_fixture {
                    use crate::contracts::inventory::SUPPORTED_RUNNER;
                    use crate::model::contract::{
                        BinaryKind, ContractPrefix, ContractSet, RunnerBinaryId, TestBinaryId,
                        TestId, TestName, Unit,
                    };
                    use crate::model::function::{
                        CfgActivity, ExplicitInputs, FunctionId, FunctionKey, Identifier,
                        ModulePath, Owner, PackageName, SourceRange, TargetFunction, Visibility,
                    };
                    use crate::model::repository::{RepositoryPath, Version};
                    use crate::model::task::{Capture, FailedExit, Observation, Task, TaskScope};
                    use crate::pipeline::{
                        NextestRunner, fixture_build_configuration, fixture_source_target,
                    };
                    use crate::plan::task_root_name;
                    use crate::process::{
                        Cancellation, ChildRequest, ChildResult, Completion, Error as ProcessError,
                        Executor,
                    };
                    use core::num::NonZeroU8;
                    use std::fs;
                    use std::io;
                    use std::path::PathBuf;
                    use std::sync::Mutex;
                    use tempfile::{TempDir, tempdir};
                    const LIST: &str = r#"{"test-count":1,"rust-suites":{"alpha":{"package-name":"alpha","binary-id":"alpha","binary-name":"alpha","kind":"lib","status":"listed","testcases":{"tests::double::doubles_two":{"ignored":false,"filter-match":{"status":"matches"}}}}}}"#;

                    /// The complete nextest result stream for the exact selected unit test.
                    const RUN: &str = concat!(
                        r#"{"type":"suite","event":"started","test_count":1,"nextest":{"crate":"alpha","test_binary":"alpha","kind":"lib"}}"#,
                        "\n",
                        r#"{"type":"test","event":"started","name":"alpha::alpha$tests::double::doubles_two"}"#,
                        "\n",
                        r#"{"type":"test","event":"ok","name":"alpha::alpha$tests::double::doubles_two","exec_time":0.01}"#,
                        "\n",
                        r#"{"type":"suite","event":"ok","passed":1,"failed":0,"ignored":0,"measured":0,"filtered_out":0,"exec_time":0.01,"nextest":{"crate":"alpha","test_binary":"alpha","kind":"lib"}}"#,
                    );

                    /// Builds one ordinary unit task through the public contract carriers.
                    fn scoped_task(package: &str, leaf: &str) -> Task {
                        let mut cargo_target = fixture_source_target().target;
                        cargo_target.package =
                            PackageName::parse(package).expect("selected package");
                        let key = FunctionKey {
                            target: cargo_target.clone(),
                            module_path: ModulePath::default(),
                            owner: Owner::Free,
                            name: Identifier::parse("double").expect("name"),
                        };
                        let target = TargetFunction::new(
                            FunctionId {
                                key: key.clone(),
                                file: RepositoryPath::parse("src/lib.rs").expect("path"),
                                span: SourceRange::new(0, 32).expect("span"),
                            },
                            Visibility::PublicContract,
                            ExplicitInputs::Present,
                            &CfgActivity::Active,
                        )
                        .expect("target");
                        let test = TestId {
                            binary: TestBinaryId {
                                package: cargo_target.package,
                                target: cargo_target.name,
                                kind: BinaryKind::Library,
                                runner_id: RunnerBinaryId::parse(package).expect("runner id"),
                            },
                            name: TestName::parse(&format!("tests::double::{leaf}")).expect("test"),
                        };
                        let unit = ContractSet::<Unit>::new(
                            key.clone(),
                            ContractPrefix::new(ModulePath::default(), key.name),
                            vec![test],
                        )
                        .expect("contract");
                        Task::new(target, TaskScope::TestUnit { unit }).expect("task")
                    }

                    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
                    pub(in crate::pipeline) enum ScopedCase {
                        Passed,
                        MissingRoot,
                        Cancelled,
                        SpawnFailed,
                        MalformedList,
                        FailedRun,
                    }

                    #[derive(Debug)]
                    #[expect(
                        clippy::field_scoped_visibility_modifiers,
                        reason = "the owning tests inspect recorded requests directly"
                    )]
                    pub(in crate::pipeline) struct ScopedExecutor {
                        case: ScopedCase,
                        leaf: String,
                        package: String,
                        pub(in crate::pipeline) requests: Mutex<Vec<ChildRequest>>,
                    }

                    #[expect(
                        clippy::missing_trait_methods,
                        reason = "the fake retains the default cancellation admission boundary"
                    )]
                    impl Executor for ScopedExecutor {
                        #[expect(
                            clippy::unwrap_in_result,
                            reason = "fixture wiring failures must fail the contract immediately"
                        )]
                        fn execute(
                            &self,
                            request: &ChildRequest,
                        ) -> Result<ChildResult, ProcessError> {
                            self.requests
                                .lock()
                                .expect("requests")
                                .push(request.clone());
                            if self.case == ScopedCase::SpawnFailed {
                                return Err(ProcessError::Spawn {
                                    command: request.rendered(),
                                    detail: "scoped child refused".to_owned(),
                                });
                            }
                            let list = request.arguments.iter().any(|argument| argument == "list");
                            let document = if list && self.case == ScopedCase::MalformedList {
                                "malformed"
                            } else if list {
                                LIST
                            } else {
                                RUN
                            };
                            let selected_document = document
                                .replace("doubles_two", &self.leaf)
                                .replace(
                                    "\"package-name\":\"alpha\"",
                                    &format!("\"package-name\":\"{}\"", self.package),
                                )
                                .replace(
                                    "\"crate\":\"alpha\"",
                                    &format!("\"crate\":\"{}\"", self.package),
                                )
                                .replace("alpha::alpha$", &format!("{}::alpha$", self.package))
                                .replace(
                                    "\"rust-suites\":{\"alpha\":",
                                    &format!("\"rust-suites\":{{\"{}\":", self.package),
                                )
                                .replace(
                                    "\"binary-id\":\"alpha\"",
                                    &format!("\"binary-id\":\"{}\"", self.package),
                                );
                            let stdout = if !list && self.case == ScopedCase::FailedRun {
                                selected_document
                                    .replace("\"event\":\"ok\"", "\"event\":\"failed\"")
                                    .replace(
                                        "\"passed\":1,\"failed\":0",
                                        "\"passed\":0,\"failed\":1",
                                    )
                            } else {
                                selected_document
                            };
                            let completion = if !list && self.case == ScopedCase::FailedRun {
                                Completion::Failed {
                                    exit: FailedExit::Code {
                                        code: NonZeroU8::new(100)
                                            .expect("nonzero test failure code"),
                                    },
                                }
                            } else {
                                Completion::Succeeded
                            };
                            Ok(ChildResult {
                                completion,
                                observation: Observation::captured(
                                    Capture::new(
                                        &stdout,
                                        u64::try_from(stdout.len()).expect("length"),
                                    )
                                    .expect("capture"),
                                    Capture::empty(),
                                ),
                            })
                        }
                    }

                    /// Retains owned arrangement and independent request predicate inputs.
                    #[derive(Debug)]
                    #[expect(
                        clippy::field_scoped_visibility_modifiers,
                        reason = "owning unit and property tests perform their own acts and assertions"
                    )]
                    pub(in crate::pipeline) struct ScopedFixture {
                        _owned: TempDir,
                        pub(in crate::pipeline) runner: NextestRunner<ScopedExecutor>,
                        pub(in crate::pipeline) selected: Task,
                        pub(in crate::pipeline) cancellation: Cancellation,
                        pub(in crate::pipeline) workspace: PathBuf,
                        pub(in crate::pipeline) argument_pairs: [[String; 2]; 5],
                        pub(in crate::pipeline) filter_fragments: [String; 2],
                        pub(in crate::pipeline) environment_pairs: [(String, String); 2],
                    }

                    /// Arranges one scoped terminal case without executing or asserting it.
                    #[expect(
                        clippy::unwrap_in_result,
                        reason = "the pinned version and selected task constructors receive known valid fixture values"
                    )]
                    pub(in crate::pipeline) fn fixture(
                        case: ScopedCase,
                        package: &str,
                        leaf: &str,
                    ) -> io::Result<ScopedFixture> {
                        let selected = scoped_task(package, leaf);
                        let owned = tempdir()?;
                        let workspace = owned.path().join("workspace");
                        fs::create_dir_all(&workspace)?;
                        let target = owned.path().join(task_root_name(selected.id()));
                        let target_text = target.to_string_lossy().into_owned();
                        let configuration = owned.path().join("rust-test-isolator-nextest.toml");
                        let lockfile = owned.path().join("Cargo.lock");
                        let argument_pairs = [
                            ["--package".to_owned(), package.to_owned()],
                            ["--target-dir".to_owned(), target_text.clone()],
                            [
                                "--config-file".to_owned(),
                                configuration.to_string_lossy().into_owned(),
                            ],
                            ["--target".to_owned(), "x86_64-unknown-linux-gnu".to_owned()],
                            ["--cargo-profile".to_owned(), "test".to_owned()],
                        ];
                        let filter_fragments = [
                            format!("package(={package})"),
                            format!("test(=tests::double::{leaf})"),
                        ];
                        let environment_pairs = [
                            ("CARGO_TARGET_DIR".to_owned(), target_text),
                            (
                                "CARGO_RESOLVER_LOCKFILE_PATH".to_owned(),
                                lockfile.to_string_lossy().into_owned(),
                            ),
                        ];
                        let runner = NextestRunner {
                            executor: ScopedExecutor {
                                case,
                                leaf: leaf.to_owned(),
                                package: package.to_owned(),
                                requests: Mutex::new(Vec::new()),
                            },
                            workspace: workspace.clone(),
                            owned: owned.path().to_path_buf(),
                            runner: Version::parse(SUPPORTED_RUNNER).expect("runner"),
                            lockfile,
                            configuration: fixture_build_configuration(),
                            roots: if case == ScopedCase::MissingRoot {
                                Vec::new()
                            } else {
                                vec![(task_root_name(selected.id()), target)]
                            },
                        };
                        let cancellation = Cancellation::new();
                        if case == ScopedCase::Cancelled {
                            cancellation.request();
                        }
                        Ok(ScopedFixture {
                            _owned: owned,
                            runner,
                            selected,
                            cancellation,
                            workspace,
                            argument_pairs,
                            filter_fragments,
                            environment_pairs,
                        })
                    }
                }

                #[test]
                #[expect(
                    clippy::panic_in_result_fn,
                    clippy::unwrap_in_result,
                    reason = "the explicit scoped task assertions follow fallible arrangement"
                )]
                fn preserves_package_scoping_and_every_scoped_task_transition() -> io::Result<()> {
                    let cases = [
                        ScopedCase::Passed,
                        ScopedCase::MissingRoot,
                        ScopedCase::Cancelled,
                        ScopedCase::SpawnFailed,
                        ScopedCase::MalformedList,
                        ScopedCase::FailedRun,
                    ];
                    for case in cases {
                        let fixture = scoped_fixture::fixture(case, "member", "doubles_two")?;

                        let result = TaskRunner::run(
                            &fixture.runner,
                            &fixture.selected,
                            &fixture.cancellation,
                        );

                        let actual = match &result {
                            Ok(TerminalState::Passed { .. }) => Some(ScopedCase::Passed),
                            Ok(TerminalState::Withheld {
                                reason: Withheld::Cancelled,
                            }) => Some(ScopedCase::Cancelled),
                            Ok(TerminalState::Failed { failure, .. }) => match failure {
                                TaskFailure::RunnerFailure { .. } => {
                                    Some(ScopedCase::MalformedList)
                                }
                                TaskFailure::ChildExit { .. } => Some(ScopedCase::FailedRun),
                                TaskFailure::ZeroTestsSelected
                                | TaskFailure::SkippedRequiredTests { .. }
                                | TaskFailure::UncoveredItems { .. }
                                | TaskFailure::MutationFailures { .. } => None,
                            },
                            Err(failure)
                                if failure.class == FailureClass::Internal
                                    && failure
                                        .detail
                                        .to_string()
                                        .contains("owns no output root") =>
                            {
                                Some(ScopedCase::MissingRoot)
                            }
                            Err(failure) if failure.class == FailureClass::Tooling => {
                                Some(ScopedCase::SpawnFailed)
                            }
                            _ => None,
                        };
                        assert_eq!(actual, Some(case), "{result:?}");
                        let requests = fixture.runner.executor.requests.lock().expect("requests");
                        let expected = match case {
                            ScopedCase::MissingRoot | ScopedCase::Cancelled => 0,
                            ScopedCase::SpawnFailed | ScopedCase::MalformedList => 1,
                            ScopedCase::Passed | ScopedCase::FailedRun => 2,
                        };
                        assert_eq!(requests.len(), expected);
                        for request in requests.iter() {
                            assert_eq!(request.program.as_str(), "cargo");
                            assert_eq!(request.directory.as_path(), fixture.workspace.as_path());
                            assert!(
                                !request
                                    .arguments
                                    .iter()
                                    .any(|argument| argument == "--workspace")
                            );
                            for pair in &fixture.argument_pairs {
                                assert!(
                                    request
                                        .arguments
                                        .windows(2)
                                        .any(|arguments| arguments == pair)
                                );
                            }
                            assert!(
                                request
                                    .arguments
                                    .iter()
                                    .any(|argument| argument == "--locked")
                            );
                            let filter = request
                                .arguments
                                .windows(2)
                                .find(|pair| pair.first().is_some_and(|argument| argument == "-E"))
                                .and_then(|pair| pair.get(1))
                                .expect("exact filter");
                            assert!(
                                fixture
                                    .filter_fragments
                                    .iter()
                                    .all(|fragment| filter.contains(fragment))
                            );
                            for pair in &fixture.environment_pairs {
                                assert!(request.environment.iter().any(|entry| entry == pair));
                            }
                        }
                    }
                    Ok(())
                }
            }
        }
    }

    mod run_failure {
        use crate::failure::FailureClass;
        use crate::pipeline::{Error, RunFailure};

        #[test]
        fn retains_an_ordinary_mutation_setup_refusal() {
            let failure = RunFailure::Ordinary(Error::Tooling {
                detail: "mutation setup refused".to_owned(),
            });

            assert_eq!(failure.primary().class(), FailureClass::Tooling);
            assert!(failure.source_evidence().is_none());
            assert_eq!(
                failure
                    .into_primary_failure()
                    .expect("the tooling refusal must be a primary failure")
                    .class(),
                FailureClass::Tooling
            );
        }
    }

    mod cleanup_retention_reason {
        mod from {
            mod owned_root_retention_error {
                use crate::pipeline::CleanupRetentionReason;
                use crate::process::OwnedRootRetentionError;

                #[cfg(unix)]
                #[test]
                fn maps_every_retention_refusal() {
                    let converted: [CleanupRetentionReason; 6] = [
                        OwnedRootRetentionError::Missing.into(),
                        OwnedRootRetentionError::Replaced.into(),
                        OwnedRootRetentionError::WrongType {
                            actual: "regular file",
                        }
                        .into(),
                        OwnedRootRetentionError::WrongOwner {
                            expected: 10,
                            actual: 20,
                        }
                        .into(),
                        OwnedRootRetentionError::WrongMode {
                            expected: 0o700,
                            actual: 0o755,
                        }
                        .into(),
                        OwnedRootRetentionError::Inspection {
                            detail: "descriptor closed".to_owned(),
                        }
                        .into(),
                    ];
                    let expected = [
                        CleanupRetentionReason::Missing,
                        CleanupRetentionReason::Replaced,
                        CleanupRetentionReason::WrongType {
                            actual: "regular file",
                        },
                        CleanupRetentionReason::WrongOwner {
                            expected: 10,
                            actual: 20,
                        },
                        CleanupRetentionReason::WrongMode {
                            expected: 0o700,
                            actual: 0o755,
                        },
                        CleanupRetentionReason::Inspection {
                            detail: "descriptor closed".to_owned(),
                        },
                    ];

                    assert_eq!(converted, expected);
                }

                #[cfg(not(unix))]
                #[test]
                fn maps_the_unsupported_platform_refusal() {
                    let converted =
                        CleanupRetentionReason::from(OwnedRootRetentionError::UnsupportedPlatform);

                    assert_eq!(converted, CleanupRetentionReason::UnsupportedPlatform);
                }
            }
        }
    }

    mod current_directory_failure {
        use super::super::{Error, Request, current_directory_failure};
        use crate::cli::Mode;
        use crate::model::selection::{Error as SelectionError, MAX_FUNCTION_QUERY_BYTES};
        use crate::model::task::JobLimit;
        use core::num::NonZeroUsize;
        use std::io;

        fn request(functions: Vec<String>) -> Request {
            Request {
                selector: None,
                functions,
                all_functions: false,
                mode: Mode::Test.into(),
                jobs: JobLimit::new(NonZeroUsize::MIN).expect("one job must be valid"),
                fail_fast: false,
                verbose: false,
            }
        }

        #[test]
        fn retains_a_bounded_rootless_refusal_as_terminal_evidence() {
            let request = request(vec!["evidence::render".to_owned()]);

            let error = current_directory_failure(&request, io::ErrorKind::NotFound);

            assert_eq!(
                error.to_string(),
                "the current directory could not be read: entity not found"
            );
            assert!(error.terminal_report().is_some());
        }

        #[test]
        fn refuses_unbounded_queries_without_copying_evidence() {
            let request = request(vec!["a".repeat(MAX_FUNCTION_QUERY_BYTES + 1)]);
            let expected_limit = u32::try_from(MAX_FUNCTION_QUERY_BYTES)
                .expect("the configured query-byte limit must fit in u32");
            let expected_length = u64::try_from(MAX_FUNCTION_QUERY_BYTES + 1)
                .expect("the first overflowing query length must fit in u64");

            let error = current_directory_failure(&request, io::ErrorKind::NotFound);

            assert!(matches!(
                &error,
                Error::Selection {
                    source: SelectionError::TooLong {
                        domain: "function query",
                        limit,
                        length,
                    }
                } if *limit == expected_limit && *length == expected_length
            ));
            assert!(error.terminal_report().is_none());
        }
    }

    mod source_or_record {
        use super::super::source_or_record;
        use crate::discover::targets::SourceReadError;
        use crate::git::blob::AcquiredSource;
        use crate::model::repository::RepositoryPath;
        use core::cell::RefCell;

        #[test]
        fn returns_success_and_retains_only_the_first_refusal() {
            let first = RefCell::new(None);
            let path = RepositoryPath::parse("src/lib.rs").expect("the source path must parse");

            let present = source_or_record(
                Ok(AcquiredSource::unobserved(
                    path.clone(),
                    Some("source".to_owned()),
                )),
                &first,
            );
            let absent = source_or_record(Ok(AcquiredSource::unobserved(path, None)), &first);
            let refused = source_or_record(
                Err(SourceReadError::new("first refusal".to_owned())),
                &first,
            );
            let repeated = source_or_record(
                Err(SourceReadError::new("later refusal".to_owned())),
                &first,
            );

            assert_eq!(
                present.as_ref().and_then(AcquiredSource::text),
                Some("source")
            );
            assert!(
                absent
                    .as_ref()
                    .is_some_and(|source| source.text().is_none())
            );
            assert_eq!(refused, None);
            assert_eq!(repeated, None);
            assert_eq!(
                first
                    .into_inner()
                    .expect("the first refusal must be retained")
                    .to_string(),
                "first refusal"
            );
        }
    }

    #[expect(
        clippy::panic,
        reason = "let-else destructuring in strict Git fixtures refuses by panicking"
    )]
    mod git_stage {
        use super::super::{
            Error, PrePlanCancellationCause, PrePlanGitCancellation, PrimaryFailure, RunFailure,
            before_report, before_report_child, before_report_current_projection,
            before_report_git, before_report_git_completed, before_report_git_completed_with,
            before_report_git_source_projection, before_report_git_source_projection_with,
            before_report_git_source_projections_projecting,
            before_report_git_source_projections_with, before_report_git_with,
            before_report_module_projection, before_report_refusal,
            before_report_target_projection, git_stage,
        };
        use crate::cargo::Error as CargoError;
        use crate::cli::Mode;
        use crate::discover::current::Error as CurrentError;
        use crate::discover::targets::Error as TargetError;
        use crate::evidence::{
            Error as EvidenceError, InvocationFailure, PlanlessChildStage, PlanlessGitStage,
            PlanlessStage, SchemaVersion,
        };
        use crate::failure::FailureClass;
        use crate::git::blob;
        use crate::git::command::{
            CancellableRunner, Completion, Error as GitError, GitCancellationFailure,
            GitCompletedFailure, GitCompletedSuccess, GitProjectionCause, Runner,
        };
        use crate::git::normalize::name_status_diff;
        use crate::model::repository::{
            AbsolutePath, Error as RepositoryError, ObjectId, RepositoryPath,
        };
        use crate::model::task::{Capture, JobLimit, Observation};
        use crate::pipeline::Request;
        use crate::process::{
            ArtifactCancellation, Cancellation, CancellationCause, CancellationSnapshot,
            ChildRequest, ChildResult, Completion as ProcessCompletion, ProcessArtifactExecutor,
            StdoutCapture,
        };
        use core::cell::Cell;
        use core::num::{NonZeroU64, NonZeroUsize};
        use std::fs;
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt as _;
        use std::path::{Path, PathBuf};
        use std::thread_local;
        use tempfile::{tempdir, tempfile};

        thread_local! {
            /// Per-test artifact projection call count for deterministic
            /// second- and third-acquisition refusal oracles.
            static ARTIFACT_PROJECTION_CALLS: Cell<usize> = const { Cell::new(0) };
        }

        /// One deterministic artifact-path projection used by Git evidence tests.
        type ArtifactProjection =
            fn(&AbsolutePath, &RepositoryPath) -> Result<AbsolutePath, RepositoryError>;

        /// A boundary that must remain unreachable after prestart cancellation.
        #[derive(Debug)]
        struct NeverRuns;

        #[expect(
            clippy::missing_trait_methods,
            clippy::panic,
            clippy::panic_in_result_fn,
            reason = "the strict fake proves ordinary sticky reads by refusing every dispatch"
        )]
        impl Runner for NeverRuns {
            fn run(&self, _arguments: &[&str]) -> Result<Completion, GitError> {
                panic!("the closed Git boundary must start no child")
            }

            fn run_with_index(
                &self,
                _index_file: &Path,
                arguments: &[&str],
            ) -> Result<Completion, GitError> {
                self.run(arguments)
            }
        }

        /// One boundary returning an already source-authored completed refusal.
        #[derive(Debug)]
        struct Observed(GitCompletedFailure);

        #[expect(
            clippy::missing_trait_methods,
            reason = "the fixture intentionally retains the cancellable defaults"
        )]
        impl Runner for Observed {
            fn run(&self, _arguments: &[&str]) -> Result<Completion, GitError> {
                Err(GitError::Observed {
                    failure: Box::new(self.0.clone()),
                })
            }

            fn run_with_index(
                &self,
                _index_file: &Path,
                arguments: &[&str],
            ) -> Result<Completion, GitError> {
                self.run(arguments)
            }
        }

        /// One stable public request for taskless evidence composition.
        fn request() -> Request {
            Request {
                selector: Some("HEAD".to_owned()),
                functions: Vec::new(),
                all_functions: false,
                mode: Mode::Test.into(),
                jobs: JobLimit::new(NonZeroUsize::MIN).expect("one job must be valid"),
                fail_fast: false,
                verbose: false,
            }
        }

        /// Builds one deterministic configured-process cancellation state.
        #[cfg(unix)]
        fn artifact(started: bool) -> ArtifactCancellation {
            artifact_with_arguments(started, vec!["status".to_owned()])
        }

        /// Builds one deterministic configured-process state for exact logical
        /// Git arguments.
        #[cfg(unix)]
        fn artifact_with_arguments(started: bool, arguments: Vec<String>) -> ArtifactCancellation {
            let directory = tempdir().expect("the artifact authority must exist");
            fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
                .expect("the artifact authority must be owner-only");
            let root = AbsolutePath::parse(
                directory
                    .path()
                    .to_str()
                    .expect("the artifact authority path must be UTF-8"),
            )
            .expect("the artifact authority path must parse");
            let limit = NonZeroU64::new(64).expect("the artifact limit must be non-zero");
            let executor = ProcessArtifactExecutor::new(root, limit)
                .expect("the artifact authority must open");
            let output =
                RepositoryPath::parse("git/stdout").expect("the artifact output path must parse");
            let artifact_request = executor.request(
                ChildRequest {
                    program: "git".to_owned(),
                    arguments,
                    directory: PathBuf::from("/workspace"),
                    environment: Vec::new(),
                    stdout_capture: StdoutCapture::Diagnostic,
                },
                output,
                limit,
            );
            if started {
                ArtifactCancellation::started_and_reaped_for_test(
                    artifact_request,
                    ChildResult {
                        completion: ProcessCompletion::Succeeded,
                        observation: Observation::captured(Capture::empty(), Capture::empty()),
                    },
                    3,
                    tempfile().expect("the retained prefix descriptor must exist"),
                    3,
                )
            } else {
                ArtifactCancellation::before_start_for_test(artifact_request, 0)
            }
        }

        /// Builds one deterministic completed-child projection refusal.
        #[cfg(unix)]
        fn completed(
            index_file: Option<PathBuf>,
            cause: GitProjectionCause,
        ) -> GitCompletedFailure {
            completed_with_arguments(index_file, vec!["status".to_owned()], cause)
        }

        /// Builds one deterministic completed-child refusal for exact Git
        /// arguments.
        #[cfg(unix)]
        fn completed_with_arguments(
            index_file: Option<PathBuf>,
            arguments: Vec<String>,
            cause: GitProjectionCause,
        ) -> GitCompletedFailure {
            let artifact = artifact_with_arguments(true, arguments.clone());
            GitCompletedFailure::for_test(
                index_file,
                arguments,
                artifact.request().clone(),
                artifact
                    .child()
                    .expect("the completed fixture must retain a child")
                    .clone(),
                3,
                cause,
            )
        }

        /// Builds one deterministic successful Git source acquisition.
        #[cfg(unix)]
        fn successful_with_arguments(arguments: Vec<String>) -> GitCompletedSuccess {
            successful_with_index(None, arguments)
        }

        /// Builds one deterministic successful indexed Git source acquisition.
        #[cfg(unix)]
        fn successful_with_index(
            index_file: Option<PathBuf>,
            arguments: Vec<String>,
        ) -> GitCompletedSuccess {
            let artifact = artifact_with_arguments(true, arguments.clone());
            GitCompletedSuccess::for_test(
                index_file,
                arguments,
                artifact.request().clone(),
                artifact
                    .child()
                    .expect("the successful fixture must retain a child")
                    .clone(),
                3,
            )
        }

        /// Builds one observed present source with its listing and blob calls.
        #[cfg(unix)]
        fn observed_present(
            path: RepositoryPath,
            text: String,
            blob: GitCompletedSuccess,
        ) -> blob::AcquiredSource {
            let listing = successful_with_arguments(vec![
                "ls-tree".to_owned(),
                "--".to_owned(),
                path.to_string(),
            ]);
            blob::AcquiredSource::observed_present_for_test(path, text, listing, blob)
        }

        /// Builds one observed absent source from its exact listing call.
        #[cfg(unix)]
        fn observed_absent(
            path: RepositoryPath,
            listing: GitCompletedSuccess,
        ) -> blob::AcquiredSource {
            blob::AcquiredSource::observed_absent_for_test(path, listing)
        }

        /// Proves V8 preserves each acquisition and its exact causal calls.
        fn assert_joint_source_calls(events: &str) {
            let event: serde_json::Value = serde_json::from_str(events.trim())
                .expect("the joint acquisition event must parse");
            let acquisitions = event
                .pointer("/failure/acquisitions")
                .and_then(serde_json::Value::as_array)
                .expect("the joint acquisitions must render");
            let observed: Vec<_> = acquisitions
                .iter()
                .map(|acquisition| {
                    let calls = acquisition
                        .pointer("/calls")
                        .and_then(serde_json::Value::as_array)
                        .expect("every observed acquisition must retain its calls");
                    (
                        acquisition
                            .pointer("/file")
                            .and_then(serde_json::Value::as_str),
                        acquisition
                            .pointer("/state")
                            .and_then(serde_json::Value::as_str),
                        calls.len(),
                        calls.first().and_then(|call| {
                            call.pointer("/invocation/arguments/0")
                                .and_then(serde_json::Value::as_str)
                        }),
                        calls.get(1).and_then(|call| {
                            call.pointer("/invocation/arguments/0")
                                .and_then(serde_json::Value::as_str)
                        }),
                    )
                })
                .collect();

            assert_eq!(
                observed,
                [
                    (
                        Some("src/lib.rs"),
                        Some("present"),
                        2,
                        Some("ls-tree"),
                        Some("cat-file"),
                    ),
                    (
                        Some("src/missing.rs"),
                        Some("absent"),
                        1,
                        Some("ls-tree"),
                        None,
                    ),
                    (
                        Some("src/missing/mod.rs"),
                        Some("absent"),
                        1,
                        Some("ls-tree"),
                        None,
                    ),
                ]
            );
            assert_eq!(
                acquisitions
                    .get(2)
                    .and_then(|acquisition| acquisition.pointer("/calls/0/invocation/index_file"))
                    .and_then(serde_json::Value::as_str),
                Some("/owned/source-index")
            );
        }

        /// Borrows the final Git call from one observed source fixture.
        #[cfg(unix)]
        fn final_git(source: &blob::AcquiredSource) -> &GitCompletedSuccess {
            source
                .calls()
                .iter()
                .last()
                .expect("an observed source fixture must retain a Git call")
        }

        /// Deterministically refuses one artifact presentation path.
        fn refuse_artifact_path(
            _root: &AbsolutePath,
            _relative: &RepositoryPath,
        ) -> Result<AbsolutePath, RepositoryError> {
            Err(RepositoryError::Empty {
                domain: "Git artifact presentation",
            })
        }

        /// Projects every frozen-schema fixture onto one stable artifact path.
        fn frozen_v7_artifact_path(
            _root: &AbsolutePath,
            _relative: &RepositoryPath,
        ) -> Result<AbsolutePath, RepositoryError> {
            AbsolutePath::parse("/owned/v7-artifact")
        }

        /// Resets the current test thread's deterministic projection call
        /// count.
        fn reset_artifact_projection_calls() {
            ARTIFACT_PROJECTION_CALLS.set(0);
        }

        /// Projects one artifact path and refuses exactly the requested
        /// zero-based call.
        fn project_unless_call(
            root: &AbsolutePath,
            relative: &RepositoryPath,
            refusal: usize,
        ) -> Result<AbsolutePath, RepositoryError> {
            let current = ARTIFACT_PROJECTION_CALLS.get();
            ARTIFACT_PROJECTION_CALLS.set(
                current
                    .checked_add(1)
                    .expect("the three-call fixture count must fit usize"),
            );
            if current == refusal {
                Err(RepositoryError::Empty {
                    domain: "Git artifact presentation",
                })
            } else {
                AbsolutePath::join(root, relative)
            }
        }

        /// Refuses the second acquisition's artifact projection.
        fn refuse_second_artifact_path(
            root: &AbsolutePath,
            relative: &RepositoryPath,
        ) -> Result<AbsolutePath, RepositoryError> {
            project_unless_call(root, relative, 1)
        }

        /// Refuses the third acquisition's artifact projection.
        fn refuse_third_artifact_path(
            root: &AbsolutePath,
            relative: &RepositoryPath,
        ) -> Result<AbsolutePath, RepositoryError> {
            project_unless_call(root, relative, 2)
        }

        /// Renders one exact source-authored Git stage refusal.
        fn event(stage: PlanlessGitStage) -> String {
            let cancellation = Cancellation::new();
            cancellation.interrupt();
            let runner = CancellableRunner::new(&NeverRuns, &cancellation);
            let seeded = runner.run(&["status"]);
            assert!(matches!(seeded, Err(GitError::Cancelled { .. })));
            let stage_failure = git_stage::<()>(
                stage,
                &runner,
                Err(RunFailure::Ordinary(Error::Tooling {
                    detail: "derived error must not replace Git cancellation".to_owned(),
                })),
            )
            .expect_err("the exact Git cancellation must win");
            assert!(matches!(&stage_failure, RunFailure::BeforeReport(_)));
            let RunFailure::BeforeReport(before_report_failure) = stage_failure else {
                return String::new();
            };
            before_report(&request(), &before_report_failure, Vec::new())
                .expect("bounded Git evidence must compose")
                .events
        }

        #[test]
        fn preserves_each_exact_pre_plan_git_stage() {
            for (stage, expected) in [
                (PlanlessGitStage::Preflight, "git_preflight"),
                (PlanlessGitStage::Resolve, "git_resolve"),
                (PlanlessGitStage::Discovery, "git_discovery"),
            ] {
                let rendered = event(stage);
                assert!(rendered.contains(&format!("\"stage\":\"{expected}\"")));
                assert!(rendered.contains("\"kind\":\"boundary_before_start\""));
                assert!(!rendered.contains("\"tasks\":"));
                assert!(!rendered.contains("\"verdict\":"));
            }
        }

        #[test]
        fn retains_each_boundary_cause_and_primary_projection() {
            for (snapshot, expected) in [
                (
                    CancellationSnapshot::Requested(CancellationCause::FailFast),
                    PrePlanCancellationCause::FailFast,
                ),
                (
                    CancellationSnapshot::Requested(CancellationCause::Interrupt),
                    PrePlanCancellationCause::Interrupt,
                ),
                (
                    CancellationSnapshot::Poisoned,
                    PrePlanCancellationCause::Poisoned,
                ),
            ] {
                let source = GitCancellationFailure::for_test(
                    None,
                    vec!["status".to_owned()],
                    snapshot,
                    None,
                );
                let RunFailure::BeforeReport(failure) =
                    before_report_git(PlanlessGitStage::Preflight, source)
                else {
                    panic!("Git cancellation must retain before-report evidence")
                };
                let Error::PrePlanGitCancelled { failure: retained } = &failure.primary else {
                    panic!("Git cancellation must retain its typed primary")
                };
                let primary = PrimaryFailure::from_error(failure.primary.clone())
                    .expect("Git cancellation must enter the primary carrier");

                assert_eq!(retained.cause(), expected);
                assert_eq!(retained.arguments(), ["status"]);
                assert!(retained.index_file().is_none());
                assert!(retained.request().is_none());
                assert!(retained.child().is_none());
                assert!(retained.written_bytes().is_none());
                assert!(retained.aggregate_used_bytes().is_none());
                assert_eq!(retained.clone(), retained.clone());
                assert_eq!(primary.pre_plan_git_cancellation(), Some(retained));
                assert!(primary.pre_plan_cancellation().is_none());
                assert_eq!(
                    primary.to_string(),
                    format!("git status was cancelled after {expected}")
                );
            }
        }

        #[test]
        #[cfg(unix)]
        fn projects_each_configured_process_cancellation_state() {
            let before_source = GitCancellationFailure::for_test(
                Some(PathBuf::from("/owned/index")),
                vec!["write-tree".to_owned()],
                CancellationSnapshot::Requested(CancellationCause::FailFast),
                Some(artifact(false)),
            );
            let started_source = GitCancellationFailure::for_test(
                None,
                vec!["status".to_owned()],
                CancellationSnapshot::Requested(CancellationCause::Interrupt),
                Some(artifact(true)),
            );

            let RunFailure::BeforeReport(before) =
                before_report_git(PlanlessGitStage::Resolve, before_source)
            else {
                panic!("process-before-start must retain evidence")
            };
            let RunFailure::BeforeReport(started) =
                before_report_git(PlanlessGitStage::Discovery, started_source)
            else {
                panic!("started process cancellation must retain evidence")
            };
            let Error::PrePlanGitCancelled {
                failure: before_primary,
            } = &before.primary
            else {
                panic!("process-before-start must retain its typed primary")
            };
            let Error::PrePlanGitCancelled {
                failure: started_primary,
            } = &started.primary
            else {
                panic!("started cancellation must retain its typed primary")
            };
            let before_event = before_report(&request(), &before, Vec::new())
                .expect("process-before-start evidence must compose")
                .events;
            let started_event = before_report(&request(), &started, Vec::new())
                .expect("started process evidence must compose")
                .events;

            assert_eq!(before_primary.index_file(), Some(Path::new("/owned/index")));
            assert!(before_primary.request().is_some());
            assert!(before_primary.child().is_none());
            assert!(before_primary.written_bytes().is_none());
            assert_eq!(before_primary.aggregate_used_bytes(), Some(0));
            assert!(before_event.contains("\"kind\":\"process_before_start\""));
            assert!(started_primary.request().is_some());
            assert!(started_primary.child().is_some());
            assert_eq!(started_primary.written_bytes(), Some(3));
            assert_eq!(started_primary.aggregate_used_bytes(), Some(3));
            assert!(started_event.contains("\"kind\":\"process_started_and_reaped\""));
        }

        #[test]
        #[cfg(unix)]
        fn retains_artifact_path_projection_refusal() {
            let source = GitCancellationFailure::for_test(
                None,
                vec!["status".to_owned()],
                CancellationSnapshot::Requested(CancellationCause::Interrupt),
                Some(artifact(false)),
            );

            let RunFailure::BeforeReport(failure) =
                before_report_git_with(PlanlessGitStage::Preflight, source, refuse_artifact_path)
            else {
                panic!("the projection refusal must remain before-report evidence")
            };

            assert!(matches!(
                failure.evidence,
                Err(EvidenceError::ArtifactPath { .. })
            ));
        }

        #[cfg(unix)]
        #[test]
        fn projects_every_completed_git_cause_and_index_identity() {
            let causes = [
                (
                    GitProjectionCause::Command {
                        source: Box::new(GitError::Spawn {
                            arguments: vec!["status".to_owned()],
                            detail: "command projection refused".to_owned(),
                        }),
                    },
                    "command",
                ),
                (
                    GitProjectionCause::Snapshot {
                        class: FailureClass::Repository,
                        detail: "snapshot projection refused".to_owned(),
                    },
                    "snapshot",
                ),
                (
                    GitProjectionCause::Resolve {
                        class: FailureClass::Selector,
                        detail: "resolve projection refused".to_owned(),
                    },
                    "resolve",
                ),
                (
                    GitProjectionCause::Normalize {
                        class: FailureClass::Discovery,
                        detail: "normalize projection refused".to_owned(),
                    },
                    "normalize",
                ),
                (
                    GitProjectionCause::SourceRead {
                        class: FailureClass::Tooling,
                        detail: "source projection refused".to_owned(),
                    },
                    "source_read",
                ),
            ];

            for (ordinal, (cause, expected)) in causes.into_iter().enumerate() {
                let index_file = (ordinal == 0).then(|| PathBuf::from("/owned/index"));
                let source = completed(index_file, cause);
                let RunFailure::BeforeReport(failure) = before_report_git_completed(
                    PlanlessGitStage::Discovery,
                    &source,
                    Error::Tooling {
                        detail: "Git projection refused".to_owned(),
                    },
                ) else {
                    panic!("completed Git evidence must remain taskless")
                };
                let report = before_report(&request(), &failure, Vec::new())
                    .expect("completed Git evidence must compose");

                assert!(
                    report
                        .events
                        .contains(&format!("\"projection\":\"{expected}\""))
                );
                assert_eq!(report.events.contains("\"index_file\":"), ordinal == 0);
                assert!(report.events.contains("\"kind\":\"git_refusal\""));
                assert!(report.events.contains("\"written_bytes\":3"));
            }
        }

        #[cfg(unix)]
        #[test]
        fn renders_normalization_refusal_against_the_exact_name_status_child() {
            let before = ObjectId::parse("1111111111111111111111111111111111111111")
                .expect("the before tree must parse");
            let after = ObjectId::parse("2222222222222222222222222222222222222222")
                .expect("the after tree must parse");
            let arguments = name_status_diff(before, after).to_vec();
            let source = completed_with_arguments(
                None,
                arguments,
                GitProjectionCause::Normalize {
                    class: FailureClass::Discovery,
                    detail: "name-status projection refused".to_owned(),
                },
            );
            let RunFailure::BeforeReport(failure) = before_report_git_completed(
                PlanlessGitStage::Discovery,
                &source,
                Error::Tooling {
                    detail: "name-status projection refused".to_owned(),
                },
            ) else {
                panic!("the normalization refusal must remain taskless")
            };
            let report = before_report(&request(), &failure, Vec::new())
                .expect("the name-status evidence must compose");

            assert!(report.events.contains("\"kind\":\"git_refusal\""));
            assert!(report.events.contains("\"projection\":\"normalize\""));
            assert!(report.events.contains("\"--name-status\""));
            assert!(!report.events.contains("\"--patch\""));
            assert!(report.events.contains("\"written_bytes\":3"));
        }

        #[cfg(unix)]
        #[test]
        fn renders_every_path_specific_source_projection_against_its_git_child() {
            let cases = [
                ("malformed-root", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
                (
                    "malformed-external-module",
                    "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                ),
                (
                    "malformed-current-source",
                    "cccccccccccccccccccccccccccccccccccccccc",
                ),
                (
                    "malformed-historical-source",
                    "dddddddddddddddddddddddddddddddddddddddd",
                ),
            ];

            for (detail, blob) in cases {
                let source = successful_with_arguments(vec![
                    "cat-file".to_owned(),
                    "blob".to_owned(),
                    blob.to_owned(),
                ]);
                let RunFailure::BeforeReport(failure) = before_report_git_source_projection(
                    &source,
                    Error::Tooling {
                        detail: detail.to_owned(),
                    },
                ) else {
                    panic!("the source projection must remain taskless")
                };
                let report = before_report(&request(), &failure, Vec::new())
                    .expect("the path-specific source evidence must compose");

                assert!(report.events.contains("\"kind\":\"git_refusal\""));
                assert!(report.events.contains("\"projection\":\"source_read\""));
                assert!(report.events.contains("\"cat-file\""));
                assert!(report.events.contains(blob));
                assert!(report.events.contains(detail));
                assert!(report.events.contains("\"written_bytes\":3"));
            }
        }

        #[cfg(unix)]
        #[test]
        fn retains_source_projection_when_its_artifact_path_refuses() {
            let source = successful_with_arguments(vec![
                "cat-file".to_owned(),
                "blob".to_owned(),
                "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee".to_owned(),
            ]);

            let RunFailure::BeforeReport(failure) = before_report_git_source_projection_with(
                &source,
                Error::Tooling {
                    detail: "source projection refused".to_owned(),
                },
                refuse_artifact_path,
            ) else {
                panic!("the artifact-path refusal must remain taskless")
            };

            assert!(matches!(
                failure.evidence,
                Err(EvidenceError::ArtifactPath { .. })
            ));
        }

        #[cfg(unix)]
        #[test]
        fn retains_an_indexed_source_projection_invocation() {
            let source = successful_with_index(
                Some(PathBuf::from("/owned/index")),
                vec![
                    "cat-file".to_owned(),
                    "blob".to_owned(),
                    "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee".to_owned(),
                ],
            );

            let RunFailure::BeforeReport(failure) = before_report_git_source_projection(
                &source,
                Error::Tooling {
                    detail: "indexed source projection refused".to_owned(),
                },
            ) else {
                panic!("the indexed source refusal must remain taskless")
            };
            let report = before_report(&request(), &failure, Vec::new())
                .expect("the indexed source evidence must compose");
            let event: serde_json::Value = serde_json::from_str(report.events.trim())
                .expect("the indexed source event must parse");

            let observed = ["/failure/invocation/index_file", "/failure/projection"]
                .map(|pointer| event.pointer(pointer).and_then(serde_json::Value::as_str));
            assert_eq!(observed, [Some("/owned/index"), Some("source_read")]);
        }

        #[cfg(unix)]
        #[test]
        fn routes_module_and_target_projections_through_their_acquired_git_child() {
            let path = RepositoryPath::parse("src/lib.rs").expect("the source path must parse");
            let module_git = successful_with_arguments(vec![
                "cat-file".to_owned(),
                "blob".to_owned(),
                "ffffffffffffffffffffffffffffffffffffffff".to_owned(),
            ]);
            let target_git = successful_with_arguments(vec![
                "cat-file".to_owned(),
                "blob".to_owned(),
                "9999999999999999999999999999999999999999".to_owned(),
            ]);
            let current_git = successful_with_arguments(vec![
                "cat-file".to_owned(),
                "blob".to_owned(),
                "7777777777777777777777777777777777777777".to_owned(),
            ]);
            let module = observed_present(path.clone(), "mod broken {".to_owned(), module_git)
                .refused(CargoError::ModuleGraph {
                    target: "witness/lib".to_owned(),
                    detail: "malformed root module".to_owned(),
                });
            let target = observed_present(path, "fn broken( {".to_owned(), target_git).refused(
                TargetError::UnconfiguredPackage {
                    package: "witness".to_owned(),
                },
            );
            let current_path =
                RepositoryPath::parse("src/current.rs").expect("the current path must parse");
            let current = observed_present(
                current_path.clone(),
                "pub fn current() {}".to_owned(),
                current_git,
            )
            .refused(CurrentError::MissingSource { path: current_path });

            let module_failure = before_report_module_projection(CargoError::SourceProjection {
                source: Box::new(module),
            });
            let target_failure = before_report_target_projection(TargetError::SourceProjection {
                source: Box::new(target),
            });
            let current_failure =
                before_report_current_projection(CurrentError::SourceProjection {
                    source: Box::new(current),
                });

            for (projected, blob) in [
                (module_failure, "ffffffffffffffffffffffffffffffffffffffff"),
                (target_failure, "9999999999999999999999999999999999999999"),
                (current_failure, "7777777777777777777777777777777777777777"),
            ] {
                let RunFailure::BeforeReport(failure) = projected else {
                    return;
                };
                let report = before_report(&request(), &failure, Vec::new())
                    .expect("the acquired source refusal must compose");
                let event: serde_json::Value = serde_json::from_str(report.events.trim())
                    .expect("the acquired source event must parse");
                let calls = event
                    .pointer("/failure/acquisitions/0/calls")
                    .and_then(serde_json::Value::as_array)
                    .expect("a present source must retain its listing and blob calls");

                assert!(report.events.contains("\"kind\":\"git_refusal\""));
                assert!(report.events.contains("\"projection\":\"source_read\""));
                assert!(report.events.contains(blob));
                assert_eq!(calls.len(), 2);
                assert_eq!(
                    calls
                        .iter()
                        .map(|call| {
                            call.pointer("/invocation/arguments/0")
                                .and_then(serde_json::Value::as_str)
                        })
                        .collect::<Vec<_>>(),
                    [Some("ls-tree"), Some("cat-file")]
                );
            }
        }

        #[cfg(unix)]
        #[test]
        fn retains_v8_projection_failure_at_each_present_source_call() {
            let path = RepositoryPath::parse("src/lib.rs").expect("the source path must parse");
            let present = || {
                observed_present(
                    path.clone(),
                    "mod broken {".to_owned(),
                    successful_with_arguments(vec!["cat-file".to_owned()]),
                )
            };

            let cases: [(blob::AcquiredSource, ArtifactProjection); 2] = [
                (present(), refuse_artifact_path),
                (present(), refuse_second_artifact_path),
            ];
            for (source, project) in cases {
                reset_artifact_projection_calls();
                let acquisitions = blob::AcquiredSources::one(source);
                let RunFailure::BeforeReport(failure) =
                    before_report_git_source_projections_projecting(
                        &acquisitions,
                        Error::Tooling {
                            detail: "source projection refused".to_owned(),
                        },
                        PlanlessStage::Discovery,
                        project,
                    )
                else {
                    panic!("the artifact projection refusal must remain taskless")
                };

                assert!(matches!(
                    failure.evidence,
                    Err(EvidenceError::ArtifactPath { .. })
                ));
            }
        }

        #[cfg(unix)]
        #[test]
        fn retains_v8_projection_failure_at_an_absent_source_listing() {
            let source = observed_absent(
                RepositoryPath::parse("src/missing.rs").expect("the source path must parse"),
                successful_with_arguments(vec!["ls-tree".to_owned()]),
            );
            let acquisitions = blob::AcquiredSources::one(source);
            let RunFailure::BeforeReport(failure) = before_report_git_source_projections_projecting(
                &acquisitions,
                Error::Tooling {
                    detail: "source projection refused".to_owned(),
                },
                PlanlessStage::Discovery,
                refuse_artifact_path,
            ) else {
                panic!("the absent-source projection refusal must remain taskless")
            };

            assert!(matches!(
                failure.evidence,
                Err(EvidenceError::ArtifactPath { .. })
            ));
        }

        #[cfg(unix)]
        #[test]
        fn renders_every_joint_source_acquisition_in_causal_order() {
            let declaring_path =
                RepositoryPath::parse("src/lib.rs").expect("the declaring path must parse");
            let missing_path =
                RepositoryPath::parse("src/missing.rs").expect("the missing path must parse");
            let rooted_path =
                RepositoryPath::parse("src/missing/mod.rs").expect("the rooted path must parse");
            let declaring = observed_present(
                declaring_path,
                "mod missing;".to_owned(),
                successful_with_arguments(vec![
                    "cat-file".to_owned(),
                    "blob".to_owned(),
                    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
                ]),
            );
            let missing = observed_absent(
                missing_path,
                successful_with_arguments(vec![
                    "ls-tree".to_owned(),
                    "--".to_owned(),
                    ":(top,literal)src/missing.rs".to_owned(),
                ]),
            );
            let rooted = observed_absent(
                rooted_path,
                successful_with_index(
                    Some(PathBuf::from("/owned/source-index")),
                    vec![
                        "ls-tree".to_owned(),
                        "--".to_owned(),
                        ":(top,literal)src/missing/mod.rs".to_owned(),
                    ],
                ),
            );
            let mut acquisitions = blob::AcquiredSources::one(declaring);
            acquisitions.push(missing);
            acquisitions.push(rooted);
            let projection = acquisitions.refused(CargoError::ModuleGraph {
                target: "witness/lib".to_owned(),
                detail: "missing module".to_owned(),
            });
            let RunFailure::BeforeReport(failure) =
                before_report_module_projection(CargoError::SourceProjection {
                    source: Box::new(projection),
                })
            else {
                panic!("the joint source refusal must remain taskless")
            };
            let report = before_report(&request(), &failure, Vec::new())
                .expect("the joint acquisition evidence must compose");
            assert_joint_source_calls(&report.events);
            assert!(
                report
                    .events
                    .contains("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
            );
            assert!(report.events.contains(":(top,literal)src/missing.rs"));
            assert!(report.events.contains("/owned/source-index"));
        }

        #[cfg(unix)]
        #[test]
        fn renders_the_frozen_v7_joint_source_shape() {
            let first = observed_present(
                RepositoryPath::parse("src/lib.rs").expect("the first path must parse"),
                "mod missing;".to_owned(),
                successful_with_index(
                    Some(PathBuf::from("/owned/v7-index")),
                    vec!["first".to_owned()],
                ),
            );
            let second = observed_absent(
                RepositoryPath::parse("src/missing.rs").expect("the second path must parse"),
                successful_with_arguments(vec!["second".to_owned()]),
            );
            let third = observed_absent(
                RepositoryPath::parse("src/missing/mod.rs").expect("the third path must parse"),
                successful_with_arguments(vec!["third".to_owned()]),
            );
            let rest = [(&third, final_git(&third))];
            let RunFailure::BeforeReport(failure) = before_report_git_source_projections_with(
                (&first, final_git(&first)),
                (&second, final_git(&second)),
                &rest,
                Error::Tooling {
                    detail: "frozen V7 source projection".to_owned(),
                },
                frozen_v7_artifact_path,
            ) else {
                panic!("the frozen V7 projection must remain taskless")
            };
            let invocation_request = request();
            let evidence = failure
                .evidence
                .expect("the frozen V7 source evidence must project");
            let rendered = InvocationFailure::new(
                invocation_request
                    .selector
                    .as_deref()
                    .expect("the frozen V7 request must retain its selector"),
                invocation_request
                    .mode
                    .single_mode()
                    .expect("the frozen V7 fixture uses one verification mode"),
                invocation_request.jobs,
                invocation_request.fail_fast,
                invocation_request.verbose,
                evidence,
                Vec::new(),
            )
            .with_schema_version_for_test(SchemaVersion::V7)
            .render()
            .expect("the frozen V7 source evidence must compose");

            assert_eq!(
                rendered,
                concat!(
                    "{\"event\":\"invocation_failure\",\"fail_fast\":false,",
                    "\"failure\":{\"acquisitions\":[{\"child\":{",
                    "\"completion\":{\"kind\":\"succeeded\"},\"stderr\":{",
                    "\"retained\":\"\",\"total_bytes\":0,\"truncated\":false},",
                    "\"stdout\":{\"retained\":\"\",\"total_bytes\":0,",
                    "\"truncated\":false}},\"file\":\"src/lib.rs\",",
                    "\"invocation\":{\"arguments\":[\"first\"],",
                    "\"index_file\":\"/owned/v7-index\",\"kind\":\"indexed\"},",
                    "\"request\":{\"child\":{\"arguments\":[\"first\"],",
                    "\"directory\":\"/workspace\",\"environment\":[],",
                    "\"program\":\"git\",\"stdout_capture\":\"diagnostic\"},",
                    "\"limit_bytes\":64,\"output\":\"/owned/v7-artifact\"},",
                    "\"state\":\"present\",\"written_bytes\":3},{\"child\":{",
                    "\"completion\":{\"kind\":\"succeeded\"},\"stderr\":{",
                    "\"retained\":\"\",\"total_bytes\":0,\"truncated\":false},",
                    "\"stdout\":{\"retained\":\"\",\"total_bytes\":0,",
                    "\"truncated\":false}},\"file\":\"src/missing.rs\",",
                    "\"invocation\":{\"arguments\":[\"second\"],",
                    "\"kind\":\"repository\"},\"request\":{\"child\":{",
                    "\"arguments\":[\"second\"],\"directory\":\"/workspace\",",
                    "\"environment\":[],\"program\":\"git\",",
                    "\"stdout_capture\":\"diagnostic\"},\"limit_bytes\":64,",
                    "\"output\":\"/owned/v7-artifact\"},\"state\":\"absent\",",
                    "\"written_bytes\":3},{\"child\":{\"completion\":{",
                    "\"kind\":\"succeeded\"},\"stderr\":{\"retained\":\"\",",
                    "\"total_bytes\":0,\"truncated\":false},\"stdout\":{",
                    "\"retained\":\"\",\"total_bytes\":0,\"truncated\":false}},",
                    "\"file\":\"src/missing/mod.rs\",\"invocation\":{",
                    "\"arguments\":[\"third\"],\"kind\":\"repository\"},",
                    "\"request\":{\"child\":{\"arguments\":[\"third\"],",
                    "\"directory\":\"/workspace\",\"environment\":[],",
                    "\"program\":\"git\",\"stdout_capture\":\"diagnostic\"},",
                    "\"limit_bytes\":64,\"output\":\"/owned/v7-artifact\"},",
                    "\"state\":\"absent\",\"written_bytes\":3}],",
                    "\"cause\":\"open\",\"class\":\"tooling\",",
                    "\"detail\":\"frozen V7 source projection\",",
                    "\"kind\":\"git_refusal\",\"projection\":\"source_read\",",
                    "\"stage\":\"git_discovery\"},\"jobs\":1,\"mode\":\"test\",",
                    "\"phase\":\"pre_plan\",\"retained_artifacts\":[],",
                    "\"schema_version\":7,\"selector\":\"HEAD\",",
                    "\"termination\":\"failed\",\"verbose\":false}\n",
                )
            );
        }

        #[cfg(unix)]
        #[test]
        fn retains_joint_source_evidence_when_an_artifact_path_refuses() {
            let first = observed_present(
                RepositoryPath::parse("src/lib.rs").expect("the first path must parse"),
                "mod missing;".to_owned(),
                successful_with_arguments(vec!["first".to_owned()]),
            );
            let second = observed_absent(
                RepositoryPath::parse("src/missing.rs").expect("the second path must parse"),
                successful_with_arguments(vec!["second".to_owned()]),
            );
            let first_git = final_git(&first);
            let second_git = final_git(&second);

            let RunFailure::BeforeReport(failure) = before_report_git_source_projections_with(
                (&first, first_git),
                (&second, second_git),
                &[],
                Error::Tooling {
                    detail: "joint projection refused".to_owned(),
                },
                refuse_artifact_path,
            ) else {
                panic!("the joint artifact refusal must remain taskless")
            };

            assert!(matches!(
                failure.evidence,
                Err(EvidenceError::ArtifactPath { .. })
            ));
        }

        #[cfg(unix)]
        #[test]
        fn retains_joint_source_evidence_when_the_second_artifact_path_refuses() {
            reset_artifact_projection_calls();
            let first = observed_present(
                RepositoryPath::parse("src/lib.rs").expect("the first path must parse"),
                "mod missing;".to_owned(),
                successful_with_arguments(vec!["first".to_owned()]),
            );
            let second = observed_absent(
                RepositoryPath::parse("src/missing.rs").expect("the second path must parse"),
                successful_with_arguments(vec!["second".to_owned()]),
            );

            let RunFailure::BeforeReport(failure) = before_report_git_source_projections_with(
                (&first, final_git(&first)),
                (&second, final_git(&second)),
                &[],
                Error::Tooling {
                    detail: "second projection refused".to_owned(),
                },
                refuse_second_artifact_path,
            ) else {
                panic!("the second artifact refusal must remain taskless")
            };

            assert!(matches!(
                failure.evidence,
                Err(EvidenceError::ArtifactPath { .. })
            ));
        }

        #[cfg(unix)]
        #[test]
        fn retains_joint_source_evidence_when_a_later_artifact_path_refuses() {
            reset_artifact_projection_calls();
            let first = observed_present(
                RepositoryPath::parse("src/lib.rs").expect("the first path must parse"),
                "mod missing;".to_owned(),
                successful_with_arguments(vec!["first".to_owned()]),
            );
            let second = observed_absent(
                RepositoryPath::parse("src/missing.rs").expect("the second path must parse"),
                successful_with_arguments(vec!["second".to_owned()]),
            );
            let third = observed_absent(
                RepositoryPath::parse("src/missing/mod.rs").expect("the third path must parse"),
                successful_with_arguments(vec!["third".to_owned()]),
            );
            let rest = [(&third, final_git(&third))];

            let RunFailure::BeforeReport(failure) = before_report_git_source_projections_with(
                (&first, final_git(&first)),
                (&second, final_git(&second)),
                &rest,
                Error::Tooling {
                    detail: "later projection refused".to_owned(),
                },
                refuse_third_artifact_path,
            ) else {
                panic!("the later artifact refusal must remain taskless")
            };

            assert!(matches!(
                failure.evidence,
                Err(EvidenceError::ArtifactPath { .. })
            ));
        }

        #[test]
        fn preserves_unobserved_module_and_target_projection_seams() {
            let path = RepositoryPath::parse("src/lib.rs").expect("the source path must parse");
            let module =
                blob::AcquiredSource::unobserved(path.clone(), Some("mod broken {".to_owned()))
                    .refused(CargoError::ModuleGraph {
                        target: "witness/lib".to_owned(),
                        detail: "malformed root module".to_owned(),
                    });
            let target = blob::AcquiredSource::unobserved(path, Some("fn broken( {".to_owned()))
                .refused(TargetError::UnconfiguredPackage {
                    package: "witness".to_owned(),
                });

            for projected in [
                before_report_module_projection(CargoError::SourceProjection {
                    source: Box::new(module),
                }),
                before_report_target_projection(TargetError::SourceProjection {
                    source: Box::new(target),
                }),
            ] {
                let RunFailure::BeforeReport(failure) = projected else {
                    return;
                };
                let report = before_report(&request(), &failure, Vec::new())
                    .expect("the unobserved source refusal must compose");

                assert!(!report.events.contains("\"kind\":\"git_refusal\""));
            }
        }

        #[test]
        fn preserves_ordinary_module_and_target_refusals() {
            let module = before_report_module_projection(CargoError::DuplicateTarget {
                target: "witness/lib".to_owned(),
            });
            let target = before_report_target_projection(TargetError::UnconfiguredPackage {
                package: "witness".to_owned(),
            });

            for (projected, stage) in [(module, "metadata"), (target, "discovery")] {
                let RunFailure::BeforeReport(failure) = projected else {
                    panic!("an ordinary projection refusal must remain taskless")
                };
                let report = before_report(&request(), &failure, Vec::new())
                    .expect("ordinary projection evidence must compose");
                let event: serde_json::Value = serde_json::from_str(report.events.trim())
                    .expect("the ordinary projection event must parse");

                let observed = ["/failure/stage", "/failure/kind"]
                    .map(|pointer| event.pointer(pointer).and_then(serde_json::Value::as_str));
                assert_eq!(observed, [Some(stage), Some("refusal")]);
            }
        }

        #[test]
        fn maps_an_ordinary_contract_child_stage_without_child_evidence() {
            let RunFailure::BeforeReport(failure) = before_report_child(
                PlanlessChildStage::ContractMapping,
                Error::Tooling {
                    detail: "contract mapping refused before child evidence".to_owned(),
                },
            ) else {
                panic!("the ordinary contract refusal must remain taskless")
            };

            let report = before_report(&request(), &failure, Vec::new())
                .expect("the ordinary contract refusal must compose");
            let event: serde_json::Value = serde_json::from_str(report.events.trim())
                .expect("the ordinary contract event must parse");

            let observed = ["/failure/stage", "/failure/kind"]
                .map(|pointer| event.pointer(pointer).and_then(serde_json::Value::as_str));
            assert_eq!(observed, [Some("contract_mapping"), Some("refusal")]);
        }

        #[cfg(unix)]
        #[test]
        fn completed_git_evidence_outranks_success_and_prior_taskless_projection() {
            let cancellation = Cancellation::new();
            let source = completed(
                None,
                GitProjectionCause::Snapshot {
                    class: FailureClass::Repository,
                    detail: "snapshot projection refused".to_owned(),
                },
            );
            let observed = Observed(source);
            let runner = CancellableRunner::new(&observed, &cancellation);
            assert!(matches!(
                runner.run(&["status"]),
                Err(GitError::Observed { .. })
            ));
            assert!(matches!(
                runner.run(&["status"]),
                Err(GitError::Observed { .. })
            ));

            let successful = git_stage(PlanlessGitStage::Preflight, &runner, Ok(()))
                .expect_err("completed Git refusal must outrank derived success");
            assert!(matches!(successful, RunFailure::BeforeReport(_)));

            let second_cancellation = Cancellation::new();
            let second_source = completed(
                None,
                GitProjectionCause::Snapshot {
                    class: FailureClass::Repository,
                    detail: "second snapshot projection refused".to_owned(),
                },
            );
            let second_observed = Observed(second_source);
            let second = CancellableRunner::new(&second_observed, &second_cancellation);
            assert!(matches!(
                second.run(&["status"]),
                Err(GitError::Observed { .. })
            ));
            let prior = before_report_refusal(
                PlanlessStage::Preflight,
                Error::Tooling {
                    detail: "prior taskless refusal".to_owned(),
                },
            );

            let enriched = git_stage::<()>(PlanlessGitStage::Preflight, &second, Err(prior))
                .expect_err("completed Git evidence must enrich a prior taskless refusal");
            let RunFailure::BeforeReport(retained) = enriched else {
                panic!("the enriched refusal must remain taskless")
            };
            assert_eq!(retained.primary.to_string(), "prior taskless refusal");
        }

        #[cfg(unix)]
        #[test]
        fn retains_completed_git_when_its_presentation_path_refuses() {
            let source = completed(
                Some(PathBuf::from("/owned/index")),
                GitProjectionCause::Normalize {
                    class: FailureClass::Discovery,
                    detail: "diff projection refused".to_owned(),
                },
            );

            let RunFailure::BeforeReport(failure) = before_report_git_completed_with(
                PlanlessGitStage::Discovery,
                &source,
                Error::Tooling {
                    detail: "diff projection refused".to_owned(),
                },
                refuse_artifact_path,
            ) else {
                panic!("the artifact path refusal must remain taskless")
            };

            assert!(matches!(
                failure.evidence,
                Err(EvidenceError::ArtifactPath { .. })
            ));
        }

        #[test]
        #[should_panic(expected = "Git cancellation evidence requires closed cancellation")]
        fn rejects_open_git_cancellation_evidence() {
            let source = GitCancellationFailure::for_test(
                None,
                vec!["status".to_owned()],
                CancellationSnapshot::Open,
                None,
            );

            let _invalid = PrePlanGitCancellation::new(source);
        }

        #[test]
        fn refuses_erased_blob_absence_from_the_sticky_source() {
            let cancellation = Cancellation::new();
            cancellation.interrupt();
            let runner = CancellableRunner::new(&NeverRuns, &cancellation);
            let tree = ObjectId::parse("0123456789abcdef0123456789abcdef01234567")
                .expect("the tree fixture must parse");
            let path =
                RepositoryPath::parse("src/lib.rs").expect("the source path fixture must parse");

            let erased = blob::read(&runner, tree, &path);
            let failure = git_stage(
                PlanlessGitStage::Discovery,
                &runner,
                Ok::<_, RunFailure>(erased),
            )
            .expect_err("sticky cancellation must outrank erased absence");

            assert!(matches!(failure, RunFailure::BeforeReport(_)));
        }

        /// Exercises every result source that the public run contract can
        /// project through one Git stage.
        pub(super) fn run_contract_scenarios() {
            preserves_each_exact_pre_plan_git_stage();
            retains_each_boundary_cause_and_primary_projection();
            #[cfg(unix)]
            projects_each_configured_process_cancellation_state();
            #[cfg(unix)]
            projects_every_completed_git_cause_and_index_identity();
            #[cfg(unix)]
            completed_git_evidence_outranks_success_and_prior_taskless_projection();
            refuses_erased_blob_absence_from_the_sticky_source();
        }
    }

    #[expect(
        clippy::panic,
        reason = "the strict fake refuses every unarranged probe"
    )]
    pub(in crate::pipeline) mod coverage_tool_versions {
        use super::super::{
            Error, PrePlanCancellation, PrePlanCancellationCause, PrimaryFailure, Request,
            RunFailure, before_report, before_report_probe, build_configuration,
            completed_probe_with_capture_environment, configurations, exact_tool_probe,
            exact_tool_versions, inventory_request, mutation_tool_versions,
            nextest_configuration_error, preflight_tool_versions, probe_with_capture,
        };
        use crate::cli::{Mode, Workflow};
        use crate::model::repository::{AbsolutePath, ToolName, ToolProbe};
        use crate::model::task::{Capture, JobLimit, Observation};
        use crate::process::{
            CancellableChildExecution, Cancellation, CancellationSnapshot, ChildExecution,
            ChildRequest, ChildResult, Completion, Error as ProcessError, Executor,
            ProcessExecutor, StdoutCapture, default_execute_cancellable, execute_cancellable,
            materialize_cancellation_poison,
        };
        use core::cell::{Cell, RefCell};
        use core::num::NonZeroUsize;
        use std::fs;
        use std::io;
        use std::path::{Path, PathBuf};
        use std::thread;
        use tempfile::tempdir;

        /// A strict probe boundary recording every exact request.
        #[derive(Debug)]
        struct Probes {
            /// Requests in probe order.
            requests: RefCell<Vec<ChildRequest>>,
            /// The arranged compiler identity.
            rustc: &'static str,
            /// One exact command that must fail at the process seam.
            refuses: Option<(&'static str, Option<&'static str>)>,
        }

        /// One completed identity drift at a known probe position.
        #[derive(Debug)]
        struct DriftedProbes {
            /// Requests in probe order.
            requests: RefCell<Vec<ChildRequest>>,
            /// The zero-based probe whose otherwise valid identity drifts.
            drift_index: usize,
            /// The exact drifted standard output retained from that child.
            drifted: &'static str,
        }

        /// One exact diagnostic probe request.
        fn probe_request(
            directory: &Path,
            program: &str,
            arguments: &[&str],
            environment: Vec<(String, String)>,
        ) -> ChildRequest {
            ChildRequest {
                program: program.to_owned(),
                arguments: arguments.iter().map(ToString::to_string).collect(),
                directory: directory.to_path_buf(),
                environment,
                stdout_capture: StdoutCapture::Diagnostic,
            }
        }

        /// The supported answer for one exact probe request.
        fn supported_probe_output(request: &ChildRequest, rustc: &'static str) -> &'static str {
            let toolchain = request
                .environment
                .iter()
                .find_map(|(name, value)| (name == "RUSTUP_TOOLCHAIN").then_some(value.as_str()));
            match (request.rendered().as_str(), toolchain) {
                ("cargo --version", Some("nightly-2026-09-03")) => {
                    "cargo 1.100.0-nightly (b2e9d5f9d 2026-09-02)\n"
                }
                ("cargo --version", None) => "cargo 1.98.1 (797e8a9bc 2026-08-05)\n",
                ("rustc --version", _) => rustc,
                ("cargo nextest --version", _) => "cargo-nextest 0.9.122 (14513ce84 2026-01-14)\n",
                ("cargo llvm-cov --version", _) => "cargo-llvm-cov 0.8.7\n",
                ("cargo mutants --version", _) => "cargo-mutants 27.1.0\n",
                ("rustup run nightly-2026-09-03 rustc --version", _) => {
                    "rustc 1.100.0-nightly (2e2b193f8 2026-09-02)\n"
                }
                (other, _) => panic!("unexpected probe: {other}"),
            }
        }

        /// One successful bounded child carrying the arranged identity.
        fn successful_probe(output: &str) -> ChildResult {
            let total = output.len().try_into().expect("the length must fit");
            ChildResult {
                completion: Completion::Succeeded,
                observation: Observation::captured(
                    Capture::new(output, total).expect("the stdout capture must build"),
                    Capture::empty(),
                ),
            }
        }

        /// Every exact request required before one mode may acquire inventory
        /// or mutation listings.
        fn mode_probe_requests(mode: Mode, directory: &Path) -> Vec<ChildRequest> {
            let mut requests = vec![
                probe_request(directory, "cargo", &["--version"], Vec::new()),
                probe_request(directory, "rustc", &["--version"], Vec::new()),
                probe_request(directory, "cargo", &["nextest", "--version"], Vec::new()),
            ];
            let branch_environment = vec![(
                "RUSTUP_TOOLCHAIN".to_owned(),
                "nightly-2026-09-03".to_owned(),
            )];
            match mode {
                Mode::Test => {}
                Mode::Coverage => requests.extend([
                    probe_request(
                        directory,
                        "cargo",
                        &["llvm-cov", "--version"],
                        branch_environment.clone(),
                    ),
                    probe_request(directory, "cargo", &["--version"], branch_environment),
                    probe_request(
                        directory,
                        "rustup",
                        &["run", "nightly-2026-09-03", "rustc", "--version"],
                        Vec::new(),
                    ),
                ]),
                Mode::Mutation => requests.push(probe_request(
                    directory,
                    "cargo",
                    &["mutants", "--version"],
                    Vec::new(),
                )),
            }
            requests
        }

        impl Executor for Probes {
            fn execute(&self, request: &ChildRequest) -> Result<ChildResult, ProcessError> {
                self.requests.borrow_mut().push(request.clone());
                let toolchain = request.environment.iter().find_map(|(name, value)| {
                    (name == "RUSTUP_TOOLCHAIN").then_some(value.as_str())
                });
                if self.refuses == Some((request.rendered().as_str(), toolchain)) {
                    return Err(ProcessError::Spawn {
                        command: request.rendered(),
                        detail: "refused probe".to_owned(),
                    });
                }
                Ok(successful_probe(supported_probe_output(
                    request, self.rustc,
                )))
            }

            #[inline]
            fn execute_cancellable(
                &self,
                request: &ChildRequest,
                cancellation: &Cancellation,
            ) -> Result<CancellableChildExecution, ProcessError> {
                default_execute_cancellable(self, request, cancellation)
            }
        }

        /// Exercises success and refusals at both ends of combined preflight.
        pub(in crate::pipeline) fn exercise_combined_probe(
            directory: &str,
            refused_command: Option<&'static str>,
        ) {
            let executor = Probes {
                requests: RefCell::new(Vec::new()),
                rustc: "rustc 1.98.1 (48a229cea 2026-09-01)\n",
                refuses: refused_command.map(|command| (command, None)),
            };
            let path = PathBuf::from(directory);
            let outcome = preflight_tool_versions(
                Workflow::CoverageMutation,
                &executor,
                &path,
                &[],
                &Cancellation::new(),
            );

            if refused_command.is_some() {
                assert!(matches!(outcome, Err(Error::Tooling { .. })));
            } else {
                let versions = outcome.expect("the exact combined probes must succeed");
                assert!(versions.exact(ToolName::CargoLlvmCov).is_some());
                assert!(versions.exact(ToolName::CargoMutants).is_some());
            }
            let requests = executor.requests.into_inner();
            let expected_count = if refused_command == Some("cargo --version") {
                1
            } else {
                7
            };
            assert_eq!(requests.len(), expected_count);
            assert_eq!(
                requests.last().map(ChildRequest::rendered),
                Some(
                    refused_command
                        .unwrap_or("cargo mutants --version")
                        .to_owned()
                )
            );
        }

        #[test]
        fn combined_preflight_retains_the_mutants_process_refusal() {
            exercise_combined_probe("/workspace", Some("cargo mutants --version"));
        }

        impl Executor for DriftedProbes {
            fn execute(&self, request: &ChildRequest) -> Result<ChildResult, ProcessError> {
                let index = self.requests.borrow().len();
                self.requests.borrow_mut().push(request.clone());
                let output = if index == self.drift_index {
                    self.drifted
                } else {
                    supported_probe_output(request, "rustc 1.98.1 (48a229cea 2026-09-01)\n")
                };
                Ok(successful_probe(output))
            }

            #[inline]
            fn execute_cancellable(
                &self,
                request: &ChildRequest,
                cancellation: &Cancellation,
            ) -> Result<CancellableChildExecution, ProcessError> {
                default_execute_cancellable(self, request, cancellation)
            }
        }

        /// Extracts one exact pre-plan cancellation from the public error.
        fn pre_plan(error: Error) -> PrePlanCancellation {
            let RunFailure::BeforeReport(source_failure) = before_report_probe(error) else {
                panic!("the probe refusal must retain source-authored evidence");
            };
            let primary = PrimaryFailure::from_error(source_failure.primary.clone())
                .expect("pre-plan cancellation must enter the primary carrier");
            assert!(primary.pre_plan_cancellation().is_some());
            assert!(primary.pre_plan_git_cancellation().is_none());
            let Error::PrePlanCancelled { failure } = source_failure.primary else {
                panic!("the refusal must retain typed pre-plan cancellation");
            };
            failure
        }

        #[test]
        fn retains_an_isolated_nextest_configuration_refusal() {
            let failure = nextest_configuration_error(io::Error::other("injected refusal"));
            let RunFailure::BeforeReport(source_failure) = failure else {
                panic!("the setup refusal must retain pre-report evidence");
            };
            let Error::Tooling { detail } = source_failure.primary else {
                panic!("the setup refusal must remain a tooling failure");
            };

            assert_eq!(
                detail,
                "could not prepare isolated nextest configuration: injected refusal"
            );
        }

        #[test]
        fn retains_each_exact_probe_from_its_exact_command() {
            let directory = PathBuf::from("/workspace");
            let executor = Probes {
                requests: RefCell::new(Vec::new()),
                rustc: "rustc 1.98.1 (48a229cea 2026-09-01)\n",
                refuses: None,
            };
            let expected_requests = vec![
                probe_request(&directory, "cargo", &["--version"], Vec::new()),
                probe_request(&directory, "rustc", &["--version"], Vec::new()),
                probe_request(&directory, "cargo", &["nextest", "--version"], Vec::new()),
                probe_request(
                    &directory,
                    "cargo",
                    &["llvm-cov", "--version"],
                    vec![(
                        "RUSTUP_TOOLCHAIN".to_owned(),
                        "nightly-2026-09-03".to_owned(),
                    )],
                ),
                probe_request(
                    &directory,
                    "cargo",
                    &["--version"],
                    vec![(
                        "RUSTUP_TOOLCHAIN".to_owned(),
                        "nightly-2026-09-03".to_owned(),
                    )],
                ),
                probe_request(
                    &directory,
                    "rustup",
                    &["run", "nightly-2026-09-03", "rustc", "--version"],
                    Vec::new(),
                ),
            ];

            let versions = preflight_tool_versions(
                Mode::Coverage.into(),
                &executor,
                &directory,
                &[],
                &Cancellation::new(),
            )
            .expect("the exact probes must build a table");

            assert_eq!(executor.requests.into_inner(), expected_requests);
            assert!(versions.exact(ToolName::Rustc).is_some());
            assert!(versions.exact(ToolName::CargoNextest).is_some());
            assert_eq!(
                versions.exact(ToolName::CargoLlvmCov),
                Some(
                    &ToolProbe::parse(ToolName::CargoLlvmCov, "cargo-llvm-cov 0.8.7")
                        .expect("the expected coverage probe must parse")
                )
            );
            assert_eq!(
                versions.exact(ToolName::CargoBranchCoverage),
                Some(
                    &ToolProbe::parse(
                        ToolName::CargoBranchCoverage,
                        "cargo 1.100.0-nightly (b2e9d5f9d 2026-09-02)",
                    )
                    .expect("the expected branch Cargo probe must parse")
                )
            );
            assert_eq!(
                versions.exact(ToolName::RustcBranchCoverage),
                Some(
                    &ToolProbe::parse(
                        ToolName::RustcBranchCoverage,
                        "rustc 1.100.0-nightly (2e2b193f8 2026-09-02)",
                    )
                    .expect("the expected branch probe must parse")
                )
            );
        }

        #[test]
        fn retains_exact_common_probes_for_test_mode() {
            let directory = PathBuf::from("/workspace");
            let executor = Probes {
                requests: RefCell::new(Vec::new()),
                rustc: "rustc 1.98.1 (48a229cea 2026-09-01)\n",
                refuses: None,
            };
            let expected_requests = vec![
                ChildRequest {
                    program: "cargo".to_owned(),
                    arguments: vec!["--version".to_owned()],
                    directory: directory.clone(),
                    environment: Vec::new(),
                    stdout_capture: StdoutCapture::Diagnostic,
                },
                ChildRequest {
                    program: "rustc".to_owned(),
                    arguments: vec!["--version".to_owned()],
                    directory: directory.clone(),
                    environment: Vec::new(),
                    stdout_capture: StdoutCapture::Diagnostic,
                },
                ChildRequest {
                    program: "cargo".to_owned(),
                    arguments: vec!["nextest".to_owned(), "--version".to_owned()],
                    directory: directory.clone(),
                    environment: Vec::new(),
                    stdout_capture: StdoutCapture::Diagnostic,
                },
            ];

            let versions = preflight_tool_versions(
                Mode::Test.into(),
                &executor,
                &directory,
                &[],
                &Cancellation::new(),
            )
            .expect("the existing test probes must build a table");

            assert_eq!(executor.requests.into_inner(), expected_requests);
            assert!(versions.exact(ToolName::Rustc).is_some());
            assert!(versions.exact(ToolName::CargoNextest).is_some());
        }

        #[test]
        fn combined_preflight_probes_the_union_once_in_phase_order() {
            let directory = PathBuf::from("/workspace");
            let executor = Probes {
                requests: RefCell::new(Vec::new()),
                rustc: "rustc 1.98.1 (48a229cea 2026-09-01)\n",
                refuses: None,
            };
            let mut expected_requests = mode_probe_requests(Mode::Coverage, &directory);
            expected_requests.push(probe_request(
                &directory,
                "cargo",
                &["mutants", "--version"],
                Vec::new(),
            ));

            let versions = preflight_tool_versions(
                Workflow::CoverageMutation,
                &executor,
                &directory,
                &[],
                &Cancellation::new(),
            )
            .expect("the combined probe union must build one table");

            assert_eq!(executor.requests.into_inner(), expected_requests);
            assert!(versions.exact(ToolName::CargoLlvmCov).is_some());
            assert!(versions.exact(ToolName::CargoBranchCoverage).is_some());
            assert!(versions.exact(ToolName::RustcBranchCoverage).is_some());
            assert!(versions.exact(ToolName::CargoMutants).is_some());
        }

        #[test]
        fn combined_preflight_stops_at_a_coverage_or_mutation_probe() {
            let directory = PathBuf::from("/workspace");
            for (drift_index, drifted) in [
                (0, "cargo 1.97.0 (797e8a9bc 2026-08-05)\n"),
                (6, "cargo-mutants 27.0.0\n"),
            ] {
                let executor = DriftedProbes {
                    requests: RefCell::new(Vec::new()),
                    drift_index,
                    drifted,
                };

                let error = preflight_tool_versions(
                    Workflow::CoverageMutation,
                    &executor,
                    &directory,
                    &[],
                    &Cancellation::new(),
                )
                .expect_err("the drifted combined probe must refuse");

                assert!(matches!(error, Error::CompletedChild { .. }));
                assert_eq!(executor.requests.into_inner().len(), drift_index + 1);
            }
        }

        #[test]
        #[expect(
            clippy::too_many_lines,
            reason = "one exhaustive table keeps every probed identity and drift class visibly aligned"
        )]
        fn refuses_every_semantic_or_build_drift_at_its_completed_probe() {
            let directory = PathBuf::from("/workspace");
            let cases = [
                (Mode::Test, 0, "cargo 1.97.0 (797e8a9bc 2026-08-05)\n"),
                (Mode::Test, 0, "cargo 1.98.1 (aaaaaaaaa 2026-06-30)\n"),
                (Mode::Test, 1, "rustc 1.97.0 (2d8144b78 2026-07-07)\n"),
                (Mode::Test, 1, "rustc 1.98.1 (aaaaaaaaa 2026-07-14)\n"),
                (
                    Mode::Test,
                    2,
                    "cargo-nextest 0.9.121 (14513ce84 2026-01-14)\n",
                ),
                (
                    Mode::Test,
                    2,
                    "cargo-nextest 0.9.122 (aaaaaaaaa 2026-01-14)\n",
                ),
                (Mode::Coverage, 3, "cargo-llvm-cov 0.8.6\n"),
                (
                    Mode::Coverage,
                    3,
                    "cargo-llvm-cov 0.8.7 (unexpected build)\n",
                ),
                (
                    Mode::Coverage,
                    4,
                    "cargo 1.98.1-nightly (b2e9d5f9d 2026-09-02)\n",
                ),
                (
                    Mode::Coverage,
                    4,
                    "cargo 1.100.0-nightly (aaaaaaaaa 2026-05-26)\n",
                ),
                (
                    Mode::Coverage,
                    5,
                    "rustc 1.98.1-nightly (2e2b193f8 2026-09-02)\n",
                ),
                (
                    Mode::Coverage,
                    5,
                    "rustc 1.100.0-nightly (aaaaaaaaa 2026-05-31)\n",
                ),
                (Mode::Mutation, 3, "cargo-mutants 27.0.0\n"),
                (
                    Mode::Mutation,
                    3,
                    "cargo-mutants 27.1.0 (unexpected build)\n",
                ),
            ];

            for (mode, drift_index, drifted) in cases {
                let executor = DriftedProbes {
                    requests: RefCell::new(Vec::new()),
                    drift_index,
                    drifted,
                };
                let expected_requests = mode_probe_requests(mode, &directory);
                let expected_request = expected_requests
                    .get(drift_index)
                    .expect("the drift index must name one mode probe")
                    .clone();
                let later_inventory_or_listing_started = Cell::new(false);

                let error = preflight_tool_versions(
                    mode.into(),
                    &executor,
                    &directory,
                    &[],
                    &Cancellation::new(),
                )
                .inspect(|_versions| later_inventory_or_listing_started.set(true))
                .expect_err("a drifted exact identity must refuse before mode acquisition");

                assert!(!later_inventory_or_listing_started.get());
                let Error::CompletedChild { failure } = &error else {
                    panic!("identity drift must retain the completed probe child");
                };
                assert!(matches!(&failure.primary, Error::Tooling { .. }));
                let children: Vec<_> = failure.children().collect();
                assert_eq!(children.len(), 1);
                let first = children
                    .first()
                    .expect("identity drift must retain its completed child");
                assert_eq!(first.0, &expected_request);
                assert_eq!(first.1, &successful_probe(drifted));
                let expected_issued = expected_requests
                    .get(..=drift_index)
                    .expect("the drift index must name an expected request");
                assert_eq!(
                    executor.requests.borrow().as_slice(),
                    expected_issued,
                    "identity drift must stop before every later probe, inventory, or listing"
                );
                let RunFailure::BeforeReport(observed) = before_report_probe(error) else {
                    panic!("identity drift must retain source-authored evidence");
                };
                let report = before_report(
                    &Request {
                        selector: Some("HEAD".to_owned()),
                        functions: Vec::new(),
                        all_functions: false,
                        mode: mode.into(),
                        jobs: JobLimit::new(NonZeroUsize::MIN).expect("one job must be valid"),
                        fail_fast: false,
                        verbose: false,
                    },
                    &observed,
                    Vec::new(),
                )
                .expect("completed probe drift evidence must compose");
                let event: serde_json::Value = serde_json::from_str(report.events.trim())
                    .expect("the taskless drift event must parse");
                let expected_arguments = expected_request
                    .arguments
                    .iter()
                    .cloned()
                    .map(serde_json::Value::String)
                    .collect::<Vec<_>>();
                let rendered = (
                    event
                        .pointer("/failure/children/0/request/program")
                        .and_then(serde_json::Value::as_str),
                    event
                        .pointer("/failure/children/0/request/arguments")
                        .and_then(serde_json::Value::as_array)
                        .map(Vec::as_slice),
                    event
                        .pointer("/failure/children/0/child/completion/kind")
                        .and_then(serde_json::Value::as_str),
                    event
                        .pointer("/failure/children/0/child/stdout/retained")
                        .and_then(serde_json::Value::as_str),
                    event
                        .pointer("/failure/children/0/child/stdout/total_bytes")
                        .and_then(serde_json::Value::as_u64),
                );
                let expected = (
                    Some(expected_request.program.as_str()),
                    Some(expected_arguments.as_slice()),
                    Some("succeeded"),
                    Some(drifted),
                    Some(u64::try_from(drifted.len()).expect("the output length must fit")),
                );

                assert_eq!(rendered, expected);
            }
        }

        #[test]
        fn retains_a_completed_child_when_the_supported_identity_is_unusable() {
            let executor = Probes {
                requests: RefCell::new(Vec::new()),
                rustc: "rustc 1.98.1 (48a229cea 2026-09-01)\n",
                refuses: None,
            };

            let error = exact_tool_probe(
                &executor,
                Path::new("/workspace"),
                "cargo",
                vec!["--version".to_owned()],
                ToolName::Cargo,
                "not a supported identity",
                &[],
                &Cancellation::new(),
            )
            .expect_err("an unusable supported identity must retain the observed child");

            let Error::CompletedChild { failure } = error else {
                panic!("the supported-identity refusal must retain its completed child")
            };
            assert!(matches!(&failure.primary, Error::Tooling { .. }));
            let children: Vec<_> = failure.children().collect();
            assert_eq!(children.len(), 1);
            let first = children
                .first()
                .expect("the supported-identity refusal must retain its child");
            assert_eq!(first.0.rendered(), "cargo --version");
            assert_eq!(
                first.1,
                &successful_probe("cargo 1.98.1 (797e8a9bc 2026-08-05)\n")
            );
        }

        #[test]
        fn selects_the_exact_mutation_probe_sequence() {
            let directory = PathBuf::from("/workspace");
            let executor = Probes {
                requests: RefCell::new(Vec::new()),
                rustc: "rustc 1.98.1 (48a229cea 2026-09-01)\n",
                refuses: None,
            };
            let expected_requests = vec![
                ChildRequest {
                    program: "cargo".to_owned(),
                    arguments: vec!["--version".to_owned()],
                    directory: directory.clone(),
                    environment: Vec::new(),
                    stdout_capture: StdoutCapture::Diagnostic,
                },
                ChildRequest {
                    program: "rustc".to_owned(),
                    arguments: vec!["--version".to_owned()],
                    directory: directory.clone(),
                    environment: Vec::new(),
                    stdout_capture: StdoutCapture::Diagnostic,
                },
                ChildRequest {
                    program: "cargo".to_owned(),
                    arguments: vec!["nextest".to_owned(), "--version".to_owned()],
                    directory: directory.clone(),
                    environment: Vec::new(),
                    stdout_capture: StdoutCapture::Diagnostic,
                },
                ChildRequest {
                    program: "cargo".to_owned(),
                    arguments: vec!["mutants".to_owned(), "--version".to_owned()],
                    directory: directory.clone(),
                    environment: Vec::new(),
                    stdout_capture: StdoutCapture::Diagnostic,
                },
            ];

            let versions = preflight_tool_versions(
                Mode::Mutation.into(),
                &executor,
                &directory,
                &[],
                &Cancellation::new(),
            )
            .expect("the exact mutation probes must build a table");

            assert_eq!(executor.requests.into_inner(), expected_requests);
            assert!(versions.exact(ToolName::Rustc).is_some());
            assert!(versions.exact(ToolName::CargoNextest).is_some());
            assert!(versions.exact(ToolName::CargoMutants).is_some());
        }

        #[test]
        fn refuses_a_malformed_exact_tool_identity() {
            let directory = PathBuf::from("/workspace");
            let executor = Probes {
                requests: RefCell::new(Vec::new()),
                rustc: "rustc\n",
                refuses: None,
            };

            let error = preflight_tool_versions(
                Mode::Coverage.into(),
                &executor,
                &directory,
                &[],
                &Cancellation::new(),
            )
            .expect_err("a malformed exact identity must refuse the preflight");

            assert!(matches!(
                &error,
                Error::CompletedChild { failure }
                    if matches!(&failure.primary, Error::Tooling { .. })
            ));
            assert_eq!(executor.requests.into_inner().len(), 2);
        }

        #[test]
        fn refuses_an_incoherent_exact_coverage_tool_set() {
            let compiler = ToolProbe::parse(ToolName::Rustc, "rustc 1.98.1 (48a229cea 2026-09-01)")
                .expect("the compiler probe must parse");

            let error = exact_tool_versions(vec![compiler.clone(), compiler], "coverage")
                .expect_err("duplicate exact probes must refuse");

            assert!(matches!(error, Error::Tooling { .. }));
            assert!(error.to_string().contains("exact coverage tool table"));
        }

        #[test]
        fn preserves_each_coverage_probe_process_refusal() {
            exercise_coverage_probe_outcomes("/workspace");
        }

        /// Covers success and each Coverage probe's process refusal.
        pub(in crate::pipeline) fn exercise_coverage_probe_outcomes(directory: &str) {
            let probes = [
                ("cargo --version", None),
                ("rustc --version", None),
                ("cargo nextest --version", None),
                ("cargo llvm-cov --version", Some("nightly-2026-09-03")),
                ("cargo --version", Some("nightly-2026-09-03")),
                ("rustup run nightly-2026-09-03 rustc --version", None),
            ];

            for (index, refusal) in probes.into_iter().enumerate() {
                let executor = Probes {
                    requests: RefCell::new(Vec::new()),
                    rustc: "rustc 1.98.1 (48a229cea 2026-09-01)\n",
                    refuses: Some(refusal),
                };

                let error = preflight_tool_versions(
                    Mode::Coverage.into(),
                    &executor,
                    &PathBuf::from(directory),
                    &[],
                    &Cancellation::new(),
                )
                .expect_err("the arranged process refusal must stop preflight");

                assert!(matches!(error, Error::Tooling { .. }));
                assert_eq!(
                    executor.requests.into_inner().len(),
                    index.checked_add(1).expect("six probes cannot overflow")
                );
            }

            let executor = Probes {
                requests: RefCell::new(Vec::new()),
                rustc: "rustc 1.98.1 (48a229cea 2026-09-01)\n",
                refuses: None,
            };
            let versions = preflight_tool_versions(
                Mode::Coverage.into(),
                &executor,
                &PathBuf::from(directory),
                &[],
                &Cancellation::new(),
            )
            .expect("the six exact Coverage probes must form one table");
            assert_eq!(executor.requests.into_inner().len(), probes.len());
            assert!(versions.exact(ToolName::CargoLlvmCov).is_some());
            assert!(versions.exact(ToolName::RustcBranchCoverage).is_some());
        }

        #[test]
        fn preserves_each_mutation_probe_process_refusal() {
            let probes = [
                ("cargo --version", None),
                ("rustc --version", None),
                ("cargo nextest --version", None),
                ("cargo mutants --version", None),
            ];

            for (index, refusal) in probes.into_iter().enumerate() {
                let executor = Probes {
                    requests: RefCell::new(Vec::new()),
                    rustc: "rustc 1.98.1 (48a229cea 2026-09-01)\n",
                    refuses: Some(refusal),
                };

                let error = mutation_tool_versions(
                    &executor,
                    &PathBuf::from("/workspace"),
                    &[],
                    &Cancellation::new(),
                )
                .expect_err("the arranged process refusal must stop preflight");

                assert!(matches!(error, Error::Tooling { .. }));
                assert_eq!(executor.requests.into_inner().len(), index + 1);
            }
        }

        #[test]
        fn interruption_starts_no_real_probe_child() {
            let directory = tempdir().expect("the probe directory must build");
            let sentinel = directory.path().join("started");
            let arguments = vec![
                "-c".to_owned(),
                "printf started > \"$1\"; printf output".to_owned(),
                "probe".to_owned(),
                sentinel.display().to_string(),
            ];
            let expected_command = format!("sh {}", arguments.join(" "));
            let cancellation = Cancellation::new();
            cancellation.interrupt();

            let error = probe_with_capture(
                &ProcessExecutor,
                directory.path(),
                "sh",
                arguments,
                StdoutCapture::Diagnostic,
                &cancellation,
            )
            .expect_err("interruption must refuse the first real probe before start");

            let failure = pre_plan(error);
            assert_eq!(failure.cause(), PrePlanCancellationCause::Interrupt);
            assert_eq!(failure.request().rendered(), expected_command);
            assert!(failure.child().is_none());
            assert!(!sentinel.exists());
            let missing =
                fs::read(&sentinel).expect_err("the cancelled child must leave no sentinel bytes");
            assert_eq!(missing.kind(), io::ErrorKind::NotFound);
        }

        #[test]
        fn interruption_reaps_one_admitted_real_probe() {
            let directory = tempdir().expect("the probe directory must build");
            let admitted = directory.path().join("admitted");
            let arguments = vec![
                "-c".to_owned(),
                "printf admitted > \"$1\"; while :; do :; done".to_owned(),
                "probe".to_owned(),
                admitted.display().to_string(),
            ];
            let expected_command = format!("sh {}", arguments.join(" "));
            let cancellation = Cancellation::new();

            let error = thread::scope(|scope| {
                let execution = scope.spawn(|| {
                    probe_with_capture(
                        &ProcessExecutor,
                        directory.path(),
                        "sh",
                        arguments,
                        StdoutCapture::Diagnostic,
                        &cancellation,
                    )
                    .expect_err("interruption must stop the admitted probe")
                });
                while !admitted.exists() {
                    thread::yield_now();
                }
                cancellation.interrupt();
                execution.join().expect("the probe lifecycle must join")
            });

            let failure = pre_plan(error);
            assert_eq!(failure.cause(), PrePlanCancellationCause::Interrupt);
            assert_eq!(failure.request().rendered(), expected_command);
            let child = failure
                .child()
                .expect("admitted cancellation must retain the reaped child");
            assert!(matches!(child.completion, Completion::Failed { .. }));
        }

        #[test]
        fn carries_the_same_cancellation_through_every_pipeline_probe_family() {
            /// One exact pipeline-owned pre-plan probe family.
            enum ProbeFamily {
                /// Required tool versions.
                ToolVersions,
                /// Compiler host tuple.
                BuildConfiguration,
                /// Effective compiler configuration.
                EffectiveConfiguration,
                /// Structured test inventory.
                StructuredInventory,
            }

            let directory = PathBuf::from("/workspace");
            let owned = PathBuf::from("/owned");
            let cases = [
                (ProbeFamily::ToolVersions, "cargo --version"),
                (ProbeFamily::BuildConfiguration, "rustc --print host-tuple"),
                (
                    ProbeFamily::EffectiveConfiguration,
                    "cargo rustc --locked --profile test --target x86_64-unknown-linux-gnu --package alpha --lib -- --print cfg",
                ),
                (
                    ProbeFamily::StructuredInventory,
                    "cargo nextest list --workspace --message-format json --ignore-default-filter --config-file /owned/rust-test-isolator-nextest.toml --target-dir /owned/inventory --target x86_64-unknown-linux-gnu --cargo-profile test --locked",
                ),
            ];

            for (case, command) in cases {
                let executor = Probes {
                    requests: RefCell::new(Vec::new()),
                    rustc: "rustc 1.98.1 (48a229cea 2026-09-01)\n",
                    refuses: None,
                };
                let cancellation = Cancellation::new();
                cancellation.interrupt();
                let result = match case {
                    ProbeFamily::ToolVersions => preflight_tool_versions(
                        Mode::Test.into(),
                        &executor,
                        &directory,
                        &[],
                        &cancellation,
                    )
                    .map(|_versions| ()),
                    ProbeFamily::BuildConfiguration => {
                        build_configuration(&executor, &directory, &cancellation)
                            .map(|_configuration| ())
                    }
                    ProbeFamily::EffectiveConfiguration => {
                        let effective_root = AbsolutePath::parse("/owned")
                            .expect("the owned root fixture must parse");
                        configurations(
                            &executor,
                            &directory,
                            &effective_root,
                            &super::super::fixture_build_configuration(),
                            &[super::super::fixture_source_target()],
                            &cancellation,
                        )
                        .map(|_configurations| ())
                    }
                    ProbeFamily::StructuredInventory => {
                        let ChildRequest {
                            program,
                            arguments,
                            directory: request_directory,
                            environment,
                            stdout_capture,
                        } = inventory_request(
                            &directory,
                            &owned,
                            &super::super::fixture_build_configuration(),
                            None,
                        );
                        completed_probe_with_capture_environment(
                            &executor,
                            &request_directory,
                            &program,
                            arguments,
                            environment,
                            stdout_capture,
                            &cancellation,
                        )
                        .map(|_probe| ())
                    }
                };

                let failure = pre_plan(result.expect_err("pre-requested probes must refuse"));
                assert_eq!(failure.cause(), PrePlanCancellationCause::Interrupt);
                assert_eq!(failure.request().rendered(), command);
                assert!(failure.child().is_none());
                assert!(executor.requests.borrow().is_empty());
            }
        }

        #[test]
        fn preserves_each_prestart_cause_without_copying_evidence() {
            let causes = [
                (PrePlanCancellationCause::FailFast, Cancellation::new()),
                (PrePlanCancellationCause::Interrupt, Cancellation::new()),
                (PrePlanCancellationCause::Poisoned, Cancellation::new()),
            ];

            for (expected, cancellation) in causes {
                match expected {
                    PrePlanCancellationCause::FailFast => cancellation.request(),
                    PrePlanCancellationCause::Interrupt => cancellation.interrupt(),
                    PrePlanCancellationCause::Poisoned => {
                        materialize_cancellation_poison(&cancellation);
                    }
                }
                let executor = Probes {
                    requests: RefCell::new(Vec::new()),
                    rustc: "rustc 1.98.1 (48a229cea 2026-09-01)\n",
                    refuses: None,
                };

                let error = preflight_tool_versions(
                    Mode::Test.into(),
                    &executor,
                    &PathBuf::from("/workspace"),
                    &[],
                    &cancellation,
                )
                .expect_err("closed admission must refuse the first tool probe");

                assert_eq!(
                    error.to_string(),
                    format!("the pre-plan child cargo --version was cancelled after {expected}")
                );
                let failure = pre_plan(error);
                let shared = failure.clone();
                assert_eq!(failure.cause(), expected);
                assert_eq!(failure, shared);
                assert_eq!(failure.request().rendered(), "cargo --version");
                assert!(failure.child().is_none());
                assert!(executor.requests.borrow().is_empty());
            }
        }

        #[test]
        #[should_panic(expected = "cancelled child evidence requires closed cancellation")]
        fn rejects_open_cancellation_beside_cancelled_child_evidence() {
            let cancellation = Cancellation::new();
            cancellation.request();
            let request = ChildRequest {
                program: "probe".to_owned(),
                arguments: Vec::new(),
                directory: PathBuf::from("/workspace"),
                environment: Vec::new(),
                stdout_capture: StdoutCapture::Diagnostic,
            };
            let executor = Probes {
                requests: RefCell::new(Vec::new()),
                rustc: "unused",
                refuses: None,
            };
            let execution = execute_cancellable(&executor, &request, &cancellation)
                .expect("pre-start cancellation must complete");
            let ChildExecution::Cancelled(cancelled) = execution else {
                panic!("pre-start cancellation must retain exact evidence");
            };

            let _invalid = PrePlanCancellation::new(cancelled, CancellationSnapshot::Open);
        }

        #[test]
        fn retains_the_exact_mutation_tool_set() {
            let directory = PathBuf::from("/workspace");
            let executor = Probes {
                requests: RefCell::new(Vec::new()),
                rustc: "rustc 1.98.1 (48a229cea 2026-09-01)\n",
                refuses: None,
            };
            let expected_requests = vec![
                ChildRequest {
                    program: "cargo".to_owned(),
                    arguments: vec!["--version".to_owned()],
                    directory: directory.clone(),
                    environment: Vec::new(),
                    stdout_capture: StdoutCapture::Diagnostic,
                },
                ChildRequest {
                    program: "rustc".to_owned(),
                    arguments: vec!["--version".to_owned()],
                    directory: directory.clone(),
                    environment: Vec::new(),
                    stdout_capture: StdoutCapture::Diagnostic,
                },
                ChildRequest {
                    program: "cargo".to_owned(),
                    arguments: vec!["nextest".to_owned(), "--version".to_owned()],
                    directory: directory.clone(),
                    environment: Vec::new(),
                    stdout_capture: StdoutCapture::Diagnostic,
                },
                ChildRequest {
                    program: "cargo".to_owned(),
                    arguments: vec!["mutants".to_owned(), "--version".to_owned()],
                    directory: directory.clone(),
                    environment: Vec::new(),
                    stdout_capture: StdoutCapture::Diagnostic,
                },
            ];

            let versions = mutation_tool_versions(&executor, &directory, &[], &Cancellation::new())
                .expect("the exact mutation probes must build a table");

            assert_eq!(*executor.requests.borrow(), expected_requests);
            assert!(versions.exact(ToolName::Rustc).is_some());
            assert!(versions.exact(ToolName::CargoNextest).is_some());
            assert_eq!(
                versions.exact(ToolName::CargoMutants),
                Some(
                    &ToolProbe::parse(ToolName::CargoMutants, "cargo-mutants 27.1.0")
                        .expect("the expected cargo-mutants probe must parse")
                )
            );
        }
    }

    mod coverage_dispatch {
        use super::super::{
            CoverageDispatch, Error, ModeDispatch, coverage_dispatch, finish_coverage_attempt,
            finish_coverage_dispatch, prepared_coverage_dispatch,
        };
        use crate::adapters::coverage;
        use crate::cli::Mode;
        use crate::contracts::inventory::{SUPPORTED_RUNNER, parse};
        use crate::contracts::map::map_all;
        use crate::failure::FailureClass;
        use crate::git::blob::TreeSources;
        use crate::git::command::ProcessRunner;
        use crate::model::repository::{
            AbsolutePath, ObjectId, ToolName, ToolProbe, ToolVersions, Version,
        };
        use crate::model::task::JobLimit;
        use crate::plan::plan_coverage;
        use crate::process::{Cancellation, ProcessExecutor};
        use crate::scheduler::RunnerFailure;
        use core::num::NonZeroUsize;
        use std::path::PathBuf;

        /// The exact pinned tool evidence coverage planning requires.
        pub(super) fn versions() -> ToolVersions {
            ToolVersions::from_probes(vec![
                ToolProbe::parse(ToolName::Cargo, "cargo 1.98.1 (797e8a9bc 2026-08-05)")
                    .expect("the Cargo probe must parse"),
                ToolProbe::parse(
                    ToolName::CargoBranchCoverage,
                    "cargo 1.100.0-nightly (b2e9d5f9d 2026-09-02)",
                )
                .expect("the branch Cargo probe must parse"),
                ToolProbe::parse(ToolName::Rustc, "rustc 1.98.1 (48a229cea 2026-09-01)")
                    .expect("the compiler probe must parse"),
                ToolProbe::parse(
                    ToolName::CargoNextest,
                    "cargo-nextest 0.9.122 (14513ce84 2026-01-14)",
                )
                .expect("the runner probe must parse"),
                ToolProbe::parse(ToolName::CargoLlvmCov, "cargo-llvm-cov 0.8.7")
                    .expect("the coverage probe must parse"),
                ToolProbe::parse(
                    ToolName::RustcBranchCoverage,
                    "rustc 1.100.0-nightly (2e2b193f8 2026-09-02)",
                )
                .expect("the branch compiler probe must parse"),
            ])
            .expect("the tool table must build")
        }

        #[test]
        fn carries_an_empty_preprobed_plan_without_touching_tools() {
            let runner = Version::parse(SUPPORTED_RUNNER).expect("the runner version must parse");
            let inventory = parse(r#"{"test-count":0,"rust-suites":{}}"#, &runner)
                .expect("the empty inventory must parse");
            let contracts =
                map_all(&[], &[], &inventory).expect("empty targets must map no contracts");
            let jobs = JobLimit::new(NonZeroUsize::MIN).expect("one job must be valid");
            let plan = plan_coverage(&[], &contracts, &versions(), jobs, false)
                .expect("exact probes must seal the empty plan");
            let tree = ObjectId::parse("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
                .expect("the after tree must parse");
            let git = ProcessRunner::new(PathBuf::from("/unread-empty-plan"));
            let snapshot = TreeSources::new(&git, tree, tree);
            let workspace = AbsolutePath::parse("/workspace").expect("the workspace must parse");
            let owned = AbsolutePath::parse("/owned").expect("the owned root must parse");
            let expected = CoverageDispatch {
                after_tree: tree,
                tasks: Vec::new(),
                outcomes: Vec::new(),
                reports: Vec::new(),
            };

            let dispatch = coverage_dispatch(
                ProcessExecutor,
                &snapshot,
                &workspace,
                &owned,
                &super::super::fixture_build_configuration(),
                plan,
                &Cancellation::new(),
            )
            .expect("an empty coverage plan must dispatch without child work");

            assert_eq!(dispatch, expected);
        }

        #[test]
        fn refuses_an_unusable_completed_report_collection() {
            let tree = ObjectId::parse("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
                .expect("the after tree must parse");
            let failure = RunnerFailure::new(FailureClass::Internal, "poisoned reports");

            let error = finish_coverage_dispatch(tree, Vec::new(), Vec::new(), Err(failure))
                .expect_err("an unusable report collection must refuse dispatch");

            assert!(matches!(error, Error::CoverageReports { .. }));

            let attempt = finish_coverage_attempt(
                tree,
                Vec::new(),
                Vec::new(),
                Err(RunnerFailure::new(
                    FailureClass::Internal,
                    "poisoned reports",
                )),
            );
            assert!(matches!(
                attempt.dispatch,
                ModeDispatch::Refused {
                    mode: Mode::Coverage,
                    outcomes
                } if outcomes.is_empty()
            ));
            assert!(matches!(
                attempt.failure,
                Some(Error::CoverageReports { .. })
            ));
        }

        #[test]
        fn refuses_unprepared_coverage_inputs() {
            let preparation = Err(coverage::Error::InputPath {
                path: "relative".to_owned(),
                detail: "not absolute".to_owned(),
            });

            let error = prepared_coverage_dispatch(
                ProcessExecutor,
                Vec::new(),
                preparation,
                &Cancellation::new(),
            )
            .expect_err("unprepared coverage inputs must refuse dispatch");

            assert!(matches!(error, Error::Coverage { .. }));
        }
    }

    pub(super) mod verified_coverage {
        use super::super::{
            CapturedDiscovery, CleanupEvidence, CleanupRefusal, CleanupRetentionReason,
            DiscoveryContext, DispatchAttempt, Error, ModeAttempt, ModeDispatch,
            PrePlanCancellationCause, Request, ResolvedTargetSelection, RetainedCleanupRefusal,
            RunControl, RunFailure, before_report, build_configuration, cargo_configuration_inputs,
            changed_discovery_from_inputs, coverage_from_attempt, current_functions_from_inputs,
            current_inventory_from_inputs, discovered_for_run, dispatch_mode,
            fixture_source_target, mode_attempt_for_run, mode_summary, prepare_cargo_lockfile,
            render, selected_discovery_for_run, verified, verified_coverage, verified_for_run,
        };
        use super::coverage_dispatch::versions;
        use super::{CORRECT_CHANGE, LIBRARY, MANIFEST, ORIGINAL_BODY};
        use crate::adapters::nextest;
        use crate::cargo::configuration::InheritedEnvironment;
        use crate::cargo::metadata::Error as MetadataError;
        use crate::cli::Mode;
        use crate::contracts::inventory::{SUPPORTED_RUNNER, TestInventory, parse};
        use crate::discover::current::{
            Error as CurrentError, FunctionDisposition, FunctionSelection,
        };
        use crate::discover::targets::Error as TargetError;
        use crate::discover::targets::{Configurations, Discovery};
        use crate::evidence::{RunSelection, RunTermination};
        use crate::failure::{ExitStatus, FailureClass, InputStability};
        use crate::git::command::{
            Completion as GitCompletion, Error as GitError, ProcessRunner, Runner,
        };
        use crate::git::normalize::resolved_change;
        use crate::git::{postflight, snapshot};
        use crate::model::function::{
            CargoTarget, CfgActivity, ExplicitInputs, FunctionId, FunctionKey, Identifier,
            ModulePath, Owner, PackageName, SourceRange, TargetFunction, TargetKind, TargetName,
            TargetSet, TypePath, Visibility,
        };
        use crate::model::repository::{
            AbsolutePath, ObjectId, RepositoryPath, RepositorySnapshot, Subdirectory, ToolName,
            ToolProbe, ToolVersions, Version, fixture_cargo_execution_inputs,
        };
        use crate::model::selection::{FunctionQueries, FunctionQuery};
        use crate::model::selector::{ResolvedChange, Selector};
        use crate::model::task::{Capture, JobLimit, Observation};
        use crate::plan;
        use crate::process::{
            CancellableChildExecution, Cancellation, ChildRequest, ChildResult, Completion,
            Error as ProcessError, Executor, ProcessExecutor, REMOVED_VARIABLES,
            default_execute_cancellable,
        };
        use crate::scheduler::RunnerFailure;
        use crate::source::config::Configuration;
        use core::num::NonZeroUsize;
        use core::sync::atomic::{AtomicUsize, Ordering};
        use fixture_harness::scratch::Repo;
        use std::collections::BTreeSet;
        #[cfg(unix)]
        use std::fs;
        use std::io;
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt as _;
        use std::path::{Path, PathBuf};
        use std::sync::Arc;
        use tempfile::tempdir;

        /// A process boundary that refuses the metadata child before start.
        #[derive(Debug)]
        struct RefusingMetadata;

        /// One strict completed nextest inventory child.
        #[derive(Debug, Clone, Copy)]
        struct InventoryProcess {
            /// The exact structured inventory document.
            document: &'static str,
        }

        /// One inventory seam that records whether a runner child started.
        #[derive(Debug, Clone)]
        struct CountingInventoryProcess {
            /// The exact structured inventory document.
            document: &'static str,
            /// The number of runner children started.
            calls: Arc<AtomicUsize>,
        }

        /// An empty inventory for one changed target.
        const EMPTY_INVENTORY: &str = r#"{"test-count":0,"rust-suites":{}}"#;

        /// The complete contracts for the changed witness function.
        const CONTRACT_INVENTORY: &str = r#"{"test-count":2,"rust-suites":{"witness":{
            "package-name":"witness","binary-id":"witness",
            "binary-name":"witness","kind":"lib","status":"listed",
            "testcases":{
            "tests::double::doubles_two":{"ignored":false,
              "filter-match":{"status":"matches"}},
            "proptests::double::doubles_every_small_value":{"ignored":false,
              "filter-match":{"status":"matches"}}}}}}"#;

        #[expect(
            clippy::unwrap_in_result,
            reason = "the fixed in-memory fixture document and capture must be representable"
        )]
        impl Executor for InventoryProcess {
            fn execute(&self, _request: &ChildRequest) -> Result<ChildResult, ProcessError> {
                let total = self
                    .document
                    .len()
                    .try_into()
                    .expect("the inventory length must fit");
                Ok(ChildResult {
                    completion: Completion::Succeeded,
                    observation: Observation::captured(
                        Capture::new(self.document, total)
                            .expect("the inventory capture must build"),
                        Capture::empty(),
                    ),
                })
            }

            #[inline]
            fn execute_cancellable(
                &self,
                request: &ChildRequest,
                cancellation: &Cancellation,
            ) -> Result<CancellableChildExecution, ProcessError> {
                default_execute_cancellable(self, request, cancellation)
            }
        }

        #[expect(
            clippy::unwrap_in_result,
            reason = "the fixed in-memory fixture document and capture must be representable"
        )]
        impl Executor for CountingInventoryProcess {
            fn execute(&self, _request: &ChildRequest) -> Result<ChildResult, ProcessError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                let total = self
                    .document
                    .len()
                    .try_into()
                    .expect("the inventory length must fit");
                Ok(ChildResult {
                    completion: Completion::Succeeded,
                    observation: Observation::captured(
                        Capture::new(self.document, total)
                            .expect("the inventory capture must build"),
                        Capture::empty(),
                    ),
                })
            }

            #[inline]
            fn execute_cancellable(
                &self,
                request: &ChildRequest,
                cancellation: &Cancellation,
            ) -> Result<CancellableChildExecution, ProcessError> {
                default_execute_cancellable(self, request, cancellation)
            }
        }

        impl Executor for RefusingMetadata {
            fn execute(&self, request: &ChildRequest) -> Result<ChildResult, ProcessError> {
                Err(ProcessError::Spawn {
                    command: request.rendered(),
                    detail: "refused metadata".to_owned(),
                })
            }

            #[inline]
            fn execute_cancellable(
                &self,
                request: &ChildRequest,
                cancellation: &Cancellation,
            ) -> Result<CancellableChildExecution, ProcessError> {
                default_execute_cancellable(self, request, cancellation)
            }
        }

        /// One real repository boundary with source listing refused.
        #[derive(Debug)]
        struct RefusingSource<'runner>(&'runner ProcessRunner);

        #[expect(
            clippy::missing_trait_methods,
            reason = "the fixture intentionally retains the cancellable defaults"
        )]
        impl Runner for RefusingSource<'_> {
            fn run(&self, arguments: &[&str]) -> Result<GitCompletion, GitError> {
                if arguments.first() == Some(&"ls-tree") {
                    return Err(GitError::Spawn {
                        arguments: arguments
                            .iter()
                            .map(|argument| (*argument).to_owned())
                            .collect(),
                        detail: "source listing refused".to_owned(),
                    });
                }
                self.0.run(arguments)
            }

            fn run_with_index(
                &self,
                index_file: &Path,
                arguments: &[&str],
            ) -> Result<GitCompletion, GitError> {
                self.0.run_with_index(index_file, arguments)
            }
        }

        /// Runs one assertion against a real empty discovery and its
        /// exact captured after snapshot.
        pub(super) fn with_empty_discovery<T>(
            assertion: impl FnOnce(&CapturedDiscovery<'_>, &AbsolutePath) -> T,
        ) -> T {
            let repo = Repo::init().expect("the repository must initialize");
            repo.write_file("Cargo.toml", MANIFEST)
                .expect("the manifest must be written");
            repo.write_file("src/lib.rs", LIBRARY)
                .expect("the library must be written");
            repo.commit_all("Add the witness package")
                .expect("the commit must apply");
            repo.write_file("README.md", "changed documentation\n")
                .expect("the non-Rust change must be written");
            let git = ProcessRunner::new(repo.path().to_path_buf());
            let selector = Selector::parse("HEAD").expect("the selector must parse");
            let root = snapshot::root(&git).expect("the repository root must resolve");
            let inputs = snapshot::read(&git).expect("the repository inputs must read");
            let change =
                resolved_change(&git, &selector, inputs).expect("the non-Rust change must resolve");
            let captured = captured_fixture_discovery(&git, &change);
            assertion(&captured, &root)
        }

        /// Runs one assertion against a real changed function and its
        /// exact captured after snapshot.
        pub(super) fn with_changed_discovery<T>(
            assertion: impl FnOnce(&CapturedDiscovery<'_>, &AbsolutePath) -> T,
        ) -> T {
            let repo = Repo::init().expect("the repository must initialize");
            repo.write_file("Cargo.toml", MANIFEST)
                .expect("the manifest must be written");
            repo.write_file("src/lib.rs", LIBRARY)
                .expect("the library must be written");
            repo.commit_all("Add the witness package")
                .expect("the commit must apply");
            repo.write_file(
                "src/lib.rs",
                &LIBRARY.replace(ORIGINAL_BODY, CORRECT_CHANGE),
            )
            .expect("the Rust change must be written");
            let git = ProcessRunner::new(repo.path().to_path_buf());
            let selector = Selector::parse("HEAD").expect("the selector must parse");
            let root = snapshot::root(&git).expect("the repository root must resolve");
            let inputs = snapshot::read(&git).expect("the repository inputs must read");
            let change =
                resolved_change(&git, &selector, inputs).expect("the Rust change must resolve");
            let captured = captured_fixture_discovery(&git, &change);
            assertion(&captured, &root)
        }

        /// Discovers real Git source bytes under this fixture's fixed Cargo
        /// target and cfg. Downstream boundary tests do not acquire Cargo inputs;
        /// the public-run integration cases independently exercise that layer.
        fn captured_fixture_discovery<'runner>(
            git: &'runner ProcessRunner,
            change: &ResolvedChange,
        ) -> CapturedDiscovery<'runner> {
            let mut target = fixture_source_target();
            target.target.package =
                PackageName::parse("witness").expect("the fixture package must parse");
            target.target.name =
                TargetName::parse("witness").expect("the fixture target must parse");
            let configuration = Configuration::new(&["unix"], &[], &[])
                .expect("the fixture configuration must build");
            let configurations =
                Configurations::new(vec![(target.target.package.clone(), configuration)]);
            changed_discovery_from_inputs(git, change, &[target], &configurations)
                .expect("the fixture discovery must complete")
        }

        /// Establishes the shared lockfile required by lower-level Cargo
        /// dispatch helpers that deliberately bypass public run preparation.
        fn prepare_owned_lockfile(workspace: &AbsolutePath, owned: &AbsolutePath) {
            let directory = PathBuf::from(workspace.to_string());
            let environment = InheritedEnvironment::capture(&REMOVED_VARIABLES)
                .expect("the fixture environment must capture");
            let inputs = cargo_configuration_inputs(&directory, workspace, environment)
                .expect("the fixture Cargo inputs must capture");
            prepare_cargo_lockfile(
                &ProcessExecutor,
                &directory,
                owned,
                &inputs.configuration,
                &Cancellation::new(),
            )
            .expect("the fixture lockfile must prepare");
            nextest::prepare_isolated_configuration(&PathBuf::from(owned.to_string()))
                .expect("the fixture nextest configuration must prepare");
        }

        #[test]
        fn interruption_closes_metadata_before_discovery() {
            let repo = Repo::init().expect("the repository must initialize");
            repo.write_file("Cargo.toml", MANIFEST)
                .expect("the manifest must be written");
            repo.write_file("src/lib.rs", LIBRARY)
                .expect("the library must be written");
            repo.commit_all("Add the witness package")
                .expect("the commit must apply");
            repo.write_file("README.md", "changed documentation\n")
                .expect("the non-Rust change must be written");
            let git = ProcessRunner::new(repo.path().to_path_buf());
            let selector = Selector::parse("HEAD").expect("the selector must parse");
            let root = snapshot::root(&git).expect("the repository root must resolve");
            let owned_directory = tempdir().expect("the owned root must build");
            let owned = AbsolutePath::parse(&owned_directory.path().to_string_lossy())
                .expect("the owned root must parse");
            let inputs = snapshot::read(&git).expect("the repository inputs must read");
            let change = resolved_change(&git, &selector, inputs).expect("the change must resolve");
            let cancellation = Cancellation::new();
            cancellation.interrupt();

            let error = discovered_for_run(
                &git,
                &ProcessExecutor,
                repo.path(),
                DiscoveryContext::new(&root, &owned, &super::super::fixture_build_configuration()),
                &change,
                &cancellation,
            )
            .expect_err("interruption must close metadata admission");

            assert!(matches!(&error, RunFailure::BeforeReport(_)));
            let RunFailure::BeforeReport(failure) = error else {
                return;
            };
            let Error::PrePlanCancelled {
                failure: child_cancellation,
            } = &failure.primary
            else {
                return;
            };
            assert_eq!(
                child_cancellation.cause(),
                PrePlanCancellationCause::Interrupt
            );
            assert_eq!(
                child_cancellation.request().rendered(),
                "cargo metadata --format-version 1 --no-deps"
            );
            assert!(child_cancellation.child().is_none());
            let report = before_report(&request(Mode::Test), &failure, Vec::new())
                .expect("metadata cancellation evidence must compose");
            assert!(report.events.contains("\"stage\":\"metadata\""));
            assert!(report.events.contains("\"cause\":\"interrupt\""));
        }

        #[expect(
            clippy::panic,
            reason = "the strict source fixture rejects any foreign refusal shape"
        )]
        #[test]
        fn retains_a_source_reader_refusal_before_discovery_completes() {
            let repo = Repo::init().expect("the repository must initialize");
            repo.write_file("Cargo.toml", MANIFEST)
                .expect("the manifest must be written");
            repo.write_file("src/lib.rs", LIBRARY)
                .expect("the library must be written");
            repo.commit_all("Add the witness package")
                .expect("the commit must apply");
            repo.write_file(
                "src/lib.rs",
                &LIBRARY.replace(ORIGINAL_BODY, CORRECT_CHANGE),
            )
            .expect("the Rust change must be written");
            let git = ProcessRunner::new(repo.path().to_path_buf());
            let selector = Selector::parse("HEAD").expect("the selector must parse");
            let root = snapshot::root(&git).expect("the repository root must resolve");
            let owned_directory = tempdir().expect("the owned root must build");
            let owned = AbsolutePath::parse(&owned_directory.path().to_string_lossy())
                .expect("the owned root must parse");
            let inputs = snapshot::read(&git).expect("the repository inputs must read");
            let change =
                resolved_change(&git, &selector, inputs).expect("the Rust change must resolve");
            let build = super::super::fixture_build_configuration();
            prepare_owned_lockfile(&root, &owned);
            let refusing = RefusingSource(&git);

            let error = discovered_for_run(
                &refusing,
                &ProcessExecutor,
                repo.path(),
                DiscoveryContext::new(&root, &owned, &build),
                &change,
                &Cancellation::new(),
            )
            .expect_err("the source-reader refusal must stop discovery");

            let RunFailure::BeforeReport(failure) = error else {
                panic!("the source-reader refusal must remain taskless")
            };
            assert!(matches!(
                failure.primary,
                Error::Discovery { source }
                    if matches!(*source, TargetError::SourceRead { .. })
            ));
        }

        /// One package-scoped compiler configuration for the fixed current
        /// source target.
        fn current_configurations() -> Configurations {
            let target = fixture_source_target();
            let configuration = Configuration::new(&["unix"], &[], &[])
                .expect("the current configuration must build");
            Configurations::new(vec![(target.target.package, configuration)])
        }

        #[expect(
            clippy::panic,
            reason = "the strict source fixture rejects any foreign refusal shape"
        )]
        #[test]
        fn retains_a_current_source_reader_refusal_before_query_resolution() {
            let repo = Repo::init().expect("the repository must initialize");
            repo.write_file("Cargo.toml", MANIFEST)
                .expect("the manifest must be written");
            repo.write_file("src/lib.rs", LIBRARY)
                .expect("the library must be written");
            repo.commit_all("Add the witness package")
                .expect("the commit must apply");
            let git = ProcessRunner::new(repo.path().to_path_buf());
            let refusing = RefusingSource(&git);
            let tree = snapshot::checkout(&git).expect("the checkout must resolve");
            let queries = FunctionQueries::parse_queries(&["double".to_owned()])
                .expect("the exact query must parse");

            let error = current_functions_from_inputs(
                &refusing,
                tree,
                &[fixture_source_target()],
                &current_configurations(),
                &queries,
            )
            .expect_err("the source-reader refusal must stop current discovery");

            let RunFailure::BeforeReport(failure) = error else {
                panic!("the current source-reader refusal must remain taskless")
            };
            assert!(matches!(
                failure.primary,
                Error::CurrentDiscovery { source }
                    if matches!(*source, CurrentError::SourceRead { .. })
            ));
        }

        #[expect(
            clippy::panic,
            reason = "the strict module fixture rejects any foreign refusal shape"
        )]
        #[test]
        fn retains_a_current_module_refusal_before_query_resolution() {
            let repo = Repo::init().expect("the repository must initialize");
            repo.write_file("Cargo.toml", MANIFEST)
                .expect("the manifest must be written");
            repo.write_file(
                "src/lib.rs",
                "#[path = \"missing.rs\"]\nmod missing;\npub fn double(value: i32) -> i32 { value * 2 }\n",
            )
            .expect("the library must be written");
            repo.commit_all("Add the incomplete witness package")
                .expect("the commit must apply");
            let git = ProcessRunner::new(repo.path().to_path_buf());
            let tree = snapshot::checkout(&git).expect("the checkout must resolve");
            let queries = FunctionQueries::parse_queries(&["double".to_owned()])
                .expect("the exact query must parse");

            let error = current_functions_from_inputs(
                &git,
                tree,
                &[fixture_source_target()],
                &current_configurations(),
                &queries,
            )
            .expect_err("the missing module must stop current discovery");

            let RunFailure::BeforeReport(failure) = error else {
                panic!("the current module refusal must remain taskless")
            };
            assert!(matches!(failure.primary, Error::Workspace { .. }));
        }

        #[test]
        fn retains_a_metadata_process_refusal_before_discovery() {
            let repo = Repo::init().expect("the repository must initialize");
            repo.write_file("Cargo.toml", MANIFEST)
                .expect("the manifest must be written");
            repo.write_file("src/lib.rs", LIBRARY)
                .expect("the library must be written");
            repo.commit_all("Add the witness package")
                .expect("the commit must apply");
            repo.write_file("README.md", "changed documentation\n")
                .expect("the non-Rust change must be written");
            let git = ProcessRunner::new(repo.path().to_path_buf());
            let selector = Selector::parse("HEAD").expect("the selector must parse");
            let root = snapshot::root(&git).expect("the repository root must resolve");
            let owned_directory = tempdir().expect("the owned root must build");
            let owned = AbsolutePath::parse(&owned_directory.path().to_string_lossy())
                .expect("the owned root must parse");
            let inputs = snapshot::read(&git).expect("the repository inputs must read");
            let change = resolved_change(&git, &selector, inputs).expect("the change must resolve");
            repo.write_file("Cargo.toml", "not valid TOML\n")
                .expect("the malformed manifest must be written");

            let error = discovered_for_run(
                &git,
                &ProcessExecutor,
                repo.path(),
                DiscoveryContext::new(&root, &owned, &super::super::fixture_build_configuration()),
                &change,
                &Cancellation::new(),
            )
            .expect_err("a metadata process refusal must stop discovery");

            assert!(matches!(&error, RunFailure::BeforeReport(_)));
            let RunFailure::BeforeReport(failure) = error else {
                return;
            };
            assert!(matches!(failure.primary, Error::Workspace { .. }));
            let report = before_report(&request(Mode::Test), &failure, Vec::new())
                .expect("the metadata refusal evidence must compose");
            assert!(report.events.contains("\"stage\":\"metadata\""));
        }

        #[test]
        fn retains_an_unstarted_metadata_refusal_without_child_evidence() {
            let repo = Repo::init().expect("the repository must initialize");
            repo.write_file("Cargo.toml", MANIFEST)
                .expect("the manifest must be written");
            repo.write_file("src/lib.rs", LIBRARY)
                .expect("the library must be written");
            repo.commit_all("Add the witness package")
                .expect("the commit must apply");
            repo.write_file("README.md", "changed documentation\n")
                .expect("the non-Rust change must be written");
            let git = ProcessRunner::new(repo.path().to_path_buf());
            let selector = Selector::parse("HEAD").expect("the selector must parse");
            let root = snapshot::root(&git).expect("the repository root must resolve");
            let owned_directory = tempdir().expect("the owned root must build");
            let owned = AbsolutePath::parse(&owned_directory.path().to_string_lossy())
                .expect("the owned root must parse");
            let inputs = snapshot::read(&git).expect("the repository inputs must read");
            let change = resolved_change(&git, &selector, inputs).expect("the change must resolve");

            let error = selected_discovery_for_run(
                &git,
                &RefusingMetadata,
                repo.path(),
                DiscoveryContext::new(&root, &owned, &super::super::fixture_build_configuration()),
                inputs.checkout(),
                ResolvedTargetSelection::Change { selector, change },
                &Cancellation::new(),
            )
            .expect_err("an unstarted metadata child must stop discovery");

            let RunFailure::BeforeReport(failure) = error else {
                return;
            };
            assert!(matches!(
                &failure.primary,
                Error::Workspace {
                    source: MetadataError::Child { .. }
                }
            ));
            let report = before_report(&request(Mode::Test), &failure, Vec::new())
                .expect("the metadata spawn refusal evidence must compose");
            let event: serde_json::Value = serde_json::from_str(report.events.trim())
                .expect("the taskless metadata refusal must parse");
            assert_eq!(
                event
                    .pointer("/failure/kind")
                    .and_then(serde_json::Value::as_str),
                Some("refusal")
            );
            assert_eq!(
                event
                    .pointer("/failure/stage")
                    .and_then(serde_json::Value::as_str),
                Some("metadata")
            );
        }

        #[test]
        fn exhaustive_selection_retains_a_current_inventory_refusal() {
            let repo = Repo::init().expect("the repository must initialize");
            repo.write_file(
                "Cargo.toml",
                "[package]\n\
                 name = \"witness\"\n\
                 version = \"0.1.0\"\n\
                 edition = \"2021\"\n\
                 \n\
                 [lib]\n\
                 path = \"src/main.rs\"\n\
                 \n\
                 [[bin]]\n\
                 name = \"witness\"\n\
                 path = \"src/main.rs\"\n",
            )
            .expect("the manifest must be written");
            repo.write_file("src/main.rs", "pub fn main() {}\n")
                .expect("the shared source must be written");
            repo.write_file(
                "Cargo.lock",
                "version = 4\n\n[[package]]\nname = \"witness\"\nversion = \"0.1.0\"\n",
            )
            .expect("the lockfile must be written");
            repo.commit_all("Add ambiguous source owners")
                .expect("the ambiguous source commit must apply");
            let git = ProcessRunner::new(repo.path().to_path_buf());
            let inputs = snapshot::read(&git).expect("the snapshot must read");
            let root = snapshot::root(&git).expect("the repository root must resolve");
            let owned_directory = tempdir().expect("the owned root must build");
            fs::copy(
                repo.path().join("Cargo.lock"),
                owned_directory.path().join("Cargo.lock"),
            )
            .expect("the owned lockfile must be seeded");
            let owned = AbsolutePath::parse(&owned_directory.path().to_string_lossy())
                .expect("the owned root must parse");
            let build = build_configuration(&ProcessExecutor, repo.path(), &Cancellation::new())
                .expect("the host configuration must resolve");

            let error = selected_discovery_for_run(
                &git,
                &ProcessExecutor,
                repo.path(),
                DiscoveryContext::new(&root, &owned, &build),
                inputs.checkout(),
                ResolvedTargetSelection::AllFunctions,
                &Cancellation::new(),
            )
            .expect_err("the ambiguous inventory must refuse exhaustive selection");

            assert!(matches!(error, RunFailure::BeforeReport(_)));
        }

        #[test]
        fn exhaustive_selection_retains_a_selection_refusal() {
            let repo = Repo::init().expect("the repository must initialize");
            repo.write_file("Cargo.toml", MANIFEST)
                .expect("the manifest must be written");
            repo.write_file("src/lib.rs", "pub fn caf\u{e9}() {}\n")
                .expect("the unsupported source must be written");
            repo.commit_all("Add unsupported source")
                .expect("the unsupported source commit must apply");
            let git = ProcessRunner::new(repo.path().to_path_buf());
            let inputs = snapshot::read(&git).expect("the repository inputs must read");
            let root = snapshot::root(&git).expect("the repository root must resolve");
            let owned_directory = tempdir().expect("the owned root must build");
            let owned = AbsolutePath::parse(&owned_directory.path().to_string_lossy())
                .expect("the owned root must parse");

            let error = selected_discovery_for_run(
                &git,
                &ProcessExecutor,
                repo.path(),
                DiscoveryContext::new(&root, &owned, &super::super::fixture_build_configuration()),
                inputs.checkout(),
                ResolvedTargetSelection::AllFunctions,
                &Cancellation::new(),
            )
            .expect_err("the unsupported identity must refuse exhaustive selection");

            assert!(matches!(error, RunFailure::BeforeReport(_)));
        }

        #[test]
        fn exhaustive_selection_accepts_a_complete_current_inventory() {
            let repo = Repo::init().expect("the repository must initialize");
            repo.write_file("Cargo.toml", MANIFEST)
                .expect("the manifest must be written");
            repo.write_file("src/lib.rs", LIBRARY)
                .expect("the source must be written");
            repo.write_file(
                "Cargo.lock",
                "# This file is automatically @generated by Cargo.\n\
                 # It is not intended for manual editing.\n\
                 version = 4\n\
                 \n\
                 [[package]]\n\
                 name = \"witness\"\n\
                 version = \"0.1.0\"\n",
            )
            .expect("the lockfile must be written");
            repo.commit_all("Add source")
                .expect("the source commit must apply");
            let git = ProcessRunner::new(repo.path().to_path_buf());
            let inputs = snapshot::read(&git).expect("the repository inputs must read");
            let root = snapshot::root(&git).expect("the repository root must resolve");
            let owned_directory = tempdir().expect("the owned root must build");
            fs::copy(
                repo.path().join("Cargo.lock"),
                owned_directory.path().join("Cargo.lock"),
            )
            .expect("the owned lockfile must be seeded");
            let owned = AbsolutePath::parse(&owned_directory.path().to_string_lossy())
                .expect("the owned root must parse");

            let (_, selection) = selected_discovery_for_run(
                &git,
                &ProcessExecutor,
                repo.path(),
                DiscoveryContext::new(&root, &owned, &super::super::fixture_build_configuration()),
                inputs.checkout(),
                ResolvedTargetSelection::AllFunctions,
                &Cancellation::new(),
            )
            .expect("the complete inventory must select");

            assert!(matches!(selection, RunSelection::AllFunctions { .. }));
        }

        #[test]
        fn current_inventory_refuses_ambiguous_source_owners() {
            let repo = Repo::init().expect("the repository must initialize");
            repo.write_file("Cargo.toml", MANIFEST)
                .expect("the manifest must be written");
            repo.write_file("src/lib.rs", LIBRARY)
                .expect("the source must be written");
            repo.commit_all("Add source")
                .expect("the source commit must apply");
            let git = ProcessRunner::new(repo.path().to_path_buf());
            let checkout = snapshot::read(&git)
                .expect("the repository inputs must read")
                .checkout();

            let first = fixture_source_target();
            let mut second = first.clone();
            second.target.name = TargetName::parse("second").expect("the target name must parse");
            let error = current_inventory_from_inputs(
                &git,
                checkout,
                &[first, second],
                &current_configurations(),
            )
            .expect_err("ambiguous source owners must refuse inventory");

            assert!(matches!(error, RunFailure::BeforeReport(_)));
        }

        /// An empty inventory for an empty target selection.
        pub(super) fn inventory() -> TestInventory {
            let runner = Version::parse(SUPPORTED_RUNNER).expect("the runner version must parse");
            parse(EMPTY_INVENTORY, &runner).expect("the empty inventory must parse")
        }

        /// The complete contracts for the changed witness function.
        pub(super) fn contract_inventory() -> TestInventory {
            let runner = Version::parse(SUPPORTED_RUNNER).expect("the runner version must parse");
            parse(CONTRACT_INVENTORY, &runner).expect("the contract inventory must parse")
        }

        /// A tool table deliberately missing both coverage probes.
        fn incomplete_versions() -> ToolVersions {
            ToolVersions::from_probes(vec![
                ToolProbe::parse(ToolName::Cargo, "cargo 1.98.1 (797e8a9bc 2026-08-05)")
                    .expect("the Cargo probe must parse"),
                ToolProbe::parse(ToolName::Rustc, "rustc 1.98.1 (48a229cea 2026-09-01)")
                    .expect("the compiler probe must parse"),
                ToolProbe::parse(
                    ToolName::CargoNextest,
                    "cargo-nextest 0.9.122 (14513ce84 2026-01-14)",
                )
                .expect("the runner probe must parse"),
            ])
            .expect("the incomplete tool table must build")
        }

        /// Coverage planning options independent of probing or output.
        fn request(mode: Mode) -> Request {
            Request {
                selector: Some("HEAD".to_owned()),
                functions: Vec::new(),
                all_functions: false,
                mode: mode.into(),
                jobs: JobLimit::new(NonZeroUsize::MIN).expect("one job must be valid"),
                fail_fast: false,
                verbose: false,
            }
        }

        /// One public method key whose owner projects to the named test module.
        fn owner_key(owner: &str) -> FunctionKey {
            FunctionKey {
                target: CargoTarget {
                    package: PackageName::parse("witness").expect("the package must parse"),
                    name: TargetName::parse("witness").expect("the target must parse"),
                    kind: TargetKind::Library,
                },
                module_path: ModulePath::default(),
                owner: Owner::Inherent {
                    type_path: TypePath::parse(owner).expect("the type path must parse"),
                },
                name: Identifier::parse("parse").expect("the function name must parse"),
            }
        }

        /// One selected method whose unselected sibling normalizes to the same prefix.
        fn case_colliding_discovery() -> Discovery {
            let selected = owner_key("Url");
            let target = TargetFunction::new(
                FunctionId {
                    key: selected.clone(),
                    file: RepositoryPath::parse("src/lib.rs").expect("the path must parse"),
                    span: SourceRange::new(0, 32).expect("the span must build"),
                },
                Visibility::PublicContract,
                ExplicitInputs::Present,
                &CfgActivity::Active,
            )
            .expect("the active function must become a target");
            Discovery::from_current(
                TargetSet::new(vec![target]).expect("the target set must build"),
                [selected, owner_key("URL")]
                    .map(|key| (key, Visibility::PublicContract, ExplicitInputs::Present))
                    .into(),
            )
        }

        /// One selected free function whose namespace is an ancestor of an
        /// unselected method namespace.
        fn ancestor_colliding_discovery() -> Discovery {
            let method = owner_key("Url");
            let selected = FunctionKey {
                owner: Owner::Free,
                name: Identifier::parse("url").expect("the function name must parse"),
                ..method.clone()
            };
            let target = TargetFunction::new(
                FunctionId {
                    key: selected.clone(),
                    file: RepositoryPath::parse("src/lib.rs").expect("the path must parse"),
                    span: SourceRange::new(0, 32).expect("the span must build"),
                },
                Visibility::PublicContract,
                ExplicitInputs::Present,
                &CfgActivity::Active,
            )
            .expect("the active function must become a target");
            Discovery::from_current(
                TargetSet::new(vec![target]).expect("the target set must build"),
                [selected, method]
                    .map(|key| (key, Visibility::PublicContract, ExplicitInputs::Present))
                    .into(),
            )
        }

        #[test]
        fn refuses_a_static_namespace_collision_before_inventory() {
            let calls = Arc::new(AtomicUsize::new(0));
            let executor = CountingInventoryProcess {
                document: EMPTY_INVENTORY,
                calls: Arc::clone(&calls),
            };
            let error = verified_for_run(
                executor,
                Path::new("/workspace"),
                Path::new("/owned"),
                &case_colliding_discovery(),
                super::super::CargoExecutionContext::new(
                    &versions(),
                    &super::super::fixture_build_configuration(),
                ),
                &request(Mode::Test),
                &Cancellation::new(),
            )
            .expect_err("a statically colliding namespace must refuse");

            let primary = error.into_primary();
            let rendering = primary.to_string();
            assert!(matches!(primary, Error::Contracts { .. }));
            assert!(
                rendering.contains("tests::url::parse")
                    && rendering.contains("Url::parse")
                    && rendering.contains("URL::parse"),
                "the collision must name the prefix and both identities: {rendering}"
            );
            assert_eq!(
                calls.load(Ordering::SeqCst),
                0,
                "contract namespace preflight must precede inventory"
            );
        }

        #[test]
        fn refuses_an_ancestor_namespace_collision_before_inventory() {
            let calls = Arc::new(AtomicUsize::new(0));
            let executor = CountingInventoryProcess {
                document: EMPTY_INVENTORY,
                calls: Arc::clone(&calls),
            };
            let error = verified_for_run(
                executor,
                Path::new("/workspace"),
                Path::new("/owned"),
                &ancestor_colliding_discovery(),
                super::super::CargoExecutionContext::new(
                    &versions(),
                    &super::super::fixture_build_configuration(),
                ),
                &request(Mode::Test),
                &Cancellation::new(),
            )
            .expect_err("an ancestor namespace collision must refuse");

            let primary = error.into_primary();
            let rendering = primary.to_string();
            assert!(matches!(primary, Error::Contracts { .. }));
            assert!(
                rendering.contains("tests::url")
                    && rendering.contains("tests::url::parse")
                    && rendering.contains("projected by url, Url::parse"),
                "the collision must name both prefixes and identities: {rendering}"
            );
            assert_eq!(
                calls.load(Ordering::SeqCst),
                0,
                "contract namespace preflight must precede inventory"
            );
        }

        /// One structured summary snapshot around the captured tree.
        pub(super) fn summary_snapshot(
            root: &AbsolutePath,
            checkout: ObjectId,
            owned: &AbsolutePath,
        ) -> RepositorySnapshot {
            let directory = PathBuf::from(root.to_string());
            let build = build_configuration(&ProcessExecutor, &directory, &Cancellation::new())
                .expect("the fixture host configuration must probe");
            RepositorySnapshot::new(
                root.clone(),
                checkout,
                checkout,
                Subdirectory::Root,
                build,
                fixture_cargo_execution_inputs(),
                BTreeSet::from([owned.clone()]),
                versions(),
            )
            .expect("the summary snapshot must build")
        }

        #[test]
        fn preserves_the_captured_tree_and_exact_empty_plan() {
            with_empty_discovery(|captured, root| {
                let owned = AbsolutePath::parse("/owned").expect("the owned root must parse");

                let dispatch = verified_coverage(
                    ProcessExecutor,
                    captured,
                    &inventory(),
                    super::super::CargoExecutionContext::new(
                        &versions(),
                        &super::super::fixture_build_configuration(),
                    ),
                    root,
                    &owned,
                    RunControl::new(&request(Mode::Coverage), &Cancellation::new()),
                )
                .expect("exact pre-probed inputs must dispatch");

                assert_eq!(dispatch.after_tree, captured.snapshot().after_tree());
                assert!(dispatch.tasks.is_empty());
                assert!(dispatch.outcomes.is_empty());
                assert!(dispatch.reports.is_empty());
            });
        }

        #[test]
        fn preserves_a_typed_planning_refusal() {
            with_empty_discovery(|captured, root| {
                let owned = AbsolutePath::parse("/owned").expect("the owned root must parse");

                let error = verified_coverage(
                    ProcessExecutor,
                    captured,
                    &inventory(),
                    super::super::CargoExecutionContext::new(
                        &incomplete_versions(),
                        &super::super::fixture_build_configuration(),
                    ),
                    root,
                    &owned,
                    RunControl::new(&request(Mode::Coverage), &Cancellation::new()),
                )
                .expect_err("missing coverage probes must refuse planning");

                assert!(matches!(
                    error,
                    Error::Plan {
                        source: plan::Error::Runner { .. }
                    }
                ));
            });
        }

        #[test]
        fn refuses_an_unmapped_target_before_planning() {
            with_changed_discovery(|captured, root| {
                let owned = AbsolutePath::parse("/owned").expect("the owned root must parse");

                let error = verified_coverage(
                    ProcessExecutor,
                    captured,
                    &inventory(),
                    super::super::CargoExecutionContext::new(
                        &versions(),
                        &super::super::fixture_build_configuration(),
                    ),
                    root,
                    &owned,
                    RunControl::new(&request(Mode::Coverage), &Cancellation::new()),
                )
                .expect_err("an unmapped target must refuse coverage planning");

                assert!(matches!(error, Error::Contracts { .. }));
            });
        }

        #[test]
        fn retains_the_completed_inventory_for_a_coverage_contract_refusal() {
            with_changed_discovery(|captured, root| {
                let owned = AbsolutePath::parse("/owned").expect("the owned root must parse");

                let snapshot = summary_snapshot(root, captured.snapshot().after_tree(), &owned);
                let configuration = snapshot.build_configuration().clone();

                let error = mode_attempt_for_run(
                    InventoryProcess {
                        document: EMPTY_INVENTORY,
                    },
                    captured,
                    super::super::CargoExecutionContext::new(&versions(), &configuration),
                    root,
                    &owned,
                    snapshot,
                    Mode::Coverage,
                    RunControl::new(&request(Mode::Coverage), &Cancellation::new()),
                )
                .expect_err("an unmapped target must retain its coverage inventory child");

                assert!(matches!(&error, RunFailure::BeforeReport(_)));
                let RunFailure::BeforeReport(failure) = error else {
                    return;
                };
                let report = before_report(&request(Mode::Coverage), &failure, Vec::new())
                    .expect("the coverage contract refusal must compose");
                let event: serde_json::Value = serde_json::from_str(report.events.trim())
                    .expect("the coverage contract event must parse");
                assert!(matches!(failure.primary, Error::Contracts { .. }));
                let observed = ["/failure/stage", "/failure/kind"]
                    .map(|pointer| event.pointer(pointer).and_then(serde_json::Value::as_str));
                assert_eq!(observed, [Some("contract_mapping"), Some("child_refusal")]);
            });
        }

        #[test]
        fn retains_the_completed_inventory_for_a_test_contract_refusal() {
            with_changed_discovery(|captured, root| {
                let owned = Path::new("/owned");
                let root_text = root.to_string();

                let error = verified_for_run(
                    InventoryProcess {
                        document: EMPTY_INVENTORY,
                    },
                    Path::new(&root_text),
                    owned,
                    captured.discovery(),
                    super::super::CargoExecutionContext::new(
                        &versions(),
                        &super::super::fixture_build_configuration(),
                    ),
                    &request(Mode::Test),
                    &Cancellation::new(),
                )
                .expect_err("an unmapped target must retain its test inventory child");

                assert!(matches!(&error, RunFailure::BeforeReport(_)));
                let RunFailure::BeforeReport(failure) = error else {
                    return;
                };
                let report = before_report(&request(Mode::Test), &failure, Vec::new())
                    .expect("the test contract refusal must compose");
                let event: serde_json::Value = serde_json::from_str(report.events.trim())
                    .expect("the test contract event must parse");
                assert!(matches!(failure.primary, Error::Contracts { .. }));
                let observed = ["/failure/stage", "/failure/kind"]
                    .map(|pointer| event.pointer(pointer).and_then(serde_json::Value::as_str));
                assert_eq!(observed, [Some("contract_mapping"), Some("child_refusal")]);
            });
        }

        #[test]
        fn routes_a_post_inventory_test_plan_refusal_without_child_evidence() {
            with_changed_discovery(|captured, root| {
                let root_text = root.to_string();
                let versions = ToolVersions::from_probes(vec![
                    ToolProbe::parse(ToolName::Rustc, "rustc 1.98.1 (48a229cea 2026-09-01)")
                        .expect("the compiler probe must parse"),
                    ToolProbe::parse(
                        ToolName::CargoNextest,
                        "cargo-nextest 0.9.122 (14513ce84 2026-01-14)",
                    )
                    .expect("the runner probe must parse"),
                ])
                .expect("the incomplete tool table must build");

                let error = verified_for_run(
                    InventoryProcess {
                        document: CONTRACT_INVENTORY,
                    },
                    Path::new(&root_text),
                    Path::new("/owned"),
                    captured.discovery(),
                    super::super::CargoExecutionContext::new(
                        &versions,
                        &super::super::fixture_build_configuration(),
                    ),
                    &request(Mode::Test),
                    &Cancellation::new(),
                )
                .expect_err("an incomplete tool table must refuse after inventory");

                assert!(matches!(&error, RunFailure::BeforeReport(_)));
                let RunFailure::BeforeReport(failure) = error else {
                    return;
                };
                let report = before_report(&request(Mode::Test), &failure, Vec::new())
                    .expect("the test planning refusal must compose");
                let event: serde_json::Value = serde_json::from_str(report.events.trim())
                    .expect("the test planning event must parse");
                assert!(matches!(failure.primary, Error::Plan { .. }));
                let observed = ["/failure/stage", "/failure/kind"]
                    .map(|pointer| event.pointer(pointer).and_then(serde_json::Value::as_str));
                assert_eq!(observed, [Some("planning"), Some("refusal")]);
            });
        }

        #[test]
        fn refuses_invalid_execution_topology_before_starting_a_child() {
            with_changed_discovery(|captured, root| {
                let error = verified_coverage(
                    ProcessExecutor,
                    captured,
                    &contract_inventory(),
                    super::super::CargoExecutionContext::new(
                        &versions(),
                        &super::super::fixture_build_configuration(),
                    ),
                    root,
                    root,
                    RunControl::new(&request(Mode::Coverage), &Cancellation::new()),
                )
                .expect_err("repository-internal artifacts must refuse dispatch");

                assert!(matches!(error, Error::Coverage { .. }));
            });
        }

        #[test]
        fn dispatches_test_outcomes_from_the_captured_discovery() {
            with_empty_discovery(|captured, root| {
                let owned = AbsolutePath::parse("/owned").expect("the owned root must parse");

                let dispatch = dispatch_mode(
                    ProcessExecutor,
                    captured,
                    &inventory(),
                    super::super::CargoExecutionContext::new(
                        &versions(),
                        &super::super::fixture_build_configuration(),
                    ),
                    root,
                    &owned,
                    RunControl::new(&request(Mode::Test), &Cancellation::new()),
                )
                .expect("the empty test plan must dispatch");

                assert!(matches!(&dispatch, ModeDispatch::Test(outcomes) if outcomes.is_empty()));
                assert!(dispatch.outcomes().is_empty());

                let summarized = mode_summary(
                    ProcessExecutor,
                    captured,
                    &versions(),
                    root,
                    &owned,
                    summary_snapshot(root, captured.snapshot().after_tree(), &owned),
                    RunControl::new(&request(Mode::Test), &Cancellation::new()),
                )
                .expect("the empty test summary must prepare");
                let (summary, human) = summarized.into_render_parts();

                assert_eq!(summary.mode(), Mode::Test);
                assert_eq!(summary.count(), 0);
                assert!(human.is_empty());
            });
        }

        #[test]
        fn refuses_a_completed_coverage_attempt_with_the_wrong_mode() {
            let error =
                coverage_from_attempt(DispatchAttempt::completed(ModeDispatch::Test(Vec::new())))
                    .expect_err("a test dispatch cannot become a coverage projection");

            assert_eq!(
                error,
                Error::Tooling {
                    detail: "a completed coverage attempt carried the wrong mode".to_owned()
                }
            );
        }

        #[test]
        fn preserves_a_combined_mutation_execution_refusal_after_cleanup() {
            use super::super::{CoverageDispatch, finalize_terminal_report, render_combined};

            with_empty_discovery(|captured, root| {
                let owned = AbsolutePath::parse("/owned").expect("the owned root must parse");
                let snapshot = summary_snapshot(root, captured.snapshot().after_tree(), &owned);
                let coverage = ModeAttempt::new(
                    snapshot.clone(),
                    DispatchAttempt::completed(ModeDispatch::Coverage(CoverageDispatch {
                        after_tree: captured.snapshot().after_tree(),
                        tasks: Vec::new(),
                        outcomes: Vec::new(),
                        reports: Vec::new(),
                    })),
                )
                .expect("the completed coverage phase must summarize");
                let mutation = ModeAttempt::new(
                    snapshot,
                    DispatchAttempt::refused(
                        Mode::Mutation,
                        Vec::new(),
                        Error::MutationReports {
                            source: RunnerFailure::new(
                                FailureClass::Internal,
                                "mutation report collection refused",
                            ),
                        },
                    ),
                )
                .expect("the refused mutation phase must summarize");
                let expected = mutation.failure.clone();
                let selector = Selector::parse("HEAD").expect("the selector must parse");
                let removed = CleanupEvidence::Removed {
                    path: PathBuf::from("/removed"),
                };

                let rendered = render_combined(
                    &RunSelection::change(selector),
                    &request(Mode::Coverage),
                    captured.discovery(),
                    coverage,
                    Some(Box::new(mutation)),
                    None,
                    None,
                    Ok(InputStability::Stable),
                    &removed,
                    RunTermination::Completed,
                );
                let error = finalize_terminal_report(removed, rendered)
                    .expect_err("the mutation execution refusal must survive successful cleanup");

                assert!(matches!(error, Error::ReportedRunFailure { failure }
                    if failure.execution == expected
                        && failure.postflight.is_none()
                        && failure.report.status == ExitStatus::Failed(FailureClass::Internal)));
            });
        }

        #[test]
        fn renders_additive_v5_phases_from_a_refused_attempt() {
            with_empty_discovery(|captured, root| {
                let owned = AbsolutePath::parse("/owned").expect("the owned root must parse");
                let snapshot = summary_snapshot(root, captured.snapshot().after_tree(), &owned);
                let refused = || {
                    let attempt = DispatchAttempt::refused(
                        Mode::Coverage,
                        Vec::new(),
                        Error::CoverageReports {
                            source: RunnerFailure::new(
                                FailureClass::Internal,
                                "coverage report collection refused",
                            ),
                        },
                    );
                    assert!(attempt.dispatch.outcomes().is_empty());
                    ModeAttempt::new(snapshot.clone(), attempt)
                        .expect("the refused empty plan must summarize")
                };
                let selector = Selector::parse("HEAD").expect("the selector must parse");
                let removed = CleanupEvidence::Removed {
                    path: PathBuf::from("/removed"),
                };

                let execution_only = render(
                    &RunSelection::change(selector.clone()),
                    &request(Mode::Coverage),
                    captured.discovery(),
                    refused(),
                    Ok(InputStability::Stable),
                    &removed,
                    RunTermination::Completed,
                );

                assert_eq!(
                    execution_only.report.status,
                    ExitStatus::Failed(FailureClass::Internal)
                );
                assert!(
                    execution_only
                        .report
                        .events
                        .contains("\"execution\":{\"failure\""),
                    "{}",
                    execution_only.report.events
                );
                assert!(
                    execution_only
                        .report
                        .events
                        .contains("\"postflight\":{\"state\":\"stable\"}")
                );

                let unverified = CleanupEvidence::Unverified {
                    refusal: CleanupRefusal::from_error(&io::Error::new(
                        io::ErrorKind::NotFound,
                        "the root disappeared",
                    )),
                    reason: CleanupRetentionReason::Missing,
                };
                let combined = render(
                    &RunSelection::change(selector),
                    &request(Mode::Coverage),
                    captured.discovery(),
                    refused(),
                    Err(postflight::Error::Snapshot {
                        source: snapshot::Error::Unresolvable { expression: "HEAD" },
                    }),
                    &unverified,
                    RunTermination::Indeterminate,
                );

                assert_eq!(
                    combined.report.status,
                    ExitStatus::Failed(FailureClass::Internal)
                );
                assert!(
                    combined
                        .report
                        .events
                        .contains("\"postflight\":{\"failure\"")
                );
                assert!(combined.report.events.contains("\"cleanup\":{\"failure\""));
                assert!(
                    combined
                        .report
                        .events
                        .contains("\"termination\":\"indeterminate\"")
                );
            });
        }

        #[test]
        fn renders_every_selection_and_retained_cleanup_shape() {
            with_changed_discovery(|captured, root| {
                let owned = AbsolutePath::parse("/owned").expect("the owned root must parse");
                let snapshot = summary_snapshot(root, captured.snapshot().after_tree(), &owned);
                let refused = || {
                    let attempt = DispatchAttempt::refused(
                        Mode::Coverage,
                        Vec::new(),
                        Error::CoverageReports {
                            source: RunnerFailure::new(
                                FailureClass::Internal,
                                "coverage report collection refused",
                            ),
                        },
                    );
                    ModeAttempt::new(snapshot.clone(), attempt)
                        .expect("the refused empty plan must summarize")
                };
                let target = captured
                    .discovery()
                    .targets()
                    .targets()
                    .next()
                    .expect("the changed discovery must contain one target")
                    .clone();
                let functions = FunctionSelection::for_test(
                    captured.discovery().clone(),
                    vec![(
                        FunctionQuery::parse_query("double")
                            .expect("the function query must parse"),
                        target,
                        FunctionDisposition::Selected,
                    )],
                );
                let retained = CleanupEvidence::Retained(RetainedCleanupRefusal {
                    path: PathBuf::from("/retained"),
                    retained: AbsolutePath::parse("/retained")
                        .expect("the retained root must parse"),
                    detail: "cleanup refused".to_owned(),
                });
                let direct = render(
                    &RunSelection::functions(&functions),
                    &request(Mode::Coverage),
                    captured.discovery(),
                    refused(),
                    Ok(InputStability::Stable),
                    &retained,
                    RunTermination::Completed,
                );
                let combined = render(
                    &RunSelection::changed_functions(
                        Selector::parse("HEAD").expect("the selector must parse"),
                        &functions,
                    ),
                    &request(Mode::Coverage),
                    captured.discovery(),
                    refused(),
                    Ok(InputStability::Stable),
                    &CleanupEvidence::Removed {
                        path: PathBuf::from("/removed"),
                    },
                    RunTermination::Completed,
                );

                assert!(direct.report.summary.contains("1 function query(s)"));
                assert!(
                    combined
                        .report
                        .summary
                        .contains("intersected with 1 function query(s)")
                );
                assert!(
                    direct
                        .report
                        .events
                        .contains("\"cleanup\":{\"retained_artifacts\"")
                );
            });
        }

        pub(in crate::pipeline) fn exercise_render() {
            renders_additive_v5_phases_from_a_refused_attempt();
            renders_every_selection_and_retained_cleanup_shape();
        }

        #[test]
        fn dispatches_coverage_from_the_exact_captured_inputs() {
            with_empty_discovery(|captured, root| {
                let owned_directory = tempdir().expect("the owned root must build");
                let owned = AbsolutePath::parse(
                    owned_directory
                        .path()
                        .to_str()
                        .expect("the owned root must be UTF-8"),
                )
                .expect("the owned root must parse");
                prepare_owned_lockfile(root, &owned);

                let dispatch = dispatch_mode(
                    ProcessExecutor,
                    captured,
                    &inventory(),
                    super::super::CargoExecutionContext::new(
                        &versions(),
                        &super::super::fixture_build_configuration(),
                    ),
                    root,
                    &owned,
                    RunControl::new(&request(Mode::Coverage), &Cancellation::new()),
                )
                .expect("the empty coverage plan must dispatch");

                assert!(matches!(
                    &dispatch,
                    ModeDispatch::Coverage(coverage)
                        if coverage.after_tree == captured.snapshot().after_tree()
                            && coverage.tasks.is_empty()
                            && coverage.outcomes.is_empty()
                            && coverage.reports.is_empty()
                ));
                assert!(dispatch.outcomes().is_empty());

                let summarized = mode_summary(
                    ProcessExecutor,
                    captured,
                    &versions(),
                    root,
                    &owned,
                    summary_snapshot(root, captured.snapshot().after_tree(), &owned),
                    RunControl::new(&request(Mode::Coverage), &Cancellation::new()),
                )
                .expect("the coverage summary must retain its reports");
                let (summary, human) = summarized.into_render_parts();
                let expected_human = format!(
                    "rust-test-isolator: coverage after tree {} produced 0 report(s) for 0 \
                     task(s)\n",
                    captured.snapshot().after_tree()
                );

                assert_eq!(summary.mode(), Mode::Coverage);
                assert_eq!(summary.count(), 0);
                assert_eq!(human, expected_human);
            });
        }

        #[test]
        fn refuses_mutation_through_the_shared_executor_dispatch_boundary() {
            with_empty_discovery(|captured, root| {
                let owned = AbsolutePath::parse("/owned").expect("the owned root must parse");

                let error = dispatch_mode(
                    ProcessExecutor,
                    captured,
                    &inventory(),
                    super::super::CargoExecutionContext::new(
                        &versions(),
                        &super::super::fixture_build_configuration(),
                    ),
                    root,
                    &owned,
                    RunControl::new(&request(Mode::Mutation), &Cancellation::new()),
                )
                .expect_err("mutation requires its dedicated artifact executor");

                assert!(matches!(error, Error::Mutation { .. }));
            });
        }

        #[test]
        fn preserves_a_coverage_inventory_refusal_while_summarizing() {
            with_empty_discovery(|captured, root| {
                let owned = AbsolutePath::parse("/owned").expect("the owned root must parse");
                let missing_path = format!("{root}/missing");
                let missing = AbsolutePath::parse(&missing_path)
                    .expect("the missing workspace path must parse");

                let summary_error = mode_summary(
                    ProcessExecutor,
                    captured,
                    &versions(),
                    &missing,
                    &owned,
                    summary_snapshot(root, captured.snapshot().after_tree(), &owned),
                    RunControl::new(&request(Mode::Coverage), &Cancellation::new()),
                )
                .expect_err("an inventory child refusal must stop summarization");

                assert!(matches!(summary_error, Error::Tooling { .. }));
            });
        }

        #[cfg(unix)]
        #[test]
        fn preserves_mutation_root_and_inventory_refusals_while_summarizing() {
            with_empty_discovery(|captured, root| {
                let missing_owned = AbsolutePath::parse("/missing-owned-root")
                    .expect("the missing owned root must parse");
                let root_error = mode_summary(
                    ProcessExecutor,
                    captured,
                    &versions(),
                    root,
                    &missing_owned,
                    summary_snapshot(root, captured.snapshot().after_tree(), &missing_owned),
                    RunControl::new(&request(Mode::Mutation), &Cancellation::new()),
                )
                .expect_err("a missing mutation root must refuse its executor");
                assert!(matches!(root_error, Error::OwnedRoot { .. }));

                let owned_directory = tempdir().expect("the owned root must build");
                fs::set_permissions(owned_directory.path(), fs::Permissions::from_mode(0o700))
                    .expect("the owned root must be owner-only");
                let owned = AbsolutePath::parse(&owned_directory.path().to_string_lossy())
                    .expect("the owned root must parse");
                let missing_workspace = AbsolutePath::parse("/missing-mutation-workspace")
                    .expect("the missing workspace must parse");
                let inventory_error = mode_summary(
                    ProcessExecutor,
                    captured,
                    &versions(),
                    &missing_workspace,
                    &owned,
                    summary_snapshot(root, captured.snapshot().after_tree(), &owned),
                    RunControl::new(&request(Mode::Mutation), &Cancellation::new()),
                )
                .expect_err("a missing mutation workspace must refuse inventory");
                assert!(
                    matches!(inventory_error, Error::Tooling { .. }),
                    "{inventory_error:?}"
                );
            });
        }

        #[test]
        fn preserves_a_coverage_dispatch_refusal_while_summarizing() {
            with_empty_discovery(|captured, root| {
                let owned_directory = tempdir().expect("the owned root must build");
                let owned = AbsolutePath::parse(
                    owned_directory
                        .path()
                        .to_str()
                        .expect("the owned root must be UTF-8"),
                )
                .expect("the owned root must parse");
                prepare_owned_lockfile(root, &owned);

                let error = mode_summary(
                    ProcessExecutor,
                    captured,
                    &incomplete_versions(),
                    root,
                    &owned,
                    summary_snapshot(root, captured.snapshot().after_tree(), &owned),
                    RunControl::new(&request(Mode::Coverage), &Cancellation::new()),
                )
                .expect_err("incomplete coverage probes must stop dispatch");

                assert!(matches!(error, Error::Plan { .. }));
            });
        }

        #[test]
        fn preserves_a_test_inventory_refusal_for_nonempty_discovery() {
            with_changed_discovery(|captured, root| {
                let missing = PathBuf::from(root.to_string()).join("missing");
                let owned = PathBuf::from("/owned");

                let error = verified(
                    ProcessExecutor,
                    &missing,
                    &owned,
                    captured.discovery(),
                    super::super::CargoExecutionContext::new(
                        &versions(),
                        &super::super::fixture_build_configuration(),
                    ),
                    &request(Mode::Test),
                    &Cancellation::new(),
                )
                .expect_err("an inventory child refusal must stop verification");

                assert!(matches!(error, Error::Tooling { .. }));

                let missing_workspace = AbsolutePath::parse(
                    missing
                        .to_str()
                        .expect("the fixture path must remain valid UTF-8"),
                )
                .expect("the missing workspace path must parse");
                let owned_root = AbsolutePath::parse(
                    owned
                        .to_str()
                        .expect("the owned fixture path must remain valid UTF-8"),
                )
                .expect("the owned root must parse");
                let summary_error = mode_summary(
                    ProcessExecutor,
                    captured,
                    &versions(),
                    &missing_workspace,
                    &owned_root,
                    summary_snapshot(root, captured.snapshot().after_tree(), &owned_root),
                    RunControl::new(&request(Mode::Test), &Cancellation::new()),
                )
                .expect_err("an inventory refusal must stop test summary preparation");

                assert!(matches!(summary_error, Error::Tooling { .. }));
            });
        }

        /// Exercises the discovery and mode transitions owned by the public
        /// run contract without replacing their boundary adapters.
        pub(super) fn run_contract_scenarios() {
            interruption_closes_metadata_before_discovery();
            retains_a_metadata_process_refusal_before_discovery();
            retains_an_unstarted_metadata_refusal_without_child_evidence();
            retains_a_source_reader_refusal_before_discovery_completes();
            refuses_a_static_namespace_collision_before_inventory();
            preserves_the_captured_tree_and_exact_empty_plan();
            preserves_a_typed_planning_refusal();
            refuses_an_unmapped_target_before_planning();
            retains_the_completed_inventory_for_a_coverage_contract_refusal();
            retains_the_completed_inventory_for_a_test_contract_refusal();
            routes_a_post_inventory_test_plan_refusal_without_child_evidence();
            dispatches_test_outcomes_from_the_captured_discovery();
            dispatches_coverage_from_the_exact_captured_inputs();
            preserves_a_coverage_inventory_refusal_while_summarizing();
            #[cfg(unix)]
            preserves_mutation_root_and_inventory_refusals_while_summarizing();
            preserves_a_coverage_dispatch_refusal_while_summarizing();
            preserves_a_test_inventory_refusal_for_nonempty_discovery();
        }
    }

    #[cfg(unix)]
    mod compose_mutation_dispatch {
        use super::super::{
            CompletedInventory, DispatchAttempt, Error, EvidenceFailureCleanup, ModeDispatch,
            PrimaryFailureKind, Request, RunFailure, before_report, before_report_listing,
            before_report_listing_with, compose_mutation_attempt_for_run,
            compose_mutation_dispatch, compose_mutation_dispatch_for_run,
            finalize_owned_run_result_with, finish_mutation_attempt, inventory_for_run,
            mutation_error, mutation_from_attempt, mutation_mode_attempt, mutation_run, owned_root,
            prepared_mutation_runner,
        };
        use super::helper_boundaries::{Replay, success};
        use super::verified_coverage::{
            contract_inventory, inventory, summary_snapshot, with_changed_discovery,
            with_empty_discovery,
        };
        use crate::adapters::mutation::{
            Error as MutationError, LISTING_AGGREGATE_LIMIT_BYTES, ListingCancellationCause,
            ListingKind, MutationRunFailure, cancelled_listing_for_test,
            completed_listing_for_test,
        };
        use crate::cli::Mode;
        use crate::evidence;
        use crate::failure::FailureClass;
        use crate::model::repository::{
            AbsolutePath, Error as RepositoryError, MAX_PATH_BYTES, RepositoryPath, ToolName,
            ToolProbe, ToolVersions,
        };
        use crate::model::task::JobLimit;
        use crate::process::{
            Cancellation, ChildExecution, ChildRequest, Completion, ProcessArtifactExecutor,
            StdoutCapture, materialize_cancellation_poison, wait_for_process_identity,
        };
        use crate::scheduler::RunnerFailure;
        use core::num::{NonZeroU64, NonZeroUsize};
        use std::collections::BTreeSet;
        use std::fs;
        use std::os::unix::fs::PermissionsExt as _;
        use std::path::Path;
        use std::sync::Arc;
        use std::thread;
        use tempfile::{TempDir, tempdir};

        const LISTING: &str = r#"[{"diff":"patch","file":"src/lib.rs","function":{"function_name":"double","return_type":"-> u64","span":{"start":{"line":3,"column":1},"end":{"line":7,"column":2}}},"genre":"FnValue","name":"src/lib.rs:6:5: replace double -> u64 with 0","package":"witness","replacement":"0","span":{"start":{"line":6,"column":5},"end":{"line":6,"column":26}}}]"#;

        const OUTCOMES: &str = r#"{"cargo_mutants_version":"27.1.0","caught":1,"end_time":"end","missed":0,"outcomes":[{"diff_path":null,"log_path":"log/baseline.log","phase_results":[],"scenario":"Baseline","summary":"Success"},{"diff_path":"diff/mutant.diff","log_path":"log/mutant.log","phase_results":[],"scenario":{"Mutant":{"file":"src/lib.rs","function":{"function_name":"double","return_type":"-> u64","span":{"end":{"column":2,"line":7},"start":{"column":1,"line":3}}},"genre":"FnValue","name":"src/lib.rs:6:5: replace double -> u64 with 0","package":"witness","replacement":"0","span":{"end":{"column":26,"line":6},"start":{"column":5,"line":6}}}},"summary":"CaughtMutant"}],"start_time":"start","success":0,"timeout":0,"total_mutants":1,"unviable":0}"#;

        const FIXTURE_MUTANTS: &str = r#"use std::io::{self, Write as _};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::{env, fs, path::Path};

fn main() {
    let arguments = env::args().collect::<Vec<_>>();
    if arguments.iter().any(|argument| argument == "--version") {
        io::stdout()
            .write_all(b"cargo-mutants 27.1.0\n")
            .expect("the version must be writable");
        return;
    }
    if arguments.iter().any(|argument| argument == "--list") {
        let mut ledger = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(".cargo/listing-runs")
            .expect("the listing ledger must open");
        ledger
            .write_all(b"run\n")
            .expect("the listing ledger must be writable");
        drop(ledger);
        let run = fs::read_to_string(".cargo/listing-runs")
            .expect("the listing ledger must be readable")
            .lines()
            .count();
        let numbered = format!(".cargo/listing-{run}.json");
        let listing = if Path::new(&numbered).exists() {
            numbered.as_str()
        } else {
            ".cargo/listing.json"
        };
        io::stdout()
            .write_all(&fs::read(listing).expect("the listing must be readable"))
            .expect("the listing must be writable");
        return;
    }
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(".cargo/outcome-runs")
        .expect("the outcome ledger must open")
        .write_all(b"run\n")
        .expect("the outcome ledger must be writable");
    let output = arguments
        .windows(2)
        .find_map(|pair| (pair[0] == "--output").then_some(&pair[1]))
        .expect("the output argument must exist");
    let output = Path::new(output);
    let task = output
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .expect("the task root name must be UTF-8");
    let root = output
        .parent()
        .and_then(Path::parent)
        .expect("the invocation root must exist");
    let canonical = fs::canonicalize(root).expect("the invocation root must canonicalize");
    let metadata = fs::metadata(root).expect("the invocation root metadata must be readable");
    fs::create_dir_all(".cargo/outcome-requests")
        .expect("the request ledger directory must build");
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(format!(".cargo/outcome-requests/{task}"))
        .expect("the request ledger must be created once")
        .write_all(
            format!(
                "output={}\nroot={}\ncanonical={}\nmode={:o}\ndevice={}\ninode={}\n",
                output.display(),
                root.display(),
                canonical.display(),
                metadata.permissions().mode() & 0o777,
                metadata.dev(),
                metadata.ino(),
            )
            .as_bytes(),
        )
        .expect("the request ledger must be writable");
    let path = Path::new(output).join("mutants.out/outcomes.json");
    fs::create_dir_all(path.parent().expect("the outcome parent must exist"))
        .expect("the outcome parent must build");
    fs::set_permissions(
        path.parent().expect("the outcome parent must exist"),
        fs::Permissions::from_mode(0o700),
    )
    .expect("the outcome parent must be owner-only");
    let mut artifact = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .expect("the outcome artifact must be created once");
    artifact
        .write_all(&fs::read(".cargo/outcomes.json").expect("the outcomes must be readable"))
        .expect("the outcome artifact must be writable");
}
"#;

        pub(super) fn install_fixture(workspace: &Path) {
            install_fixture_with(workspace, LISTING, OUTCOMES);
        }

        /// Installs the same external-tool fixture for the default-feature
        /// source layout used by the public cross-adapter witness.
        pub(super) fn install_feature_fixture(workspace: &Path) {
            let listing = feature_document(LISTING);
            let outcomes = feature_document(OUTCOMES);
            install_fixture_with(workspace, &listing, &outcomes);
        }

        /// Shifts the base function and mutation spans by the feature gate's
        /// one additional source line.
        fn feature_document(document: &str) -> String {
            document
                .replace("\"line\":7", "\"line\":8")
                .replace("src/lib.rs:6:5", "src/lib.rs:7:5")
                .replace("\"line\":6", "\"line\":7")
        }

        /// Installs one exact listing and outcomes pair behind the Cargo
        /// alias used by public mutation tests.
        fn install_fixture_with(workspace: &Path, listing: &str, outcomes: &str) {
            fs::create_dir_all(workspace.join(".cargo"))
                .expect("the Cargo configuration directory must build");
            // The fake tool is a separate package: its Cargo invocations must
            // not compile the application whose mutation outcome it supplies.
            fs::create_dir_all(workspace.join(".cargo/fixture/src"))
                .expect("the alias package directory must build");
            fs::write(
                workspace.join(".cargo/fixture/Cargo.toml"),
                "[package]\nname = \"witness\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[[bin]]\nname = \"fixture_mutants\"\npath = \"src/main.rs\"\n\n[workspace]\n",
            )
            .expect("the alias package manifest must be writable");
            fs::write(
                workspace.join(".cargo/config.toml"),
                "[alias]\nmutants = \"run --quiet --manifest-path .cargo/fixture/Cargo.toml --bin fixture_mutants --\"\n",
            )
            .expect("the Cargo alias must be writable");
            fs::write(workspace.join(".cargo/listing.json"), listing)
                .expect("the listing fixture must be writable");
            fs::write(workspace.join(".cargo/outcomes.json"), outcomes)
                .expect("the outcome fixture must be writable");
            fs::write(
                workspace.join(".cargo/fixture/src/main.rs"),
                FIXTURE_MUTANTS,
            )
            .expect("the alias binary must be writable");
        }

        fn versions() -> ToolVersions {
            ToolVersions::from_probes(vec![
                ToolProbe::parse(ToolName::Cargo, "cargo 1.98.1 (797e8a9bc 2026-08-05)")
                    .expect("the Cargo probe must parse"),
                ToolProbe::parse(ToolName::Rustc, "rustc 1.98.1 (48a229cea 2026-09-01)")
                    .expect("the compiler probe must parse"),
                ToolProbe::parse(
                    ToolName::CargoNextest,
                    "cargo-nextest 0.9.122 (14513ce84 2026-01-14)",
                )
                .expect("the runner probe must parse"),
                ToolProbe::parse(ToolName::CargoMutants, "cargo-mutants 27.1.0")
                    .expect("the mutation probe must parse"),
            ])
            .expect("the mutation tool table must build")
        }

        fn request() -> Request {
            Request {
                selector: Some("HEAD".to_owned()),
                functions: Vec::new(),
                all_functions: false,
                mode: Mode::Mutation.into(),
                jobs: JobLimit::new(NonZeroUsize::MIN).expect("one job must be valid"),
                fail_fast: false,
                verbose: false,
            }
        }

        /// One parsed empty inventory inseparable from its completed child.
        fn completed_inventory(workspace: &Path, owned: &Path) -> CompletedInventory {
            const DOCUMENT: &str = r#"{"test-count":0,"rust-suites":{}}"#;
            inventory_for_run(
                &Replay::new(vec![Ok(success(DOCUMENT))]),
                workspace,
                owned,
                &versions(),
                &super::super::fixture_build_configuration(),
                &Cancellation::new(),
                BTreeSet::new(),
            )
            .expect("the completed inventory must retain its source child")
        }

        fn executor(limit: u64) -> (TempDir, ProcessArtifactExecutor) {
            let owned = tempdir().expect("the owned root must build");
            fs::set_permissions(owned.path(), fs::Permissions::from_mode(0o700))
                .expect("the owned root mode must restrict");
            let owned_root =
                AbsolutePath::parse(owned.path().to_str().expect("the owned root must be UTF-8"))
                    .expect("the owned root must parse");
            let executor = ProcessArtifactExecutor::new(
                owned_root,
                NonZeroU64::new(limit).expect("the aggregate limit must be non-zero"),
            )
            .expect("the concrete artifact executor must open");
            (owned, executor)
        }

        /// Builds the exact root length for the initial-listing boundary.
        fn one_over_root() -> AbsolutePath {
            let mut components = vec!["a".repeat(254); 15];
            components.push("a".repeat(241));
            RepositoryPath::parse(&components.join("/"))
                .map(AbsolutePath::from_relative)
                .expect("the bounded fixture root must parse")
        }

        /// Projects the real listing relative path one byte past the bound.
        fn one_over_listing_output(
            _actual_root: &AbsolutePath,
            relative: &RepositoryPath,
        ) -> Result<AbsolutePath, RepositoryError> {
            one_over_root().join(relative)
        }

        fn incomplete_versions() -> ToolVersions {
            ToolVersions::from_probes(vec![
                ToolProbe::parse(ToolName::Cargo, "cargo 1.98.1 (797e8a9bc 2026-08-05)")
                    .expect("the Cargo probe must parse"),
                ToolProbe::parse(ToolName::Rustc, "rustc 1.98.1 (48a229cea 2026-09-01)")
                    .expect("the compiler probe must parse"),
                ToolProbe::parse(
                    ToolName::CargoNextest,
                    "cargo-nextest 0.9.122 (14513ce84 2026-01-14)",
                )
                .expect("the runner probe must parse"),
            ])
            .expect("the incomplete mutation tool table must build")
        }

        #[test]
        fn composes_one_completed_dispatch_through_the_same_executor() {
            with_changed_discovery(|captured, workspace| {
                let workspace_text = workspace.to_string();
                let workspace_path = Path::new(&workspace_text);
                install_fixture(workspace_path);
                let (_owned, executor) = executor(LISTING_AGGREGATE_LIMIT_BYTES);

                let dispatch = compose_mutation_dispatch(
                    executor,
                    captured,
                    &contract_inventory(),
                    super::super::CargoExecutionContext::new(
                        &versions(),
                        &super::super::fixture_build_configuration(),
                    ),
                    workspace,
                    &request(),
                    &Cancellation::new(),
                )
                .expect("the exact mutation inputs must compose");

                assert_eq!(dispatch.after_tree(), captured.snapshot().after_tree());
                assert_eq!(dispatch.tasks().len(), 2);
                assert_eq!(dispatch.outcomes().len(), 2);
                assert_eq!(dispatch.reports().len(), 2);
                assert!(
                    dispatch
                        .outcomes()
                        .iter()
                        .all(|outcome| outcome.state.is_passed())
                );
                let run = dispatch
                    .completed_run()
                    .expect("the completed dispatch must retain its invocation");
                let listing = run
                    .plan()
                    .selections()
                    .source()
                    .attributed()
                    .listing()
                    .artifact();
                assert!(run.executor().owns(listing.path()));
                assert!(run.executor().used_bytes() > listing.total_bytes());
                assert_eq!(
                    fs::read_to_string(workspace_path.join(".cargo/listing-runs"))
                        .expect("the listing ledger must remain readable")
                        .lines()
                        .count(),
                    3
                );
                assert_eq!(
                    fs::read_to_string(workspace_path.join(".cargo/outcome-runs"))
                        .expect("the outcome ledger must remain readable")
                        .lines()
                        .count(),
                    2
                );
            });
        }

        #[test]
        fn an_empty_selection_starts_no_listing_or_task_child() {
            with_empty_discovery(|captured, workspace| {
                let (owned, executor) = executor(LISTING_AGGREGATE_LIMIT_BYTES);

                let dispatch = compose_mutation_dispatch(
                    executor,
                    captured,
                    &inventory(),
                    super::super::CargoExecutionContext::new(
                        &versions(),
                        &super::super::fixture_build_configuration(),
                    ),
                    workspace,
                    &request(),
                    &Cancellation::new(),
                )
                .expect("the empty selection must compose without a child");

                assert_eq!(dispatch.after_tree(), captured.snapshot().after_tree());
                assert!(dispatch.tasks().is_empty());
                assert!(dispatch.outcomes().is_empty());
                assert!(dispatch.reports().is_empty());
                assert!(dispatch.completed_run().is_none());
                assert_eq!(
                    fs::read_dir(owned.path())
                        .expect("the owned root must remain readable")
                        .count(),
                    0
                );
            });
        }

        #[test]
        fn preserves_contract_mapping_before_listing_acquisition() {
            with_changed_discovery(|captured, workspace| {
                let (owned, executor) = executor(LISTING_AGGREGATE_LIMIT_BYTES);

                let error = compose_mutation_dispatch(
                    executor,
                    captured,
                    &inventory(),
                    super::super::CargoExecutionContext::new(
                        &versions(),
                        &super::super::fixture_build_configuration(),
                    ),
                    workspace,
                    &request(),
                    &Cancellation::new(),
                )
                .expect_err("an unmapped contract must stop before listing acquisition");

                assert!(matches!(error, Error::Contracts { .. }));
                assert_eq!(error.class(), FailureClass::Contract);
                assert_eq!(
                    fs::read_dir(owned.path())
                        .expect("the owned root must remain readable")
                        .count(),
                    0
                );
            });
        }

        #[test]
        fn retains_completed_inventory_for_mutation_contract_refusal() {
            with_changed_discovery(|captured, workspace| {
                let (owned, executor) = executor(LISTING_AGGREGATE_LIMIT_BYTES);
                let workspace_text = workspace.to_string();
                let workspace_path = Path::new(&workspace_text);
                let completed = completed_inventory(workspace_path, owned.path());

                let error = compose_mutation_attempt_for_run(
                    executor,
                    captured,
                    completed.inventory(),
                    Some(&completed),
                    super::super::CargoExecutionContext::new(
                        &versions(),
                        &super::super::fixture_build_configuration(),
                    ),
                    workspace,
                    &request(),
                    &Cancellation::new(),
                )
                .expect_err("an unmapped target must retain its mutation inventory child");

                assert!(matches!(&error, RunFailure::BeforeReport(_)));
                let RunFailure::BeforeReport(failure) = error else {
                    return;
                };
                let report = before_report(&request(), &failure, Vec::new())
                    .expect("the mutation contract refusal must compose");
                let event: serde_json::Value = serde_json::from_str(report.events.trim())
                    .expect("the mutation contract event must parse");
                assert!(matches!(failure.primary, Error::Contracts { .. }));
                let observed = ["/failure/stage", "/failure/kind"]
                    .map(|pointer| event.pointer(pointer).and_then(serde_json::Value::as_str));
                assert_eq!(observed, [Some("contract_mapping"), Some("child_refusal")]);
                assert_eq!(
                    fs::read_dir(owned.path())
                        .expect("the owned root must remain readable")
                        .count(),
                    0
                );
            });
        }

        #[test]
        fn preserves_listing_refusal_before_any_listing_child() {
            with_changed_discovery(|captured, workspace| {
                let (owned, executor) = executor(LISTING_AGGREGATE_LIMIT_BYTES - 1);

                let error = compose_mutation_dispatch(
                    executor,
                    captured,
                    &contract_inventory(),
                    super::super::CargoExecutionContext::new(
                        &versions(),
                        &super::super::fixture_build_configuration(),
                    ),
                    workspace,
                    &request(),
                    &Cancellation::new(),
                )
                .expect_err("the wrong aggregate budget must stop listing acquisition");

                assert_eq!(
                    error,
                    Error::Mutation {
                        source: MutationError::ArtifactBudget {
                            expected: LISTING_AGGREGATE_LIMIT_BYTES,
                            found: LISTING_AGGREGATE_LIMIT_BYTES - 1,
                        },
                    }
                );
                let source = MutationError::ArtifactBudget {
                    expected: LISTING_AGGREGATE_LIMIT_BYTES,
                    found: LISTING_AGGREGATE_LIMIT_BYTES - 1,
                };
                assert_eq!(error.to_string(), source.to_string());
                assert_eq!(error.class(), FailureClass::Internal);
                assert_eq!(
                    fs::read_dir(owned.path())
                        .expect("the owned root must remain readable")
                        .count(),
                    0
                );
            });
        }

        #[expect(
            clippy::panic,
            reason = "the strict listing fixture rejects any foreign refusal shape"
        )]
        #[test]
        fn preserves_a_completed_listing_refusal_and_its_artifact() {
            with_changed_discovery(|captured, workspace| {
                let workspace_text = workspace.to_string();
                let workspace_path = Path::new(&workspace_text);
                install_fixture_with(workspace_path, "{", OUTCOMES);
                let (_owned, executor) = executor(LISTING_AGGREGATE_LIMIT_BYTES);

                let error = compose_mutation_dispatch_for_run(
                    executor,
                    captured,
                    &contract_inventory(),
                    super::super::CargoExecutionContext::new(
                        &versions(),
                        &super::super::fixture_build_configuration(),
                    ),
                    workspace,
                    &request(),
                    &Cancellation::new(),
                )
                .expect_err("the malformed completed listing must refuse before planning");
                let RunFailure::BeforeReport(failure) = error else {
                    panic!("the completed listing must carry taskless evidence")
                };

                let report = before_report(&request(), &failure, Vec::new())
                    .expect("the completed listing evidence must compose");
                assert!(report.events.contains("\"kind\":\"listing_refusal\""));
                assert!(report.events.contains("\"listing\":{\"kind\":\"initial\"}"));
                assert!(report.events.contains("\"written_bytes\":1"));
                assert!(
                    report
                        .events
                        .contains("\"completion\":{\"kind\":\"succeeded\"}")
                );

                let Error::Mutation { source } = failure.primary else {
                    panic!("the completed listing primary must remain typed")
                };
                assert!(matches!(source, MutationError::CompletedListing { .. }));
                let path_projection = before_report_listing_with(source, one_over_listing_output);
                let RunFailure::BeforeReport(projected) = path_projection else {
                    panic!("the path refusal must retain before-report evidence")
                };
                assert!(matches!(
                    projected.evidence,
                    Err(evidence::Error::ArtifactPath { .. })
                ));
            });
        }

        /// Retains completed-listing provenance when presentation cannot bind its path.
        pub(in crate::pipeline) fn exercise_completed_listing_path_refusal(
            target_index: u64,
            payload: &str,
        ) {
            let (owned, executor) = executor(LISTING_AGGREGATE_LIMIT_BYTES);
            let artifact_request = executor.request(
                ChildRequest {
                    program: "printf".to_owned(),
                    arguments: vec!["%s".to_owned(), payload.to_owned()],
                    directory: owned.path().to_path_buf(),
                    environment: Vec::new(),
                    stdout_capture: StdoutCapture::Diagnostic,
                },
                RepositoryPath::parse("completed-listing-outputs.json")
                    .expect("the completed listing path must parse"),
                NonZeroU64::new(64).expect("the listing limit must be non-zero"),
            );
            let execution = executor
                .execute_artifact_cancellable(&artifact_request, &Cancellation::new())
                .expect("the listing fixture must complete");
            assert!(matches!(&execution, ChildExecution::Completed(_)));
            let ChildExecution::Completed(completed) = execution else {
                return;
            };
            assert_eq!(completed.child().completion, Completion::Succeeded);
            let source = completed_listing_for_test(
                ListingKind::Target {
                    index: target_index,
                },
                artifact_request,
                Arc::new(completed),
                MutationError::Unattributed {
                    candidate: payload.to_owned(),
                },
            );
            let expected_primary = PrimaryFailureKind::Mutation(source.clone());
            let report_root = owned_root().expect("the report root must build");
            let report_path = report_root.path().to_path_buf();
            let expected_bytes = u64::try_from(payload.len()).expect("fixture bytes must fit");

            let projected = before_report_listing_with(source, one_over_listing_output);
            let result = finalize_owned_run_result_with::<()>(
                report_root,
                Err(projected),
                &request(),
                TempDir::close,
            );

            assert!(matches!(&result, Err(Error::EvidenceAfterFailure { .. })));
            let Err(Error::EvidenceAfterFailure { failure }) = result else {
                return;
            };
            assert_eq!(failure.primary.0, expected_primary);
            assert_eq!(
                failure.evidence,
                evidence::Error::ArtifactPath {
                    source: RepositoryError::TooLong {
                        domain: "path",
                        limit: MAX_PATH_BYTES,
                        length: MAX_PATH_BYTES + 1,
                    },
                }
            );
            assert_eq!(failure.cleanup, EvidenceFailureCleanup::Removed);
            assert!(
                Error::EvidenceAfterFailure { failure }
                    .terminal_report()
                    .is_none()
            );
            assert!(!report_path.exists());
            assert_eq!(executor.used_bytes(), expected_bytes);
            assert_eq!(
                fs::read(owned.path().join("completed-listing-outputs.json"))
                    .expect("the completed listing must retain its exact bytes"),
                payload.as_bytes()
            );
        }

        #[test]
        fn renders_every_completed_listing_projection_with_its_completed_child() {
            let (_owned, executor) = executor(LISTING_AGGREGATE_LIMIT_BYTES);
            let artifact_request = executor.request(
                ChildRequest {
                    program: "printf".to_owned(),
                    arguments: vec!["listing".to_owned()],
                    directory: Path::new("/").to_path_buf(),
                    environment: Vec::new(),
                    stdout_capture: StdoutCapture::Diagnostic,
                },
                RepositoryPath::parse("initial-projection.json")
                    .expect("the listing output path must parse"),
                NonZeroU64::new(64).expect("the listing limit must be non-zero"),
            );
            let execution = executor
                .execute_artifact_cancellable(&artifact_request, &Cancellation::new())
                .expect("the listing fixture must complete");
            let ChildExecution::Completed(completed) = execution else {
                return;
            };
            let shared_result = Arc::new(completed);
            let cases = [
                (
                    ListingKind::Initial,
                    MutationError::Unattributed {
                        candidate: "wrong-span".to_owned(),
                    },
                    "\"listing\":{\"kind\":\"initial\"}",
                    "\"class\":\"discovery\"",
                    "wrong-span",
                ),
                (
                    ListingKind::Initial,
                    MutationError::Ambiguous {
                        candidate: "ambiguous".to_owned(),
                    },
                    "\"listing\":{\"kind\":\"initial\"}",
                    "\"class\":\"discovery\"",
                    "ambiguous",
                ),
                (
                    ListingKind::Initial,
                    MutationError::EmptySelection,
                    "\"listing\":{\"kind\":\"initial\"}",
                    "\"class\":\"contract\"",
                    "cannot be empty",
                ),
                (
                    ListingKind::Initial,
                    MutationError::DuplicateSelection {
                        candidate: "duplicate".to_owned(),
                    },
                    "\"listing\":{\"kind\":\"initial\"}",
                    "\"class\":\"contract\"",
                    "duplicate",
                ),
                (
                    ListingKind::Global,
                    MutationError::DuplicateTarget {
                        qualified: "duplicate-target".to_owned(),
                    },
                    "\"listing\":{\"kind\":\"global\"}",
                    "\"class\":\"contract\"",
                    "duplicate-target",
                ),
                (
                    ListingKind::Global,
                    MutationError::UnrequestedTarget {
                        qualified: "unrequested-target".to_owned(),
                    },
                    "\"listing\":{\"kind\":\"global\"}",
                    "\"class\":\"discovery\"",
                    "unrequested-target",
                ),
            ];

            for (kind, cause_source, listing, class, detail) in cases {
                let refusal = completed_listing_for_test(
                    kind,
                    artifact_request.clone(),
                    Arc::clone(&shared_result),
                    cause_source,
                );
                let projected = before_report_listing(refusal);
                assert!(matches!(&projected, RunFailure::BeforeReport(_)));
                let RunFailure::BeforeReport(failure) = projected else {
                    return;
                };
                let report = before_report(&request(), &failure, Vec::new())
                    .expect("the completed initial listing evidence must compose");

                assert!(report.events.contains("\"kind\":\"listing_refusal\""));
                assert!(report.events.contains(listing));
                assert!(report.events.contains("\"arguments\":[\"listing\"]"));
                assert!(report.events.contains(class));
                assert!(report.events.contains(detail));
                assert!(report.events.contains("\"written_bytes\":7"));
            }
        }

        #[test]
        fn preserves_listing_cancellation_before_plan_or_task_execution() {
            with_changed_discovery(|captured, workspace| {
                let (owned, executor) = executor(LISTING_AGGREGATE_LIMIT_BYTES);
                let cancellation = Cancellation::new();
                cancellation.interrupt();

                let error = compose_mutation_dispatch_for_run(
                    executor,
                    captured,
                    &contract_inventory(),
                    super::super::CargoExecutionContext::new(
                        &versions(),
                        &super::super::fixture_build_configuration(),
                    ),
                    workspace,
                    &request(),
                    &cancellation,
                )
                .expect_err("listing cancellation must stop before plan sealing");

                assert!(matches!(&error, RunFailure::BeforeReport(_)));
                let RunFailure::BeforeReport(failure) = error else {
                    return;
                };
                assert!(matches!(
                    &failure.primary,
                    Error::Mutation {
                        source: MutationError::Cancelled { .. }
                    }
                ));
                if let Error::Mutation {
                    source:
                        MutationError::Cancelled {
                            failure: cancellation_failure,
                        },
                } = &failure.primary
                {
                    assert_eq!(
                        cancellation_failure.cause(),
                        ListingCancellationCause::Interrupt
                    );
                    assert_eq!(
                        cancellation_failure.request().child().rendered(),
                        "cargo mutants --no-config --profile test --cargo-arg=--target=x86_64-unknown-linux-gnu --cargo-arg=--locked --workspace --list --json"
                    );
                    assert!(cancellation_failure.child().is_none());
                    assert!(cancellation_failure.partial().is_none());
                    assert_eq!(cancellation_failure.aggregate_used_bytes(), 0);
                }
                let report = before_report(&request(), &failure, Vec::new())
                    .expect("the listing cancellation evidence must compose");
                assert!(report.events.contains("\"stage\":\"mutation_listing\""));
                assert!(report.events.contains("\"listing\":{\"kind\":\"initial\"}"));
                assert!(
                    report
                        .events
                        .contains("\"state\":{\"kind\":\"before_start\"}")
                );
                assert!(report.events.contains("\"aggregate_used_bytes\":0"));
                assert!(report.events.contains("\"retained_artifacts\":[]"));
                assert_eq!(
                    fs::read_dir(owned.path())
                        .expect("the owned root must remain readable")
                        .count(),
                    0
                );
            });
        }

        /// Retains each pre-start cancellation cause and exact listing identity.
        pub(in crate::pipeline) fn exercise_listing_cancellation_causes(target_index: u64) {
            let target_listing_json =
                format!(r#""listing":{{"kind":"target","target_index":{target_index}}}"#);
            let cases = [
                (
                    ListingKind::Initial,
                    ListingCancellationCause::FailFast,
                    "\"cause\":\"fail_fast\"",
                    "\"listing\":{\"kind\":\"initial\"}",
                ),
                (
                    ListingKind::Global,
                    ListingCancellationCause::Interrupt,
                    "\"cause\":\"interrupt\"",
                    "\"listing\":{\"kind\":\"global\"}",
                ),
                (
                    ListingKind::Target {
                        index: target_index,
                    },
                    ListingCancellationCause::Poisoned,
                    "\"cause\":\"poisoned\"",
                    target_listing_json.as_str(),
                ),
            ];

            for (kind, expected_cause, cause_json, listing_json) in cases {
                let (owned, executor) = executor(LISTING_AGGREGATE_LIMIT_BYTES);
                let artifact_request = executor.request(
                    ChildRequest {
                        program: "printf".to_owned(),
                        arguments: vec!["unused".to_owned()],
                        directory: Path::new("/workspace").to_path_buf(),
                        environment: Vec::new(),
                        stdout_capture: StdoutCapture::Diagnostic,
                    },
                    RepositoryPath::parse("projection.json")
                        .expect("the projection path must parse"),
                    NonZeroU64::new(64).expect("the listing limit must be non-zero"),
                );
                let cancellation = Cancellation::new();
                match expected_cause {
                    ListingCancellationCause::FailFast => cancellation.request(),
                    ListingCancellationCause::Interrupt => cancellation.interrupt(),
                    ListingCancellationCause::Poisoned => {
                        materialize_cancellation_poison(&cancellation);
                    }
                }
                let execution = executor
                    .execute_artifact_cancellable(&artifact_request, &cancellation)
                    .expect("closed admission must retain cancellation evidence");
                assert!(matches!(&execution, ChildExecution::Cancelled(_)));
                let ChildExecution::Cancelled(cancelled) = execution else {
                    return;
                };
                let source = cancelled_listing_for_test(kind, cancelled, &cancellation);
                let projected = before_report_listing(source);
                assert!(matches!(&projected, RunFailure::BeforeReport(_)));
                let RunFailure::BeforeReport(failure) = projected else {
                    return;
                };
                let report = before_report(&request(), &failure, Vec::new())
                    .expect("the projected listing failure must compose");

                assert!(report.events.contains(cause_json));
                assert!(report.events.contains(listing_json));
                assert!(
                    report
                        .events
                        .contains("\"state\":{\"kind\":\"before_start\"}")
                );
                assert_eq!(
                    fs::read_dir(owned.path())
                        .expect("closed admission must leave a readable owned root")
                        .count(),
                    0
                );
            }
        }

        /// Retains an admitted child's generated partial bytes after reaping.
        pub(in crate::pipeline) fn exercise_started_listing_cancellation(payload: &str) {
            const ADMISSION_ATTEMPTS: usize = 10_000;

            let (owned, executor) = executor(LISTING_AGGREGATE_LIMIT_BYTES);
            let fixture = tempdir().expect("the admitted-listing fixture must exist");
            let sentinel = fixture.path().join("admitted");
            let release = fixture.path().join("release");
            let artifact_request = executor.request(
                ChildRequest {
                    program: "sh".to_owned(),
                    arguments: vec![
                        "-c".to_owned(),
                        concat!(
                            "printf '%s' \"$1\"; ",
                            "printf '%s' \"$$\" > \"$2.tmp\"; mv \"$2.tmp\" \"$2\"; ",
                            "while [ ! -e \"$3\" ]; do sleep 0.01; done"
                        )
                        .to_owned(),
                        "listing".to_owned(),
                        payload.to_owned(),
                        sentinel.display().to_string(),
                        release.display().to_string(),
                    ],
                    directory: fixture.path().to_path_buf(),
                    environment: Vec::new(),
                    stdout_capture: StdoutCapture::Diagnostic,
                },
                RepositoryPath::parse("started.json").expect("the started-listing path must parse"),
                NonZeroU64::new(64).expect("the listing limit must be non-zero"),
            );
            let cancellation = Cancellation::new();

            let execution = thread::scope(|scope| {
                let running = scope.spawn(|| {
                    executor.execute_artifact_cancellable(&artifact_request, &cancellation)
                });
                let admitted = wait_for_process_identity(&sentinel, &release, ADMISSION_ATTEMPTS);
                cancellation.interrupt();
                let execution = running
                    .join()
                    .expect("the admitted listing lifecycle must join");
                (admitted, execution)
            });
            assert!(
                execution
                    .0
                    .expect("the admission wait must publish or release")
                    .is_some(),
                "the listing child must reach admission"
            );
            let completed = execution
                .1
                .expect("admitted cancellation must retain exact evidence");
            assert!(matches!(&completed, ChildExecution::Cancelled(_)));
            let ChildExecution::Cancelled(cancelled) = completed else {
                return;
            };
            let source = cancelled_listing_for_test(ListingKind::Initial, cancelled, &cancellation);
            let projected = before_report_listing(source);
            assert!(matches!(&projected, RunFailure::BeforeReport(_)));
            let RunFailure::BeforeReport(failure) = projected else {
                return;
            };
            let report = before_report(&request(), &failure, Vec::new())
                .expect("the admitted listing failure must compose");

            assert!(
                report
                    .events
                    .contains("\"state\":{\"child\":{\"completion\"")
            );
            assert!(report.events.contains("\"kind\":\"started_and_reaped\""));
            assert!(
                report
                    .events
                    .contains(&format!("\"written_bytes\":{}", payload.len()))
            );
            assert_eq!(
                fs::read(owned.path().join("started.json"))
                    .expect("the partial listing artifact must remain readable"),
                payload.as_bytes()
            );
        }

        /// Preserves primary cancellation when its presentation path is refused.
        pub(in crate::pipeline) fn exercise_listing_cancellation_path_refusal() {
            with_changed_discovery(|captured, workspace| {
                let (owned, executor) = executor(LISTING_AGGREGATE_LIMIT_BYTES);
                let cancellation = Cancellation::new();
                cancellation.interrupt();
                let initial_failure = compose_mutation_dispatch_for_run(
                    executor,
                    captured,
                    &contract_inventory(),
                    super::super::CargoExecutionContext::new(
                        &versions(),
                        &super::super::fixture_build_configuration(),
                    ),
                    workspace,
                    &request(),
                    &cancellation,
                )
                .expect_err("listing cancellation must stop before plan sealing");
                assert!(matches!(&initial_failure, RunFailure::BeforeReport(_)));
                let RunFailure::BeforeReport(initial) = initial_failure else {
                    return;
                };
                assert!(matches!(&initial.primary, Error::Mutation { .. }));
                let Error::Mutation { source } = initial.primary else {
                    return;
                };
                assert!(matches!(&source, MutationError::Cancelled { .. }));
                let MutationError::Cancelled {
                    failure: listing_failure,
                } = &source
                else {
                    return;
                };
                assert_eq!(
                    listing_failure.request().stdout().relative().to_string(),
                    "mutation/listings/initial.json"
                );
                assert_eq!(one_over_root().relative().to_string().len(), 4066);
                let projected = before_report_listing_with(source, one_over_listing_output);
                let report_root = owned_root().expect("the report root must build");

                let error = finalize_owned_run_result_with::<()>(
                    report_root,
                    Err(projected),
                    &request(),
                    TempDir::close,
                )
                .expect_err("overbound presentation evidence must fail closed");

                assert!(matches!(&error, Error::EvidenceAfterFailure { .. }));
                let Error::EvidenceAfterFailure {
                    failure: evidence_failure,
                } = &error
                else {
                    return;
                };
                assert_eq!(
                    evidence_failure.evidence,
                    evidence::Error::ArtifactPath {
                        source: RepositoryError::TooLong {
                            domain: "path",
                            limit: MAX_PATH_BYTES,
                            length: MAX_PATH_BYTES + 1,
                        },
                    }
                );
                assert!(matches!(
                    evidence_failure.cleanup,
                    EvidenceFailureCleanup::Removed
                ));
                assert!(matches!(
                    &evidence_failure.primary.0,
                    PrimaryFailureKind::Mutation(MutationError::Cancelled {
                        failure: preserved_listing_failure,
                    }) if preserved_listing_failure.child().is_none()
                        && preserved_listing_failure.partial().is_none()
                        && preserved_listing_failure.aggregate_used_bytes() == 0
                ));
                assert!(error.terminal_report().is_none());
                assert_eq!(
                    fs::read_dir(owned.path())
                        .expect("the listing root must remain readable")
                        .count(),
                    0
                );
            });
        }

        #[test]
        fn preserves_plan_refusal_after_listing_acquisition() {
            with_changed_discovery(|captured, workspace| {
                let workspace_text = workspace.to_string();
                let workspace_path = Path::new(&workspace_text);
                install_fixture(workspace_path);
                let (_owned, executor) = executor(LISTING_AGGREGATE_LIMIT_BYTES);

                let error = compose_mutation_dispatch(
                    executor,
                    captured,
                    &contract_inventory(),
                    super::super::CargoExecutionContext::new(
                        &incomplete_versions(),
                        &super::super::fixture_build_configuration(),
                    ),
                    workspace,
                    &request(),
                    &Cancellation::new(),
                )
                .expect_err("an incomplete tool table must stop plan sealing");

                assert!(matches!(error, Error::Plan { .. }));
                assert_eq!(error.class(), FailureClass::Tooling);
                assert_eq!(
                    fs::read_to_string(workspace_path.join(".cargo/listing-runs"))
                        .expect("the listing ledger must remain readable")
                        .lines()
                        .count(),
                    3
                );
                assert!(!workspace_path.join(".cargo/outcome-runs").exists());
            });
        }

        #[test]
        fn preserves_runner_refusal_class_and_diagnostic() {
            let source = RunnerFailure::new(
                FailureClass::Internal,
                "a mutation task could not retain its analysis",
            );
            let error = mutation_run(Err(MutationRunFailure::for_test(
                Vec::new(),
                source.clone(),
            )))
            .expect_err("a runner refusal must remain a pipeline refusal");

            assert_eq!(error.class(), source.class);
            assert_eq!(error.to_string(), source.detail.to_string());

            let attempt =
                finish_mutation_attempt(Err(MutationRunFailure::for_test(Vec::new(), source)));
            assert!(matches!(
                attempt.dispatch,
                ModeDispatch::Refused {
                    mode: Mode::Mutation,
                    outcomes
                } if outcomes.is_empty()
            ));
            assert!(matches!(
                attempt.failure,
                Some(Error::MutationReports { .. })
            ));
        }

        #[test]
        fn preserves_mutation_adapter_refusal_identity() {
            let source = MutationError::ArtifactPath {
                detail: "refused mutation root".to_owned(),
            };

            let error = mutation_error(source.clone());

            assert_eq!(
                error,
                Error::Mutation {
                    source: source.clone()
                }
            );

            let attempt = prepared_mutation_runner(&[], Err(source)).execute(&Cancellation::new());
            assert!(matches!(
                attempt.dispatch,
                ModeDispatch::Refused {
                    mode: Mode::Mutation,
                    outcomes
                } if outcomes.is_empty()
            ));
            assert!(matches!(attempt.failure, Some(Error::Mutation { .. })));
        }

        #[test]
        fn refuses_legacy_mutation_projection_for_failed_or_foreign_attempts() {
            let failed = mutation_from_attempt(DispatchAttempt::refused(
                Mode::Mutation,
                Vec::new(),
                Error::Tooling {
                    detail: "planned mutation refused".to_owned(),
                },
            ))
            .expect_err("a refused attempt cannot become a completed mutation dispatch");
            assert!(matches!(
                failed,
                RunFailure::Ordinary(Error::Tooling { .. })
            ));

            let foreign =
                mutation_from_attempt(DispatchAttempt::completed(ModeDispatch::Test(Vec::new())))
                    .expect_err("a test dispatch cannot become a mutation projection");
            assert!(matches!(
                foreign,
                RunFailure::Ordinary(Error::Tooling { .. })
            ));

            with_empty_discovery(|captured, root| {
                let owned = AbsolutePath::parse("/owned").expect("the owned root must parse");
                let snapshot = summary_snapshot(root, captured.snapshot().after_tree(), &owned);
                let error = mutation_mode_attempt(
                    snapshot,
                    Err(RunFailure::Ordinary(Error::Tooling {
                        detail: "mutation composition refused".to_owned(),
                    })),
                )
                .expect_err("the pre-summary refusal must survive composition");

                assert!(matches!(error, RunFailure::Ordinary(Error::Tooling { .. })));
            });
        }

        /// Exercises each constructive mutation composition outcome through
        /// fixtures shared with the public run contract.
        pub(super) fn run_contract_scenarios() {
            composes_one_completed_dispatch_through_the_same_executor();
            an_empty_selection_starts_no_listing_or_task_child();
            preserves_contract_mapping_before_listing_acquisition();
            preserves_listing_refusal_before_any_listing_child();
            preserves_plan_refusal_after_listing_acquisition();
            preserves_runner_refusal_class_and_diagnostic();
        }
    }

    mod verified_test_interruption {
        use super::super::{Error, RunControl, verified_test};
        use super::verified_coverage::with_changed_discovery;
        use crate::cli::Mode;
        use crate::contracts::inventory::{SUPPORTED_RUNNER, parse};
        use crate::model::repository::{ToolName, ToolVersions, Version};
        use crate::model::task::JobLimit;
        use crate::pipeline::Request;
        use crate::plan;
        use crate::process::{Cancellation, ProcessExecutor};
        use core::num::NonZeroUsize;
        use std::path::PathBuf;

        #[test]
        fn refuses_a_plan_without_the_pinned_runner() {
            with_changed_discovery(|captured, root| {
                let runner = Version::parse(SUPPORTED_RUNNER)
                    .expect("the inventory runner version must parse");
                let inventory = parse(
                    r#"{"test-count":2,"rust-suites":{"witness":{
                        "package-name":"witness","binary-id":"witness",
                        "binary-name":"witness","kind":"lib","status":"listed",
                        "testcases":{
                        "tests::double::doubles_two":{"ignored":false,
                          "filter-match":{"status":"matches"}},
                        "proptests::double::doubles_every_small_value":{"ignored":false,
                          "filter-match":{"status":"matches"}}}}}}"#,
                    &runner,
                )
                .expect("the contract inventory must parse");
                let compiler = Version::parse("1.98.1").expect("the compiler version must parse");
                let versions = ToolVersions::new(vec![(ToolName::Rustc, compiler)])
                    .expect("the compiler-only table must build");
                let directory = PathBuf::from(root.to_string());
                let owned = directory.join("owned");
                let request = Request {
                    selector: Some("HEAD".to_owned()),
                    functions: Vec::new(),
                    all_functions: false,
                    mode: Mode::Test.into(),
                    jobs: JobLimit::new(NonZeroUsize::MIN).expect("one job must be valid"),
                    fail_fast: false,
                    verbose: false,
                };

                let error = verified_test(
                    ProcessExecutor,
                    &directory,
                    &owned,
                    captured.discovery(),
                    &inventory,
                    super::super::CargoExecutionContext::new(
                        &versions,
                        &super::super::fixture_build_configuration(),
                    ),
                    RunControl::new(&request, &Cancellation::new()),
                )
                .expect_err("a plan without cargo-nextest must be refused");

                assert!(matches!(
                    error,
                    Error::Plan {
                        source: plan::Error::Runner { .. }
                    }
                ));
            });
        }
    }

    pub(super) mod from_dispatch {
        use super::super::{
            CoverageDispatch, DispatchAttempt, Error, ModeAttempt, ModeDispatch, ModeSummary,
            MutationDispatch, PrimaryFailure, Report, mutation_mode_summary, summarize_mutation,
        };
        use super::coverage_dispatch::versions;
        use super::verified_coverage::{
            contract_inventory, summary_snapshot, with_changed_discovery,
        };
        use crate::adapters::coverage::TaskReport;
        use crate::cli::Mode;
        use crate::contracts::map::map_all;
        use crate::failure::ExitStatus;
        use crate::model::repository::{AbsolutePath, RepositorySnapshot};
        use crate::model::task::{
            self, CoverageClaim, JobLimit, Observation, Task, TaskFailure, TaskOutcome,
            TerminalState, Withheld,
        };
        use crate::plan::{self, plan_coverage, plan_default};
        use core::num::NonZeroUsize;
        use std::path::PathBuf;

        /// Builds one task in each implemented mode from one changed
        /// function and its complete contracts.
        fn with_tasks<T>(assertion: impl FnOnce(Task, Task, RepositorySnapshot) -> T) -> T {
            with_changed_discovery(|captured, root| {
                let targets = captured
                    .discovery()
                    .targets()
                    .targets()
                    .cloned()
                    .collect::<Vec<_>>();
                let contracts = map_all(
                    &targets,
                    captured.discovery().module_functions(),
                    &contract_inventory(),
                )
                .expect("the complete contracts must map");
                let jobs = JobLimit::new(NonZeroUsize::MIN).expect("one job must be valid");
                let test = plan_default(&targets, &contracts, &versions(), jobs, false)
                    .expect("the test plan must build")
                    .tasks()
                    .first()
                    .expect("the changed target must produce a test task")
                    .clone();
                let coverage = plan_coverage(&targets, &contracts, &versions(), jobs, false)
                    .expect("the coverage plan must build")
                    .plan()
                    .tasks()
                    .first()
                    .expect("the changed target must produce a coverage task")
                    .clone();
                let owned = AbsolutePath::parse("/owned").expect("the owned root must parse");
                let snapshot = summary_snapshot(root, captured.snapshot().after_tree(), &owned);
                assertion(test, coverage, snapshot)
            })
        }

        /// One task that reached no observation.
        fn withheld(task: Task) -> TaskOutcome {
            TaskOutcome {
                task,
                state: TerminalState::Withheld {
                    reason: Withheld::Unstarted,
                },
            }
        }

        #[test]
        fn refuses_a_post_plan_carrier_with_a_foreign_task_mode() {
            with_tasks(|test, _coverage, snapshot| {
                let error = ModeSummary::new(
                    snapshot,
                    ModeDispatch::Refused {
                        mode: Mode::Coverage,
                        outcomes: vec![withheld(test)],
                    },
                )
                .expect_err("a refused coverage run cannot carry a test-mode task");

                assert!(matches!(
                    error,
                    Error::Plan {
                        source: plan::Error::Model { .. }
                    }
                ));
            });
        }

        #[test]
        fn retains_valid_test_and_refused_summaries() {
            with_tasks(|_test, _coverage, snapshot| {
                let test = ModeSummary::new(snapshot.clone(), ModeDispatch::Test(Vec::new()))
                    .expect("an empty test dispatch must summarize");
                let refused = ModeSummary::new(
                    snapshot,
                    ModeDispatch::Refused {
                        mode: Mode::Test,
                        outcomes: Vec::new(),
                    },
                )
                .expect("an empty refused dispatch must summarize");

                assert_eq!(test.summary().mode(), Mode::Test);
                assert_eq!(refused.summary().mode(), Mode::Test);
                assert_eq!(test.into_render_parts().0.mode(), Mode::Test);
                assert_eq!(refused.into_render_parts().0.mode(), Mode::Test);
            });
        }

        /// A successful empty selection and an execution refusal cannot share a verdict.
        pub(in crate::pipeline) fn exercise_mode_attempt_passed(detail: &str) {
            with_tasks(|test, _coverage, snapshot| {
                let completed = ModeSummary::new(
                    snapshot.clone(),
                    ModeDispatch::Test(vec![TaskOutcome {
                        task: test.clone(),
                        state: TerminalState::Passed {
                            observation: Observation::blank(),
                        },
                    }]),
                )
                .expect("a completed test dispatch must summarize");
                assert_eq!(
                    completed.summary().verdict(),
                    task::AggregateVerdict::Passed
                );
                assert!(
                    ModeAttempt {
                        summary: completed,
                        failure: None,
                    }
                    .passed()
                );

                let failed_summary = ModeSummary::new(
                    snapshot.clone(),
                    ModeDispatch::Test(vec![TaskOutcome {
                        task: test,
                        state: TerminalState::Failed {
                            observation: Observation::blank(),
                            failure: TaskFailure::ZeroTestsSelected,
                        },
                    }]),
                )
                .expect("a failed test dispatch must summarize");
                assert!(
                    !ModeAttempt {
                        summary: failed_summary,
                        failure: None,
                    }
                    .passed()
                );

                let summary = ModeSummary::new(snapshot, ModeDispatch::Test(Vec::new()))
                    .expect("an empty test dispatch must summarize");
                let successful = ModeAttempt {
                    summary,
                    failure: None,
                };
                assert!(successful.passed());

                let failed = ModeAttempt {
                    summary: successful.summary,
                    failure: Some(
                        PrimaryFailure::from_error(Error::Tooling {
                            detail: detail.to_owned(),
                        })
                        .expect("a tooling refusal must be a primary failure"),
                    ),
                };
                assert!(!failed.passed());
            });
        }

        #[test]
        fn mode_attempt_passed_requires_no_primary_failure() {
            exercise_mode_attempt_passed("injected refusal");
        }

        #[test]
        fn refuses_a_nonprimary_error_in_a_post_plan_attempt() {
            with_tasks(|_test, _coverage, snapshot| {
                let error = ModeAttempt::new(
                    snapshot,
                    DispatchAttempt {
                        dispatch: ModeDispatch::Test(Vec::new()),
                        failure: Some(Error::Cleanup {
                            path: PathBuf::from("/retained"),
                            detail: "cleanup refused".to_owned(),
                            report: Box::new(Report {
                                events: String::new(),
                                summary: String::new(),
                                status: ExitStatus::Success,
                            }),
                        }),
                    },
                )
                .expect_err("cleanup is not an execution-phase primary");

                assert!(matches!(error, Error::Cleanup { .. }));
            });
        }

        /// One coverage task with a source-level passing claim.
        fn covered(task: Task) -> TaskOutcome {
            let claim = CoverageClaim::source_level_union(NonZeroUsize::MIN);
            TaskOutcome {
                task,
                state: TerminalState::Passed {
                    observation: Observation::blank().with_coverage_claim(claim),
                },
            }
        }

        #[test]
        fn refuses_a_coverage_task_in_a_test_summary() {
            with_tasks(|_test, coverage, snapshot| {
                let error =
                    ModeSummary::new(snapshot, ModeDispatch::Test(vec![withheld(coverage)]))
                        .expect_err("a foreign coverage task must refuse a test summary");

                assert!(matches!(
                    error,
                    Error::Plan {
                        source: plan::Error::Model { .. }
                    }
                ));
            });
        }

        #[test]
        fn refuses_a_test_task_in_a_coverage_summary() {
            with_tasks(|test, _coverage, snapshot| {
                let task = test.id().clone();
                let after_tree = snapshot.checkout();
                let dispatch = CoverageDispatch {
                    after_tree,
                    tasks: vec![task],
                    outcomes: vec![withheld(test)],
                    reports: Vec::new(),
                };

                let error = ModeSummary::new(snapshot, ModeDispatch::Coverage(dispatch))
                    .expect_err("a foreign test task must refuse a coverage summary");

                assert!(matches!(
                    error,
                    Error::Plan {
                        source: plan::Error::Model { .. }
                    }
                ));
            });
        }

        #[test]
        fn retains_a_nonempty_coverage_report_in_the_human_rendering() {
            with_tasks(|_test, coverage, snapshot| {
                let task = coverage.id().clone();
                let after_tree = snapshot.checkout();
                let report = TaskReport::new(
                    "cargo llvm-cov --branch".to_owned(),
                    PathBuf::from("/owned/unit/report/coverage.json"),
                    "every enforced coverage item executed\n".to_owned(),
                );
                let dispatch = CoverageDispatch {
                    after_tree,
                    tasks: vec![task.clone()],
                    outcomes: vec![covered(coverage)],
                    reports: vec![(task, report)],
                };

                let summarized = ModeSummary::new(snapshot, ModeDispatch::Coverage(dispatch))
                    .expect("a covered task and its report must summarize");
                assert_eq!(summarized.summary().mode(), Mode::Coverage);
                let (summary, human) = summarized.into_render_parts();

                assert_eq!(summary.count(), 1);
                assert!(human.contains("produced 1 report(s) for 1 task(s)"));
                assert!(human.contains("coverage command cargo llvm-cov --branch"));
                assert!(human.contains("coverage report /owned/unit/report/coverage.json"));
            });
        }

        #[test]
        fn retains_an_empty_mutation_projection_without_executor_authority() {
            with_tasks(|_test, _coverage, snapshot| {
                let after_tree = snapshot.checkout();
                let dispatch = MutationDispatch::Empty { after_tree };
                assert!(dispatch.completed_run().is_none());
                assert!(
                    ModeDispatch::Mutation(MutationDispatch::Empty { after_tree })
                        .outcomes()
                        .is_empty()
                );

                let summarized = summarize_mutation(snapshot, dispatch)
                    .expect("the empty mutation projection must summarize");
                assert_eq!(summarized.summary().mode(), Mode::Mutation);
                let (summary, human) = summarized.into_render_parts();

                assert_eq!(summary.mode(), Mode::Mutation);
                assert_eq!(summary.count(), 0);
                assert_eq!(
                    human,
                    format!(
                        "rust-test-isolator: mutation after tree {after_tree} produced 0 \
                         report(s) for 0 task(s)\n"
                    )
                );
            });
        }

        #[test]
        fn retains_a_mutation_summary_validation_refusal() {
            with_tasks(|_test, _coverage, snapshot| {
                let dispatch = MutationDispatch::Empty {
                    after_tree: snapshot.checkout(),
                };

                let error = mutation_mode_summary(
                    dispatch,
                    Err(task::Error::Empty {
                        domain: "injected mutation summary",
                    }),
                )
                .expect_err("a mutation summary model refusal must propagate");

                assert!(matches!(
                    error,
                    Error::Plan {
                        source: plan::Error::Model {
                            source: task::Error::Empty { .. },
                        },
                    }
                ));
            });
        }

        pub(in crate::pipeline) fn exercise() {
            retains_valid_test_and_refused_summaries();
            refuses_a_post_plan_carrier_with_a_foreign_task_mode();
            refuses_a_coverage_task_in_a_test_summary();
            refuses_a_test_task_in_a_coverage_summary();
            retains_a_nonempty_coverage_report_in_the_human_rendering();
            retains_an_empty_mutation_projection_without_executor_authority();
            retains_a_mutation_summary_validation_refusal();
        }
    }

    mod verified_test {
        use super::super::{Error, Request, RunControl, verified_test};
        use super::verified_coverage::{contract_inventory, with_changed_discovery};
        use crate::cli::Mode;
        use crate::model::repository::{ToolName, ToolVersions, Version};
        use crate::model::task::JobLimit;
        use crate::plan;
        use crate::process::{Cancellation, ProcessExecutor};
        use core::num::NonZeroUsize;
        use std::path::PathBuf;

        #[test]
        fn refuses_a_plan_without_the_pinned_runner() {
            with_changed_discovery(|captured, root| {
                let compiler = Version::parse("1.98.1").expect("the compiler version must parse");
                let versions = ToolVersions::new(vec![(ToolName::Rustc, compiler)])
                    .expect("the compiler-only table must build");
                let directory = PathBuf::from(root.to_string());
                let owned = directory.join("owned");
                let request = Request {
                    selector: Some("HEAD".to_owned()),
                    functions: Vec::new(),
                    all_functions: false,
                    mode: Mode::Test.into(),
                    jobs: JobLimit::new(NonZeroUsize::MIN).expect("one job is valid"),
                    fail_fast: false,
                    verbose: false,
                };

                let error = verified_test(
                    ProcessExecutor,
                    &directory,
                    &owned,
                    captured.discovery(),
                    &contract_inventory(),
                    super::super::CargoExecutionContext::new(
                        &versions,
                        &super::super::fixture_build_configuration(),
                    ),
                    RunControl::new(&request, &Cancellation::new()),
                )
                .expect_err("a plan without cargo-nextest must be refused");

                assert!(matches!(
                    error,
                    Error::Plan {
                        source: plan::Error::Runner { .. }
                    }
                ));
            });
        }
    }

    mod boundary_contract {
        use super::super::{
            artifact_executor_error, coverage_error, discovery_error, nextest_runner_failure,
            owned_root_error, postflight_error, task_root,
        };
        use crate::adapters::{coverage, mutation, nextest};
        use crate::cargo::metadata;
        use crate::contracts::{inventory, map};
        use crate::discover::targets;
        use crate::evidence;
        use crate::failure::{ExitStatus, FailureClass};
        use crate::git::{normalize, postflight, snapshot};
        use crate::model::selector;
        use crate::model::task::{ExternalCommand, Observation, TaskFailure, TerminalState};
        use crate::pipeline::{Error, PrimaryFailure, Report};
        use crate::plan;
        use crate::process::ArtifactCause;
        use crate::scheduler::RunnerFailure;
        use core::error::Error as _;
        use std::io;

        #[test]
        #[expect(
            clippy::too_many_lines,
            reason = "one exhaustive table proves the closed pipeline error boundary"
        )]
        fn errors_retain_their_classes_statuses_and_renderings() {
            let errors = [
                Error::Selector {
                    source: selector::Error::Empty { domain: "selector" },
                },
                Error::Preflight {
                    source: snapshot::Error::Unresolvable { expression: "HEAD" },
                },
                Error::Resolve {
                    source: normalize::Error::Status {
                        detail: "invalid status".to_owned(),
                    },
                },
                Error::Workspace {
                    source: metadata::Error::Failed {
                        detail: "metadata failed".to_owned(),
                    },
                },
                Error::Discovery {
                    source: Box::new(targets::Error::UnconfiguredPackage {
                        package: "alpha".to_owned(),
                    }),
                },
                Error::Inventory {
                    source: inventory::Error::Schema {
                        detail: "invalid inventory".to_owned(),
                    },
                },
                Error::Contracts {
                    source: map::Error::Unmapped {
                        targets: Vec::new(),
                    },
                },
                Error::Plan {
                    source: plan::Error::Runner {
                        detail: "runner absent".to_owned(),
                    },
                },
                Error::Coverage {
                    source: coverage::Error::InputPath {
                        path: "relative".to_owned(),
                        detail: "not absolute".to_owned(),
                    },
                },
                Error::Mutation {
                    source: mutation::Error::ArtifactPath {
                        detail: "not absolute".to_owned(),
                    },
                },
                Error::CoverageReports {
                    source: RunnerFailure::new(FailureClass::Internal, "poisoned reports"),
                },
                Error::MutationReports {
                    source: RunnerFailure::new(FailureClass::Verification, "invalid outcomes"),
                },
                Error::Postflight {
                    source: postflight::Error::Snapshot {
                        source: snapshot::Error::Unresolvable { expression: "HEAD" },
                    },
                },
                Error::Tooling {
                    detail: "tool failed".to_owned(),
                },
                Error::Evidence {
                    source: evidence::Error::UnsupportedSchemaVersion {
                        version: "2".to_owned(),
                    },
                },
                Error::OwnedRoot {
                    detail: "read only".to_owned(),
                },
                Error::Cleanup {
                    path: "/owned/refused".into(),
                    detail: "read only".to_owned(),
                    report: Box::new(Report {
                        events: String::new(),
                        summary: String::new(),
                        status: ExitStatus::Failed(FailureClass::Repository),
                    }),
                },
                Error::Directory {
                    directory: "relative".to_owned(),
                },
            ];
            let classes = [
                FailureClass::Selector,
                FailureClass::Repository,
                FailureClass::Tooling,
                FailureClass::Tooling,
                FailureClass::Discovery,
                FailureClass::Tooling,
                FailureClass::Contract,
                FailureClass::Tooling,
                FailureClass::Internal,
                FailureClass::Internal,
                FailureClass::Internal,
                FailureClass::Verification,
                FailureClass::Repository,
                FailureClass::Tooling,
                FailureClass::Tooling,
                FailureClass::Repository,
                FailureClass::Repository,
                FailureClass::Repository,
            ];
            for (error, class) in errors.into_iter().zip(classes) {
                assert_eq!(error.class(), class);
                assert_eq!(error.exit_status(), ExitStatus::Failed(class));
                assert!(!error.to_string().is_empty());
                assert!(error.source().is_none());
                assert!(error.cleanup_failure().is_none());
                match PrimaryFailure::from_error(error.clone()) {
                    Ok(primary) => {
                        assert_eq!(primary.class(), class);
                        assert_eq!(primary.to_string(), error.to_string());
                    }
                    Err(rejected) => {
                        assert!(matches!(error, Error::Cleanup { .. }));
                        assert_eq!(rejected, error);
                    }
                }
            }
        }

        #[test]
        fn private_boundary_adapters_retain_their_failure_classes() {
            let owned = owned_root_error(io::Error::other("read only"));
            assert!(matches!(owned, Error::OwnedRoot { .. }));

            let artifact = artifact_executor_error(ArtifactCause::Io {
                operation: "open invocation root",
                detail: "read only".to_owned(),
            });
            assert!(matches!(artifact, Error::OwnedRoot { .. }));

            let discovery = discovery_error(targets::Error::UnconfiguredPackage {
                package: "alpha".to_owned(),
            });
            assert!(matches!(discovery, Error::Discovery { .. }));

            let coverage = coverage_error(coverage::Error::InputPath {
                path: "relative".to_owned(),
                detail: "not absolute".to_owned(),
            });
            assert!(matches!(coverage, Error::Coverage { .. }));

            let runner = nextest_runner_failure(nextest::Error::ForeignScope { mode: "coverage" })
                .expect_err("a pre-child nextest refusal must remain unobserved");
            assert_eq!(runner.class, FailureClass::Internal);

            let attempted = Observation::blank().with_command(ExternalCommand::new(
                "cargo".to_owned(),
                vec!["nextest".to_owned(), "list".to_owned()],
            ));
            let observed = nextest_runner_failure(nextest::Error::Observed {
                source: Box::new(nextest::Error::Inventory {
                    source: inventory::Error::Schema {
                        detail: "invalid inventory".to_owned(),
                    },
                }),
                observation: Box::new(attempted),
            })
            .expect("a post-child nextest refusal must remain observed");
            assert!(matches!(
                observed,
                TerminalState::Failed {
                    observation,
                    failure: TaskFailure::RunnerFailure { .. },
                } if observation.command().is_some_and(|command| command.program() == "cargo")
            ));

            let postflight = postflight_error(postflight::Error::Snapshot {
                source: snapshot::Error::Unresolvable { expression: "HEAD" },
            });
            assert!(matches!(postflight, Error::Postflight { .. }));

            let absent =
                task_root(&[], "absent", "fixture").expect_err("an unassigned task must refuse");
            assert_eq!(absent.class, FailureClass::Internal);
        }
    }

    /// Owned and reference conversions with independently scoped contracts.
    const REFERENCE_CONVERSION_LIBRARY: &str = r#"
pub struct Input(pub u8);
pub struct RoutingInput(pub u8);
impl TryFrom<Input> for RoutingInput {
    type Error = ();
    fn try_from(input: Input) -> Result<Self, Self::Error> { Ok(Self(input.0)) }
}
impl TryFrom<&str> for RoutingInput {
    type Error = ();
    fn try_from(input: &str) -> Result<Self, Self::Error> {
        Ok(Self(input.len() as u8))
    }
}
impl TryFrom<&mut Input> for RoutingInput {
    type Error = ();
    fn try_from(input: &mut Input) -> Result<Self, Self::Error> {
        Ok(Self(input.0 + 0))
    }
}
#[cfg(test)]
mod tests {
    mod routing_input {
        mod try_from {
            mod input {
                #[test]
                fn converts() {
                    assert_eq!(crate::RoutingInput::try_from(crate::Input(3)).unwrap().0, 3);
                }
            }
            mod shared_ref {
                mod str {
                    #[test]
                    fn converts() {
                        assert_eq!(crate::RoutingInput::try_from("abc").unwrap().0, 3);
                    }
                }
            }
            mod mut_ref {
                mod input {
                    #[test]
                    fn converts() {
                        assert_eq!(crate::RoutingInput::try_from(&mut crate::Input(3)).unwrap().0, 3);
                    }
                }
            }
        }
    }
}
#[cfg(test)]
mod proptests {
    mod routing_input {
        mod try_from {
            mod input {
                #[test]
                fn converts() {
                    for value in 0..8 {
                        assert_eq!(crate::RoutingInput::try_from(crate::Input(value)).unwrap().0, value);
                    }
                }
            }
            mod shared_ref {
                mod str {
                    #[test]
                    fn converts() {
                        for text in ["", "a", "abc"] {
                            assert_eq!(crate::RoutingInput::try_from(text).unwrap().0, text.len() as u8);
                        }
                    }
                }
            }
            mod mut_ref {
                mod input {
                    #[test]
                    fn converts() {
                        for value in 0..8 {
                            assert_eq!(crate::RoutingInput::try_from(&mut crate::Input(value)).unwrap().0, value);
                        }
                    }
                }
            }
        }
    }
}
"#;

    /// The fixture package's manifest.
    const MANIFEST: &str = "[package]\n\
        name = \"witness\"\n\
        version = \"0.1.0\"\n\
        edition = \"2021\"\n\
        \n\
        [lib]\n\
        path = \"src/lib.rs\"\n";

    /// A fixture manifest whose sole library artifact is a C-compatible
    /// dynamic library.
    const CDYLIB_MANIFEST: &str = "[package]\n\
        name = \"witness\"\n\
        version = \"0.1.0\"\n\
        edition = \"2021\"\n\
        \n\
        [lib]\n\
        path = \"src/lib.rs\"\n\
        crate-type = [\"cdylib\"]\n";

    /// A fixture manifest containing one binary that default features do not
    /// enable.
    const REQUIRED_FEATURE_MANIFEST: &str = "[package]\n\
        name = \"witness\"\n\
        version = \"0.1.0\"\n\
        edition = \"2021\"\n\
        \n\
        [features]\n\
        disabled = []\n\
        \n\
        [lib]\n\
        path = \"src/lib.rs\"\n\
        \n\
        [[bin]]\n\
        name = \"disabled\"\n\
        path = \"src/bin/disabled.rs\"\n\
        required-features = [\"disabled\"]\n";

    /// A fixture manifest whose library root is the repository-root
    /// `lib.rs` file.
    const ROOT_LIBRARY_MANIFEST: &str = "[package]\n\
        name = \"witness\"\n\
        version = \"0.1.0\"\n\
        edition = \"2021\"\n\
        \n\
        [lib]\n\
        path = \"lib.rs\"\n";

    /// The fixture library, following the adopted test convention in
    /// both classes.
    const LIBRARY: &str = "//! Witness library following the adopted test convention.\n\
        \n\
        /// Doubles a value.\n\
        #[must_use]\n\
        pub fn double(value: u64) -> u64 {\n\
        \x20   value * 2\n\
        }\n\
        \n\
        #[cfg(test)]\n\
        mod tests {\n\
        \x20   mod double {\n\
        \x20       #[test]\n\
        \x20       fn doubles_two() {\n\
        \x20           assert_eq!(crate::double(2), 4);\n\
        \x20       }\n\
        \x20   }\n\
        }\n\
        \n\
        #[cfg(test)]\n\
        mod proptests {\n\
        \x20   mod double {\n\
        \x20       #[test]\n\
        \x20       fn doubles_every_small_value() {\n\
        \x20           for value in 0..8 {\n\
        \x20               assert_eq!(crate::double(value), value + value);\n\
        \x20           }\n\
        \x20       }\n\
        \x20   }\n\
        }\n";

    /// A zero-input function with a unit contract and no property module.
    const ZERO_INPUT_LIBRARY: &str = "//! Zero-input witness library.\n\
        \n\
        /// Returns the fixture value.\n\
        #[must_use]\n\
        pub fn double() -> u64 {\n\
        \x20   2\n\
        }\n\
        \n\
        #[cfg(test)]\n\
        mod tests {\n\
        \x20   mod double {\n\
        \x20       #[test]\n\
        \x20       fn returns_two() {\n\
        \x20           assert_eq!(crate::double(), 2);\n\
        \x20       }\n\
        \x20   }\n\
        }\n";

    /// The committed zero-input body line.
    const ZERO_INPUT_BODY: &str = "\x20   2";

    /// A type-explicit but behavior-preserving zero-input body line.
    const ZERO_INPUT_CHANGE: &str = "\x20   2_u64";

    /// The changed library whose contract still holds.
    const CORRECT_CHANGE: &str = "\x20   value.wrapping_mul(2)";

    /// The changed library whose contract no longer holds.
    const BROKEN_CHANGE: &str = "\x20   value * 3";

    /// A contract-preserving branch neither fixture class reaches.
    const UNCOVERED_CHANGE: &str = "\x20   if value == u64::MAX {\n\
        \x20       value\n\
        \x20   } else {\n\
        \x20       value.wrapping_mul(2)\n\
        \x20   }";

    /// The committed body line every change replaces.
    const ORIGINAL_BODY: &str = "\x20   value * 2";

    /// A library containing only a recognized non-targeting struct.
    const STRUCT_LIBRARY: &str = "pub struct Record {\n\
        \x20   pub value: u8,\n\
        }\n";

    /// The struct-only library after its field changes.
    const STRUCT_CHANGE: &str = "pub struct Record {\n\
        \x20   pub value: u16,\n\
        }\n";

    /// A manifest whose default feature is on.
    const FEATURE_MANIFEST: &str = "[package]\n\
        name = \"witness\"\n\
        version = \"0.1.0\"\n\
        edition = \"2021\"\n\
        \n\
        [features]\n\
        default = [\"extra\"]\n\
        extra = []\n\
        \n\
        [lib]\n\
        path = \"src/lib.rs\"\n";

    /// A library whose only function is gated on the default feature.
    const FEATURE_LIBRARY: &str = "//! Witness library gated on a default-on feature.\n\
        \n\
        /// Doubles a value when the feature is enabled.\n\
        #[cfg(feature = \"extra\")]\n\
        #[must_use]\n\
        pub fn double(value: u64) -> u64 {\n\
        \x20   value * 2\n\
        }\n\
        \n\
        #[cfg(test)]\n\
        mod tests {\n\
        \x20   mod double {\n\
        \x20       #[test]\n\
        \x20       fn doubles_two() {\n\
        \x20           assert_eq!(crate::double(2), 4);\n\
        \x20       }\n\
        \x20   }\n\
        }\n\
        \n\
        #[cfg(test)]\n\
        mod proptests {\n\
        \x20   mod double {\n\
        \x20       #[test]\n\
        \x20       fn doubles_every_small_value() {\n\
        \x20           for value in 0..8 {\n\
        \x20               assert_eq!(crate::double(value), value + value);\n\
        \x20           }\n\
        \x20       }\n\
        \x20   }\n\
        }\n";

    /// A library whose changed function is private and reachable only
    /// through its module's public contract.
    const PRIVATE_LIBRARY: &str = "//! Witness library with a private helper.\n\
        \n\
        /// Describes a value's magnitude.\n\
        #[must_use]\n\
        pub fn describe(value: u64) -> &'static str {\n\
        \x20   if is_large(value) { \"large\" } else { \"small\" }\n\
        }\n\
        \n\
        fn is_large(value: u64) -> bool {\n\
        \x20   value > 100\n\
        }\n\
        \n\
        #[cfg(test)]\n\
        mod tests {\n\
        \x20   mod describe {\n\
        \x20       #[test]\n\
        \x20       fn one_is_small() {\n\
        \x20           assert_eq!(crate::describe(1), \"small\");\n\
        \x20       }\n\
        \x20   }\n\
        }\n\
        \n\
        #[cfg(test)]\n\
        mod proptests {\n\
        \x20   mod describe {\n\
        \x20       #[test]\n\
        \x20       fn classification_is_total() {\n\
        \x20           for value in 0..4 {\n\
        \x20               assert!(!crate::describe(value).is_empty());\n\
        \x20           }\n\
        \x20       }\n\
        \x20   }\n\
        }\n";

    /// A private target whose public contract has an inactive same-key twin
    /// with a different property-test requirement.
    const CFG_TWIN_PRIVATE_LIBRARY: &str = "//! Cfg-exclusive private-contract witness.\n\
        \n\
        /// Describes the active configuration.\n\
        #[cfg(feature = \"extra\")]\n\
        #[must_use]\n\
        pub fn describe() -> &'static str {\n\
        \x20   secret()\n\
        }\n\
        \n\
        /// Describes one value only when the default feature is absent.\n\
        #[cfg(not(feature = \"extra\"))]\n\
        #[must_use]\n\
        pub fn describe(value: u64) -> &'static str {\n\
        \x20   if value == 0 { \"zero\" } else { \"nonzero\" }\n\
        }\n\
        \n\
        fn secret() -> &'static str {\n\
        \x20   \"active\"\n\
        }\n\
        \n\
        #[cfg(test)]\n\
        mod tests {\n\
        \x20   mod describe {\n\
        \x20       #[test]\n\
        \x20       fn reports_the_active_configuration() {\n\
        \x20           assert_eq!(crate::describe(), \"active\");\n\
        \x20       }\n\
        \x20   }\n\
        }\n";

    /// The private library's committed body line.
    const PRIVATE_BODY: &str = "\x20   value > 100";

    /// The private library's changed body line, which keeps the
    /// public contract passing.
    const PRIVATE_CHANGE: &str = "\x20   value >= 101";

    /// A library declaring two same-named methods on distinct owners.
    const COLLIDING_LIBRARY: &str = "//! Witness library with owner-qualified contracts.\n\
        \n\
        /// The first owner.\n\
        pub struct Alpha;\n\
        \n\
        /// The second owner.\n\
        pub struct Beta;\n\
        \n\
        impl Alpha {\n\
        \x20   /// Names the alpha.\n\
        \x20   #[must_use]\n\
        \x20   pub fn name() -> &'static str {\n\
        \x20       \"alpha\"\n\
        \x20   }\n\
        }\n\
        \n\
        impl Beta {\n\
        \x20   /// Names the beta.\n\
        \x20   #[must_use]\n\
        \x20   pub fn name() -> &'static str {\n\
        \x20       \"beta\"\n\
        \x20   }\n\
        }\n\
        \n\
        #[cfg(test)]\n\
        mod tests {\n\
        \x20   mod alpha {\n\
        \x20       mod name {\n\
        \x20           #[test]\n\
        \x20           fn names_alpha() {\n\
        \x20               assert_eq!(crate::Alpha::name(), \"ALPHA\");\n\
        \x20           }\n\
        \x20       }\n\
        \x20   }\n\
        \n\
        \x20   mod beta {\n\
        \x20       mod name {\n\
        \x20           #[test]\n\
        \x20           fn names_beta() {\n\
        \x20               assert_eq!(crate::Beta::name(), \"beta\");\n\
        \x20           }\n\
        \x20       }\n\
        \x20   }\n\
        }\n";

    /// The colliding library's committed body line.
    const COLLIDING_BODY: &str = "\x20       \"alpha\"";

    /// The colliding library's changed body line.
    const COLLIDING_CHANGE: &str = "\x20       \"ALPHA\"";

    /// A library whose distinct owner spellings project to one test module.
    const NORMALIZED_COLLISION_LIBRARY: &str = "//! Witness library with a normalized owner collision.\n\
        \n\
        /// A conventional URL owner.\n\
        pub struct Url;\n\
        \n\
        /// An acronym URL owner.\n\
        pub struct URL;\n\
        \n\
        impl Url {\n\
        \x20   /// Parses through the conventional owner.\n\
        \x20   #[must_use]\n\
        \x20   pub fn parse() -> &'static str {\n\
        \x20       \"url\"\n\
        \x20   }\n\
        }\n\
        \n\
        impl URL {\n\
        \x20   /// Parses through the acronym owner.\n\
        \x20   #[must_use]\n\
        \x20   pub fn parse() -> &'static str {\n\
        \x20       \"URL\"\n\
        \x20   }\n\
        }\n";

    /// The normalized-collision library's committed body line.
    const NORMALIZED_COLLISION_BODY: &str = "\x20       \"url\"";

    /// The normalized-collision library's changed body line.
    const NORMALIZED_COLLISION_CHANGE: &str = "\x20       \"Url\"";

    mod class {
        use crate::adapters::coverage::Error as CoverageError;
        use crate::failure::{ExitStatus, FailureClass};
        use crate::pipeline::{Error, Report};
        use crate::scheduler::RunnerFailure;
        use std::path::PathBuf;

        #[test]
        fn reports_a_cleanup_refusal_as_a_repository_failure() {
            let error = Error::Cleanup {
                path: PathBuf::from("/owned/refused"),
                detail: "refused".to_owned(),
                report: Box::new(Report {
                    events: String::new(),
                    summary: String::new(),
                    status: ExitStatus::Failed(FailureClass::Repository),
                }),
            };

            assert_eq!(error.class(), FailureClass::Repository);
        }

        #[test]
        fn preserves_each_coverage_refusal_class() {
            let coverage = Error::Coverage {
                source: CoverageError::InputPath {
                    path: "relative".to_owned(),
                    detail: "not absolute".to_owned(),
                },
            };
            let reports = Error::CoverageReports {
                source: RunnerFailure::new(FailureClass::Internal, "poisoned reports"),
            };

            assert_eq!(coverage.class(), FailureClass::Internal);
            assert_eq!(reports.class(), FailureClass::Internal);
        }
    }

    mod error_display {
        use crate::adapters::coverage::Error as CoverageError;
        use crate::failure::{ExitStatus, FailureClass};
        use crate::pipeline::{Error, Report};
        use crate::scheduler::RunnerFailure;
        use std::path::PathBuf;

        #[test]
        fn renders_the_exact_cleanup_path_and_detail() {
            let error = Error::Cleanup {
                path: PathBuf::from("/owned/refused"),
                detail: "refused".to_owned(),
                report: Box::new(Report {
                    events: String::new(),
                    summary: String::new(),
                    status: ExitStatus::Failed(FailureClass::Repository),
                }),
            };

            assert_eq!(
                error.to_string(),
                "the invocation-owned output root /owned/refused could not be removed: refused"
            );
        }

        #[test]
        fn renders_each_coverage_refusal_detail() {
            let coverage = Error::Coverage {
                source: CoverageError::InputPath {
                    path: "relative".to_owned(),
                    detail: "not absolute".to_owned(),
                },
            };
            let reports = Error::CoverageReports {
                source: RunnerFailure::new(FailureClass::Internal, "poisoned reports"),
            };

            assert_eq!(
                coverage.to_string(),
                "coverage input path relative is unusable: not absolute"
            );
            assert_eq!(reports.to_string(), "poisoned reports");
        }
    }

    #[expect(
        clippy::panic,
        reason = "let-else destructuring in strict probe-carrier fixtures refuses by panicking"
    )]
    pub(super) mod helper_boundaries {
        use super::super::{
            CompletedProbe, Error, PrimaryFailure, Request, RunFailure, absolute_directory,
            before_report, before_report_discovery, before_report_mode, before_report_preflight,
            before_report_probe, build_configuration, cargo_environment, cargo_workspace,
            cargo_workspace_absolute, cargo_workspace_from_manifest, cargo_workspace_subdirectory,
            completed_probe_pair_refusal, configuration_arguments, configuration_snapshot_error,
            configurations, current_directory_failure, exact_cargo_version, inventory,
            inventory_for_run, prepare_cargo_lockfile, probe_with_capture,
            run_with_cleanup_and_root, tool_versions,
        };
        use crate::cargo::configuration::{ConfigurationInputs, Error as ConfigurationError};
        use crate::cli::Mode;
        use crate::contracts::map::{Error as ContractMapError, Unmapped};
        use crate::failure::FailureClass;
        use crate::git::snapshot;
        use crate::model::function::{PackageName, TargetKind, TargetName};
        use crate::model::repository::{
            AbsolutePath, Subdirectory, ToolName, ToolVersions, Version,
        };
        use crate::model::task::{Capture, FailedExit, JobLimit, Observation};
        use crate::plan::Error as PlanError;
        use crate::process::{
            CancellableChildExecution, Cancellation, ChildRequest, ChildResult, Completion,
            Error as ProcessError, Executor, ProcessExecutor, StdoutCapture,
            default_execute_cancellable,
        };
        use core::cell::{Cell, RefCell};
        use core::error::Error as _;
        use core::fmt;
        use core::num::{NonZeroU8, NonZeroUsize};
        use std::collections::BTreeSet;
        #[cfg(unix)]
        use std::ffi::OsString;
        use std::fs;
        use std::io;
        #[cfg(unix)]
        use std::os::unix::ffi::OsStringExt as _;
        #[cfg(unix)]
        use std::os::unix::fs::symlink;
        use std::path::Path;
        #[cfg(unix)]
        use std::path::PathBuf;
        use tempfile::tempdir;

        /// A deterministic child-result queue.
        pub(in crate::pipeline) struct Replay {
            /// Answers returned in issue order.
            answers: RefCell<Vec<Result<ChildResult, ProcessError>>>,
            /// Requests issued through the boundary.
            requests: RefCell<Vec<ChildRequest>>,
        }

        impl Replay {
            /// Builds one answer queue.
            pub(in crate::pipeline) fn new(
                answers: Vec<Result<ChildResult, ProcessError>>,
            ) -> Self {
                Self {
                    answers: RefCell::new(answers),
                    requests: RefCell::new(Vec::new()),
                }
            }
        }

        impl fmt::Debug for Replay {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("Replay")
            }
        }

        impl Executor for Replay {
            fn execute(&self, request: &ChildRequest) -> Result<ChildResult, ProcessError> {
                self.requests.borrow_mut().push(request.clone());
                let mut answers = self.answers.borrow_mut();
                if answers.is_empty() {
                    return Err(ProcessError::Spawn {
                        command: request.rendered(),
                        detail: "the replay ran out of answers".to_owned(),
                    });
                }
                answers.remove(0)
            }

            #[inline]
            fn execute_cancellable(
                &self,
                request: &ChildRequest,
                cancellation: &Cancellation,
            ) -> Result<CancellableChildExecution, ProcessError> {
                default_execute_cancellable(self, request, cancellation)
            }
        }

        /// One completed child answer.
        pub(in crate::pipeline) fn child(
            stdout: &str,
            stdout_total: u64,
            stderr: &str,
            completion: Completion,
        ) -> ChildResult {
            let stderr_total = u64::try_from(stderr.len()).unwrap_or(u64::MAX);
            ChildResult {
                completion,
                observation: Observation::captured(
                    Capture::new(stdout, stdout_total).expect("the fixture output must record"),
                    Capture::new(stderr, stderr_total)
                        .expect("the fixture diagnostics must record"),
                ),
            }
        }

        /// One successful child answer with complete output.
        pub(in crate::pipeline) fn success(stdout: &str) -> ChildResult {
            let total = u64::try_from(stdout.len()).unwrap_or(u64::MAX);
            child(stdout, total, "", Completion::Succeeded)
        }

        /// The common tool table accepted before a mode-specific pin exists.
        fn common_versions() -> ToolVersions {
            ToolVersions::new(vec![
                (
                    ToolName::Cargo,
                    Version::parse("1.98.1").expect("the Cargo version must parse"),
                ),
                (
                    ToolName::Rustc,
                    Version::parse("1.98.1").expect("the rustc version must parse"),
                ),
            ])
            .expect("the common tool table must build")
        }

        /// The common tool table plus the exact inventory runner.
        pub(in crate::pipeline) fn inventory_versions() -> ToolVersions {
            ToolVersions::new(vec![
                (
                    ToolName::Cargo,
                    Version::parse("1.98.1").expect("the Cargo version must parse"),
                ),
                (
                    ToolName::Rustc,
                    Version::parse("1.98.1").expect("the rustc version must parse"),
                ),
                (
                    ToolName::CargoNextest,
                    Version::parse("0.9.122").expect("the nextest version must parse"),
                ),
            ])
            .expect("the inventory tool table must build")
        }

        #[test]
        fn probe_classifies_every_child_outcome_and_capture_shape() {
            let directory = Path::new("/workspace");
            let cancellation = Cancellation::new();
            let success = Replay::new(vec![Ok(success("answer\n"))]);
            let answer = probe_with_capture(
                &success,
                directory,
                "probe",
                Vec::new(),
                StdoutCapture::Diagnostic,
                &cancellation,
            )
            .expect("successful output must return");
            assert_eq!(answer, "answer\n");

            let process = Replay::new(vec![Err(ProcessError::Spawn {
                command: "probe".to_owned(),
                detail: "absent".to_owned(),
            })]);
            assert!(matches!(
                probe_with_capture(
                    &process,
                    directory,
                    "probe",
                    Vec::new(),
                    StdoutCapture::Diagnostic,
                    &cancellation,
                ),
                Err(Error::Tooling { .. })
            ));

            let truncated = Replay::new(vec![Ok(child("prefix", 7, "", Completion::Succeeded))]);
            let bound = probe_with_capture(
                &truncated,
                directory,
                "probe",
                Vec::new(),
                StdoutCapture::Diagnostic,
                &cancellation,
            )
            .expect_err("truncated output must refuse");
            assert!(bound.to_string().contains("capture bound"));

            let code = NonZeroU8::new(1).expect("one is non-zero");
            let failed = Replay::new(vec![Ok(child(
                "",
                0,
                "failure",
                Completion::Failed {
                    exit: FailedExit::Code { code },
                },
            ))]);
            let exit = probe_with_capture(
                &failed,
                directory,
                "probe",
                Vec::new(),
                StdoutCapture::Diagnostic,
                &cancellation,
            )
            .expect_err("an unsuccessful child must refuse");
            assert!(exit.to_string().contains("failure"));
        }

        #[test]
        fn source_proven_probe_projection_retains_the_completed_child() {
            let source = tool_versions(
                &Replay::new(vec![Ok(success("cargo not-a-version\n"))]),
                Path::new("/workspace"),
                &[],
                &Cancellation::new(),
            )
            .expect_err("an invalid exact identity must refuse after completion");
            assert!(matches!(source, Error::CompletedChild { .. }));
            assert_eq!(source.class(), FailureClass::Tooling);
            assert_eq!(
                source.source().map(ToString::to_string),
                Some(source.to_string())
            );
            let primary = PrimaryFailure::from_error(source.clone())
                .expect("a completed-child refusal must retain its primary");
            assert_eq!(primary.class(), FailureClass::Tooling);
            let RunFailure::BeforeReport(failure) = before_report_probe(source) else {
                return;
            };
            let request = Request {
                selector: Some("HEAD".to_owned()),
                functions: Vec::new(),
                all_functions: false,
                mode: Mode::Test.into(),
                jobs: JobLimit::new(NonZeroUsize::MIN).expect("one job must be valid"),
                fail_fast: false,
                verbose: false,
            };

            let report = before_report(&request, &failure, Vec::new())
                .expect("completed probe evidence must compose");
            let event: serde_json::Value =
                serde_json::from_str(report.events.trim()).expect("the taskless event must parse");

            let observed = [
                "/failure/kind",
                "/failure/stage",
                "/failure/children/0/request/program",
                "/failure/children/0/child/completion/kind",
            ]
            .map(|pointer| event.pointer(pointer).and_then(serde_json::Value::as_str));
            assert_eq!(
                observed,
                [
                    Some("child_refusal"),
                    Some("probe"),
                    Some("cargo"),
                    Some("succeeded"),
                ]
            );
        }

        #[test]
        fn rootless_preflight_refusals_emit_one_taskless_document_without_cleanup() {
            let request = Request {
                selector: Some("HEAD".to_owned()),
                functions: Vec::new(),
                all_functions: false,
                mode: Mode::Test.into(),
                jobs: JobLimit::new(NonZeroUsize::MIN).expect("one job must be valid"),
                fail_fast: false,
                verbose: false,
            };
            let cleanup_called = Cell::new(false);
            let root = run_with_cleanup_and_root(
                ProcessExecutor,
                &request,
                Path::new("/workspace"),
                &Cancellation::new(),
                Box::new(|_owned| {
                    cleanup_called.set(true);
                    Ok(())
                }),
                Err(Error::OwnedRoot {
                    detail: "permission denied".to_owned(),
                }),
            )
            .expect_err("root creation refusal must report before cleanup");
            let current = current_directory_failure(&request, io::ErrorKind::NotFound);

            assert_eq!(
                current.to_string(),
                "the current directory could not be read: entity not found"
            );

            for error in [&root, &current] {
                let report = error
                    .terminal_report()
                    .expect("a rootless refusal must retain terminal evidence");
                let event: serde_json::Value = serde_json::from_str(report.events.trim())
                    .expect("the rootless event must parse");
                let observed = ["/event", "/failure/stage", "/failure/class"]
                    .map(|pointer| event.pointer(pointer).and_then(serde_json::Value::as_str));
                assert_eq!(
                    observed,
                    [
                        Some("invocation_failure"),
                        Some("preflight"),
                        Some("repository"),
                    ]
                );
                assert!(
                    event
                        .get("retained_artifacts")
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(Vec::is_empty)
                );
                assert!(event.get("run_id").is_none());
                assert!(event.get("task_id").is_none());
            }
            assert!(!cleanup_called.get());
        }

        #[test]
        fn completed_probe_refusal_preserves_duplicate_request_results() {
            let request = ChildRequest {
                program: "cargo".to_owned(),
                arguments: vec!["rustc".to_owned()],
                directory: Path::new("/workspace").to_path_buf(),
                environment: Vec::new(),
                stdout_capture: StdoutCapture::Diagnostic,
            };
            let child = success("unix\n");
            let probe = CompletedProbe {
                request: request.clone(),
                child: child.clone(),
            };
            let error = completed_probe_pair_refusal(
                Error::Tooling {
                    detail: "duplicate probes disagreed".to_owned(),
                },
                probe.clone(),
                probe,
            );
            let Error::CompletedChild { failure } = error else {
                panic!("the paired probes must produce completed-child evidence")
            };

            assert_eq!(
                failure
                    .children()
                    .map(|(observed_request, observed_child)| {
                        (observed_request.clone(), observed_child.clone())
                    })
                    .collect::<Vec<_>>(),
                vec![(request.clone(), child.clone()), (request, child)]
            );
        }

        #[test]
        fn configuration_helpers_retain_invalid_reports() {
            let directory = Path::new("/workspace");
            let cancellation = Cancellation::new();
            let unavailable = || {
                Err(ProcessError::Spawn {
                    command: "probe".to_owned(),
                    detail: "injected".to_owned(),
                })
            };
            let triple = Replay::new(vec![Ok(success("not a target\n"))]);
            assert!(matches!(
                build_configuration(&triple, directory, &cancellation),
                Err(Error::CompletedChild { failure })
                    if matches!(&failure.primary, Error::Tooling { .. })
            ));
            assert!(matches!(
                build_configuration(&Replay::new(vec![unavailable()]), directory, &cancellation,),
                Err(Error::Tooling { .. })
            ));

            let valid = Replay::new(vec![Ok(success(
                "unix\ntarget_arch=\"aarch64\"\nfeature=\"extra\"\ncustom\n",
            ))]);
            let package = PackageName::parse("alpha").expect("the package must parse");
            let owned = AbsolutePath::parse("/owned").expect("the owned root must parse");
            let configured = configurations(
                &valid,
                directory,
                &owned,
                &super::super::fixture_build_configuration(),
                &[super::super::fixture_source_target()],
                &cancellation,
            )
            .expect("built-in atoms must configure");
            assert!(configured.get(&package).is_some());
            assert_eq!(
                valid
                    .requests
                    .borrow()
                    .first()
                    .expect("the Cargo-driven cfg probe must run")
                    .rendered(),
                "cargo rustc --locked --profile test --target x86_64-unknown-linux-gnu --package alpha --lib -- --print cfg"
            );
            assert!(matches!(
                configurations(
                    &Replay::new(vec![unavailable()]),
                    directory,
                    &owned,
                    &super::super::fixture_build_configuration(),
                    &[super::super::fixture_source_target()],
                    &cancellation,
                ),
                Err(Error::Tooling { .. })
            ));

            let empty = Replay::new(Vec::new());
            let empty_configurations = configurations(
                &empty,
                directory,
                &owned,
                &super::super::fixture_build_configuration(),
                &[],
                &cancellation,
            )
            .expect("an empty target set needs no cfg probe");
            assert!(empty_configurations.get(&package).is_none());
            assert!(empty.requests.borrow().is_empty());
        }

        /// Proves V8 renders both causal compiler probes without legacy fields.
        fn assert_v8_configuration_children(source: Error) {
            let RunFailure::BeforeReport(observed) = before_report_probe(source) else {
                panic!("the configuration mismatch must remain taskless")
            };
            let report = before_report(
                &Request {
                    selector: Some("HEAD".to_owned()),
                    functions: Vec::new(),
                    all_functions: false,
                    mode: Mode::Test.into(),
                    jobs: JobLimit::new(NonZeroUsize::MIN).expect("one job must be valid"),
                    fail_fast: false,
                    verbose: false,
                },
                &observed,
                Vec::new(),
            )
            .expect("the configuration mismatch evidence must compose");
            let event: serde_json::Value = serde_json::from_str(report.events.trim())
                .expect("the configuration mismatch event must parse");
            let children = event
                .pointer("/failure/children")
                .and_then(serde_json::Value::as_array)
                .expect("V8 must render both causal compiler probes");

            assert_eq!(children.len(), 2);
            assert_eq!(
                children
                    .iter()
                    .map(|child| {
                        (
                            child
                                .pointer("/request/program")
                                .and_then(serde_json::Value::as_str),
                            child
                                .pointer("/child/stdout/retained")
                                .and_then(serde_json::Value::as_str),
                        )
                    })
                    .collect::<Vec<_>>(),
                [
                    (Some("cargo"), Some("unix\ntarget_arch=\"aarch64\"\n")),
                    (
                        Some("cargo"),
                        Some("unix\ndebug_assertions\ntarget_arch=\"aarch64\"\n"),
                    ),
                ]
            );
            assert!(event.pointer("/failure/request").is_none());
            assert!(event.pointer("/failure/child").is_none());
        }

        #[test]
        fn configuration_mismatch_retains_exact_probes_in_target_order() {
            let directory = Path::new("/workspace");
            let owned = AbsolutePath::parse("/owned").expect("the owned root must parse");
            let build = super::super::fixture_build_configuration();
            let library = super::super::fixture_source_target();
            let mut binary = library.clone();
            binary.target.kind = TargetKind::Binary;
            binary.target.name = TargetName::parse("alpha_cli").expect("the target must parse");
            let first_child = success("unix\ntarget_arch=\"aarch64\"\n");
            let conflicting_child = success("unix\ndebug_assertions\ntarget_arch=\"aarch64\"\n");
            let environment = cargo_environment(
                &Path::new("/owned").join("configuration-target"),
                &Path::new("/owned").join("Cargo.lock"),
            );
            let expected_requests = vec![
                ChildRequest {
                    program: "cargo".to_owned(),
                    arguments: configuration_arguments(&library, &build),
                    directory: directory.to_path_buf(),
                    environment: environment.clone(),
                    stdout_capture: StdoutCapture::Diagnostic,
                },
                ChildRequest {
                    program: "cargo".to_owned(),
                    arguments: configuration_arguments(&binary, &build),
                    directory: directory.to_path_buf(),
                    environment,
                    stdout_capture: StdoutCapture::Diagnostic,
                },
            ];
            let probes = Replay::new(vec![Ok(first_child.clone()), Ok(conflicting_child.clone())]);

            let mismatch = configurations(
                &probes,
                directory,
                &owned,
                &build,
                &[library, binary],
                &Cancellation::new(),
            )
            .expect_err("package targets with different cfg sets must refuse");
            let Error::CompletedChild { failure } = mismatch else {
                panic!("the configuration mismatch must retain completed children")
            };

            assert_eq!(
                failure.primary().to_string(),
                "Cargo targets alpha:lib:alpha and alpha:bin:alpha_cli reported different effective configurations"
            );
            assert_eq!(
                failure
                    .children()
                    .map(|(request, child)| (request.clone(), child.clone()))
                    .collect::<Vec<_>>(),
                vec![
                    (
                        expected_requests
                            .first()
                            .expect("the library request must exist")
                            .clone(),
                        first_child,
                    ),
                    (
                        expected_requests
                            .get(1)
                            .expect("the binary request must exist")
                            .clone(),
                        conflicting_child,
                    ),
                ]
            );
            assert_eq!(probes.requests.into_inner(), expected_requests);
            assert_v8_configuration_children(Error::CompletedChild { failure });
        }

        #[test]
        fn tool_and_inventory_helpers_require_their_pins_and_schema() {
            let directory = Path::new("/workspace");
            let cancellation = Cancellation::new();
            let unavailable = || {
                Err(ProcessError::Spawn {
                    command: "probe".to_owned(),
                    detail: "injected".to_owned(),
                })
            };
            assert!(matches!(
                tool_versions(
                    &Replay::new(vec![unavailable()]),
                    directory,
                    &[],
                    &cancellation,
                ),
                Err(Error::Tooling { .. })
            ));
            assert!(matches!(
                tool_versions(
                    &Replay::new(vec![
                        Ok(success("cargo 1.98.1 (797e8a9bc 2026-08-05)\n")),
                        unavailable(),
                    ]),
                    directory,
                    &[],
                    &cancellation,
                ),
                Err(Error::Tooling { .. })
            ));
            assert!(matches!(
                tool_versions(
                    &Replay::new(vec![
                        Ok(success("cargo 1.98.1 (797e8a9bc 2026-08-05)\n")),
                        Ok(success("rustc 1.98.1 (48a229cea 2026-09-01)\n")),
                        unavailable(),
                    ]),
                    directory,
                    &[],
                    &cancellation,
                ),
                Err(Error::Tooling { .. })
            ));
            let tools = Replay::new(vec![
                Ok(success("cargo 1.98.1 (797e8a9bc 2026-08-05)\n")),
                Ok(success("rustc 1.98.1 (48a229cea 2026-09-01)\n")),
                Ok(success("cargo-nextest 0.9.122 (14513ce84 2026-01-14)\n")),
            ]);
            let versions =
                tool_versions(&tools, directory, &[], &cancellation).expect("all tools must pin");
            assert!(versions.exact(ToolName::Cargo).is_some());
            assert!(versions.version(ToolName::Rustc).is_some());

            let missing = ToolVersions::new(vec![(
                ToolName::Rustc,
                Version::parse("1.98.1").expect("the version must parse"),
            )])
            .expect("the table must build");
            let owned = Path::new("/owned");
            let no_runner = inventory(
                &Replay::new(Vec::new()),
                directory,
                owned,
                &missing,
                &super::super::fixture_build_configuration(),
                &cancellation,
            )
            .expect_err("inventory requires a nextest pin");
            assert!(matches!(no_runner, Error::Tooling { .. }));

            let malformed = Replay::new(vec![Ok(success("not inventory"))]);
            let invalid = inventory(
                &malformed,
                directory,
                owned,
                &versions,
                &super::super::fixture_build_configuration(),
                &cancellation,
            )
            .expect_err("an invalid inventory must refuse");
            assert!(matches!(
                &invalid,
                Error::CompletedChild { failure }
                    if matches!(&failure.primary, Error::Inventory { .. })
            ));

            let inaccessible = inventory(
                &Replay::new(vec![unavailable()]),
                directory,
                owned,
                &versions,
                &super::super::fixture_build_configuration(),
                &cancellation,
            )
            .expect_err("an inventory process failure must refuse");
            assert!(matches!(inaccessible, Error::Tooling { .. }));
        }

        #[test]
        fn source_proven_inventory_refusals_retain_the_completed_child() {
            let versions = inventory_versions();
            let observed = inventory_for_run(
                &Replay::new(vec![Ok(success("not inventory"))]),
                Path::new("/workspace"),
                Path::new("/owned"),
                &versions,
                &super::super::fixture_build_configuration(),
                &Cancellation::new(),
                BTreeSet::new(),
            )
            .expect_err("a source-proven inventory refusal must retain its child");
            let RunFailure::BeforeReport(failure) = observed else {
                return;
            };
            let report = before_report(
                &Request {
                    selector: Some("HEAD".to_owned()),
                    functions: Vec::new(),
                    all_functions: false,
                    mode: Mode::Test.into(),
                    jobs: JobLimit::new(NonZeroUsize::MIN).expect("one job must be valid"),
                    fail_fast: false,
                    verbose: false,
                },
                &failure,
                Vec::new(),
            )
            .expect("the observed inventory refusal must compose");
            let event: serde_json::Value = serde_json::from_str(report.events.trim())
                .expect("the taskless failure must parse");

            assert_eq!(
                event
                    .pointer("/failure/kind")
                    .and_then(serde_json::Value::as_str),
                Some("child_refusal")
            );
            assert_eq!(
                event
                    .pointer("/failure/children/0/request/program")
                    .and_then(serde_json::Value::as_str),
                Some("cargo")
            );
            assert_eq!(
                event
                    .pointer("/failure/children/0/child/completion/kind")
                    .and_then(serde_json::Value::as_str),
                Some("succeeded")
            );
        }

        #[test]
        fn contract_mapping_refusals_retain_the_completed_inventory_child() {
            let completed = inventory_for_run(
                &Replay::new(vec![Ok(success(r#"{"test-count":0,"rust-suites":{}}"#))]),
                Path::new("/workspace"),
                Path::new("/owned"),
                &inventory_versions(),
                &super::super::fixture_build_configuration(),
                &Cancellation::new(),
                BTreeSet::new(),
            )
            .expect("the empty inventory must retain its completed child");
            let cases = [
                ("missing_unit", "no unit contract was found"),
                ("missing_property", "no property contract was found"),
                ("collision", "one contract prefix names two functions"),
            ];

            for (qualified, detail) in cases {
                let primary = Error::Contracts {
                    source: ContractMapError::Unmapped {
                        targets: vec![Unmapped {
                            qualified: qualified.to_owned(),
                            detail: detail.to_owned(),
                            remedy: "repair the exact contract mapping",
                        }],
                    },
                };
                let RunFailure::BeforeReport(failure) = completed.contract_refusal(primary) else {
                    return;
                };
                let report = before_report(
                    &Request {
                        selector: Some("HEAD".to_owned()),
                        functions: Vec::new(),
                        all_functions: false,
                        mode: Mode::Test.into(),
                        jobs: JobLimit::new(NonZeroUsize::MIN).expect("one job must be valid"),
                        fail_fast: false,
                        verbose: false,
                    },
                    &failure,
                    Vec::new(),
                )
                .expect("the observed contract refusal must compose");
                let event: serde_json::Value = serde_json::from_str(report.events.trim())
                    .expect("the taskless contract refusal must parse");

                assert_eq!(
                    event
                        .pointer("/failure/stage")
                        .and_then(serde_json::Value::as_str),
                    Some("contract_mapping")
                );
                assert_eq!(
                    event
                        .pointer("/failure/kind")
                        .and_then(serde_json::Value::as_str),
                    Some("child_refusal")
                );
                assert_eq!(
                    event
                        .pointer("/failure/children/0/request/program")
                        .and_then(serde_json::Value::as_str),
                    Some("cargo")
                );
                assert_eq!(
                    event
                        .pointer("/failure/children/0/child/completion/kind")
                        .and_then(serde_json::Value::as_str),
                    Some("succeeded")
                );
                assert!(report.events.contains("\"nextest\""));
                assert!(report.events.contains("\"list\""));
                assert!(report.events.contains(qualified));
            }
        }

        #[test]
        fn source_proven_inventory_refusals_cover_every_terminal_shape() {
            let configuration = super::super::fixture_build_configuration();
            let directory = Path::new("/workspace");
            let owned = Path::new("/owned");
            let open = Cancellation::new();

            let missing = inventory_for_run(
                &Replay::new(Vec::new()),
                directory,
                owned,
                &common_versions(),
                &configuration,
                &open,
                BTreeSet::new(),
            )
            .expect_err("a missing nextest pin must refuse");
            assert!(matches!(missing, RunFailure::BeforeReport(_)));

            let interrupted = Cancellation::new();
            interrupted.interrupt();
            let cancelled = inventory_for_run(
                &Replay::new(Vec::new()),
                directory,
                owned,
                &inventory_versions(),
                &configuration,
                &interrupted,
                BTreeSet::new(),
            )
            .expect_err("a pre-start interruption must refuse");
            assert!(matches!(
                cancelled.into_primary(),
                Error::PrePlanCancelled { .. }
            ));

            let total = u64::try_from(StdoutCapture::Structured.limit() + 1)
                .expect("the structured bound must fit u64");
            let truncated = inventory_for_run(
                &Replay::new(vec![Ok(child("prefix", total, "", Completion::Succeeded))]),
                directory,
                owned,
                &inventory_versions(),
                &configuration,
                &open,
                BTreeSet::new(),
            )
            .expect_err("truncated inventory must refuse");
            assert!(matches!(truncated, RunFailure::BeforeReport(_)));

            let failed = inventory_for_run(
                &Replay::new(vec![Ok(child(
                    "",
                    0,
                    "runner failed",
                    Completion::Failed {
                        exit: FailedExit::Code {
                            code: NonZeroU8::MIN,
                        },
                    },
                ))]),
                directory,
                owned,
                &inventory_versions(),
                &configuration,
                &open,
                BTreeSet::new(),
            )
            .expect_err("a failed inventory child must refuse");
            assert!(matches!(failed, RunFailure::BeforeReport(_)));

            let ordinary = RunFailure::Ordinary(Error::Tooling {
                detail: "ordinary refusal".to_owned(),
            });
            assert!(matches!(ordinary.into_primary(), Error::Tooling { .. }));
        }

        #[test]
        fn mode_refusals_name_planning_and_preflight_stages() {
            for (primary, stage) in [
                (
                    Error::Contracts {
                        source: ContractMapError::Unmapped {
                            targets: Vec::new(),
                        },
                    },
                    "contract_mapping",
                ),
                (
                    Error::Plan {
                        source: PlanError::MissingContracts {
                            qualified: "alpha::double".to_owned(),
                        },
                    },
                    "planning",
                ),
                (
                    Error::Tooling {
                        detail: "mode setup refused".to_owned(),
                    },
                    "preflight",
                ),
            ] {
                let RunFailure::BeforeReport(failure) = before_report_mode(primary) else {
                    continue;
                };
                let report = before_report(
                    &Request {
                        selector: Some("HEAD".to_owned()),
                        functions: Vec::new(),
                        all_functions: false,
                        mode: Mode::Test.into(),
                        jobs: JobLimit::new(NonZeroUsize::MIN).expect("one job must be valid"),
                        fail_fast: false,
                        verbose: false,
                    },
                    &failure,
                    Vec::new(),
                )
                .expect("the mode refusal must compose");
                assert!(report.events.contains(&format!("\"stage\":\"{stage}\"")));
            }
        }

        #[test]
        fn ordinary_preflight_and_discovery_refusals_use_exact_stages() {
            for (projected, stage) in [
                (
                    before_report_preflight(Error::Tooling {
                        detail: "preflight refused".to_owned(),
                    }),
                    "preflight",
                ),
                (
                    before_report_discovery(Error::Tooling {
                        detail: "discovery refused".to_owned(),
                    }),
                    "discovery",
                ),
            ] {
                let RunFailure::BeforeReport(failure) = projected else {
                    continue;
                };
                let report = before_report(
                    &Request {
                        selector: Some("HEAD".to_owned()),
                        functions: Vec::new(),
                        all_functions: false,
                        mode: Mode::Test.into(),
                        jobs: JobLimit::new(NonZeroUsize::MIN).expect("one job must be valid"),
                        fail_fast: false,
                        verbose: false,
                    },
                    &failure,
                    Vec::new(),
                )
                .expect("the ordinary refusal must compose");
                assert!(report.events.contains(&format!("\"stage\":\"{stage}\"")));
            }
        }

        #[test]
        fn absolute_directories_require_an_absolute_model_path() {
            let error = absolute_directory(Path::new("relative"))
                .expect_err("a relative output root must refuse");
            assert!(matches!(error, Error::Directory { .. }));
        }

        #[test]
        fn adapts_an_environment_capture_refusal_to_snapshot_preflight() {
            let error = configuration_snapshot_error(ConfigurationError::EnvironmentDrift);

            assert!(matches!(error, snapshot::Error::Configuration { .. }));
        }

        #[test]
        fn exact_cargo_preflight_refuses_mismatch_and_process_failure() {
            let directory = Path::new("/workspace");
            let cancellation = Cancellation::new();
            let mismatch = Replay::new(vec![Ok(success("cargo 1.96.0 (deadbeef0 2026-01-01)\n"))]);
            let unavailable = Replay::new(vec![Err(ProcessError::Spawn {
                command: "cargo --version".to_owned(),
                detail: "injected".to_owned(),
            })]);

            let mismatch_error = exact_cargo_version(&mismatch, directory, &cancellation)
                .expect_err("a different exact Cargo identity must refuse");
            let process_error = exact_cargo_version(&unavailable, directory, &cancellation)
                .expect_err("a Cargo probe process failure must refuse");

            assert!(matches!(
                &mismatch_error,
                Error::CompletedChild { failure }
                    if matches!(&failure.primary, Error::Tooling { .. })
            ));
            assert!(
                mismatch_error
                    .to_string()
                    .contains("unsupported exact identity")
            );
            assert!(matches!(process_error, Error::Tooling { .. }));
        }

        #[test]
        fn lockfile_preparation_retains_a_seed_refusal() {
            let root = tempdir().expect("the fixture root must build");
            let workspace = root.path().join("workspace");
            let cargo_home = root.path().join("cargo-home");
            let owned_directory = root.path().join("owned");
            fs::create_dir_all(&workspace).expect("the workspace must build");
            fs::create_dir_all(&cargo_home).expect("the Cargo home must build");
            fs::create_dir_all(&owned_directory).expect("the owned root must build");
            fs::write(workspace.join("Cargo.lock"), "version = 4\n")
                .expect("the source lockfile must be written");
            fs::write(owned_directory.join("Cargo.lock"), "occupied\n")
                .expect("the occupied destination must be written");
            let inputs =
                ConfigurationInputs::capture_for_workspace(&workspace, &cargo_home, &workspace)
                    .expect("the Cargo inputs must capture");
            let owned = AbsolutePath::parse(&owned_directory.to_string_lossy())
                .expect("the owned root must parse");

            let error = prepare_cargo_lockfile(
                &Replay::new(Vec::new()),
                &workspace,
                &owned,
                &inputs,
                &Cancellation::new(),
            )
            .expect_err("an occupied lockfile seed must refuse preparation");

            assert!(matches!(error, Error::Preflight { .. }));
        }

        #[test]
        fn copies_an_existing_lock_without_regenerating_it() {
            let root = tempdir().expect("the fixture root must build");
            let workspace = root.path().join("workspace");
            let cargo_home = root.path().join("cargo-home");
            let owned_directory = root.path().join("owned");
            fs::create_dir_all(&workspace).expect("the workspace must build");
            fs::create_dir_all(&cargo_home).expect("the Cargo home must build");
            fs::create_dir_all(&owned_directory).expect("the owned root must build");
            let expected = b"version = 4\n";
            fs::write(workspace.join("Cargo.lock"), expected)
                .expect("the source lockfile must be written");
            let inputs =
                ConfigurationInputs::capture_for_workspace(&workspace, &cargo_home, &workspace)
                    .expect("the Cargo inputs must capture");
            let owned = AbsolutePath::parse(&owned_directory.to_string_lossy())
                .expect("the owned root must parse");
            let executor = Replay::new(Vec::new());

            prepare_cargo_lockfile(&executor, &workspace, &owned, &inputs, &Cancellation::new())
                .expect("an existing lock needs no regeneration");

            assert!(executor.requests.borrow().is_empty());
            assert_eq!(
                fs::read(owned_directory.join("Cargo.lock"))
                    .expect("the owned lock must remain readable"),
                expected
            );
        }

        #[test]
        fn resolves_root_and_nested_cargo_workspaces() {
            let repository_directory = tempdir().expect("the repository root must build");
            let nested_path = repository_directory.path().join("nested/workspace");
            fs::create_dir_all(&nested_path).expect("the nested workspace must build");
            fs::write(
                repository_directory.path().join("Cargo.toml"),
                "[workspace]\n",
            )
            .expect("the root manifest must be written");
            fs::write(nested_path.join("Cargo.toml"), "[workspace]\n")
                .expect("the nested manifest must be written");
            let repository = AbsolutePath::parse(
                repository_directory
                    .path()
                    .to_str()
                    .expect("the repository path must be UTF-8"),
            )
            .expect("the repository path must parse");

            let root = cargo_workspace_from_manifest(
                &repository,
                &repository_directory
                    .path()
                    .join("Cargo.toml")
                    .to_string_lossy(),
            )
            .expect("the root workspace must resolve");
            let nested_workspace = cargo_workspace_from_manifest(
                &repository,
                &nested_path.join("Cargo.toml").to_string_lossy(),
            )
            .expect("the nested workspace must resolve");

            assert_eq!(root.relative, Subdirectory::Root);
            assert!(matches!(nested_workspace.relative, Subdirectory::Under(_)));
            assert_eq!(nested_workspace.relative.to_string(), "nested/workspace");
        }

        #[test]
        fn refuses_unusable_or_foreign_workspace_locations() {
            let repository_directory = tempdir().expect("the repository root must build");
            let foreign_directory = tempdir().expect("the foreign root must build");
            fs::write(foreign_directory.path().join("Cargo.toml"), "[workspace]\n")
                .expect("the foreign manifest must be written");
            let repository = AbsolutePath::parse(
                repository_directory
                    .path()
                    .to_str()
                    .expect("the repository path must be UTF-8"),
            )
            .expect("the repository path must parse");
            let malformed = cargo_workspace_from_manifest(&repository, "relative/Cargo.toml")
                .expect_err("a relative manifest path must refuse");
            let wrong_name = cargo_workspace_from_manifest(&repository, "/workspace/Manifest.toml")
                .expect_err("a non-Cargo manifest path must refuse");
            let missing = cargo_workspace_from_manifest(
                &repository,
                &repository_directory
                    .path()
                    .join("missing/Cargo.toml")
                    .to_string_lossy(),
            )
            .expect_err("an absent workspace must refuse");
            let foreign = cargo_workspace_from_manifest(
                &repository,
                &foreign_directory
                    .path()
                    .join("Cargo.toml")
                    .to_string_lossy(),
            )
            .expect_err("a workspace outside the repository must refuse");
            let absent_repository_root = AbsolutePath::parse("/missing/repository")
                .expect("the absent repository identity must parse");
            let absent_repository = cargo_workspace_from_manifest(
                &absent_repository_root,
                &foreign_directory
                    .path()
                    .join("Cargo.toml")
                    .to_string_lossy(),
            )
            .expect_err("an absent repository must refuse");
            let malformed_suffix = cargo_workspace_subdirectory(Path::new("invalid\nworkspace"))
                .expect_err("a malformed relative workspace path must refuse");

            for error in [
                malformed,
                wrong_name,
                missing,
                foreign,
                absent_repository,
                malformed_suffix,
            ] {
                assert!(matches!(error, Error::Tooling { .. }));
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_workspace_paths_outside_the_identity_grammar() {
            let malformed = cargo_workspace_absolute(Path::new("/invalid\nworkspace"))
                .expect_err("a workspace outside absolute-path grammar must refuse");
            let non_utf8_path =
                PathBuf::from(OsString::from_vec(b"/invalid-\xff-workspace".to_vec()));
            let non_utf8 = cargo_workspace_absolute(&non_utf8_path)
                .expect_err("a non-UTF-8 workspace must refuse");

            let repository_directory = tempdir().expect("the repository root must build");
            let repository = AbsolutePath::parse(
                repository_directory
                    .path()
                    .to_str()
                    .expect("the repository path must be UTF-8"),
            )
            .expect("the repository path must parse");
            let malformed_workspace = repository_directory.path().join("invalid\nworkspace");
            fs::create_dir_all(&malformed_workspace).expect("the malformed workspace must build");
            fs::write(malformed_workspace.join("Cargo.toml"), "[workspace]\n")
                .expect("the malformed workspace manifest must be written");
            let malformed_relative = cargo_workspace_from_manifest(
                &repository,
                &malformed_workspace.join("Cargo.toml").to_string_lossy(),
            )
            .expect_err("a malformed workspace suffix must refuse");

            let parent = tempdir().expect("the repository parent must build");
            let actual_repository = parent.path().join("invalid\nrepository");
            let nested_workspace = actual_repository.join("nested");
            fs::create_dir_all(&nested_workspace).expect("the aliased workspace must build");
            fs::write(nested_workspace.join("Cargo.toml"), "[workspace]\n")
                .expect("the aliased workspace manifest must be written");
            let repository_alias = parent.path().join("repository-alias");
            symlink(&actual_repository, &repository_alias)
                .expect("the repository alias must build");
            let aliased_repository = AbsolutePath::parse(
                repository_alias
                    .to_str()
                    .expect("the repository alias must be UTF-8"),
            )
            .expect("the repository alias must parse");
            let malformed_absolute = cargo_workspace_from_manifest(
                &aliased_repository,
                &repository_alias.join("nested/Cargo.toml").to_string_lossy(),
            )
            .expect_err("a malformed canonical repository path must refuse");

            for error in [malformed, non_utf8, malformed_relative, malformed_absolute] {
                assert!(matches!(error, Error::Tooling { .. }));
            }
        }

        #[test]
        fn cargo_workspace_probe_retains_its_request_and_process_refusal() {
            let repository_directory = tempdir().expect("the repository root must build");
            let owned_directory = tempdir().expect("the owned root must build");
            let repository = AbsolutePath::parse(
                repository_directory
                    .path()
                    .to_str()
                    .expect("the repository path must be UTF-8"),
            )
            .expect("the repository root must parse");
            let owned = AbsolutePath::parse(
                owned_directory
                    .path()
                    .to_str()
                    .expect("the owned path must be UTF-8"),
            )
            .expect("the owned root must parse");
            let replay = Replay::new(vec![Err(ProcessError::Spawn {
                command: "cargo locate-project".to_owned(),
                detail: "injected".to_owned(),
            })]);

            let error = cargo_workspace(
                &replay,
                repository_directory.path(),
                &repository,
                &owned,
                &Cancellation::new(),
            )
            .expect_err("a locate-project process refusal must propagate");
            let requests = replay.requests.borrow();
            let request = requests.first().expect("one request must be issued");

            assert!(matches!(error, Error::Tooling { .. }));
            assert_eq!(
                request.rendered(),
                "cargo locate-project --workspace --message-format plain"
            );
            assert!(request.environment.iter().any(|(name, value)| {
                name == "CARGO_RESOLVER_LOCKFILE_PATH"
                    && value == &owned_directory.path().join("Cargo.lock").to_string_lossy()
            }));
        }

        /// Exercises every source-proven refusal adapter that the public run
        /// contract shares with the focused helper tests above.
        pub(super) fn run_contract_scenarios() {
            source_proven_inventory_refusals_retain_the_completed_child();
            source_proven_inventory_refusals_cover_every_terminal_shape();
            mode_refusals_name_planning_and_preflight_stages();
            ordinary_preflight_and_discovery_refusals_use_exact_stages();
            cargo_workspace_probe_retains_its_request_and_process_refusal();
        }
    }

    pub(super) mod run {
        #![expect(
            clippy::disallowed_methods,
            reason = "serde_json's test-only json macro internally unwraps infallible literals"
        )]
        use super::coverage_tool_versions::{
            exercise_combined_probe, exercise_coverage_probe_outcomes,
        };
        use super::from_dispatch::exercise_mode_attempt_passed;
        use super::{
            BROKEN_CHANGE, CDYLIB_MANIFEST, CFG_TWIN_PRIVATE_LIBRARY, COLLIDING_BODY,
            COLLIDING_CHANGE, COLLIDING_LIBRARY, CORRECT_CHANGE, FEATURE_LIBRARY, FEATURE_MANIFEST,
            LIBRARY, MANIFEST, NORMALIZED_COLLISION_BODY, NORMALIZED_COLLISION_CHANGE,
            NORMALIZED_COLLISION_LIBRARY, ORIGINAL_BODY, PRIVATE_BODY, PRIVATE_CHANGE,
            PRIVATE_LIBRARY, REFERENCE_CONVERSION_LIBRARY, REQUIRED_FEATURE_MANIFEST,
            ROOT_LIBRARY_MANIFEST, STRUCT_CHANGE, STRUCT_LIBRARY, UNCOVERED_CHANGE,
            ZERO_INPUT_BODY, ZERO_INPUT_CHANGE, ZERO_INPUT_LIBRARY,
        };
        use crate::adapters::mutation::ListingKind;
        use crate::cli::{Mode, Workflow};
        use crate::evidence::ListingKindPresentation;
        use crate::failure::{ExitStatus, FailureClass};
        use crate::model::repository::{
            AbsolutePath, TargetTriple, ToolName, ToolVersions, Version,
        };
        use crate::model::selection::{Error as SelectionError, MAX_FUNCTION_QUERY_BYTES};
        use crate::model::task::{Capture, JobLimit, Observation};
        use crate::pipeline::{
            Error, PrePlanCancellationCause, PrimaryFailureKind, Report, Request, RunFailure,
            before_report_preflight, captured_cargo_inputs, cargo_configuration_inputs,
            configuration_from, finalize_owned_result, listing_presentation, owned_root,
            prepare_cargo_lockfile, prepared_run_inputs, run_cancellable, run_with,
            run_with_cancellation, run_with_cleanup, run_with_cleanup_and_root,
        };
        use crate::process::{
            CancellableChildExecution, Cancellation, ChildRequest, ChildResult, Completion,
            Error as ProcessError, Executor, ProcessExecutor, REMOVED_VARIABLES,
            default_execute_cancellable,
        };
        use core::cell::Cell;
        use core::error::Error as _;
        use core::num::NonZeroUsize;
        use core::slice;
        use core::sync::atomic::{AtomicBool, Ordering};
        use fixture_harness::scratch::Repo;
        use std::fs;
        use std::io;
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt as _;
        use std::path::Path;
        use std::sync::{Arc, Mutex, Once};
        use tempfile::{TempDir, tempdir};

        pub(in crate::pipeline) mod ordinary_child_refusal_projection {
            use super::request;
            use crate::pipeline::{RunFailure, before_report};

            /// Composes the public failure event after the adapter has returned.
            pub(in crate::pipeline) fn event(failure: &RunFailure) -> serde_json::Value {
                let source = failure.source_evidence().expect("source-authored refusal");
                let report = before_report(&request(), source, Vec::new()).expect("failure event");
                serde_json::from_str(report.events.trim()).expect("one failure event")
            }

            /// Independently arranged ordinary refusal fields, with no child frame.
            pub(in crate::pipeline) fn expected(stage: &str, detail: &str) -> serde_json::Value {
                serde_json::json!({"kind":"refusal","stage":stage,
                    "cause":"open","class":"tooling","detail":detail})
            }
        }

        #[test]
        fn preserves_every_ordinary_child_stage_without_child_evidence() {
            use crate::evidence::PlanlessChildStage;
            use crate::pipeline::before_report_child;
            use ordinary_child_refusal_projection::{event, expected};

            for (stage, label) in [
                (PlanlessChildStage::Metadata, "metadata"),
                (PlanlessChildStage::Probe, "probe"),
                (PlanlessChildStage::ContractMapping, "contract_mapping"),
            ] {
                let primary = Error::Tooling {
                    detail: "refused before child evidence".to_owned(),
                };
                let expected = expected(label, "refused before child evidence");

                let failure = before_report_child(stage, primary);
                let observed = event(&failure);

                assert_eq!(observed.get("failure"), Some(&expected));
            }
        }

        pub(in crate::pipeline) mod child_cancellation_projection {
            use super::request;
            use crate::model::task::{Capture, FailedExit, Observation};
            use crate::pipeline::{
                Error, PrePlanCancellation, PrePlanCancellationCause, RunFailure, before_report,
            };
            use crate::process::{
                Cancellation, CancelledChild, ChildExecution, ChildRequest, ChildResult,
                Completion, ProcessExecutor, StdoutCapture, execute_cancellable,
                materialize_cancellation_poison,
            };
            use core::num::NonZeroU8;
            use std::path::PathBuf;

            /// Exact ordinary cancellation evidence with no process or task authority.
            pub(in crate::pipeline) fn primary(
                cause: PrePlanCancellationCause,
                reaped: bool,
                payload: &str,
            ) -> Error {
                let cancellation = Cancellation::new();
                match cause {
                    PrePlanCancellationCause::FailFast => cancellation.request(),
                    PrePlanCancellationCause::Interrupt => cancellation.interrupt(),
                    PrePlanCancellationCause::Poisoned => {
                        materialize_cancellation_poison(&cancellation);
                    }
                }
                let request = ChildRequest {
                    program: "cancelled-probe".to_owned(),
                    arguments: vec!["--version".to_owned()],
                    directory: PathBuf::from("/workspace"),
                    environment: vec![("MODE".to_owned(), "projection".to_owned())],
                    stdout_capture: StdoutCapture::Structured,
                };
                let cancelled = if reaped {
                    let child = ChildResult {
                        completion: Completion::Failed {
                            exit: FailedExit::Code {
                                code: NonZeroU8::MIN,
                            },
                        },
                        observation: Observation::captured(
                            Capture::new(
                                payload,
                                u64::try_from(payload.len()).expect("bounded payload"),
                            )
                            .expect("complete stdout"),
                            Capture::new("stopped", 7).expect("complete stderr"),
                        ),
                    };
                    CancelledChild::started_and_reaped(request, child, &cancellation)
                        .expect("the token is already cancelled")
                } else {
                    match execute_cancellable(&ProcessExecutor, &request, &cancellation)
                        .expect("pre-requested cancellation must not spawn")
                    {
                        ChildExecution::Cancelled(child) => Some(child),
                        ChildExecution::Completed(_child) => None,
                    }
                    .expect("the child must be refused before start")
                };
                Error::PrePlanCancelled {
                    failure: PrePlanCancellation::new(cancelled, cancellation.snapshot()),
                }
            }

            /// Independently arranged request fields, including nonempty arguments/environment.
            pub(in crate::pipeline) fn expected_request() -> serde_json::Value {
                serde_json::json!({"program":"cancelled-probe","arguments":["--version"],
                    "directory":"/workspace","environment":[{"name":"MODE","value":"projection"}],
                    "stdout_capture":"structured"})
            }

            /// The complete expected lifecycle frame, without production renderers.
            pub(in crate::pipeline) fn expected_state(
                reaped: bool,
                payload: &str,
            ) -> serde_json::Value {
                if reaped {
                    serde_json::json!({"kind":"started_and_reaped","child":{
                        "completion":{"kind":"failed","exit":"exit code 1"},
                        "stdout":{"retained":payload,"total_bytes":payload.len(),"truncated":false},
                        "stderr":{"retained":"stopped","total_bytes":7,"truncated":false}}})
                } else {
                    serde_json::json!({"kind":"before_start"})
                }
            }

            /// Composes the public event after the adapter under test has returned.
            pub(in crate::pipeline) fn event(failure: &RunFailure) -> serde_json::Value {
                let source = failure
                    .source_evidence()
                    .expect("source-authored cancellation");
                let report = before_report(&request(), source, Vec::new()).expect("failure event");
                serde_json::from_str(report.events.trim()).expect("one failure event")
            }
        }

        #[test]
        fn preserves_every_cause_and_exact_child_lifecycle() {
            use crate::pipeline::before_report_probe;
            use child_cancellation_projection::{event, expected_request, expected_state, primary};

            for (cause, label) in [
                (PrePlanCancellationCause::FailFast, "fail_fast"),
                (PrePlanCancellationCause::Interrupt, "interrupt"),
                (PrePlanCancellationCause::Poisoned, "poisoned"),
            ] {
                for reaped in [false, true] {
                    let primary = primary(cause, reaped, "partial");
                    let request = expected_request();
                    let state = expected_state(reaped, "partial");

                    let failure = before_report_probe(primary);
                    let observed = event(&failure);

                    assert_eq!(
                        observed
                            .pointer("/failure/kind")
                            .and_then(serde_json::Value::as_str),
                        Some("child_cancellation")
                    );
                    assert_eq!(
                        observed
                            .pointer("/failure/stage")
                            .and_then(serde_json::Value::as_str),
                        Some("probe")
                    );
                    assert_eq!(
                        observed
                            .pointer("/failure/cause")
                            .and_then(serde_json::Value::as_str),
                        Some(label)
                    );
                    assert_eq!(observed.pointer("/failure/request"), Some(&request));
                    assert_eq!(observed.pointer("/failure/state"), Some(&state));
                    assert!(observed.pointer("/failure/children").is_none());
                }
            }
        }

        pub(in crate::pipeline) mod inventory_for_run {
            use super::super::helper_boundaries::{Replay, child, success};
            use super::request;
            use crate::model::function::PackageName;
            use crate::model::task::FailedExit;
            use crate::pipeline::{
                CompletedChild, CompletedChildren, Error, PrePlanCancellation, RunFailure,
                before_report, fixture_build_configuration, inventory_request,
            };
            use crate::process::{
                CancellableChildExecution, Cancellation, CancelledChild, ChildRequest, ChildResult,
                Completion, Error as ProcessError, Executor, default_execute_cancellable,
            };
            use core::num::NonZeroU8;
            use std::path::Path;

            /// One complete, unfiltered package inventory.
            pub(in crate::pipeline) fn document(package: &str) -> String {
                format!(
                    r#"{{"test-count":1,"rust-suites":{{"{package}":{{"package-name":"{package}","binary-id":"{package}","binary-name":"{package}","kind":"lib","status":"listed","testcases":{{"tests::probe::works":{{"ignored":false,"filter-match":{{"status":"matches"}}}}}}}}}}}}"#
                )
            }

            /// The public event produced from an exact source failure.
            pub(in crate::pipeline) fn event(failure: &RunFailure) -> serde_json::Value {
                let observed = failure
                    .source_evidence()
                    .expect("inventory source evidence");
                let report =
                    before_report(&request(), observed, Vec::new()).expect("failure event");
                serde_json::from_str(report.events.trim()).expect("one JSON event")
            }

            /// Each exact completed child in issue order.
            pub(super) fn children(event: &serde_json::Value) -> &[serde_json::Value] {
                event
                    .pointer("/failure/children")
                    .and_then(serde_json::Value::as_array)
                    .expect("completed child observations")
            }

            /// The selected package on one exact inventory request.
            pub(in crate::pipeline) fn package(child: &serde_json::Value) -> &str {
                child
                    .pointer("/request/arguments")
                    .and_then(serde_json::Value::as_array)
                    .and_then(|arguments| arguments.last())
                    .and_then(serde_json::Value::as_str)
                    .expect("single selected package")
            }

            /// The exact bounded stdout retained for one completed child.
            pub(super) fn stdout(child: &serde_json::Value) -> &str {
                child
                    .pointer("/child/stdout/retained")
                    .and_then(serde_json::Value::as_str)
                    .expect("retained child stdout")
            }

            /// Arranges exact reaped evidence beside a distinct earlier owner completion.
            pub(in crate::pipeline) fn reaped_owner_cancellation(
                payload: &str,
                cancellation: &Cancellation,
            ) -> (Error, CompletedChildren) {
                let alpha = PackageName::parse("alpha").expect("prior owner");
                let beta = PackageName::parse("beta").expect("cancelled owner");
                let request = |owner| {
                    inventory_request(
                        Path::new("/workspace"),
                        Path::new("/owned"),
                        &fixture_build_configuration(),
                        Some(owner),
                    )
                };
                let prior = CompletedChildren::one(CompletedChild::new(
                    request(&alpha),
                    success(&document("alpha")),
                ));
                let result = child(
                    payload,
                    u64::try_from(payload.len()).expect("bounded payload"),
                    "stopped",
                    Completion::Failed {
                        exit: FailedExit::Code {
                            code: NonZeroU8::MIN,
                        },
                    },
                );
                cancellation.interrupt();
                let cancelled =
                    CancelledChild::started_and_reaped(request(&beta), result, cancellation)
                        .expect("the arranged token is interrupted");
                let primary = Error::PrePlanCancelled {
                    failure: PrePlanCancellation::new(cancelled, cancellation.snapshot()),
                };
                (primary, prior)
            }

            /// Requests interruption immediately after the first owned listing completes.
            #[derive(Debug)]
            pub(in crate::pipeline) struct CancelAfterFirst<'cancellation> {
                inner: Replay,
                cancellation: &'cancellation Cancellation,
            }

            impl<'cancellation> CancelAfterFirst<'cancellation> {
                /// Arranges the replay and the exact token interrupted after its first answer.
                pub(in crate::pipeline) const fn new(
                    inner: Replay,
                    cancellation: &'cancellation Cancellation,
                ) -> Self {
                    Self {
                        inner,
                        cancellation,
                    }
                }
            }

            impl Executor for CancelAfterFirst<'_> {
                fn execute(&self, request: &ChildRequest) -> Result<ChildResult, ProcessError> {
                    let result = self.inner.execute(request);
                    self.cancellation.interrupt();
                    result
                }

                fn execute_cancellable(
                    &self,
                    request: &ChildRequest,
                    cancellation: &Cancellation,
                ) -> Result<CancellableChildExecution, ProcessError> {
                    default_execute_cancellable(self, request, cancellation)
                }
            }
        }

        #[test]
        fn scopes_discovery_to_exactly_one_owner_or_the_legacy_workspace() {
            use crate::model::function::PackageName;
            use crate::pipeline::{fixture_build_configuration, inventory_request};
            use std::path::Path;

            let alpha = PackageName::parse("alpha").expect("package");

            let request = inventory_request(
                Path::new("/workspace"),
                Path::new("/owned"),
                &fixture_build_configuration(),
                Some(&alpha),
            );
            let unscoped = inventory_request(
                Path::new("/workspace"),
                Path::new("/owned"),
                &fixture_build_configuration(),
                None,
            );

            assert!(
                !request
                    .arguments
                    .iter()
                    .any(|argument| argument == "--workspace")
            );
            assert_eq!(
                request
                    .arguments
                    .iter()
                    .filter(|argument| *argument == "--package")
                    .count(),
                1
            );
            assert_eq!(
                request
                    .arguments
                    .get(request.arguments.len() - 2..)
                    .expect("package arguments"),
                ["--package", "alpha"]
            );
            assert!(
                unscoped
                    .arguments
                    .iter()
                    .any(|argument| argument == "--workspace")
            );
            assert!(
                !unscoped
                    .arguments
                    .iter()
                    .any(|argument| argument == "--package")
            );
            assert_eq!(request.environment, unscoped.environment);
            assert_eq!(request.stdout_capture, unscoped.stdout_capture);
            assert_eq!(request.directory, unscoped.directory);
        }

        #[test]
        fn combines_separate_owner_builds_and_keeps_every_mapping_observation() {
            use crate::model::function::PackageName;
            use crate::pipeline::tests::helper_boundaries::{Replay, inventory_versions, success};
            use crate::pipeline::tests::run::inventory_for_run::{children, document, event};
            use crate::pipeline::{fixture_build_configuration, inventory_for_run};
            use crate::process::Cancellation;
            use std::collections::BTreeSet;
            use std::path::Path;

            let alpha = PackageName::parse("alpha").expect("owner");
            let beta = PackageName::parse("beta").expect("owner");
            let executor = Replay::new(vec![
                Ok(success(&document("alpha"))),
                Ok(success(&document("beta"))),
            ]);

            let completed = inventory_for_run(
                &executor,
                Path::new("/workspace"),
                Path::new("/owned"),
                &inventory_versions(),
                &fixture_build_configuration(),
                &Cancellation::new(),
                BTreeSet::from([&alpha, &beta]),
            )
            .expect("separate inventories");
            let failure = completed.contract_refusal(Error::Tooling {
                detail: "mapping witness".to_owned(),
            });
            let observed = event(&failure);

            assert_eq!(completed.inventory().entries().len(), 2);
            let observations = children(&observed);
            assert_eq!(observations.len(), 2);
            for (child, expected) in observations.iter().zip(["alpha", "beta"]) {
                let arguments = child
                    .pointer("/request/arguments")
                    .and_then(serde_json::Value::as_array)
                    .expect("request arguments");
                assert_eq!(
                    arguments
                        .iter()
                        .filter(|argument| argument.as_str() == Some("--package"))
                        .count(),
                    1
                );
                assert_eq!(
                    arguments.last().and_then(serde_json::Value::as_str),
                    Some(expected)
                );
                assert!(
                    !arguments
                        .iter()
                        .any(|argument| argument.as_str() == Some("--workspace"))
                );
            }
        }

        #[test]
        fn retains_prior_owner_before_later_parse_or_exit_refusal() {
            use crate::model::function::PackageName;
            use crate::model::task::FailedExit;
            use crate::pipeline::tests::helper_boundaries::child;
            use crate::pipeline::tests::helper_boundaries::{Replay, inventory_versions, success};
            use crate::pipeline::tests::run::inventory_for_run::{
                children, document, event, package, stdout,
            };
            use crate::pipeline::{fixture_build_configuration, inventory_for_run};
            use crate::process::Cancellation;
            use crate::process::Completion;
            use core::num::NonZeroU8;
            use std::collections::BTreeSet;
            use std::path::Path;

            let alpha = PackageName::parse("alpha").expect("owner");
            let beta = PackageName::parse("beta").expect("owner");
            for (refused, duplicate) in [
                (success("not inventory"), false),
                (
                    child(
                        "",
                        0,
                        "runner failed",
                        Completion::Failed {
                            exit: FailedExit::Code {
                                code: NonZeroU8::MIN,
                            },
                        },
                    ),
                    false,
                ),
                // Valid separately, this later listing repeats the first test identity.
                (success(&document("alpha")), true),
            ] {
                let executor =
                    Replay::new(vec![Ok(success(&document("alpha"))), Ok(refused.clone())]);

                let failure = inventory_for_run(
                    &executor,
                    Path::new("/workspace"),
                    Path::new("/owned"),
                    &inventory_versions(),
                    &fixture_build_configuration(),
                    &Cancellation::new(),
                    BTreeSet::from([&alpha, &beta]),
                )
                .expect_err("the second owner refuses");
                let observed = event(&failure);

                let completed = children(&observed);
                assert_eq!(completed.len(), 2);
                assert_eq!(
                    completed.iter().map(package).collect::<Vec<_>>(),
                    vec!["alpha", "beta"]
                );
                assert_eq!(
                    completed.iter().map(stdout).collect::<Vec<_>>(),
                    vec![
                        document("alpha"),
                        refused.observation.stdout().retained().to_owned()
                    ]
                );
                if duplicate {
                    assert!(
                        observed
                            .pointer("/failure/detail")
                            .and_then(serde_json::Value::as_str)
                            .expect("inventory refusal diagnostic")
                            .contains("duplicate test identity")
                    );
                }
            }
        }

        #[test]
        fn retains_the_completed_owner_when_the_next_process_cannot_start() {
            use crate::model::function::PackageName;
            use crate::pipeline::tests::helper_boundaries::{Replay, inventory_versions, success};
            use crate::pipeline::tests::run::inventory_for_run::{
                children, document, event, package,
            };
            use crate::pipeline::{fixture_build_configuration, inventory_for_run};
            use crate::process::Cancellation;
            use crate::process::Error as ProcessError;
            use std::collections::BTreeSet;
            use std::path::Path;

            let alpha = PackageName::parse("alpha").expect("owner");
            let beta = PackageName::parse("beta").expect("owner");
            let executor = Replay::new(vec![
                Ok(success(&document("alpha"))),
                Err(ProcessError::Spawn {
                    command: "cargo nextest list --package beta".to_owned(),
                    detail: "cannot start beta".to_owned(),
                }),
            ]);

            let failure = inventory_for_run(
                &executor,
                Path::new("/workspace"),
                Path::new("/owned"),
                &inventory_versions(),
                &fixture_build_configuration(),
                &Cancellation::new(),
                BTreeSet::from([&alpha, &beta]),
            )
            .expect_err("a later spawn refusal must retain the prior completed child");
            let observed = event(&failure);

            assert_eq!(
                children(&observed).iter().map(package).collect::<Vec<_>>(),
                vec!["alpha"]
            );
            assert!(
                observed
                    .pointer("/failure/detail")
                    .and_then(serde_json::Value::as_str)
                    .expect("spawn diagnostic")
                    .contains("cannot start beta")
            );
        }

        #[test]
        fn retains_the_reaped_cancelled_owner_beside_the_completed_owner() {
            use crate::evidence::PlanlessChildStage;
            use crate::pipeline::before_report_child_after;
            use crate::pipeline::tests::run::inventory_for_run::{
                children, document, event, package, reaped_owner_cancellation, stdout,
            };
            use crate::process::Cancellation;

            let cancellation = Cancellation::new();
            let (primary, prior) = reaped_owner_cancellation("partial", &cancellation);

            let failure =
                before_report_child_after(PlanlessChildStage::Probe, primary, Some(&prior));
            let observed = event(&failure);

            for (path, expected) in [
                ("/failure/kind", "child_cancellation"),
                ("/failure/cause", "interrupt"),
                ("/failure/state/kind", "started_and_reaped"),
                ("/failure/state/child/stdout/retained", "partial"),
                ("/failure/state/child/stderr/retained", "stopped"),
                ("/failure/state/child/completion/exit", "exit code 1"),
            ] {
                assert_eq!(
                    observed.pointer(path).and_then(serde_json::Value::as_str),
                    Some(expected)
                );
            }
            assert_eq!(
                children(&observed).iter().map(package).collect::<Vec<_>>(),
                vec!["alpha"]
            );
            assert_eq!(
                stdout(children(&observed).first().expect("prior child")),
                document("alpha")
            );
            assert_eq!(
                observed
                    .pointer("/failure/request/arguments")
                    .and_then(serde_json::Value::as_array)
                    .and_then(|arguments| arguments.last())
                    .and_then(serde_json::Value::as_str),
                Some("beta")
            );
        }

        #[test]
        fn retains_the_first_owner_when_cancellation_prevents_the_second() {
            use crate::model::function::PackageName;
            use crate::pipeline::tests::helper_boundaries::{Replay, inventory_versions, success};
            use crate::pipeline::tests::run::inventory_for_run::{
                CancelAfterFirst, document, event,
            };
            use crate::pipeline::{fixture_build_configuration, inventory_for_run};
            use crate::process::Cancellation;
            use std::collections::BTreeSet;
            use std::path::Path;

            let alpha = PackageName::parse("alpha").expect("owner");
            let beta = PackageName::parse("beta").expect("owner");
            let cancellation = Cancellation::new();
            let executor = CancelAfterFirst::new(
                Replay::new(vec![Ok(success(&document("alpha")))]),
                &cancellation,
            );

            let failure = inventory_for_run(
                &executor,
                Path::new("/workspace"),
                Path::new("/owned"),
                &inventory_versions(),
                &fixture_build_configuration(),
                &cancellation,
                BTreeSet::from([&alpha, &beta]),
            )
            .expect_err("the next owner must retain exact before-start cancellation");
            let observed = event(&failure);

            assert_eq!(
                observed
                    .pointer("/failure/kind")
                    .and_then(serde_json::Value::as_str),
                Some("child_cancellation")
            );
            assert_eq!(
                observed
                    .pointer("/failure/cause")
                    .and_then(serde_json::Value::as_str),
                Some("interrupt")
            );
            assert_eq!(
                observed
                    .pointer("/failure/state/kind")
                    .and_then(serde_json::Value::as_str),
                Some("before_start")
            );
            assert_eq!(
                observed
                    .pointer("/failure/children")
                    .and_then(serde_json::Value::as_array)
                    .map(Vec::len),
                Some(1)
            );
            assert_eq!(
                observed
                    .pointer("/failure/children/0/child/stdout/retained")
                    .and_then(serde_json::Value::as_str),
                Some(document("alpha").as_str())
            );
            assert_eq!(
                observed
                    .pointer("/failure/request/arguments")
                    .and_then(serde_json::Value::as_array)
                    .and_then(|arguments| arguments.last())
                    .and_then(serde_json::Value::as_str),
                Some("beta")
            );
        }

        #[test]
        fn cargo_configuration_capture_retains_its_typed_preflight_refusal() {
            let root = AbsolutePath::parse("/workspace").expect("the root must parse");
            let environment = InheritedEnvironment::capture(&REMOVED_VARIABLES)
                .expect("the fixture environment must capture");
            let error = cargo_configuration_inputs(Path::new("relative"), &root, environment)
                .expect_err("a relative Cargo invocation directory must refuse");

            assert!(matches!(error, snapshot::Error::Configuration { .. }));
            assert_eq!(error.class(), FailureClass::Repository);
            assert!(error.to_string().contains("not absolute"));
            assert!(error.source().is_some());
        }

        #[test]
        fn captures_one_complete_cargo_execution_input_identity() {
            let workspace = tempdir().expect("the workspace must build");
            let root = AbsolutePath::parse(&workspace.path().to_string_lossy())
                .expect("the workspace root must parse");
            let environment = InheritedEnvironment::capture(&REMOVED_VARIABLES)
                .expect("the fixture environment must capture");

            let inputs = cargo_configuration_inputs(workspace.path(), &root, environment)
                .expect("the complete Cargo inputs must capture");

            assert!(!inputs.identity.configuration_graph().to_string().is_empty());
            assert!(!inputs.identity.source_lock().to_string().is_empty());
            assert!(
                !inputs
                    .identity
                    .inherited_environment()
                    .to_string()
                    .is_empty()
            );
        }

        #[test]
        fn refuses_a_malformed_configuration_during_complete_capture() {
            let workspace = tempdir().expect("the workspace must build");
            let config = workspace.path().join(".cargo/config.toml");
            fs::create_dir_all(config.parent().expect("the config parent must exist"))
                .expect("the config parent must build");
            fs::write(&config, "not valid TOML\n").expect("the malformed config must be written");
            let root = AbsolutePath::parse(&workspace.path().to_string_lossy())
                .expect("the workspace root must parse");
            let environment = InheritedEnvironment::capture(&REMOVED_VARIABLES)
                .expect("the fixture environment must capture");

            let error = cargo_configuration_inputs(workspace.path(), &root, environment)
                .expect_err("the malformed configuration must refuse capture");

            assert!(matches!(error, snapshot::Error::Configuration { .. }));
        }

        #[cfg(unix)]
        #[test]
        fn refuses_an_unrepresentable_captured_identity_path() {
            let path = PathBuf::from(OsString::from_vec(b"/workspace/invalid-\xff".to_vec()));
            let configuration = fixture_configuration_with_source(path);
            let environment = InheritedEnvironment::capture(&REMOVED_VARIABLES)
                .expect("the fixture environment must capture");

            let error = captured_cargo_inputs(configuration, environment)
                .expect_err("the identity path must refuse composition");

            assert!(matches!(error, snapshot::Error::Configuration { .. }));
        }

        #[test]
        fn covers_every_private_mode_summary_dispatch() {
            super::from_dispatch::exercise();
        }

        #[test]
        fn covers_every_private_render_shape() {
            exercise_private_render_contract();
        }

        #[test]
        fn preserves_every_listing_kind_presentation() {
            exercise_listing_presentations(7);
        }

        #[test]
        #[cfg(unix)]
        fn preserves_each_listing_cancellation_cause_before_start() {
            let target_index = u64::from(u32::MAX)
                .checked_add(1)
                .expect("the first unbounded target index must fit u64");

            super::compose_mutation_dispatch::exercise_listing_cancellation_causes(target_index);
        }

        #[test]
        #[cfg(unix)]
        fn preserves_started_listing_cancellation_and_partial_bytes() {
            super::compose_mutation_dispatch::exercise_started_listing_cancellation("partial");
        }

        #[test]
        #[cfg(unix)]
        fn preserves_listing_cancellation_when_presentation_refuses() {
            super::compose_mutation_dispatch::exercise_listing_cancellation_path_refusal();
        }

        #[test]
        #[cfg(unix)]
        fn preserves_completed_listing_when_presentation_refuses() {
            let target_index = u64::from(u32::MAX)
                .checked_add(1)
                .expect("the first unbounded target index must fit u64");

            exercise_completed_listing_path_refusal(target_index, "listing");
        }

        pub(in crate::pipeline) fn exercise_listing_presentations(index: u64) {
            assert_eq!(
                listing_presentation(ListingKind::Initial),
                ListingKindPresentation::Initial,
            );
            assert_eq!(
                listing_presentation(ListingKind::Global),
                ListingKindPresentation::Global,
            );
            assert_eq!(
                listing_presentation(ListingKind::Target { index }),
                ListingKindPresentation::Target { index },
            );
        }

        pub(in crate::pipeline) fn exercise_private_render_contract() {
            static CONTRACT: Once = Once::new();
            CONTRACT.call_once(|| {
                super::verified_coverage::exercise_render();
                renders_deterministic_skipped_diagnostics_when_verbose();
            });
        }

        #[cfg(unix)]
        pub(in crate::pipeline) use super::compose_mutation_dispatch::{
            exercise_completed_listing_path_refusal, exercise_listing_cancellation_causes,
            exercise_listing_cancellation_path_refusal, exercise_started_listing_cancellation,
        };
        #[cfg(unix)]
        use super::compose_mutation_dispatch::{install_feature_fixture, install_fixture};
        use crate::cargo::configuration::InheritedEnvironment;
        #[cfg(unix)]
        use crate::cargo::configuration::fixture_configuration_with_source;
        #[cfg(unix)]
        use crate::evidence::{RunId, RunOptions};
        #[cfg(unix)]
        use crate::git::command::ProcessRunner;
        use crate::git::snapshot;
        #[cfg(unix)]
        use crate::model::function::{PackageName, TargetName};
        #[cfg(unix)]
        use crate::model::repository::{
            BuildConfiguration, CargoExecutionInputs, FeatureSelection, ObjectId, Profile,
            RepositorySnapshot, Subdirectory,
        };
        #[cfg(unix)]
        use crate::model::selector::Selector;
        #[cfg(unix)]
        use crate::pipeline::{build_configuration, configurations, preflight_tool_versions};
        #[cfg(unix)]
        use crate::process::StdoutCapture;
        use crate::source::config::Activity;
        use crate::source::index::Index;
        use serde_json::Value;
        #[cfg(unix)]
        use serde_json::json;
        #[cfg(unix)]
        use std::collections::BTreeSet;
        use std::env;
        #[cfg(unix)]
        use std::ffi::OsString;
        #[cfg(unix)]
        use std::os::unix::ffi::OsStringExt as _;
        #[cfg(unix)]
        use std::path::PathBuf;

        /// A real process boundary that restores the repository's stable
        /// toolchain when these tests run inside nightly branch coverage.
        #[derive(Debug, Clone, Copy)]
        struct StableProcess;

        impl StableProcess {
            /// Adds the stable Rustup selection to one Cargo-aware request
            /// unless the production adapter already selected a toolchain.
            fn request(request: &ChildRequest) -> ChildRequest {
                let mut configured = request.clone();
                if matches!(configured.program.as_str(), "cargo" | "rustc")
                    && !configured
                        .environment
                        .iter()
                        .any(|(name, _value)| name == "RUSTUP_TOOLCHAIN")
                {
                    configured
                        .environment
                        .push(("RUSTUP_TOOLCHAIN".to_owned(), "1.98.1".to_owned()));
                }
                configured
            }
        }

        impl Executor for StableProcess {
            fn execute(&self, request: &ChildRequest) -> Result<ChildResult, ProcessError> {
                ProcessExecutor.execute(&Self::request(request))
            }

            #[inline]
            fn execute_cancellable(
                &self,
                request: &ChildRequest,
                cancellation: &Cancellation,
            ) -> Result<CancellableChildExecution, ProcessError> {
                ProcessExecutor.execute_cancellable(&Self::request(request), cancellation)
            }
        }

        #[test]
        fn excludes_the_test_profile_atom_from_production_discovery() {
            let configuration = configuration_from("debug_assertions\ntest\nunix\n");
            assert_eq!(configuration.name_activity("test"), Activity::Inactive);

            let source = "struct Owner;\n\
                #[cfg(test)]\n\
                impl Owner {\n\
                \x20   pub fn fixture(&self) {}\n\
                }\n";
            let index = Index::parse(source, &configuration)
                .expect("the test-only fixture must remain parser-valid");
            let function = index
                .functions()
                .first()
                .copied()
                .expect("the inactive method must remain classified");
            assert_eq!(function.activity, Activity::Inactive);
        }

        /// A real process boundary that admits parser-valid duplicate fixture
        /// identities through pre-discovery Cargo probes so discovery can
        /// prove its own ambiguity evidence.
        #[derive(Debug, Clone, Copy)]
        struct PermissiveConfiguration;

        impl Executor for PermissiveConfiguration {
            fn execute(&self, request: &ChildRequest) -> Result<ChildResult, ProcessError> {
                let is_configuration_probe = request.program == "cargo"
                    && request.arguments.first().map(String::as_str) == Some("rustc")
                    && request
                        .arguments
                        .windows(2)
                        .any(|pair| pair == ["--print", "cfg"]);
                if is_configuration_probe {
                    return Ok(success("unix\ntarget_arch=\"aarch64\"\n"));
                }
                let is_inventory = request.program == "cargo"
                    && request.arguments.first().map(String::as_str) == Some("nextest")
                    && request.arguments.get(1).map(String::as_str) == Some("list");
                if is_inventory {
                    return Ok(success(r#"{"test-count":0,"rust-suites":{}}"#));
                }
                StableProcess.execute(request)
            }

            #[inline]
            fn execute_cancellable(
                &self,
                request: &ChildRequest,
                cancellation: &Cancellation,
            ) -> Result<CancellableChildExecution, ProcessError> {
                default_execute_cancellable(self, request, cancellation)
            }
        }

        /// Runs one real fixture with a stable test-runtime toolchain even
        /// when the enclosing compiler is the pinned coverage nightly.
        pub(in crate::pipeline) fn run(
            request: &Request,
            directory: &Path,
        ) -> Result<Report, Error> {
            if env::var("RUSTUP_TOOLCHAIN")
                .is_ok_and(|toolchain| toolchain.starts_with("nightly-2026-09-03"))
            {
                run_with(StableProcess, request, directory)
            } else {
                super::super::run(request, directory)
            }
        }

        /// An injected boundary that strictly owns every coverage
        /// command while preserving real execution for the rest of
        /// the public pipeline.
        #[derive(Debug, Clone, Default)]
        struct PublicCoverage {
            /// Exact coverage commands in execution order.
            requests: Arc<Mutex<Vec<ChildRequest>>>,
        }

        impl PublicCoverage {
            /// Returns the exact coverage commands after the run.
            fn requests(&self) -> Vec<ChildRequest> {
                self.requests
                    .lock()
                    .expect("the request lock must remain usable")
                    .clone()
            }
        }

        impl Executor for PublicCoverage {
            #[expect(
                clippy::panic,
                clippy::panic_in_result_fn,
                clippy::unwrap_in_result,
                reason = "the strict fake must reject malformed coverage commands immediately"
            )]
            fn execute(&self, request: &ChildRequest) -> Result<ChildResult, ProcessError> {
                if request.rendered() == "cargo llvm-cov --version" {
                    return Ok(success("cargo-llvm-cov 0.8.7\n"));
                }
                if request.rendered() == "rustup run nightly-2026-09-03 rustc --version" {
                    return Ok(success("rustc 1.100.0-nightly (2e2b193f8 2026-09-02)\n"));
                }
                if request.program != "cargo"
                    || request.arguments.first().map(String::as_str) != Some("llvm-cov")
                {
                    return StableProcess.execute(request);
                }
                let [
                    llvm_cov,
                    locked,
                    package_flag,
                    package,
                    target_flag,
                    target,
                    no_cfg_coverage,
                    no_cfg_coverage_nightly,
                    branch,
                    json,
                    output_path,
                    report,
                    nextest,
                    profile_flag,
                    profile,
                    config_file,
                    nextest_configuration,
                    ignore_filter,
                    no_fail_fast,
                    expression,
                    _filter,
                ] = request.arguments.as_slice()
                else {
                    panic!("unexpected coverage command: {}", request.rendered());
                };
                assert_eq!(
                    [
                        llvm_cov.as_str(),
                        locked.as_str(),
                        package_flag.as_str(),
                        target_flag.as_str(),
                        no_cfg_coverage.as_str(),
                        no_cfg_coverage_nightly.as_str(),
                        branch.as_str(),
                        json.as_str(),
                        output_path.as_str(),
                        nextest.as_str(),
                        profile_flag.as_str(),
                        profile.as_str(),
                        config_file.as_str(),
                        ignore_filter.as_str(),
                        no_fail_fast.as_str(),
                        expression.as_str(),
                    ],
                    [
                        "llvm-cov",
                        "--locked",
                        "--package",
                        "--target",
                        "--no-cfg-coverage",
                        "--no-cfg-coverage-nightly",
                        "--branch",
                        "--json",
                        "--output-path",
                        "nextest",
                        "--cargo-profile",
                        "test",
                        "--config-file",
                        "--ignore-default-filter",
                        "--no-fail-fast",
                        "-E",
                    ]
                );
                assert_eq!(package, "witness");
                TargetTriple::parse(target).expect("the explicit coverage target must parse");
                assert!(Path::new(nextest_configuration).is_absolute());
                self.requests
                    .lock()
                    .expect("the request lock must remain usable")
                    .push(request.clone());
                let source = request.directory.join("src/lib.rs");
                let body = fs::read_to_string(&source)
                    .expect("the strict coverage fixture source must be readable");
                let export = coverage_export(&source, body.contains("u64::MAX"));
                fs::write(report, export).expect("the arranged coverage report must be writable");
                Ok(success(&request.rendered()))
            }

            #[inline]
            fn execute_cancellable(
                &self,
                request: &ChildRequest,
                cancellation: &Cancellation,
            ) -> Result<CancellableChildExecution, ProcessError> {
                default_execute_cancellable(self, request, cancellation)
            }
        }

        /// Refuses the Coverage inventory after combined tool preflight.
        #[derive(Debug)]
        struct MalformedInventory;

        impl Executor for MalformedInventory {
            fn execute(&self, request: &ChildRequest) -> Result<ChildResult, ProcessError> {
                if request.program == "cargo"
                    && request.arguments.first().map(String::as_str) == Some("nextest")
                    && request.arguments.get(1).map(String::as_str) == Some("list")
                {
                    return Ok(success("{"));
                }
                PublicCoverage::default().execute(request)
            }

            fn execute_cancellable(
                &self,
                request: &ChildRequest,
                cancellation: &Cancellation,
            ) -> Result<CancellableChildExecution, ProcessError> {
                default_execute_cancellable(self, request, cancellation)
            }
        }

        /// A phase-boundary seam that acts exactly once after a real
        /// coverage task has completed.
        #[derive(Debug)]
        struct AfterCoverage {
            coverage: PublicCoverage,
            action: AfterCoverageAction,
            fired: AtomicBool,
        }

        /// The externally observable event injected at the phase boundary.
        #[derive(Debug)]
        enum AfterCoverageAction {
            /// Requests caller interruption before Mutation admission.
            Interrupt,
            /// Changes a recorded source input before Mutation admission.
            Drift(PathBuf),
        }

        impl AfterCoverage {
            /// Builds one single-use phase-boundary seam.
            fn new(action: AfterCoverageAction) -> Self {
                Self {
                    coverage: PublicCoverage::default(),
                    action,
                    fired: AtomicBool::new(false),
                }
            }

            /// Whether this request is an admitted coverage task rather than
            /// the coverage-version probe.
            fn is_coverage_task(request: &ChildRequest) -> bool {
                request.program == "cargo"
                    && request.arguments.first().map(String::as_str) == Some("llvm-cov")
                    && request
                        .arguments
                        .iter()
                        .any(|argument| argument == "--locked")
            }
        }

        impl Executor for AfterCoverage {
            fn execute(&self, request: &ChildRequest) -> Result<ChildResult, ProcessError> {
                self.coverage.execute(request)
            }

            #[expect(
                clippy::unwrap_in_result,
                reason = "the strict fixture must reject unreadable or unwritable drift inputs"
            )]
            fn execute_cancellable(
                &self,
                request: &ChildRequest,
                cancellation: &Cancellation,
            ) -> Result<CancellableChildExecution, ProcessError> {
                let result = self.coverage.execute_cancellable(request, cancellation);
                if Self::is_coverage_task(request) && !self.fired.swap(true, Ordering::SeqCst) {
                    match &self.action {
                        AfterCoverageAction::Interrupt => cancellation.interrupt(),
                        AfterCoverageAction::Drift(path) => {
                            let mut source = fs::read_to_string(path)
                                .expect("the drift witness must remain readable");
                            source.push_str("\n// changed between phases\n");
                            fs::write(path, source)
                                .expect("the drift witness must remain writable");
                        }
                    }
                }
                result
            }
        }

        #[derive(Debug)]
        struct RefusingPreflight;

        impl Executor for RefusingPreflight {
            fn execute(&self, request: &ChildRequest) -> Result<ChildResult, ProcessError> {
                if request.rendered() == "rustc --version" {
                    return Err(ProcessError::Spawn {
                        command: request.rendered(),
                        detail: "refused preflight".to_owned(),
                    });
                }
                StableProcess.execute(request)
            }

            #[inline]
            fn execute_cancellable(
                &self,
                request: &ChildRequest,
                cancellation: &Cancellation,
            ) -> Result<CancellableChildExecution, ProcessError> {
                default_execute_cancellable(self, request, cancellation)
            }
        }

        /// One successful child with exact bounded standard output.
        fn success(stdout: &str) -> ChildResult {
            let total = stdout.len().try_into().expect("the output length must fit");
            ChildResult {
                completion: Completion::Succeeded,
                observation: Observation::captured(
                    Capture::new(stdout, total).expect("the output capture must build"),
                    Capture::empty(),
                ),
            }
        }

        /// Stable repository inputs captured independently of the report.
        #[cfg(unix)]
        struct MutationExpectationSeed {
            /// The canonical repository root.
            repository: AbsolutePath,
            /// The recorded `HEAD` commit.
            head: ObjectId,
            /// The recorded checkout tree.
            checkout: ObjectId,
            /// The independently probed build configuration.
            configuration: BuildConfiguration,
            /// The independently probed exact mutation tools.
            tools: ToolVersions,
            /// The independently observed Cargo alias diagnostic.
            stderr: Capture,
        }

        /// Dynamic coordinates bound independently of rendered output.
        #[cfg(unix)]
        struct MutationExpectation {
            /// The recorded `HEAD` commit.
            head: ObjectId,
            /// The exact after/checkout tree.
            checkout: ObjectId,
            /// The deterministic run identity.
            run_id: RunId,
            /// The exact non-secret Cargo input identities.
            cargo_execution_inputs: CargoExecutionInputs,
            /// The independently observed or exactly parsed root path.
            owned: PathBuf,
            /// The independently probed host target reproduced by cargo-mutants.
            target: TargetTriple,
            /// The independently observed Cargo alias diagnostic.
            stderr: Capture,
        }

        #[cfg(unix)]
        const JSON_ZERO: u64 = 0;

        #[cfg(unix)]
        const JSON_TWO: u64 = 2;

        #[cfg(unix)]
        const JSON_THIRTEEN: u64 = 13;

        /// Captures every stable expected field before the public run.
        #[cfg(unix)]
        fn mutation_expectation_seed(repo: &Repo) -> MutationExpectationSeed {
            let git = ProcessRunner::new(repo.path().to_path_buf());
            let repository = snapshot::root(&git).expect("the repository root must resolve");
            let inputs = snapshot::read(&git).expect("the repository inputs must be captured");
            let configuration =
                build_configuration(&StableProcess, repo.path(), &Cancellation::new())
                    .expect("the build configuration must be independently probed");
            let tools = preflight_tool_versions(
                Mode::Mutation.into(),
                &StableProcess,
                repo.path(),
                &[],
                &Cancellation::new(),
            )
            .expect("the mutation tools must be independently probed");
            let alias = StableProcess
                .execute(&ChildRequest {
                    program: "cargo".to_owned(),
                    arguments: vec!["mutants".to_owned(), "--version".to_owned()],
                    directory: repo.path().to_path_buf(),
                    environment: Vec::new(),
                    stdout_capture: StdoutCapture::Diagnostic,
                })
                .expect("the alias diagnostic probe must complete");
            assert_eq!(alias.completion, Completion::Succeeded);
            assert_eq!(
                alias.observation.stdout().retained(),
                "cargo-mutants 27.1.0\n"
            );
            MutationExpectationSeed {
                repository,
                head: inputs.head(),
                checkout: inputs.checkout(),
                configuration,
                tools,
                stderr: alias.observation.stderr().clone(),
            }
        }

        /// Binds creator-side root evidence into deterministic run identity.
        #[cfg(unix)]
        fn bind_mutation_expectation(
            seed: MutationExpectationSeed,
            owned: PathBuf,
        ) -> MutationExpectation {
            assert!(owned.is_absolute());
            assert!(
                owned
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(super::super::OWNED_ROOT_PREFIX))
            );
            let excluded =
                AbsolutePath::parse(owned.to_str().expect("the invocation root must be UTF-8"))
                    .expect("the invocation root must be absolute");
            let target = seed.configuration.target.clone();
            let repository_path = PathBuf::from(seed.repository.to_string());
            let environment = InheritedEnvironment::capture(&REMOVED_VARIABLES)
                .expect("the inherited environment must be independently recaptured");
            let cargo_execution_inputs =
                cargo_configuration_inputs(&repository_path, &seed.repository, environment)
                    .expect("the stable Cargo inputs must be independently recaptured")
                    .identity;
            let snapshot = RepositorySnapshot::new(
                seed.repository,
                seed.head,
                seed.checkout,
                Subdirectory::Root,
                seed.configuration,
                cargo_execution_inputs,
                BTreeSet::from([excluded]),
                seed.tools,
            )
            .expect("the expected snapshot must be coherent");
            let selector = Selector::parse("HEAD").expect("the selector must parse");
            let jobs = JobLimit::new(NonZeroUsize::new(2).expect("two jobs are non-zero"))
                .expect("two jobs must be valid");
            let run_id = RunId::of(
                &snapshot,
                selector.kind(),
                Mode::Mutation,
                RunOptions {
                    jobs,
                    fail_fast: false,
                },
            );
            MutationExpectation {
                head: seed.head,
                checkout: seed.checkout,
                run_id,
                cargo_execution_inputs,
                owned,
                target,
                stderr: seed.stderr,
            }
        }

        /// The exact probed mutation tool array in canonical order.
        #[cfg(unix)]
        fn mutation_tools_json() -> Value {
            json!([
                {"build":"(797e8a9bc 2026-08-05)","exact":true,"name":"cargo","reported_name":"cargo","version":"1.98.1"},
                {"build":"(48a229cea 2026-09-01)","exact":true,"name":"rustc","reported_name":"rustc","version":"1.98.1"},
                {"build":"(14513ce84 2026-01-14)","exact":true,"name":"cargo-nextest","reported_name":"cargo-nextest","version":"0.9.122"},
                {"exact":true,"name":"cargo-mutants","reported_name":"cargo-mutants","version":"27.1.0"}
            ])
        }

        /// The exact V6 Cargo execution-input identity object.
        #[cfg(unix)]
        fn cargo_execution_inputs_json(expected: &MutationExpectation) -> Value {
            json!({
                "configuration_graph":expected.cargo_execution_inputs.configuration_graph().to_string(),
                "inherited_environment":expected.cargo_execution_inputs.inherited_environment().to_string(),
                "source_lock":expected.cargo_execution_inputs.source_lock().to_string()
            })
        }

        /// The exact selected mutation candidate.
        #[cfg(unix)]
        fn mutation_candidate_json() -> Value {
            json!({
                "file":"src/lib.rs",
                "function":"double",
                "function_span":{"end_exclusive":{"column":2,"line":7},"start":{"column":1,"line":3}},
                "genre":"FnValue",
                "mutation_span":{"end_exclusive":{"column":26,"line":6},"start":{"column":5,"line":6}},
                "name":"src/lib.rs:6:5: replace double -> u64 with 0",
                "package":"witness",
                "replacement":"0",
                "return_type":"-> u64"
            })
        }

        /// One exact mutation evidence object.
        #[cfg(unix)]
        fn mutation_evidence_json() -> Value {
            json!({
                "caught":{"count":1,"items":[mutation_candidate_json()]},
                "unviable":{"count":0,"items":[]}
            })
        }

        /// One complete task event with no defaulted or ignored fields.
        #[cfg(unix)]
        fn mutation_task_event(
            expected: &MutationExpectation,
            class: &str,
            prefix: &str,
            task_id: &str,
            task_kind: &str,
        ) -> Value {
            json!({
                "cargo_execution_inputs":cargo_execution_inputs_json(expected),
                "checkout":expected.checkout.to_string(),
                "contracts":[{"class":class,"prefix":prefix,"test_count":1}],
                "event":"task_observation",
                "fail_fast":false,
                "head":expected.head.to_string(),
                "jobs":JSON_TWO,
                "mode":"mutation",
                "mutation_evidence":mutation_evidence_json(),
                "observation":{
                    "stderr":{
                        "retained":expected.stderr.retained(),
                        "total_bytes":expected.stderr.total_bytes(),
                        "truncated":expected.stderr.is_truncated()
                    },
                    "stdout":{"retained":"","total_bytes":0,"truncated":false}
                },
                "run_id":expected.run_id.to_string(),
                "schema_version":JSON_THIRTEEN,
                "selection":{
                    "kind":"change",
                    "queries":[],
                    "selector":{
                        "normalized":{"kind":"current-change"},
                        "original":"HEAD"
                    }
                },
                "selector":"HEAD",
                "selector_kind":"current-change",
                "state":"passed",
                "target":"double",
                "target_detail":{
                    "cargo_target":"witness",
                    "file":"src/lib.rs",
                    "function_kind":"free-function",
                    "module_path":"",
                    "name":"double",
                    "owner":{"kind":"free"},
                    "package":"witness",
                    "span_end":155,
                    "span_start":60,
                    "target_kind":"lib",
                    "visibility":"public"
                },
                "task_id":task_id,
                "task_kind":task_kind,
                "tools":mutation_tools_json()
            })
        }

        /// The exact complete JSONL document for a nonempty mutation run.
        #[cfg(unix)]
        fn mutation_events(
            expected: &MutationExpectation,
            retained_artifacts: &[String],
        ) -> String {
            let unit = mutation_task_event(
                expected,
                "unit",
                "tests::double",
                "double#mutation-unit",
                "mutation-unit",
            );
            let property = mutation_task_event(
                expected,
                "property",
                "proptests::double",
                "double#mutation-property",
                "mutation-property",
            );
            let summary = json!({
                "cargo_execution_inputs":cargo_execution_inputs_json(expected),
                "checkout":expected.checkout.to_string(),
                "cleanup":if retained_artifacts.is_empty() {
                    json!({"state":"removed"})
                } else {
                    json!({"retained_artifacts":retained_artifacts,"state":"retained"})
                },
                "event":"run_summary",
                "execution":{"state":"completed"},
                "fail_fast":false,
                "head":expected.head.to_string(),
                "jobs":JSON_TWO,
                "mode":"mutation",
                "postflight":{"state":"stable"},
                "run_id":expected.run_id.to_string(),
                "schema_version":JSON_THIRTEEN,
                "selection":{
                    "kind":"change",
                    "queries":[],
                    "selector":{
                        "normalized":{"kind":"current-change"},
                        "original":"HEAD"
                    }
                },
                "selector":"HEAD",
                "selector_kind":"current-change",
                "task_count":JSON_TWO,
                "tasks":[
                    {"mutation_evidence":mutation_evidence_json(),"state":"passed","task_id":"double#mutation-unit","task_kind":"mutation-unit"},
                    {"mutation_evidence":mutation_evidence_json(),"state":"passed","task_id":"double#mutation-property","task_kind":"mutation-property"}
                ],
                "termination":"completed",
                "tools":mutation_tools_json(),
                "verdict":"passed"
            });
            let mut rendered = [unit, property, summary]
                .into_iter()
                .map(|event| serde_json::to_string(&event).expect("the expected event must render"))
                .collect::<Vec<_>>()
                .join("\n");
            rendered.push('\n');
            rendered
        }

        /// The exact sole summary event for an empty mutation run.
        #[cfg(unix)]
        fn empty_mutation_events(expected: &MutationExpectation) -> String {
            let mut rendered = serde_json::to_string(&json!({
                "cargo_execution_inputs":cargo_execution_inputs_json(expected),
                "checkout":expected.checkout.to_string(),
                "cleanup":{"state":"removed"},
                "event":"run_summary",
                "execution":{"state":"completed"},
                "fail_fast":false,
                "head":expected.head.to_string(),
                "jobs":JSON_TWO,
                "mode":"mutation",
                "postflight":{"state":"stable"},
                "run_id":expected.run_id.to_string(),
                "schema_version":JSON_THIRTEEN,
                "selection":{
                    "kind":"change",
                    "queries":[],
                    "selector":{
                        "normalized":{"kind":"current-change"},
                        "original":"HEAD"
                    }
                },
                "selector":"HEAD",
                "selector_kind":"current-change",
                "task_count":JSON_ZERO,
                "tasks":[],
                "termination":"completed",
                "tools":mutation_tools_json(),
                "verdict":"empty_selection"
            }))
            .expect("the expected empty event must render");
            rendered.push('\n');
            rendered
        }

        /// Physical root evidence recorded by independent child requests.
        #[cfg(unix)]
        #[derive(Debug, Clone, PartialEq, Eq)]
        struct OutcomeRootEvidence {
            /// The lexical root supplied to both child requests.
            path: PathBuf,
            /// The physical root observed by both children.
            canonical: PathBuf,
            /// The owner-only mode observed by both children.
            mode: u32,
            /// The device observed by both children.
            device: u64,
            /// The inode observed by both children.
            inode: u64,
        }

        /// Reads one exact six-field child request record.
        #[cfg(unix)]
        fn outcome_request_record(path: &Path) -> (PathBuf, OutcomeRootEvidence) {
            let text = fs::read_to_string(path).expect("the request ledger must be readable");
            let [
                output_text,
                root_text,
                canonical_text,
                mode_text,
                device_text,
                inode_text,
            ]: [&str; 6] = text
                .lines()
                .collect::<Vec<_>>()
                .try_into()
                .expect("the request ledger must contain exactly six ordered fields");
            let output_path = PathBuf::from(
                output_text
                    .strip_prefix("output=")
                    .expect("the output field must be first"),
            );
            let root_path = PathBuf::from(
                root_text
                    .strip_prefix("root=")
                    .expect("the root field must be second"),
            );
            let canonical_path = PathBuf::from(
                canonical_text
                    .strip_prefix("canonical=")
                    .expect("the canonical field must be third"),
            );
            let parsed_mode = u32::from_str_radix(
                mode_text
                    .strip_prefix("mode=")
                    .expect("the mode field must be fourth"),
                8,
            )
            .expect("the mode must be octal");
            let parsed_device = device_text
                .strip_prefix("device=")
                .expect("the device field must be fifth")
                .parse()
                .expect("the device must be numeric");
            let parsed_inode = inode_text
                .strip_prefix("inode=")
                .expect("the inode field must be sixth")
                .parse()
                .expect("the inode must be numeric");
            assert_eq!(
                text,
                format!(
                    "output={}\nroot={}\ncanonical={}\nmode={parsed_mode:o}\ndevice={parsed_device}\ninode={parsed_inode}\n",
                    output_path.display(),
                    root_path.display(),
                    canonical_path.display(),
                )
            );
            (
                output_path,
                OutcomeRootEvidence {
                    path: root_path,
                    canonical: canonical_path,
                    mode: parsed_mode,
                    device: parsed_device,
                    inode: parsed_inode,
                },
            )
        }

        /// Cross-checks the two exact independent child requests.
        #[cfg(unix)]
        fn outcome_root_evidence(repo: &Repo) -> OutcomeRootEvidence {
            const UNIT_ROOT: &str = "task-17910218d0c8a3992a1891b1257dcb1f";
            const PROPERTY_ROOT: &str = "task-c290ccfac94686383c961f121653e28c";
            let directory = repo.path().join(".cargo/outcome-requests");
            let mut names = fs::read_dir(&directory)
                .expect("the request ledger directory must be readable")
                .map(|entry| {
                    entry
                        .expect("the request ledger entry must be readable")
                        .file_name()
                        .into_string()
                        .expect("the request ledger name must be UTF-8")
                })
                .collect::<Vec<_>>();
            names.sort();
            assert_eq!(names, [UNIT_ROOT, PROPERTY_ROOT]);
            let (unit_output, unit) = outcome_request_record(&directory.join(UNIT_ROOT));
            let (property_output, property) =
                outcome_request_record(&directory.join(PROPERTY_ROOT));
            assert_eq!(unit, property);
            assert!(unit.path.is_absolute());
            assert!(unit.canonical.is_absolute());
            assert_eq!(unit.mode, 0o700);
            assert_ne!(unit.device, 0);
            assert_ne!(unit.inode, 0);
            assert_eq!(unit_output, unit.path.join(UNIT_ROOT).join("output"));
            assert_eq!(
                property_output,
                unit.path.join(PROPERTY_ROOT).join("output")
            );
            let physical_parent = fs::canonicalize(
                unit.path
                    .parent()
                    .expect("the invocation root must have a parent"),
            )
            .expect("the invocation root parent must canonicalize");
            assert_eq!(
                unit.canonical,
                physical_parent.join(
                    unit.path
                        .file_name()
                        .expect("the invocation root must have a name")
                )
            );
            unit
        }

        /// Parses the sole dynamic field in an otherwise exact empty report.
        #[cfg(unix)]
        fn empty_removed_root(human: &str) -> PathBuf {
            let [_, _, removed]: [&str; 3] = human
                .lines()
                .collect::<Vec<_>>()
                .try_into()
                .expect("the empty human report must contain exactly three lines");
            let root = PathBuf::from(
                removed
                    .strip_prefix("rust-test-isolator: invocation-owned artifacts removed from ")
                    .expect("the third line must carry the removed invocation root"),
            );
            AbsolutePath::parse(root.to_str().expect("the removed root must be UTF-8"))
                .expect("the removed root must be absolute");
            assert!(
                root.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(super::super::OWNED_ROOT_PREFIX))
            );
            assert_eq!(
                fs::canonicalize(root.parent().expect("the removed root must have a parent"))
                    .expect("the removed root parent must canonicalize"),
                fs::canonicalize(env::temp_dir())
                    .expect("the physical temporary directory must canonicalize")
            );
            assert!(!root.exists());
            root
        }

        /// Runs every scenario exactly once from a generated cyclic starting
        /// point, proving that isolated fixture order does not change the
        /// public contract.
        fn run_scenarios(scenarios: &[fn()], start: usize) -> usize {
            let Some(start_index) = start.checked_rem(scenarios.len()) else {
                return 0;
            };
            let (later_scenarios, earlier_scenarios) = scenarios.split_at(start_index);
            for scenario in later_scenarios.iter().chain(earlier_scenarios) {
                scenario();
            }
            scenarios.len()
        }

        /// Exercises the private source-proven stages inherited by the public
        /// run contract.
        pub(in crate::pipeline) fn contract_scenario_matrix(start: usize) -> usize {
            let scenarios: [fn(); 4] = [
                super::git_stage::run_contract_scenarios,
                super::verified_coverage::run_contract_scenarios,
                super::compose_mutation_dispatch::run_contract_scenarios,
                super::helper_boundaries::run_contract_scenarios,
            ];

            run_scenarios(&scenarios, start)
        }

        /// Adds only the public scenarios that reach private pipeline stages
        /// which cannot accept an injected boundary.
        pub(in crate::pipeline) fn property_contract_scenario_matrix(
            start: usize,
        ) -> (usize, usize) {
            let private_count = contract_scenario_matrix(start);
            #[cfg(unix)]
            let public_scenarios: [fn(); 4] = [
                retains_selector_preflight_and_resolution_failures,
                retains_lockfile_preparation_and_module_graph_failures,
                returns_an_empty_mutation_report_without_listing_or_task_children,
                refuses_a_normalized_owner_collision_before_inventory,
            ];
            #[cfg(not(unix))]
            let public_scenarios: [fn(); 3] = [
                retains_selector_preflight_and_resolution_failures,
                retains_lockfile_preparation_and_module_graph_failures,
                refuses_a_normalized_owner_collision_before_inventory,
            ];
            let public_count = run_scenarios(&public_scenarios, start);

            (private_count, public_count)
        }

        #[test]
        fn preserves_every_source_proven_private_stage() {
            let executed = contract_scenario_matrix(0);

            assert_eq!(executed, 4);
        }

        #[test]
        fn preserves_each_prepared_run_input_refusal() {
            let versions = || {
                ToolVersions::new(vec![(
                    ToolName::Rustc,
                    Version::parse("1.98.1").expect("the version must parse"),
                )])
                .expect("the tool table must build")
            };
            let owned = || AbsolutePath::parse("/owned").expect("the owned path must parse");

            let tooling = prepared_run_inputs(
                Err(Error::Tooling {
                    detail: "refused tools".to_owned(),
                }),
                Ok(owned()),
            )
            .expect_err("a tool refusal must stop preparation");
            let directory = prepared_run_inputs(
                Ok(versions()),
                Err(Error::Directory {
                    directory: "relative".to_owned(),
                }),
            )
            .expect_err("a directory refusal must stop preparation");

            assert!(matches!(tooling, Error::Tooling { .. }));
            assert!(matches!(directory, Error::Directory { .. }));
        }

        #[cfg(unix)]
        #[test]
        fn creates_and_finalizes_one_owner_only_invocation_root() {
            let owned = owned_root().expect("the invocation root must build");
            let path = owned.path().to_path_buf();

            let mode = fs::metadata(&path)
                .expect("the invocation root must remain present")
                .permissions()
                .mode()
                & 0o777;
            let finalized =
                finalize_owned_result(owned, Ok(())).expect("the invocation root must be removed");

            assert_eq!(mode, 0o700);
            let removed = finalized
                .cleanup
                .into_removed()
                .expect("successful cleanup must record a removed root");
            assert_eq!(removed, path);
            assert!(!removed.exists());
        }

        #[test]
        fn preserves_a_public_coverage_preflight_refusal() {
            let repo = witness();

            let error = run_with(RefusingPreflight, &coverage_request(), repo.path())
                .expect_err("a refused coverage preflight must stop the invocation");

            assert!(matches!(&error, Error::ReportedFailure { .. }));
            let Error::ReportedFailure { failure } = error else {
                return;
            };
            assert_eq!(failure.primary().class(), FailureClass::Tooling);
            assert!(failure.primary().pre_plan_cancellation().is_none());
            assert!(failure.report().events.contains("\"stage\":\"probe\""));
        }

        #[cfg(unix)]
        #[test]
        fn runs_public_mutation_through_one_owned_artifact_root() {
            let repo = mutation_witness();
            write(&repo, &LIBRARY.replace(ORIGINAL_BODY, CORRECT_CHANGE));
            let seed = mutation_expectation_seed(&repo);

            let report = run(&mutation_request(), repo.path())
                .expect("the public mutation invocation must complete");
            let root = outcome_root_evidence(&repo);
            let expected = bind_mutation_expectation(seed, root.path);
            let unit = expected
                .owned
                .join("task-17910218d0c8a3992a1891b1257dcb1f/output");
            let property = expected
                .owned
                .join("task-c290ccfac94686383c961f121653e28c/output");
            let expected_human = format!(
                "rust-test-isolator: mutation after tree {} produced 2 report(s) for 2 task(s)\n\
                 rust-test-isolator: mutation task double#mutation-unit\n\
                 rust-test-isolator: mutation command cargo mutants --no-config --profile test --cargo-arg=--target={} --cargo-arg=--locked --jobs 1 --package witness --test-tool nextest --timeout 120 --output {} --file src/lib.rs --re ^(?:src/lib\\.rs:6:5: replace double \\-> u64 with 0)$ --in-diff {}/mutation-projection-target-0.diff -- --config-file {}/rust-test-isolator-nextest.toml --ignore-default-filter --max-fail=1:immediate -E package(=witness) & ((binary_id(=witness) & test(=tests::double::doubles_two)))\n\
                 rust-test-isolator: mutation outcomes {}/mutants.out/outcomes.json (727 bytes)\n\
                 rust-test-isolator: mutation result caught 1, surviving 0, timed-out 0, unaccounted 0, unviable 0\n\
                 rust-test-isolator: mutation task double#mutation-property\n\
                 rust-test-isolator: mutation command cargo mutants --no-config --profile test --cargo-arg=--target={} --cargo-arg=--locked --jobs 1 --package witness --test-tool nextest --timeout 120 --output {} --file src/lib.rs --re ^(?:src/lib\\.rs:6:5: replace double \\-> u64 with 0)$ --in-diff {}/mutation-projection-target-0.diff -- --config-file {}/rust-test-isolator-nextest.toml --ignore-default-filter --max-fail=1:immediate -E package(=witness) & ((binary_id(=witness) & test(=proptests::double::doubles_every_small_value)))\n\
                 rust-test-isolator: mutation outcomes {}/mutants.out/outcomes.json (727 bytes)\n\
                 rust-test-isolator: mutation result caught 1, surviving 0, timed-out 0, unaccounted 0, unviable 0\n\
                 rust-test-isolator: selector HEAD resolved to 2 task(s); verdict passed\n\
                 rust-test-isolator: invocation-owned artifacts removed from {}\n",
                expected.checkout,
                expected.target,
                unit.display(),
                expected.owned.display(),
                expected.owned.display(),
                unit.display(),
                expected.target,
                property.display(),
                expected.owned.display(),
                expected.owned.display(),
                property.display(),
                expected.owned.display(),
            );

            assert_eq!(report.status, ExitStatus::Success);
            assert_eq!(report.events, mutation_events(&expected, &[]));
            assert_eq!(report.summary, expected_human);
            assert_eq!(
                fs::read(repo.path().join(".cargo/listing-runs"))
                    .expect("the listing ledger must remain readable"),
                b"run\nrun\nrun\n"
            );
            assert_eq!(
                fs::read(repo.path().join(".cargo/outcome-runs"))
                    .expect("the outcome ledger must remain readable"),
                b"run\nrun\n"
            );
            assert!(!expected.owned.exists());
        }

        #[cfg(unix)]
        #[test]
        fn presents_initial_listing_refusal_through_public_mutation() {
            let (repo, expected) = listing_failure_witness(1);

            let result = run(&mutation_request(), repo.path());

            let error = result.expect_err("the initial listing must refuse");
            let report = error
                .terminal_report()
                .expect("the initial listing refusal must retain terminal evidence");

            assert!(report.events.contains(expected), "{}", report.events);
        }

        #[cfg(unix)]
        #[test]
        fn presents_global_listing_refusal_through_public_mutation() {
            let (repo, expected) = listing_failure_witness(2);

            let result = run(&mutation_request(), repo.path());

            let error = result.expect_err("the global listing must refuse");
            let report = error
                .terminal_report()
                .expect("the global listing refusal must retain terminal evidence");

            assert!(report.events.contains(expected), "{}", report.events);
        }

        #[cfg(unix)]
        #[test]
        fn presents_target_listing_refusal_through_public_mutation() {
            let (repo, expected) = listing_failure_witness(3);

            let result = run(&mutation_request(), repo.path());

            let error = result.expect_err("the target listing must refuse");
            let report = error
                .terminal_report()
                .expect("the target listing refusal must retain terminal evidence");

            assert!(report.events.contains(expected), "{}", report.events);
        }

        #[cfg(unix)]
        #[test]
        fn runs_zero_input_mutation_without_a_property_task() {
            let repo = zero_input_mutation_witness();
            write(
                &repo,
                &ZERO_INPUT_LIBRARY.replace(ZERO_INPUT_BODY, ZERO_INPUT_CHANGE),
            );

            let report = run(&mutation_request(), repo.path())
                .expect("the unit-only mutation invocation must complete");

            assert_eq!(report.status, ExitStatus::Success, "{}", report.events);
            assert!(report.events.contains("\"task_kind\":\"mutation-unit\""));
            assert!(!report.events.contains("mutation-property"));
            assert!(report.events.contains("\"task_count\":1"));
        }

        /// Refuses cleanup after relinquishing the exact owned root.
        #[cfg(unix)]
        fn retain_owned_root(owned: TempDir) -> io::Result<()> {
            drop(owned.keep());
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the terminal cleanup witness refused removal",
            ))
        }

        #[cfg(unix)]
        #[test]
        fn attaches_terminal_evidence_when_cleanup_refuses() {
            let repo = mutation_witness();
            write(&repo, &LIBRARY.replace(ORIGINAL_BODY, CORRECT_CHANGE));
            let seed = mutation_expectation_seed(&repo);
            let cancellation = Cancellation::new();

            let error = run_with_cleanup(
                StableProcess,
                &mutation_request(),
                repo.path(),
                &cancellation,
                Box::new(retain_owned_root),
            )
            .expect_err("the cleanup refusal must fail the invocation");
            let root = outcome_root_evidence(&repo);
            let expected = bind_mutation_expectation(seed, root.path);
            let expected_human = format!(
                "rust-test-isolator: mutation after tree {} produced 2 report(s) for 2 task(s)\n\
                 rust-test-isolator: mutation task double#mutation-unit\n\
                 rust-test-isolator: mutation command cargo mutants --no-config --profile test --cargo-arg=--target={} --cargo-arg=--locked --jobs 1 --package witness --test-tool nextest --timeout 120 --output {}/task-17910218d0c8a3992a1891b1257dcb1f/output --file src/lib.rs --re ^(?:src/lib\\.rs:6:5: replace double \\-> u64 with 0)$ --in-diff {}/mutation-projection-target-0.diff -- --config-file {}/rust-test-isolator-nextest.toml --ignore-default-filter --max-fail=1:immediate -E package(=witness) & ((binary_id(=witness) & test(=tests::double::doubles_two)))\n\
                 rust-test-isolator: mutation outcomes {}/task-17910218d0c8a3992a1891b1257dcb1f/output/mutants.out/outcomes.json (727 bytes)\n\
                 rust-test-isolator: mutation result caught 1, surviving 0, timed-out 0, unaccounted 0, unviable 0\n\
                 rust-test-isolator: mutation task double#mutation-property\n\
                 rust-test-isolator: mutation command cargo mutants --no-config --profile test --cargo-arg=--target={} --cargo-arg=--locked --jobs 1 --package witness --test-tool nextest --timeout 120 --output {}/task-c290ccfac94686383c961f121653e28c/output --file src/lib.rs --re ^(?:src/lib\\.rs:6:5: replace double \\-> u64 with 0)$ --in-diff {}/mutation-projection-target-0.diff -- --config-file {}/rust-test-isolator-nextest.toml --ignore-default-filter --max-fail=1:immediate -E package(=witness) & ((binary_id(=witness) & test(=proptests::double::doubles_every_small_value)))\n\
                 rust-test-isolator: mutation outcomes {}/task-c290ccfac94686383c961f121653e28c/output/mutants.out/outcomes.json (727 bytes)\n\
                 rust-test-isolator: mutation result caught 1, surviving 0, timed-out 0, unaccounted 0, unviable 0\n\
                 rust-test-isolator: selector HEAD resolved to 2 task(s); verdict passed\n",
                expected.checkout,
                expected.target,
                expected.owned.display(),
                expected.owned.display(),
                expected.owned.display(),
                expected.owned.display(),
                expected.target,
                expected.owned.display(),
                expected.owned.display(),
                expected.owned.display(),
                expected.owned.display(),
            );
            let (path, detail, report) = match &error {
                Error::Cleanup {
                    path,
                    detail,
                    report,
                } => Some((path, detail, report)),
                Error::Selection { .. }
                | Error::Selector { .. }
                | Error::Preflight { .. }
                | Error::Resolve { .. }
                | Error::Workspace { .. }
                | Error::Discovery { .. }
                | Error::CurrentDiscovery { .. }
                | Error::Inventory { .. }
                | Error::Contracts { .. }
                | Error::Plan { .. }
                | Error::Coverage { .. }
                | Error::Mutation { .. }
                | Error::CoverageReports { .. }
                | Error::MutationReports { .. }
                | Error::Postflight { .. }
                | Error::Tooling { .. }
                | Error::PrePlanCancelled { .. }
                | Error::CompletedChild { .. }
                | Error::PrePlanGitCancelled { .. }
                | Error::Evidence { .. }
                | Error::OwnedRoot { .. }
                | Error::CleanupUnverified { .. }
                | Error::CleanupUnverifiedReported { .. }
                | Error::CleanupAfterUnverified { .. }
                | Error::CleanupAfterFailure { .. }
                | Error::ReportedFailure { .. }
                | Error::ReportedRunFailure { .. }
                | Error::CleanupAfterReportedFailure { .. }
                | Error::EvidenceAfterFailure { .. }
                | Error::Directory { .. }
                | Error::CurrentDirectory { .. } => None,
            }
            .expect("the cleanup refusal must retain its terminal report");

            assert_eq!(path.as_path(), expected.owned.as_path());
            assert_eq!(detail, "the terminal cleanup witness refused removal");
            assert_eq!(
                report.events,
                mutation_events(
                    &expected,
                    slice::from_ref(&expected.owned.display().to_string()),
                )
            );
            assert_eq!(report.summary, expected_human);
            assert_eq!(report.status, ExitStatus::Failed(FailureClass::Repository));
            assert_eq!(error.exit_status(), report.status);
            assert_eq!(error.terminal_report(), Some(report.as_ref()));
            assert!(expected.owned.exists());

            fs::remove_dir_all(&expected.owned)
                .expect("the retained fixture root must be removable");
        }

        #[cfg(unix)]
        #[test]
        fn refuses_public_mutation_before_git_preflight() {
            let repo = mutation_witness();
            write(&repo, &LIBRARY.replace(ORIGINAL_BODY, CORRECT_CHANGE));
            let cancellation = Cancellation::new();
            cancellation.interrupt();

            let error = run_cancellable(&mutation_request(), repo.path(), &cancellation)
                .expect_err("pre-plan interruption must return terminal evidence");

            assert!(matches!(&error, Error::ReportedFailure { .. }));
            let Error::ReportedFailure { failure } = &error else {
                return;
            };
            let git_cancellation = failure
                .primary()
                .pre_plan_git_cancellation()
                .expect("the primary must retain exact Git cancellation evidence");
            assert_eq!(
                git_cancellation.cause(),
                PrePlanCancellationCause::Interrupt
            );
            assert_eq!(
                git_cancellation.arguments(),
                ["rev-parse", "--show-toplevel"]
            );
            assert!(git_cancellation.index_file().is_none());
            assert!(git_cancellation.request().is_none());
            assert!(git_cancellation.child().is_none());
            assert_eq!(git_cancellation.written_bytes(), None);
            assert_eq!(git_cancellation.aggregate_used_bytes(), None);
            assert_eq!(error.class(), FailureClass::Tooling);
            let report = error
                .terminal_report()
                .expect("the planless interruption must carry one terminal report");
            assert_eq!(
                report.events,
                "{\"event\":\"invocation_failure\",\"fail_fast\":false,\
                     \"failure\":{\"cause\":\"interrupt\",\"class\":\"tooling\",\
                     \"detail\":\"git rev-parse --show-toplevel was cancelled after \
                     interruption\",\"invocation\":{\"arguments\":[\"rev-parse\",\
                     \"--show-toplevel\"],\"kind\":\"repository\"},\"kind\":\
                     \"git_cancellation\",\"stage\":\"git_preflight\",\"state\":{\
                     \"kind\":\"boundary_before_start\"}},\"jobs\":2,\
                     \"mode\":\"mutation\",\"phase\":\"pre_plan\",\
                     \"retained_artifacts\":[],\"schema_version\":13,\
                     \"selection\":{\"kind\":\"change\",\"queries\":[],\
                     \"selector\":\"HEAD\"},\"termination\":\"interrupted\",\
                     \"verbose\":false}\n"
            );
            assert_eq!(
                report.summary,
                "rust-test-isolator: invocation failed before planning\n"
            );
            assert_eq!(report.status, ExitStatus::Failed(FailureClass::Tooling));
            assert!(!repo.path().join(".cargo/listing-runs").exists());
            assert!(!repo.path().join(".cargo/outcome-runs").exists());
            assert!(!repo.path().join(".cargo/outcome-requests").exists());
        }

        #[test]
        fn refuses_public_coverage_before_git_preflight() {
            let repo = witness();
            write(&repo, &LIBRARY.replace(ORIGINAL_BODY, CORRECT_CHANGE));
            let executor = PublicCoverage::default();
            let cancellation = Cancellation::new();
            cancellation.interrupt();

            let error = run_with_cancellation(
                executor.clone(),
                &coverage_request(),
                repo.path(),
                &cancellation,
            )
            .expect_err("pre-plan interruption must return terminal evidence");

            assert!(matches!(&error, Error::ReportedFailure { .. }));
            let Error::ReportedFailure { failure } = &error else {
                return;
            };
            let git_cancellation = failure
                .primary()
                .pre_plan_git_cancellation()
                .expect("the primary must retain exact Git cancellation evidence");
            assert_eq!(
                git_cancellation.cause(),
                PrePlanCancellationCause::Interrupt
            );
            assert_eq!(
                git_cancellation.arguments(),
                ["rev-parse", "--show-toplevel"]
            );
            assert!(git_cancellation.request().is_none());
            assert!(git_cancellation.child().is_none());
            assert_eq!(error.class(), FailureClass::Tooling);
            assert_eq!(
                error.terminal_report().map(|report| report.status),
                Some(ExitStatus::Failed(FailureClass::Tooling))
            );
            assert!(executor.requests().is_empty());
        }

        #[cfg(unix)]
        #[test]
        fn returns_an_empty_mutation_report_without_listing_or_task_children() {
            let repo = mutation_witness();
            repo.write_file("README.md", "fixture documentation\n")
                .expect("the non-Rust change must be written");
            repo.commit_all("Document the mutation fixture")
                .expect("the non-Rust change must commit");
            let seed = mutation_expectation_seed(&repo);

            let report = run(&mutation_request(), repo.path())
                .expect("the empty public mutation invocation must complete");
            let removed = empty_removed_root(&report.summary);
            let expected = bind_mutation_expectation(seed, removed);
            let expected_human = format!(
                "rust-test-isolator: mutation after tree {} produced 0 report(s) for 0 task(s)\n\
                 rust-test-isolator: selector HEAD resolved to 0 task(s); verdict empty_selection\n\
                 rust-test-isolator: invocation-owned artifacts removed from {}\n",
                expected.checkout,
                expected.owned.display(),
            );

            assert_eq!(report.status, ExitStatus::Success);
            assert_eq!(report.events, empty_mutation_events(&expected));
            assert_eq!(report.summary, expected_human);
            assert!(!repo.path().join(".cargo/listing-runs").exists());
            assert!(!repo.path().join(".cargo/outcome-runs").exists());
            assert!(!repo.path().join(".cargo/outcome-requests").exists());
            assert!(!expected.owned.exists());
        }

        /// A truthful synthetic export for the exact fixture source.
        fn coverage_export(source: &Path, uncovered: bool) -> String {
            let (branches, segments, regions) = if uncovered {
                (
                    "[6,8,6,25,0,1,0,0,4]",
                    "[5,1,1,true,true,false],[7,9,0,true,true,false],\
                     [7,14,0,false,false,false],[11,2,0,false,false,false]",
                    "[7,9,7,14,0,0,0,0]",
                )
            } else {
                (
                    "",
                    "[5,1,1,true,true,false],[7,2,0,false,false,false]",
                    "[5,1,7,2,1,0,0,0]",
                )
            };
            format!(
                r#"{{"data":[{{"files":[{{"branches":[],"mcdc_records":[],
                "expansions":[],"filename":"{}","segments":[{segments}],
                "summary":{{}}}}],"functions":[{{"branches":[{branches}],
                "mcdc_records":[],"count":1,"filenames":["{}"],
                "name":"double","regions":[{regions}]}}],"totals":{{}}}}],
                "type":"llvm.coverage.json.export","version":"3.1.0",
                "cargo_llvm_cov":{{}}}}"#,
                source.display(),
                source.display(),
            )
        }

        /// A scratch repository holding the committed fixture package.
        pub(super) fn witness() -> Repo {
            packaged(MANIFEST, LIBRARY)
        }

        /// A committed real Cargo package whose mutants command is a fixture
        /// alias rather than the external cargo-mutants binary.
        #[cfg(unix)]
        fn mutation_witness() -> Repo {
            let repo = witness();
            install_fixture(repo.path());
            repo.write_file(
                ".gitignore",
                "target\nCargo.lock\n.cargo/listing-runs\n.cargo/outcome-runs\n\
                 .cargo/outcome-requests\n",
            )
            .expect("the mutation ignore rules must be written");
            repo.commit_all("Add the mutation fixture")
                .expect("the mutation fixture commit must apply");
            repo
        }

        /// A committed default-feature package using the mutation fixture
        /// whose candidate spans match [`FEATURE_LIBRARY`].
        #[cfg(unix)]
        fn feature_mutation_witness() -> Repo {
            let repo = packaged(FEATURE_MANIFEST, FEATURE_LIBRARY);
            install_feature_fixture(repo.path());
            repo.write_file(
                ".gitignore",
                "target\nCargo.lock\n.cargo/listing-runs\n.cargo/outcome-runs\n\
                 .cargo/outcome-requests\n",
            )
            .expect("the mutation ignore rules must be written");
            repo.commit_all("Add the default-feature mutation fixture")
                .expect("the mutation fixture commit must apply");
            repo
        }

        /// A committed zero-input package using the mutation fixture alias.
        #[cfg(unix)]
        fn zero_input_mutation_witness() -> Repo {
            let repo = packaged(MANIFEST, ZERO_INPUT_LIBRARY);
            install_fixture(repo.path());
            repo.write_file(
                ".gitignore",
                "target\nCargo.lock\n.cargo/listing-runs\n.cargo/outcome-runs\n\
                 .cargo/outcome-requests\n",
            )
            .expect("the mutation ignore rules must be written");
            repo.commit_all("Add the mutation fixture")
                .expect("the mutation fixture commit must apply");
            repo
        }

        /// A scratch repository holding the given committed package.
        pub(super) fn packaged(manifest: &str, library: &str) -> Repo {
            packaged_at(manifest, "src/lib.rs", library)
        }

        /// A scratch repository holding the given committed package and exact
        /// library root.
        fn packaged_at(manifest: &str, library_path: &str, library: &str) -> Repo {
            let repo = Repo::init().expect("the repository must initialize");
            repo.write_file("Cargo.toml", manifest)
                .expect("the manifest must be written");
            repo.write_file(library_path, library)
                .expect("the library must be written");
            // A library crate conventionally ignores its lock file,
            // and the runner writes one; an ignored path is not
            // executed source, so it neither enters the snapshot nor
            // drifts it.
            repo.write_file(".gitignore", "target\nCargo.lock\n")
                .expect("the ignore rules must be written");
            repo.commit_all("Add the witness package")
                .expect("the commit must apply");
            repo
        }

        /// Rewrites the library's body line and returns the report of
        /// running the default mode over the resulting dirty checkout.
        fn changed(repo: &Repo, body: &str) -> Report {
            rewritten(repo, LIBRARY, ORIGINAL_BODY, body).expect("the invocation must complete")
        }

        /// Rewrites the fixture and runs coverage over the dirty checkout.
        fn covered_change(repo: &Repo, body: &str) -> (Report, Vec<ChildRequest>) {
            covered_rewritten(repo, LIBRARY, ORIGINAL_BODY, body)
        }

        /// Rewrites one fixture and runs coverage over the dirty checkout.
        fn covered_rewritten(
            repo: &Repo,
            library: &str,
            from: &str,
            to: &str,
        ) -> (Report, Vec<ChildRequest>) {
            write(repo, &library.replace(from, to));
            let executor = PublicCoverage::default();
            let report = run_with(executor.clone(), &coverage_request(), repo.path())
                .expect("the coverage invocation must complete");
            (report, executor.requests())
        }

        /// Rewrites one library's body line and runs the default mode
        /// over the resulting dirty checkout.
        fn rewritten(repo: &Repo, library: &str, from: &str, to: &str) -> Result<Report, Error> {
            write(repo, &library.replace(from, to));
            run(&request(), repo.path())
        }

        /// Writes the library, whose failure is a broken fixture
        /// rather than an invocation outcome.
        pub(super) fn write(repo: &Repo, library: &str) {
            repo.write_file("src/lib.rs", library)
                .expect("the change must be written");
        }

        /// The default-mode request every witness runs under.
        pub(super) fn request() -> Request {
            Request {
                selector: Some("HEAD".to_owned()),
                functions: Vec::new(),
                all_functions: false,
                mode: Mode::Test.into(),
                jobs: JobLimit::new(NonZeroUsize::MIN).expect("one job is valid"),
                fail_fast: false,
                verbose: false,
            }
        }

        /// The coverage-mode request used by the public wiring witness.
        fn coverage_request() -> Request {
            Request {
                mode: Mode::Coverage.into(),
                jobs: JobLimit::new(NonZeroUsize::new(2).expect("two coverage jobs must be valid"))
                    .expect("two coverage jobs must fit the scheduler"),
                ..request()
            }
        }

        /// The combined coverage-mutation request used by workflow witnesses.
        fn combined_request() -> Request {
            Request {
                mode: Workflow::CoverageMutation,
                jobs: JobLimit::new(NonZeroUsize::new(2).expect("two jobs must be valid"))
                    .expect("two jobs must fit the scheduler"),
                ..request()
            }
        }

        /// The mutation-mode request used by the public wiring witness.
        #[cfg(unix)]
        pub(in crate::pipeline) fn mutation_request() -> Request {
            mutation_request_with_jobs(2)
        }

        /// Arranges one mutation-mode request with the generated job limit.
        #[cfg(unix)]
        pub(in crate::pipeline) fn mutation_request_with_jobs(jobs: usize) -> Request {
            Request {
                mode: Mode::Mutation.into(),
                jobs: JobLimit::new(
                    NonZeroUsize::new(jobs).expect("the mutation jobs must be non-zero"),
                )
                .expect("the mutation jobs must fit the scheduler"),
                ..request()
            }
        }

        /// Arranges one public mutation whose selected listing phase is
        /// malformed.
        #[cfg(unix)]
        pub(in crate::pipeline) fn listing_failure_witness(phase: u8) -> (Repo, &'static str) {
            const EXPECTED: [&str; 3] = [
                "\"listing\":{\"kind\":\"initial\"}",
                "\"listing\":{\"kind\":\"global\"}",
                "\"listing\":{\"kind\":\"target\",\"target_index\":0}",
            ];
            let expected = phase
                .checked_sub(1)
                .and_then(|index| EXPECTED.get(usize::from(index)))
                .copied()
                .expect("the listing phase must be between one and three");
            let repo = mutation_witness();
            write(&repo, &LIBRARY.replace(ORIGINAL_BODY, CORRECT_CHANGE));
            repo.write_file(&format!(".cargo/listing-{phase}.json"), "{")
                .expect("the malformed listing must be writable");
            (repo, expected)
        }

        /// Two selected owners whose joint build would enable a dependency feature.
        fn feature_unification_witness(predicate: &str) -> Repo {
            const OWNER: &str = "pub fn probe(value: i32) -> i32 { value * 1 }
#[cfg(test)]
mod tests {
    mod probe {
        #[test]
        fn always_present() { assert_eq!(crate::probe(1), 1); }
        #[cfg(FEATURE_PREDICATE)]
        #[test]
        fn feature_gated_contract() { assert_eq!(crate::probe(2), 999); }
    }
}
#[cfg(test)]
mod proptests {
    mod probe {
        #[test]
        fn identity_for_examples() { assert_eq!(crate::probe(-1), -1); }
    }
}
";
            const ENABLER: &str = "pub fn consume(value: i32) -> i32 { owner::probe(value) * 1 }
#[cfg(test)]
mod tests {
    mod consume {
        #[test]
        fn always_present() { assert_eq!(crate::consume(1), 1); }
    }
}
#[cfg(test)]
mod proptests {
    mod consume {
        #[test]
        fn identity_for_examples() { assert_eq!(crate::consume(-1), -1); }
    }
}
";
            let repo = Repo::init().expect("feature workspace");
            let owner = OWNER.replace("FEATURE_PREDICATE", predicate);
            for (path, contents) in [
                (
                    "Cargo.toml",
                    "[workspace]\nresolver='3'\nmembers=['owner','enabler']\n",
                ),
                (".gitignore", "target\nCargo.lock\n"),
                (
                    "owner/Cargo.toml",
                    "[package]\nname='owner'\nversion='0.0.0'\nedition='2024'\n[features]\nextra=[]\n",
                ),
                (
                    "enabler/Cargo.toml",
                    "[package]\nname='enabler'\nversion='0.0.0'\nedition='2024'\n[dependencies]\nowner={path='../owner',features=['extra']}\n",
                ),
                ("owner/src/lib.rs", owner.as_str()),
                ("enabler/src/lib.rs", ENABLER),
            ] {
                repo.write_file(path, contents).expect("workspace source");
            }
            repo.commit_all("Add feature-context contracts")
                .expect("fixture base");
            repo.write_file("owner/src/lib.rs", &owner.replace(" * 1", " + 0"))
                .expect("owner change");
            repo.write_file("enabler/src/lib.rs", &ENABLER.replace(" * 1", " + 0"))
                .expect("enabler change");
            repo
        }

        #[test]
        fn keeps_contracts_in_each_owners_feature_context() {
            for (predicate, expected, unit_count) in [
                (
                    "not(feature = \"extra\")",
                    ExitStatus::Failed(FailureClass::Verification),
                    2,
                ),
                ("feature = \"extra\"", ExitStatus::Success, 1),
            ] {
                let repo = feature_unification_witness(predicate);

                let report = run(&request(), repo.path()).expect("ordinary feature-context run");

                assert_eq!(report.status, expected, "{}", report.events);
                let owner = report
                    .events
                    .lines()
                    .map(|line| {
                        serde_json::from_str::<serde_json::Value>(line).expect("event JSON")
                    })
                    .find(|event| {
                        event
                            .pointer("/target_detail/package")
                            .and_then(serde_json::Value::as_str)
                            == Some("owner")
                    })
                    .expect("selected owner task");
                assert_eq!(
                    owner
                        .pointer("/contracts/0/test_count")
                        .and_then(serde_json::Value::as_u64),
                    Some(unit_count)
                );
                if unit_count == 2 {
                    assert!(report.events.contains("feature_gated_contract"));
                }
                assert!(report.events.contains("\"state\":\"stable\""));
                assert!(report.events.contains("\"state\":\"removed\""));
            }
        }

        #[test]
        fn discovers_selected_contracts_without_compiling_an_unrelated_workspace_member() {
            let repo = witness();
            repo.write_file(
                "Cargo.toml",
                &format!("{MANIFEST}\n[workspace]\nmembers=['unrelated']\n"),
            )
            .expect("workspace manifest");
            repo.write_file(
                "unrelated/Cargo.toml",
                "[package]\nname='unrelated'\nversion='0.0.0'\nedition='2024'\n",
            )
            .expect("unrelated manifest");
            repo.write_file(
                "unrelated/src/lib.rs",
                "compile_error!(\"unrelated package must not compile\");\n",
            )
            .expect("unrelated source");
            repo.commit_all("Add an unrelated workspace member")
                .expect("workspace commit");
            let report = changed(&repo, CORRECT_CHANGE);
            assert_eq!(report.status, ExitStatus::Success, "{}", report.events);
            assert!(report.events.contains("tests::double"));
            assert!(report.events.contains("proptests::double"));
            assert!(report.events.contains("\"state\":\"removed\""));
        }

        #[test]
        fn verifies_a_changed_function_end_to_end_and_exits_zero() {
            let repo = witness();

            let report = changed(&repo, CORRECT_CHANGE);

            assert_eq!(
                report.status,
                ExitStatus::Success,
                "the passing witness must exit zero: {}",
                report.events
            );
        }

        #[cfg(unix)]
        #[test]
        fn runs_coverage_before_mutation_and_emits_one_workflow_summary() {
            let repo = mutation_witness();
            write(&repo, &LIBRARY.replace(ORIGINAL_BODY, CORRECT_CHANGE));
            let executor = PublicCoverage::default();

            let report = run_with(executor, &combined_request(), repo.path())
                .expect("the combined workflow must complete");
            let events = report
                .events
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).expect("event must parse"))
                .collect::<Vec<_>>();
            let workflow = events.last().expect("workflow summary must be last");
            let phases = workflow
                .pointer("/phases")
                .and_then(Value::as_array)
                .expect("ordered phases must be present");

            assert_eq!(report.status, ExitStatus::Success, "{}", report.events);
            let schema_version: i32 = 14;
            assert_eq!(
                workflow.pointer("/schema_version"),
                Some(&Value::from(schema_version))
            );
            assert_eq!(
                workflow.pointer("/event"),
                Some(&Value::from("workflow_summary"))
            );
            assert_eq!(workflow.pointer("/verdict"), Some(&Value::from("passed")));
            assert_eq!(
                phases.first().and_then(|phase| phase.pointer("/phase")),
                Some(&Value::from("coverage"))
            );
            assert_eq!(
                phases.get(1).and_then(|phase| phase.pointer("/phase")),
                Some(&Value::from("mutation"))
            );
            assert_eq!(
                phases.first().and_then(|phase| phase.pointer("/state")),
                Some(&Value::from("completed"))
            );
            assert_eq!(
                phases.get(1).and_then(|phase| phase.pointer("/state")),
                Some(&Value::from("completed"))
            );
            assert_eq!(
                workflow.pointer("/cleanup/state"),
                Some(&Value::from("removed"))
            );
            let root = outcome_root_evidence(&repo);
            assert!(!root.path.exists());
            assert!(report.summary.contains("passed coverage then mutation"));
            assert!(!report.summary.contains("coverage task double"));
            assert_eq!(
                fs::read(repo.path().join(".cargo/listing-runs"))
                    .expect("mutation listing must run after coverage"),
                b"run\nrun\nrun\n"
            );
        }

        #[test]
        fn combined_summary_names_every_selection_shape() {
            let mut request = combined_request();
            assert_eq!(super::super::combined_selection_label(&request), "HEAD");
            request.selector = None;
            request.functions = vec!["double".to_owned()];
            assert_eq!(
                super::super::combined_selection_label(&request),
                "1 function query(s)"
            );
            request.functions.clear();
            request.all_functions = true;
            assert_eq!(
                super::super::combined_selection_label(&request),
                "all current production functions"
            );
        }

        #[test]
        fn combined_preflight_retains_coverage_and_mutants_probe_refusals() {
            exercise_combined_probe("/workspace", Some("cargo --version"));
            exercise_combined_probe("/workspace", Some("cargo mutants --version"));
        }

        #[test]
        fn coverage_preflight_retains_each_probe_refusal() {
            exercise_coverage_probe_outcomes("/workspace");
        }

        #[test]
        fn run_failure_primary_preserves_both_refusal_origins() {
            for source_proven in [false, true] {
                let primary = Error::Tooling {
                    detail: "probe refused".to_owned(),
                };
                let failure = if source_proven {
                    before_report_preflight(primary)
                } else {
                    RunFailure::Ordinary(primary)
                };

                assert!(matches!(
                    failure.primary(),
                    Error::Tooling { detail } if detail == "probe refused"
                ));
            }
        }

        #[test]
        fn run_failure_source_evidence_tracks_its_origin() {
            let ordinary = RunFailure::Ordinary(Error::Tooling {
                detail: "ordinary refusal".to_owned(),
            });
            let sourced = before_report_preflight(Error::Tooling {
                detail: "preflight refusal".to_owned(),
            });

            assert!(ordinary.source_evidence().is_none());
            assert!(sourced.source_evidence().is_some());
        }

        #[test]
        fn run_failure_into_primary_failure_preserves_both_origins() {
            for source_proven in [false, true] {
                let primary = Error::Tooling {
                    detail: "probe refused".to_owned(),
                };
                let failure = if source_proven {
                    before_report_preflight(primary)
                } else {
                    RunFailure::Ordinary(primary)
                };
                let converted = failure
                    .into_primary_failure()
                    .expect("a tooling refusal must remain a primary failure");

                assert_eq!(converted.class(), FailureClass::Tooling);
                assert!(converted.to_string().contains("probe refused"));
            }
        }

        #[test]
        fn mode_attempt_passed_distinguishes_a_primary_failure() {
            exercise_mode_attempt_passed("selected unit refusal");
        }

        #[test]
        fn coverage_failure_skips_every_mutation_child() {
            let repo = witness();
            write(&repo, &LIBRARY.replace(ORIGINAL_BODY, UNCOVERED_CHANGE));
            let executor = PublicCoverage::default();

            let mut request = combined_request();
            request.verbose = true;
            let report = run_with(executor, &request, repo.path())
                .expect("a planned coverage failure must retain a report");
            let workflow: Value = serde_json::from_str(
                report
                    .events
                    .lines()
                    .last()
                    .expect("workflow summary must be last"),
            )
            .expect("workflow summary must parse");

            assert_eq!(
                report.status,
                ExitStatus::Failed(FailureClass::Verification)
            );
            assert_eq!(workflow.pointer("/verdict"), Some(&Value::from("failed")));
            assert_eq!(
                workflow.pointer("/phases/1/state"),
                Some(&Value::from("skipped"))
            );
            assert_eq!(
                workflow.pointer("/phases/1/reason"),
                Some(&Value::from("coverage_failed"))
            );
            assert!(
                report
                    .summary
                    .contains("mutation not run because coverage_failed")
            );
            assert!(!repo.path().join(".cargo/listing-runs").exists());
            assert!(!repo.path().join(".cargo/outcome-runs").exists());
        }

        #[test]
        fn combined_coverage_inventory_refusal_stops_before_mutation() {
            let repo = witness();
            write(&repo, &LIBRARY.replace(ORIGINAL_BODY, CORRECT_CHANGE));

            let error = run_with(MalformedInventory, &combined_request(), repo.path())
                .expect_err("the malformed Coverage inventory must refuse");
            let report = error
                .terminal_report()
                .expect("the combined refusal must retain taskless evidence");

            assert_ne!(report.status, ExitStatus::Success);
            assert!(report.events.contains("\"workflow\":\"coverage-mutation\""));
            assert!(!repo.path().join(".cargo/listing-runs").exists());
        }

        #[cfg(unix)]
        #[test]
        fn combined_mutation_listing_refusal_retains_a_nonzero_status() {
            let (repo, _expected) = listing_failure_witness(1);

            let error = run_with(PublicCoverage::default(), &combined_request(), repo.path())
                .expect_err("the malformed Mutation listing must refuse");
            let report = error
                .terminal_report()
                .expect("the combined refusal must retain terminal evidence");

            assert_ne!(report.status, ExitStatus::Success);
            assert!(report.events.contains("\"workflow\":\"coverage-mutation\""));
            assert!(report.events.contains("\"listing\""), "{}", report.events);
            assert!(report.events.contains("\"phase\":\"coverage\""));
            assert!(report.events.contains("\"event\":\"workflow_summary\""));
            assert!(report.events.contains("\"reason\":\"mutation_refused\""));
            let coverage_end = report
                .events
                .find("\"event\":\"run_summary\"")
                .expect("Coverage phase evidence must be present");
            let refusal = report
                .events
                .find("\"event\":\"invocation_failure\"")
                .expect("the source-authored Mutation refusal must be present");
            let workflow_end = report
                .events
                .rfind("\"event\":\"workflow_summary\"")
                .expect("the final workflow summary must be present");
            assert!(coverage_end < refusal && refusal < workflow_end);
            assert!(report.summary.contains("mutation setup refused"));
        }

        #[cfg(unix)]
        #[test]
        fn mutation_failure_controls_the_combined_exit_status() {
            let repo = mutation_witness();
            write(&repo, &LIBRARY.replace(ORIGINAL_BODY, CORRECT_CHANGE));
            let surviving = fs::read_to_string(repo.path().join(".cargo/outcomes.json"))
                .expect("the caught-mutant fixture must be readable")
                .replace("\"caught\":1", "\"caught\":0")
                .replace("\"missed\":0", "\"missed\":1")
                .replace(
                    "\"summary\":\"CaughtMutant\"",
                    "\"summary\":\"MissedMutant\"",
                );
            fs::write(repo.path().join(".cargo/outcomes.json"), surviving)
                .expect("the surviving-mutant fixture must be writable");

            let report = run_with(PublicCoverage::default(), &combined_request(), repo.path())
                .expect("a planned mutation failure must retain a report");

            assert_eq!(
                report.status,
                ExitStatus::Failed(FailureClass::Verification)
            );
            assert!(report.events.contains("\"phase\":\"mutation\""));
            assert!(report.events.contains("\"verdict\":\"failed\""));
            assert!(report.summary.contains("surviving 1"));
            assert!(report.summary.contains("mutation task double"));
        }

        #[cfg(unix)]
        #[test]
        fn combined_empty_selection_runs_neither_phase_children() {
            let repo = mutation_witness();
            repo.write_file("README.md", "fixture documentation\n")
                .expect("the non-Rust change must be written");
            repo.commit_all("Document the mutation fixture")
                .expect("the non-Rust change must commit");

            let report = run_with(PublicCoverage::default(), &combined_request(), repo.path())
                .expect("the empty combined workflow must complete");

            assert_eq!(report.status, ExitStatus::Success, "{}", report.events);
            assert!(report.events.contains("\"verdict\":\"empty_selection\""));
            assert!(
                report
                    .summary
                    .contains("passed coverage then mutation for 0 function(s)")
            );
            assert!(!repo.path().join(".cargo/listing-runs").exists());
            assert!(!repo.path().join(".cargo/outcome-runs").exists());
        }

        /// Exercises the combined terminal report with a generated non-code change.
        #[cfg(unix)]
        pub(in crate::pipeline) fn property_combined_empty_selection(documentation: &str) {
            let repo = mutation_witness();
            repo.write_file("README.md", documentation)
                .expect("the generated documentation must be writable");
            repo.commit_all("Document the mutation fixture")
                .expect("the generated documentation must commit");

            let report = run_with(PublicCoverage::default(), &combined_request(), repo.path())
                .expect("the generated empty combined workflow must complete");

            assert_eq!(report.status, ExitStatus::Success, "{}", report.events);
            assert!(report.events.contains("\"event\":\"workflow_summary\""));
            assert!(report.events.contains("\"verdict\":\"empty_selection\""));
            assert!(!repo.path().join(".cargo/listing-runs").exists());
            assert!(!repo.path().join(".cargo/outcome-runs").exists());
        }

        #[cfg(unix)]
        #[test]
        fn mutation_non_applicability_is_a_combined_success() {
            let repo = zero_input_mutation_witness();
            write(
                &repo,
                &ZERO_INPUT_LIBRARY.replace(ZERO_INPUT_BODY, ZERO_INPUT_CHANGE),
            );
            fs::write(repo.path().join(".cargo/listing.json"), "[]")
                .expect("the empty mutation listing must be writable");

            let report = run_with(PublicCoverage::default(), &combined_request(), repo.path())
                .expect("mutation non-applicability must complete the workflow");

            assert_eq!(report.status, ExitStatus::Success, "{}", report.events);
            assert!(report.events.contains("\"state\":\"not_applicable\""));
            assert!(report.events.contains("\"verdict\":\"not_applicable\""));
            assert!(report.summary.contains("passed coverage then mutation"));
            assert!(!repo.path().join(".cargo/outcome-runs").exists());
        }

        #[cfg(unix)]
        #[test]
        fn combined_cleanup_refusal_is_a_nonzero_workflow_failure() {
            let repo = mutation_witness();
            write(&repo, &LIBRARY.replace(ORIGINAL_BODY, CORRECT_CHANGE));
            let cancellation = Cancellation::new();

            let error = run_with_cleanup(
                PublicCoverage::default(),
                &combined_request(),
                repo.path(),
                &cancellation,
                Box::new(retain_owned_root),
            )
            .expect_err("retained cleanup must fail the combined workflow");
            let report = error
                .terminal_report()
                .expect("the cleanup refusal must retain terminal evidence");
            let root = outcome_root_evidence(&repo);

            assert_eq!(report.status, ExitStatus::Failed(FailureClass::Repository));
            assert!(report.events.contains("\"state\":\"retained\""));
            assert!(report.summary.contains("combined workflow for HEAD failed"));
            assert!(root.path.exists());
            fs::remove_dir_all(&root.path).expect("the retained fixture root must be removable");
        }

        /// Exercises failed Mutation rendering and retained cleanup under a run option.
        #[cfg(unix)]
        pub(in crate::pipeline) fn property_combined_render_failures(fail_fast: bool) {
            let mutation_repo = mutation_witness();
            write(
                &mutation_repo,
                &LIBRARY.replace(ORIGINAL_BODY, CORRECT_CHANGE),
            );
            let surviving = fs::read_to_string(mutation_repo.path().join(".cargo/outcomes.json"))
                .expect("the caught-mutant fixture must be readable")
                .replace("\"caught\":1", "\"caught\":0")
                .replace("\"missed\":0", "\"missed\":1")
                .replace(
                    "\"summary\":\"CaughtMutant\"",
                    "\"summary\":\"MissedMutant\"",
                );
            fs::write(mutation_repo.path().join(".cargo/outcomes.json"), surviving)
                .expect("the surviving-mutant fixture must be writable");
            let mut mutation_request = combined_request();
            mutation_request.verbose = true;
            let mutation_report = run_with(
                PublicCoverage::default(),
                &mutation_request,
                mutation_repo.path(),
            )
            .expect("a failed Mutation task must retain a combined report");
            assert_eq!(
                mutation_report.status,
                ExitStatus::Failed(FailureClass::Verification)
            );
            assert!(mutation_report.summary.contains("mutation task double"));

            let cleanup_repo = mutation_witness();
            write(
                &cleanup_repo,
                &LIBRARY.replace(ORIGINAL_BODY, CORRECT_CHANGE),
            );
            let mut cleanup_request = combined_request();
            cleanup_request.fail_fast = fail_fast;
            let cleanup_error = run_with_cleanup(
                PublicCoverage::default(),
                &cleanup_request,
                cleanup_repo.path(),
                &Cancellation::new(),
                Box::new(retain_owned_root),
            )
            .expect_err("retained cleanup must fail the generated combined run");
            let cleanup_report = cleanup_error
                .terminal_report()
                .expect("retained cleanup must retain terminal evidence");
            let owned = outcome_root_evidence(&cleanup_repo);
            assert_eq!(
                cleanup_report.status,
                ExitStatus::Failed(FailureClass::Repository)
            );
            assert!(cleanup_report.events.contains("\"state\":\"retained\""));
            fs::remove_dir_all(&owned.path).expect("the retained fixture root must be removable");
        }

        #[cfg(unix)]
        #[test]
        fn interruption_between_phases_prevents_mutation_admission() {
            let repo = zero_input_mutation_witness();
            write(
                &repo,
                &ZERO_INPUT_LIBRARY.replace(ZERO_INPUT_BODY, ZERO_INPUT_CHANGE),
            );
            let executor = AfterCoverage::new(AfterCoverageAction::Interrupt);

            let result = run_with(executor, &combined_request(), repo.path());
            let report = match &result {
                Ok(report) => report,
                Err(error) => error
                    .terminal_report()
                    .expect("interruption must retain terminal evidence"),
            };

            assert_ne!(report.status, ExitStatus::Success);
            assert!(report.events.contains("\"reason\":\"interrupted\""));
            assert!(
                report
                    .summary
                    .contains("mutation not run because interrupted")
            );
            assert!(!repo.path().join(".cargo/listing-runs").exists());
            assert!(!repo.path().join(".cargo/outcome-runs").exists());
        }

        #[cfg(unix)]
        #[test]
        fn input_drift_between_phases_prevents_mutation_admission() {
            let repo = zero_input_mutation_witness();
            write(
                &repo,
                &ZERO_INPUT_LIBRARY.replace(ZERO_INPUT_BODY, ZERO_INPUT_CHANGE),
            );
            let executor =
                AfterCoverage::new(AfterCoverageAction::Drift(repo.path().join("src/lib.rs")));

            let result = run_with(executor, &combined_request(), repo.path());
            let report = match &result {
                Ok(report) => report,
                Err(error) => error
                    .terminal_report()
                    .expect("input drift must retain terminal evidence"),
            };

            assert_eq!(report.status, ExitStatus::Failed(FailureClass::Repository));
            assert!(report.events.contains("\"reason\":\"input_drift\""));
            assert!(
                report
                    .summary
                    .contains("mutation not run because input_drift")
            );
            assert!(!repo.path().join(".cargo/listing-runs").exists());
            assert!(!repo.path().join(".cargo/outcome-runs").exists());
        }

        /// Checks every combined admission refusal under generated run options.
        #[cfg(unix)]
        pub(in crate::pipeline) fn property_combined_attempt_branches(
            fail_fast: bool,
            verbose: bool,
        ) {
            let configured = || {
                let mut request = combined_request();
                request.fail_fast = fail_fast;
                request.verbose = verbose;
                request
            };

            let uncovered = witness();
            write(
                &uncovered,
                &LIBRARY.replace(ORIGINAL_BODY, UNCOVERED_CHANGE),
            );
            let coverage_result =
                run_with(PublicCoverage::default(), &configured(), uncovered.path());
            let coverage_report = match &coverage_result {
                Ok(completed) => completed,
                Err(refusal) => refusal
                    .terminal_report()
                    .expect("a Coverage failure must retain a combined report"),
            };
            assert!(
                coverage_report
                    .events
                    .contains("\"reason\":\"coverage_failed\"")
            );
            assert!(!uncovered.path().join(".cargo/listing-runs").exists());

            let malformed = witness();
            write(&malformed, &LIBRARY.replace(ORIGINAL_BODY, CORRECT_CHANGE));
            let inventory_error = run_with(MalformedInventory, &configured(), malformed.path())
                .expect_err("a malformed Coverage inventory must refuse");
            assert!(inventory_error.terminal_report().is_some());

            let interrupted = zero_input_mutation_witness();
            write(
                &interrupted,
                &ZERO_INPUT_LIBRARY.replace(ZERO_INPUT_BODY, ZERO_INPUT_CHANGE),
            );
            let interruption_result = run_with(
                AfterCoverage::new(AfterCoverageAction::Interrupt),
                &configured(),
                interrupted.path(),
            );
            let interruption_report = match &interruption_result {
                Ok(completed) => completed,
                Err(refusal) => refusal
                    .terminal_report()
                    .expect("interruption must retain a combined report"),
            };
            assert!(
                interruption_report
                    .events
                    .contains("\"reason\":\"interrupted\"")
            );
            assert!(!interrupted.path().join(".cargo/listing-runs").exists());

            let drifted = zero_input_mutation_witness();
            write(
                &drifted,
                &ZERO_INPUT_LIBRARY.replace(ZERO_INPUT_BODY, ZERO_INPUT_CHANGE),
            );
            let drift_result = run_with(
                AfterCoverage::new(AfterCoverageAction::Drift(
                    drifted.path().join("src/lib.rs"),
                )),
                &configured(),
                drifted.path(),
            );
            let drift_report = match &drift_result {
                Ok(completed) => completed,
                Err(refusal) => refusal
                    .terminal_report()
                    .expect("input drift must retain a combined report"),
            };
            assert!(drift_report.events.contains("\"reason\":\"input_drift\""));
            assert!(!drifted.path().join(".cargo/listing-runs").exists());

            let (listing, _expected) = listing_failure_witness(1);
            let listing_error = run_with(PublicCoverage::default(), &configured(), listing.path())
                .expect_err("Mutation listing refusal must retain a combined report");
            let listing_report = listing_error
                .terminal_report()
                .expect("Mutation listing refusal must retain terminal evidence");
            assert!(
                listing_report
                    .events
                    .contains("\"reason\":\"mutation_refused\"")
            );
        }

        #[test]
        fn verifies_one_exact_unchanged_current_function_without_a_git_selector() {
            let repo = witness();
            let mut function_request = request();
            function_request.selector = None;
            function_request.functions = vec!["double".to_owned()];

            let report = run(&function_request, repo.path())
                .expect("the function-only invocation must complete");

            assert_eq!(report.status, ExitStatus::Success, "{}", report.events);
            assert!(report.events.contains("\"kind\":\"functions\""));
            assert!(report.events.contains("\"original\":\"double\""));
            assert!(report.events.contains("\"disposition\":\"selected\""));
            assert!(report.events.contains("\"task_count\":1"));
            assert!(
                report
                    .summary
                    .contains("1 function query(s) resolved to 1 task(s)")
            );
        }

        #[test]
        fn verifies_every_current_production_function_without_a_git_selector() {
            let repo = witness();
            let exhaustive_request = Request {
                selector: None,
                all_functions: true,
                ..request()
            };

            let report = run(&exhaustive_request, repo.path())
                .expect("the exhaustive current invocation must complete");

            assert_eq!(report.status, ExitStatus::Success, "{}", report.events);
            assert!(report.events.contains("\"kind\":\"all-functions\""));
            assert!(report.events.contains("\"disposition\":\"selected\""));
            assert!(report.events.contains("\"exclusions\":[]"));
            assert!(!report.events.contains("\"queries\""));
            assert!(report.events.contains("\"task_count\":1"));
            assert!(
                report
                    .summary
                    .contains("all current production functions resolved to 1 task(s)")
            );
        }

        #[test]
        fn refuses_exhaustive_selection_for_an_unsupported_identity() {
            let repo = packaged(MANIFEST, "pub fn caf\u{e9}() {}\n");
            let exhaustive_request = Request {
                selector: None,
                all_functions: true,
                ..request()
            };

            let error = run(&exhaustive_request, repo.path())
                .expect_err("an unsupported current identity must refuse");

            assert!(
                error
                    .to_string()
                    .contains("unsupported production function")
            );
        }

        #[test]
        fn maps_a_private_query_through_only_the_active_cfg_twin_contract() {
            let repo = packaged(FEATURE_MANIFEST, CFG_TWIN_PRIVATE_LIBRARY);
            let mut function_request = request();
            function_request.selector = None;
            function_request.functions = vec!["secret".to_owned()];

            let report = run(&function_request, repo.path())
                .expect("the active public contract must verify the private query");
            let task: Value = serde_json::from_str(
                report
                    .events
                    .lines()
                    .next()
                    .expect("the selected private function must emit one task event"),
            )
            .expect("the selected private function task event must parse");
            let contracts: Value = serde_json::from_str(
                r#"[{"class":"unit","prefix":"tests::describe","test_count":1}]"#,
            )
            .expect("the exact unit-only contracts fixture must parse");

            assert_eq!(report.status, ExitStatus::Success, "{}", report.events);
            assert!(report.events.contains("\"original\":\"secret\""));
            assert!(report.events.contains("\"task_count\":1"));
            assert_eq!(task.pointer("/contracts"), Some(&contracts));
        }

        #[test]
        fn selects_changed_reference_conversions_with_exact_contracts() {
            let library = REFERENCE_CONVERSION_LIBRARY;
            for (argument, suffix, before, after) in [
                (
                    "&str",
                    "shared_ref::str",
                    "input.len() as u8",
                    "input.as_bytes().len() as u8",
                ),
                ("&mut Input", "mut_ref::input", "input.0 + 0", "input.0"),
                (
                    "&'a str",
                    "shared_ref::str",
                    "input.len() as u8",
                    "input.as_bytes().len() as u8",
                ),
            ] {
                let variant_library = if argument == "&'a str" {
                    library
                        .replace("impl TryFrom<&str>", "impl<'a> TryFrom<&'a str>")
                        .replace("input: &str", "input: &'a str")
                } else {
                    library.to_owned()
                };
                let repo = packaged(MANIFEST, &variant_library);
                write(&repo, &variant_library.replacen(before, after, 1));
                repo.commit_all("Change one reference conversion")
                    .expect("the changed conversion must commit");
                let query = format!("<TryFrom<{argument}> for RoutingInput>::try_from");
                for (selector, functions) in [
                    (Some("HEAD".to_owned()), Vec::new()),
                    (None, vec![query.clone()]),
                    (Some("HEAD".to_owned()), vec![query.clone()]),
                ] {
                    let invocation = Request {
                        selector,
                        functions,
                        ..request()
                    };
                    let report = run(&invocation, repo.path())
                        .expect("the reference conversion invocation must complete");
                    assert_eq!(report.status, ExitStatus::Success, "{}", report.events);
                    let events = report
                        .events
                        .lines()
                        .map(|line| {
                            serde_json::from_str::<Value>(line).expect("the event must parse")
                        })
                        .collect::<Vec<_>>();
                    let task = events.first().expect("the task event must be present");
                    assert_eq!(
                        task.pointer("/schema_version").and_then(Value::as_u64),
                        Some(15)
                    );
                    let contracts = task
                        .pointer("/contracts")
                        .and_then(Value::as_array)
                        .expect("the task must carry exact contracts");
                    let prefixes = contracts
                        .iter()
                        .map(|contract| {
                            contract
                                .pointer("/prefix")
                                .and_then(Value::as_str)
                                .expect("each contract must have a prefix")
                        })
                        .collect::<Vec<_>>();
                    assert_eq!(
                        prefixes,
                        [
                            format!("tests::routing_input::try_from::{suffix}"),
                            format!("proptests::routing_input::try_from::{suffix}"),
                        ]
                    );
                    for contract in contracts {
                        assert_eq!(
                            contract.pointer("/test_count").and_then(Value::as_u64),
                            Some(1)
                        );
                    }
                    let summary = events.last().expect("the summary must be present");
                    assert_eq!(
                        summary.pointer("/task_count").and_then(Value::as_u64),
                        Some(1)
                    );
                }
            }
        }

        #[test]
        fn retains_reference_owner_history_when_lifetimes_change_or_methods_are_deleted() {
            let repo = packaged(MANIFEST, REFERENCE_CONVERSION_LIBRARY);
            let verbose_request = Request {
                verbose: true,
                ..request()
            };
            let explicit = REFERENCE_CONVERSION_LIBRARY
                .replace("impl TryFrom<&str>", "impl<'a> TryFrom<&'a str>");
            write(&repo, &explicit);
            repo.commit_all("Name the reference lifetime")
                .expect("the lifetime change must commit");

            let changed =
                run(&verbose_request, repo.path()).expect("the changed lifetime owner must verify");
            assert_eq!(changed.status, ExitStatus::Success, "{}", changed.events);
            assert!(changed.events.contains("\"task_count\":1"));
            assert!(
                changed
                    .events
                    .contains("tests::routing_input::try_from::shared_ref::str")
            );
            assert!(
                changed
                    .events
                    .contains("proptests::routing_input::try_from::shared_ref::str")
            );
            assert!(changed.events.contains("TryFrom<&'a str>"));
            assert!(
                changed
                    .summary
                    .contains("deleted function <TryFrom<&str> for RoutingInput>::try_from")
            );
            assert!(
                !changed
                    .events
                    .contains("tests::routing_input::try_from::input")
            );
            assert!(
                !changed
                    .events
                    .contains("tests::routing_input::try_from::mut_ref::input")
            );

            let (before_impl, remaining) = explicit
                .split_once("impl<'a> TryFrom<&'a str>")
                .expect("the named reference implementation must exist");
            let (_, following_impl) = remaining
                .split_once("impl TryFrom<&mut Input>")
                .expect("the surviving mutable implementation must exist");
            // Isolate deletion evidence from the fail-safe boundary rule:
            // a deletion point touching the surviving header selects its methods.
            let deleted = format!("{before_impl}\nimpl TryFrom<&mut Input>{following_impl}")
                .replace("crate::RoutingInput::try_from(\"abc\").unwrap().0", "3")
                .replace(
                    "crate::RoutingInput::try_from(text).unwrap().0",
                    "text.len() as u8",
                );
            write(&repo, &deleted);
            repo.commit_all("Remove the shared reference conversion")
                .expect("the reference deletion must commit");

            let removed = run(&verbose_request, repo.path())
                .expect("the deleted reference owner must be explicitly skipped");
            assert_eq!(removed.status, ExitStatus::Success, "{}", removed.events);
            assert!(removed.events.contains("\"task_count\":0"));
            assert!(removed.events.contains("\"verdict\":\"empty_selection\""));
            assert!(
                removed
                    .summary
                    .contains("deleted function <TryFrom<&'a str> for RoutingInput>::try_from")
            );
            assert!(!removed.events.contains("\"event\":\"task_report\""));

            let survivors = run(
                &Request {
                    selector: None,
                    all_functions: true,
                    ..request()
                },
                repo.path(),
            )
            .expect("the remaining owned and mutable conversions must compile and verify");
            assert_eq!(
                survivors.status,
                ExitStatus::Success,
                "{}",
                survivors.events
            );
            assert!(survivors.events.contains("\"task_count\":2"));
            for class in ["tests", "proptests"] {
                assert!(
                    survivors
                        .events
                        .contains(&format!("{class}::routing_input::try_from::input"))
                );
                assert!(
                    survivors
                        .events
                        .contains(&format!("{class}::routing_input::try_from::mut_ref::input"))
                );
                assert!(!survivors.events.contains(&format!(
                    "{class}::routing_input::try_from::shared_ref::str"
                )));
            }
        }

        #[test]
        fn intersects_one_exact_function_with_the_selected_change() {
            let repo = witness();
            write(&repo, &LIBRARY.replace(ORIGINAL_BODY, CORRECT_CHANGE));
            let mut function_request = request();
            function_request.functions = vec!["double".to_owned()];

            let report = run(&function_request, repo.path())
                .expect("the changed-function invocation must complete");

            assert_eq!(report.status, ExitStatus::Success, "{}", report.events);
            assert!(report.events.contains("\"kind\":\"changed-functions\""));
            assert!(report.events.contains("\"original\":\"double\""));
            assert!(report.events.contains("\"disposition\":\"selected\""));
            assert!(report.events.contains("\"task_count\":1"));
            assert!(report.summary.contains(
                "selector HEAD intersected with 1 function query(s) resolved to 1 task(s)"
            ));
        }

        #[test]
        fn retains_selected_and_outside_queries_in_a_partial_intersection() {
            let repo = packaged(MANIFEST, PRIVATE_LIBRARY);
            write(
                &repo,
                &PRIVATE_LIBRARY.replace(PRIVATE_BODY, PRIVATE_CHANGE),
            );
            let mut function_request = request();
            function_request.functions = vec!["is_large".to_owned(), "describe".to_owned()];

            let report = run(&function_request, repo.path())
                .expect("the partial changed-function invocation must complete");
            let summary: Value = serde_json::from_str(
                report
                    .events
                    .lines()
                    .last()
                    .expect("the run summary must be present"),
            )
            .expect("the run summary must parse");
            let dispositions = summary
                .pointer("/selection/queries")
                .and_then(Value::as_array)
                .expect("the normalized query evidence must be present")
                .iter()
                .map(|query| {
                    (
                        query.pointer("/original").and_then(Value::as_str),
                        query.pointer("/disposition").and_then(Value::as_str),
                    )
                })
                .collect::<Vec<_>>();

            assert_eq!(report.status, ExitStatus::Success, "{}", report.events);
            assert_eq!(
                dispositions,
                [
                    (Some("describe"), Some("outside-change")),
                    (Some("is_large"), Some("selected")),
                ]
            );
            assert_eq!(
                summary.pointer("/task_count").and_then(Value::as_u64),
                Some(1),
                "{}",
                report.events
            );
            assert!(report.summary.contains(
                "selector HEAD intersected with 2 function query(s) resolved to 1 task(s)"
            ));
        }

        #[test]
        fn reports_a_valid_function_outside_the_change_as_an_explicit_empty_selection() {
            let repo = packaged(MANIFEST, PRIVATE_LIBRARY);
            write(
                &repo,
                &PRIVATE_LIBRARY.replace(PRIVATE_BODY, PRIVATE_CHANGE),
            );
            let mut function_request = request();
            function_request.functions = vec!["describe".to_owned()];

            let report = run(&function_request, repo.path())
                .expect("an outside-change query must complete explicitly");

            assert_eq!(report.status, ExitStatus::Success, "{}", report.events);
            assert!(report.events.contains("\"kind\":\"changed-functions\""));
            assert!(report.events.contains("\"original\":\"describe\""));
            assert!(report.events.contains("\"disposition\":\"outside-change\""));
            assert!(report.events.contains("\"task_count\":0"));
            assert!(report.events.contains("\"verdict\":\"empty_selection\""));
            assert!(report.summary.contains(
                "selector HEAD intersected with 1 function query(s) resolved to 0 task(s); \
                 verdict empty_selection"
            ));
        }

        #[test]
        fn refuses_a_missing_current_function_before_planning_with_the_raw_request() {
            let repo = witness();
            let mut function_request = request();
            function_request.selector = None;
            function_request.functions = vec!["missing".to_owned()];

            let error = run(&function_request, repo.path())
                .expect_err("a missing exact current function must refuse");
            let mut combined_request = request();
            combined_request.functions = vec!["missing".to_owned()];
            let combined = run(&combined_request, repo.path())
                .expect_err("a combined missing current function must refuse");

            assert!(matches!(&combined, Error::ReportedFailure { .. }));
            assert_eq!(combined.class(), FailureClass::Discovery);
            assert!(matches!(&error, Error::ReportedFailure { .. }));
            let Error::ReportedFailure { failure } = &error else {
                return;
            };

            assert!(matches!(
                &failure.primary().0,
                PrimaryFailureKind::CurrentDiscovery(_)
            ));
            assert!(failure.primary().to_string().contains("missing"));
            assert_eq!(error.class(), FailureClass::Discovery);
            assert!(failure.report().events.contains("\"stage\":\"discovery\""));
            assert!(
                failure
                    .report()
                    .events
                    .contains("\"selection\":{\"kind\":\"functions\",\"queries\":[\"missing\"]}")
            );
            assert!(!failure.report().events.contains("\"run_id\":"));
        }

        #[test]
        fn refuses_an_unbounded_embedding_request_before_evidence_or_root_creation() {
            let repo = witness();
            let mut function_request = request();
            function_request.selector = None;
            function_request.functions = vec!["a".repeat(MAX_FUNCTION_QUERY_BYTES + 1)];
            let expected_limit = u32::try_from(MAX_FUNCTION_QUERY_BYTES)
                .expect("the configured query-byte limit must fit in u32");
            let expected_length = u64::try_from(MAX_FUNCTION_QUERY_BYTES + 1)
                .expect("the first overflowing query length must fit in u64");

            let error = run(&function_request, repo.path())
                .expect_err("an unbounded embedding request must refuse at ingress");

            assert!(matches!(
                &error,
                Error::Selection {
                    source: SelectionError::TooLong {
                        domain: "function query",
                        limit,
                        length,
                    }
                } if *limit == expected_limit && *length == expected_length
            ));
            assert!(error.terminal_report().is_none());
        }

        #[test]
        fn reports_an_owned_root_refusal_without_running_cleanup() {
            let request = request();
            let cleanup_called = Cell::new(false);

            let error = run_with_cleanup_and_root(
                ProcessExecutor,
                &request,
                Path::new("/workspace"),
                &Cancellation::new(),
                Box::new(|_root| {
                    cleanup_called.set(true);
                    Ok(())
                }),
                Err(Error::OwnedRoot {
                    detail: "permission denied".to_owned(),
                }),
            )
            .expect_err("a root refusal must report before cleanup");

            assert_eq!(
                error.to_string(),
                "the invocation-owned output root could not be created: permission denied"
            );
            assert!(!cleanup_called.get());
            assert!(error.terminal_report().is_some());
        }

        #[test]
        #[expect(
            clippy::panic,
            reason = "the exact public error variant is part of this provenance contract"
        )]
        fn historical_ambiguity_retains_both_exact_source_acquisitions() {
            let before = "pub fn run() -> u8 { 1 }\n";
            let after = "pub fn run() -> u8 { 2 }\npub fn run() -> u8 { 2 }\n";
            let repo = packaged(MANIFEST, before);
            write(&repo, after);

            let error = run_with(PermissiveConfiguration, &request(), repo.path())
                .expect_err("ambiguous historical mapping must refuse before planning");
            let Error::ReportedFailure { failure } = error else {
                panic!("historical ambiguity returned an unexpected error variant")
            };
            let event: Value = serde_json::from_str(failure.report().events.trim())
                .expect("the historical ambiguity event must parse");
            let acquisitions = event
                .pointer("/failure/acquisitions")
                .and_then(Value::as_array)
                .expect("V8 must retain current then historical acquisitions");

            assert_eq!(acquisitions.len(), 2);
            assert_eq!(
                acquisitions
                    .iter()
                    .map(|acquisition| {
                        (
                            acquisition.pointer("/file").and_then(Value::as_str),
                            acquisition.pointer("/state").and_then(Value::as_str),
                            acquisition
                                .pointer("/calls")
                                .and_then(Value::as_array)
                                .map(Vec::len),
                            acquisition
                                .pointer("/calls/0/invocation/arguments/0")
                                .and_then(Value::as_str),
                            acquisition
                                .pointer("/calls/1/invocation/arguments/0")
                                .and_then(Value::as_str),
                        )
                    })
                    .collect::<Vec<_>>(),
                [
                    (
                        Some("src/lib.rs"),
                        Some("present"),
                        Some(2),
                        Some("ls-tree"),
                        Some("cat-file"),
                    ),
                    (
                        Some("src/lib.rs"),
                        Some("present"),
                        Some(2),
                        Some("ls-tree"),
                        Some("cat-file"),
                    ),
                ]
            );
            assert_ne!(
                acquisitions
                    .first()
                    .and_then(|source| source.pointer("/calls/1/invocation/arguments/2")),
                acquisitions
                    .get(1)
                    .and_then(|source| source.pointer("/calls/1/invocation/arguments/2")),
                "current and historical blob calls must name different trees"
            );
        }

        #[test]
        fn preserves_a_changed_source_refusal_after_current_queries_resolve() {
            let repo = packaged(MANIFEST, "pub fn run( {\n");
            write(&repo, "pub fn run() {}\n");
            let mut combined = request();
            combined.functions = vec!["run".to_owned()];

            let error = run(&combined, repo.path())
                .expect_err("the malformed historical source must refuse discovery");

            assert!(matches!(&error, Error::ReportedFailure { .. }));
            assert_eq!(error.class(), FailureClass::Discovery);
            assert!(
                error
                    .terminal_report()
                    .expect("the discovery refusal must retain taskless evidence")
                    .events
                    .contains("\"stage\":\"git_discovery\"")
            );
        }

        #[test]
        fn verifies_a_changed_function_in_a_pure_cdylib_target() {
            let repo = packaged(CDYLIB_MANIFEST, LIBRARY);

            let report = changed(&repo, CORRECT_CHANGE);

            assert_eq!(report.status, ExitStatus::Success, "{}", report.events);
            assert!(
                report.events.contains("\"task_count\":1"),
                "{}",
                report.events
            );
            assert!(report.events.contains("\"target_kind\":\"lib\""));
        }

        #[test]
        fn omits_a_default_disabled_required_feature_target_before_cargo_probing() {
            let repo = packaged(REQUIRED_FEATURE_MANIFEST, LIBRARY);
            repo.write_file(
                "src/bin/disabled.rs",
                "compile_error!(\"the disabled binary must never compile\");\nfn main() {}\n",
            )
            .expect("the disabled binary must be written");
            repo.commit_all("Add the disabled binary")
                .expect("the disabled binary must commit");

            let report = changed(&repo, CORRECT_CHANGE);

            assert_eq!(report.status, ExitStatus::Success, "{}", report.events);
            assert!(report.events.contains("\"task_count\":1"));
            assert!(!report.events.contains("disabled"));
        }

        #[test]
        fn verifies_a_changed_function_in_a_repository_root_library() {
            let repo = packaged_at(ROOT_LIBRARY_MANIFEST, "lib.rs", LIBRARY);
            repo.write_file("lib.rs", &LIBRARY.replace(ORIGINAL_BODY, CORRECT_CHANGE))
                .expect("the root library change must be written");

            let report = run(&request(), repo.path()).expect("the root library run must complete");

            assert_eq!(report.status, ExitStatus::Success, "{}", report.events);
            assert!(report.events.contains("\"file\":\"lib.rs\""));
            assert!(report.events.contains("\"task_count\":1"));
        }

        #[test]
        fn verifies_a_zero_input_function_without_property_tests() {
            let repo = packaged(MANIFEST, ZERO_INPUT_LIBRARY);

            let report = rewritten(
                &repo,
                ZERO_INPUT_LIBRARY,
                ZERO_INPUT_BODY,
                ZERO_INPUT_CHANGE,
            )
            .expect("the unit-only invocation must complete");

            assert_eq!(report.status, ExitStatus::Success, "{}", report.events);
            assert!(report.events.contains("tests::double::returns_two"));
            assert!(!report.events.contains("proptests"));
            assert!(report.events.contains("\"task_count\":1"));
        }

        #[test]
        fn removes_invocation_owned_artifacts_before_returning() {
            let repo = witness();

            let report = changed(&repo, CORRECT_CHANGE);

            let removed = report
                .summary
                .lines()
                .nth(1)
                .and_then(|line| {
                    line.strip_prefix(
                        "rust-test-isolator: invocation-owned artifacts removed from ",
                    )
                })
                .expect("the summary must report successful cleanup");
            assert!(
                !Path::new(removed).exists(),
                "the returned report must name an absent owned root: {removed}"
            );
        }

        #[test]
        fn coverage_reaches_repository_preflight() {
            let mut coverage = request();
            coverage.mode = Mode::Coverage.into();

            let error = run(&coverage, Path::new("/absent/repository"))
                .expect_err("an absent repository must refuse coverage preflight");

            assert!(matches!(&error, Error::ReportedFailure { .. }));
            assert!(
                error
                    .terminal_report()
                    .expect("repository preflight refusal must be reported")
                    .events
                    .contains("\"stage\":\"preflight\"")
            );
        }

        #[test]
        fn combined_preplan_failure_names_the_workflow() {
            let error = run(&combined_request(), Path::new("/absent/repository"))
                .expect_err("an absent repository must refuse combined preflight");
            let report = error
                .terminal_report()
                .expect("combined preflight refusal must be reported");
            let event: Value = serde_json::from_str(
                report
                    .events
                    .lines()
                    .next()
                    .expect("taskless evidence must contain one event"),
            )
            .expect("taskless evidence must parse");

            let schema_version: i32 = 14;
            assert_eq!(
                event.pointer("/schema_version"),
                Some(&Value::from(schema_version))
            );
            assert_eq!(
                event.pointer("/workflow"),
                Some(&Value::from("coverage-mutation"))
            );
            assert!(event.get("mode").is_none());
        }

        #[test]
        fn retains_selector_preflight_and_resolution_failures() {
            let repo = witness();
            let mut invalid = request();
            invalid.selector = Some(String::new());
            let selector = run(&invalid, repo.path()).expect_err("an empty selector must refuse");
            assert!(matches!(&selector, Error::ReportedFailure { .. }));
            assert!(selector.to_string().contains("Git selector is unusable"));
            assert!(
                selector
                    .terminal_report()
                    .expect("selector refusal must be reported")
                    .events
                    .contains("\"stage\":\"selector\"")
            );

            let outside = TempDir::new().expect("the outside directory must build");
            let preflight = run(&request(), outside.path())
                .expect_err("a directory outside Git must refuse preflight");
            assert!(matches!(&preflight, Error::ReportedFailure { .. }));
            assert!(
                preflight
                    .terminal_report()
                    .expect("preflight refusal must be reported")
                    .events
                    .contains("\"stage\":\"git_preflight\"")
            );

            let mut absent = request();
            absent.selector = Some("refs/heads/absent..".to_owned());
            let resolution =
                run(&absent, repo.path()).expect_err("an absent revision must refuse resolution");
            assert!(matches!(&resolution, Error::ReportedFailure { .. }));
            assert!(
                resolution
                    .terminal_report()
                    .expect("resolution refusal must be reported")
                    .events
                    .contains("\"stage\":\"git_resolve\""),
                "unexpected resolution failure: {resolution:?}"
            );
        }

        #[test]
        fn retains_lockfile_preparation_and_module_graph_failures() {
            let invalid_manifest = witness();
            invalid_manifest
                .write_file("Cargo.toml", "not valid TOML\n")
                .expect("the invalid manifest must be written");
            let metadata = run(&request(), invalid_manifest.path())
                .expect_err("invalid metadata must refuse the workspace");
            assert!(matches!(&metadata, Error::ReportedFailure { .. }));
            let Error::ReportedFailure {
                failure: metadata_failure,
            } = &metadata
            else {
                return;
            };
            assert!(matches!(
                &metadata_failure.primary().0,
                PrimaryFailureKind::Tooling(_)
            ));
            assert!(
                metadata_failure
                    .report()
                    .events
                    .contains("\"stage\":\"probe\"")
            );

            let invalid_graph = packaged(
                MANIFEST,
                "#[path = \"elsewhere.rs\"] mod shared;\npub fn value() {}\n",
            );
            invalid_graph
                .write_file("README.md", "changed\n")
                .expect("the non-Rust change must be written");
            let graph = run(&request(), invalid_graph.path())
                .expect_err("an overridden module path must refuse the workspace");
            assert!(matches!(&graph, Error::ReportedFailure { .. }));
            let Error::ReportedFailure {
                failure: graph_failure,
            } = &graph
            else {
                return;
            };
            assert!(matches!(
                &graph_failure.primary().0,
                PrimaryFailureKind::Workspace(_)
            ));
            assert!(
                graph_failure
                    .report()
                    .events
                    .contains("\"stage\":\"git_discovery\"")
            );
            assert!(
                graph_failure
                    .report()
                    .events
                    .contains("\"kind\":\"git_refusal\"")
            );
            assert!(
                graph_failure
                    .report()
                    .events
                    .contains("\"projection\":\"source_read\"")
            );
            assert!(graph_failure.report().events.contains("\"acquisitions\":["));
            assert!(graph_failure.report().events.contains("src/lib.rs"));
            assert!(graph_failure.report().events.contains("src/elsewhere.rs"));
        }

        #[test]
        fn emits_one_task_observation_and_one_summary_as_jsonl() {
            let repo = witness();

            let report = changed(&repo, CORRECT_CHANGE);

            let events: Vec<&str> = report.events.lines().collect();
            assert_eq!(
                events.len(),
                2,
                "one observation plus one summary: {}",
                report.events
            );
            assert!(
                events
                    .first()
                    .is_some_and(|line| line.contains("\"event\":\"task_observation\"")),
                "the first line must be the task observation: {}",
                report.events
            );
            assert!(
                events
                    .get(1)
                    .is_some_and(|line| line.contains("\"event\":\"run_summary\"")),
                "the last line must be the run summary: {}",
                report.events
            );
        }

        #[test]
        fn names_the_discovered_function_and_its_contracts_in_the_evidence() {
            let repo = witness();

            let report = changed(&repo, CORRECT_CHANGE);

            assert!(
                report.events.contains("\"target\":\"double\""),
                "the changed function must be named: {}",
                report.events
            );
            assert!(
                report.events.contains("tests::double")
                    && report.events.contains("proptests::double"),
                "both contract classes must be named: {}",
                report.events
            );
        }

        #[test]
        fn keeps_every_json_line_free_of_human_prose() {
            let repo = witness();

            let report = changed(&repo, CORRECT_CHANGE);

            assert!(
                report
                    .events
                    .lines()
                    .all(|line| line.starts_with('{') && line.ends_with('}')),
                "stdout carries JSONL only: {}",
                report.events
            );
            assert!(
                report.summary.starts_with("rust-test-isolator:"),
                "the human rendering belongs on stderr: {}",
                report.summary
            );
        }

        #[test]
        fn reports_a_broken_contract_as_a_verification_failure() {
            let repo = witness();

            let report = changed(&repo, BROKEN_CHANGE);

            assert_eq!(
                report.status,
                ExitStatus::Failed(FailureClass::Verification),
                "the failing witness must exit with the verification class: {}",
                report.events
            );
        }

        #[test]
        fn reports_an_unmapped_changed_function_before_planning() {
            let repo = witness();
            write(
                &repo,
                &LIBRARY
                    .replace("pub fn double", "pub fn renamed")
                    .replace("crate::double", "crate::renamed"),
            );

            let error = run(&request(), repo.path())
                .expect_err("an unmapped changed function must refuse before planning");
            let report = error
                .terminal_report()
                .expect("the contract refusal must retain taskless terminal evidence");
            let event: serde_json::Value = serde_json::from_str(report.events.trim())
                .expect("the taskless failure must be one JSON object");

            assert_eq!(
                event.get("event").and_then(serde_json::Value::as_str),
                Some("invocation_failure")
            );
            assert_eq!(
                event.get("phase").and_then(serde_json::Value::as_str),
                Some("pre_plan")
            );
            assert_eq!(
                event
                    .pointer("/failure/stage")
                    .and_then(serde_json::Value::as_str),
                Some("contract_mapping")
            );
            assert_eq!(
                event
                    .pointer("/failure/class")
                    .and_then(serde_json::Value::as_str),
                Some("contract")
            );
            assert_eq!(report.status, ExitStatus::Failed(FailureClass::Contract));
        }

        #[test]
        fn records_the_failed_verdict_in_the_summary_event() {
            let repo = witness();

            let report = changed(&repo, BROKEN_CHANGE);

            assert!(
                report.events.contains("\"verdict\":\"failed\""),
                "the summary must carry the failed verdict: {}",
                report.events
            );
            assert!(
                report.events.contains("\"state\":\"failed\""),
                "the task must carry its failed state: {}",
                report.events
            );
        }

        #[test]
        fn verifies_a_function_gated_on_an_enabled_default_feature() {
            let repo = packaged(FEATURE_MANIFEST, FEATURE_LIBRARY);

            let report = rewritten(&repo, FEATURE_LIBRARY, ORIGINAL_BODY, CORRECT_CHANGE)
                .expect("an enabled feature must not refuse discovery");

            assert_eq!(
                report.status,
                ExitStatus::Success,
                "a compiled feature-gated function is a target, not a refusal: {}",
                report.events
            );
            assert!(
                report.events.contains("\"target\":\"double\""),
                "the gated function must be discovered: {}",
                report.events
            );
        }

        #[test]
        fn preserves_the_lockfile_of_a_nested_cargo_workspace() {
            let repo = Repo::init().expect("the repository must initialize");
            let workspace = repo.path().join("nested");
            let lockfile = concat!(
                "# This file is automatically @generated by Cargo.\n",
                "# It is not intended for manual editing.\n",
                "version = 4\n\n",
                "[[package]]\n",
                "name = \"witness\"\n",
                "version = \"0.1.0\"\n",
            );
            repo.write_file("nested/Cargo.toml", MANIFEST)
                .expect("the nested manifest must be written");
            repo.write_file("nested/Cargo.lock", lockfile)
                .expect("the nested lockfile must be written");
            repo.write_file("nested/src/lib.rs", LIBRARY)
                .expect("the nested library must be written");
            repo.commit_all("Add the nested witness workspace")
                .expect("the nested workspace commit must apply");
            repo.write_file(
                "nested/src/lib.rs",
                &LIBRARY.replace(ORIGINAL_BODY, CORRECT_CHANGE),
            )
            .expect("the nested change must be written");

            let report = run(&request(), &workspace)
                .expect("the nested Cargo workspace invocation must complete");

            assert_eq!(report.status, ExitStatus::Success, "{}", report.events);
            assert_eq!(
                fs::read(workspace.join("Cargo.lock"))
                    .expect("the nested lockfile must remain readable"),
                lockfile.as_bytes()
            );
            assert!(!repo.path().join("Cargo.lock").exists());
            assert!(!repo.path().join("target").exists());
        }

        #[test]
        fn overrides_an_ambient_target_and_observes_the_test_profile() {
            let manifest = format!("{MANIFEST}\n[profile.test]\ndebug-assertions = false\n");
            let library = LIBRARY.replace(
                "#[must_use]\npub fn double",
                "#[cfg(not(debug_assertions))]\n#[must_use]\npub fn double",
            );
            let repo = packaged(&manifest, &library);
            repo.write_file(
                ".cargo/config.toml",
                "[build]\ntarget = \"thumbv7em-none-eabihf\"\n",
            )
            .expect("the ambient Cargo target must be written");
            repo.commit_all("Add an ambient non-host Cargo target")
                .expect("the Cargo configuration commit must apply");
            write(&repo, &library.replace(ORIGINAL_BODY, CORRECT_CHANGE));

            let report = run(&request(), repo.path())
                .expect("explicit effective Cargo axes must override the ambient target");

            assert_eq!(report.status, ExitStatus::Success, "{}", report.events);
            assert!(
                report.summary.contains("resolved to 1 task(s)"),
                "the test-profile-only function must be discovered and verified: {}",
                report.summary
            );
            assert!(!repo.path().join("target").exists());
        }

        #[cfg(unix)]
        #[test]
        #[expect(
            clippy::too_many_lines,
            reason = "one cross-mode witness retains every effective Cargo assertion together"
        )]
        fn realizes_one_default_workspace_configuration_across_every_mode() {
            let repo = feature_mutation_witness();
            let canonical_repo =
                fs::canonicalize(repo.path()).expect("the fixture repository must canonicalize");
            write(
                &repo,
                &FEATURE_LIBRARY.replace(ORIGINAL_BODY, CORRECT_CHANGE),
            );
            let cancellation = Cancellation::new();
            let configuration = build_configuration(&StableProcess, repo.path(), &cancellation)
                .expect("the host build configuration must resolve");
            let package = PackageName::parse("witness").expect("the package must parse");
            let owned_directory = TempDir::new().expect("the cfg-probe root must build");
            let owned = AbsolutePath::parse(&owned_directory.path().to_string_lossy())
                .expect("the cfg-probe root must parse");
            let workspace = AbsolutePath::parse(&canonical_repo.to_string_lossy())
                .expect("the workspace must parse");
            let environment = InheritedEnvironment::capture(&REMOVED_VARIABLES)
                .expect("the fixture environment must capture");
            let cargo_inputs = cargo_configuration_inputs(repo.path(), &workspace, environment)
                .expect("the Cargo inputs must capture");
            prepare_cargo_lockfile(
                &StableProcess,
                repo.path(),
                &owned,
                &cargo_inputs.configuration,
                &cancellation,
            )
            .expect("the cfg-probe lock must prepare");
            let mut source_target = super::super::fixture_source_target();
            source_target.target.package = package.clone();
            source_target.target.name =
                TargetName::parse("witness").expect("the target must parse");
            let configured = configurations(
                &StableProcess,
                repo.path(),
                &owned,
                &configuration,
                &[source_target],
                &cancellation,
            )
            .expect("the host cfg set must resolve");
            let effective = configured
                .require(&package)
                .expect("the owning package must have one configuration");

            let default = run(&request(), repo.path())
                .expect("the default invocation must use the shared configuration");
            let coverage_executor = PublicCoverage::default();
            let coverage = run_with(coverage_executor.clone(), &coverage_request(), repo.path())
                .expect("the coverage invocation must use the shared configuration");
            let mutation = run(&mutation_request(), repo.path())
                .expect("the mutation invocation must use the shared configuration");
            let coverage_requests = coverage_executor.requests();
            let forbidden_flags = [
                "--all-features",
                "--features",
                "--no-default-features",
                "--release",
            ];

            assert_eq!(configuration.profile, Profile::Test);
            assert_eq!(configuration.features, FeatureSelection::Default);
            assert!(!configuration.target.text().is_empty());
            assert_eq!(effective.name_activity("unix"), Activity::Active);
            assert_eq!(
                effective.pair_activity("feature", "extra"),
                Activity::Active
            );
            assert_eq!(
                effective.name_activity("has_vendored_ssl"),
                Activity::Unknown
            );
            assert_eq!(default.status, ExitStatus::Success, "{}", default.events);
            assert_eq!(coverage.status, ExitStatus::Success, "{}", coverage.events);
            assert_eq!(mutation.status, ExitStatus::Success, "{}", mutation.events);
            assert_eq!(coverage_requests.len(), 2);
            assert!(
                coverage_requests.iter().all(|child| {
                    child.directory == canonical_repo
                        && child
                            .arguments
                            .iter()
                            .all(|argument| !forbidden_flags.contains(&argument.as_str()))
                        && child.arguments.windows(2).any(|pair| {
                            pair.first().map(String::as_str) == Some("--target")
                                && pair.get(1).map(String::as_str)
                                    == Some(configuration.target.text())
                        })
                        && child.arguments.windows(2).any(|pair| {
                            pair.first().map(String::as_str) == Some("--cargo-profile")
                                && pair.get(1).map(String::as_str) == Some("test")
                        })
                        && child
                            .arguments
                            .last()
                            .is_some_and(|filter| filter.contains("package(=witness)"))
                }),
                "unexpected coverage requests: {coverage_requests:#?}"
            );
            assert!([&default, &coverage, &mutation].iter().all(|report| {
                report.events.contains("\"target\":\"double\"")
                    && report
                        .summary
                        .split_whitespace()
                        .all(|token| !forbidden_flags.contains(&token))
            }));
            assert_eq!(mutation.summary.matches("--package witness").count(), 2);
            assert_eq!(mutation.summary.matches("--file src/lib.rs").count(), 2);
            assert_eq!(mutation.summary.matches("--profile test").count(), 2);
            assert_eq!(
                mutation
                    .summary
                    .matches(&format!("--cargo-arg=--target={}", configuration.target))
                    .count(),
                2
            );
        }

        #[test]
        fn verifies_a_private_function_through_its_modules_public_contracts() {
            let repo = packaged(MANIFEST, PRIVATE_LIBRARY);

            let report = rewritten(&repo, PRIVATE_LIBRARY, PRIVATE_BODY, PRIVATE_CHANGE)
                .expect("the private target must map through its module");

            assert_eq!(
                report.status,
                ExitStatus::Success,
                "the public contract must verify the private change: {}",
                report.events
            );
            assert!(
                report.events.contains("\"target\":\"is_large\"")
                    && report.events.contains("\"visibility\":\"private\""),
                "the private function is the target: {}",
                report.events
            );
            assert!(
                report.events.contains("tests::describe")
                    && report.events.contains("proptests::describe"),
                "its scope is the module's public contract: {}",
                report.events
            );
        }

        #[test]
        fn verifies_same_named_functions_on_distinct_owners() {
            let repo = packaged(MANIFEST, COLLIDING_LIBRARY);

            let report = rewritten(&repo, COLLIDING_LIBRARY, COLLIDING_BODY, COLLIDING_CHANGE)
                .expect("distinct owners must map to distinct contract namespaces");

            assert_eq!(report.status, ExitStatus::Success, "{}", report.events);
        }

        #[test]
        fn refuses_a_normalized_owner_collision_before_inventory() {
            let repo = packaged(MANIFEST, NORMALIZED_COLLISION_LIBRARY);

            let error = rewritten(
                &repo,
                NORMALIZED_COLLISION_LIBRARY,
                NORMALIZED_COLLISION_BODY,
                NORMALIZED_COLLISION_CHANGE,
            )
            .expect_err("the normalized owner collision must refuse");
            let rendering = error.to_string();

            assert_eq!(
                error.exit_status(),
                ExitStatus::Failed(FailureClass::Contract)
            );
            assert!(
                rendering.contains("tests::url::parse")
                    && rendering.contains("Url::parse")
                    && rendering.contains("URL::parse"),
                "unexpected collision: {rendering}"
            );
        }

        #[test]
        fn reports_an_honest_empty_selection_for_a_non_rust_change() {
            let repo = witness();
            repo.write_file("README.md", "witness\n")
                .expect("the change must be written");

            let report = run(&request(), repo.path()).expect("the invocation must complete");

            assert_eq!(report.status, ExitStatus::Success);
            assert!(
                report.events.contains("\"verdict\":\"empty_selection\""),
                "a non-Rust change performs no function verification: {}",
                report.events
            );
        }

        #[test]
        fn keeps_skipped_diagnostics_silent_by_default() {
            let repo = packaged(MANIFEST, STRUCT_LIBRARY);
            write(&repo, STRUCT_CHANGE);

            let report = run(&request(), repo.path()).expect("the invocation must complete");

            assert_eq!(report.status, ExitStatus::Success);
            assert_eq!(report.summary.lines().count(), 2);
            assert!(
                !report.events.contains("skipped"),
                "JSONL must not carry skipped diagnostics: {}",
                report.events
            );
        }

        #[test]
        fn renders_deterministic_skipped_diagnostics_when_verbose() {
            let repo = packaged(MANIFEST, STRUCT_LIBRARY);
            write(&repo, STRUCT_CHANGE);
            let mut verbose = request();
            verbose.verbose = true;
            let current_end = STRUCT_CHANGE.trim_end().len();
            let historical_end = STRUCT_LIBRARY.trim_end().len();

            let report = run(&verbose, repo.path()).expect("the invocation must complete");

            let diagnostics: Vec<&str> = report.summary.lines().skip(2).collect();
            assert_eq!(
                diagnostics,
                vec![
                    format!(
                        "rust-test-isolator: skipped current src/lib.rs bytes \
                         0..{current_end}: struct definition"
                    ),
                    format!(
                        "rust-test-isolator: skipped historical src/lib.rs bytes \
                         0..{historical_end}: struct definition"
                    ),
                ]
            );
            assert!(
                !report.events.contains("skipped"),
                "JSONL must remain unpolluted: {}",
                report.events
            );
        }

        #[test]
        fn runs_an_empty_coverage_selection_through_the_public_pipeline() {
            let repo = witness();
            repo.write_file("README.md", "coverage witness\n")
                .expect("the change must be written");

            let report = run(&coverage_request(), repo.path())
                .expect("the coverage invocation must complete");

            assert_eq!(report.status, ExitStatus::Success);
            assert!(
                report.events.contains("\"mode\":\"coverage\"")
                    && report.events.contains("\"verdict\":\"empty_selection\"")
                    && report
                        .events
                        .lines()
                        .all(|line| line.starts_with('{') && line.ends_with('}')),
                "stdout must remain coverage JSONL: {}",
                report.events
            );
            assert!(
                report
                    .summary
                    .starts_with("rust-test-isolator: coverage after tree ")
                    && report
                        .summary
                        .contains("produced 0 report(s) for 0 task(s)\n"),
                "stderr must retain the coverage carrier: {}",
                report.summary
            );
        }

        #[test]
        fn verifies_one_changed_function_in_two_coverage_tasks() {
            let repo = witness();

            let (report, requests) = covered_change(&repo, CORRECT_CHANGE);

            let events: Vec<_> = report.events.lines().collect();
            let report_paths: Vec<_> = report
                .summary
                .lines()
                .filter(|line| line.starts_with("rust-test-isolator: coverage report "))
                .collect();
            assert_eq!(report.status, ExitStatus::Success, "{}", report.events);
            assert_eq!(events.len(), 3, "two tasks plus one run summary");
            assert!(
                events
                    .iter()
                    .all(|line| line.starts_with('{') && line.ends_with('}')),
                "coverage stdout must remain JSONL: {}",
                report.events
            );
            assert_eq!(
                events
                    .iter()
                    .filter(|line| line.contains("\"event\":\"task_observation\""))
                    .count(),
                2
            );
            assert!(
                report.events.contains("\"jobs\":2")
                    && report.events.contains("\"task_kind\":\"coverage-unit\"")
                    && report
                        .events
                        .contains("\"task_kind\":\"coverage-property\"")
                    && report.summary.matches("coverage command").count() == 2
                    && report.summary.matches("source-level union").count() == 2
                    && report.summary.contains("tests::double::doubles_two")
                    && report
                        .summary
                        .contains("proptests::double::doubles_every_small_value"),
                "both isolated classes must retain reports: {}",
                report.summary
            );
            assert_eq!(report_paths.len(), 2);
            assert_ne!(report_paths.first(), report_paths.get(1));
            assert_eq!(requests.len(), 2);
        }

        #[cfg(unix)]
        #[test]
        #[cfg_attr(
            coverage,
            ignore = "a cargo-llvm-cov invocation cannot be nested inside its own coverage run"
        )]
        fn real_pinned_coverage_accepts_the_test_cargo_profile() {
            let repo = witness();
            write(&repo, &LIBRARY.replace(ORIGINAL_BODY, CORRECT_CHANGE));

            let report = run(&coverage_request(), repo.path())
                .expect("the real coverage invocation must complete");

            assert_eq!(report.status, ExitStatus::Success, "{}", report.events);
            assert_eq!(
                report
                    .events
                    .lines()
                    .filter(|line| line.contains("\"event\":\"task_observation\""))
                    .count(),
                2
            );
            assert!(report.events.contains("\"verdict\":\"passed\""));
            assert!(report.events.contains("\"termination\":\"completed\""));
            assert!(
                report
                    .events
                    .contains("\"cleanup\":{\"state\":\"removed\"}")
            );
            assert_eq!(report.summary.matches("coverage command").count(), 2);
        }

        #[test]
        fn verifies_zero_input_coverage_without_a_property_task() {
            let repo = packaged(MANIFEST, ZERO_INPUT_LIBRARY);

            let (report, requests) = covered_rewritten(
                &repo,
                ZERO_INPUT_LIBRARY,
                ZERO_INPUT_BODY,
                ZERO_INPUT_CHANGE,
            );

            assert_eq!(report.status, ExitStatus::Success, "{}", report.events);
            assert_eq!(requests.len(), 1);
            assert!(report.events.contains("\"task_kind\":\"coverage-unit\""));
            assert!(!report.events.contains("coverage-property"));
            assert!(report.events.contains("\"task_count\":1"));
        }

        #[test]
        fn reports_every_uncovered_branch_from_both_coverage_tasks() {
            let repo = witness();

            let (report, requests) = covered_change(&repo, UNCOVERED_CHANGE);

            let events: Vec<_> = report.events.lines().collect();
            let report_paths: Vec<_> = report
                .summary
                .lines()
                .filter(|line| line.starts_with("rust-test-isolator: coverage report "))
                .collect();
            assert_eq!(
                report.status,
                ExitStatus::Failed(FailureClass::Verification)
            );
            assert_eq!(events.len(), 3);
            assert!(
                events
                    .first()
                    .is_some_and(|line| line.contains("\"task_kind\":\"coverage-unit\""))
            );
            assert!(
                events
                    .get(1)
                    .is_some_and(|line| line.contains("\"task_kind\":\"coverage-property\""))
            );
            assert!(
                events
                    .get(2)
                    .is_some_and(|line| line.contains("\"event\":\"run_summary\""))
            );
            assert_eq!(report.events.matches("\"state\":\"failed\"").count(), 4);
            assert_eq!(
                report
                    .events
                    .matches("\"kind\":\"uncovered-items\"")
                    .count(),
                2
            );
            assert_eq!(
                report.events.matches("\"execution_count\":0").count(),
                6,
                "{}",
                report.events
            );
            assert_eq!(
                report
                    .events
                    .matches("\"dimension\":{\"kind\":\"line\"}")
                    .count(),
                2
            );
            assert_eq!(
                report
                    .events
                    .matches("\"dimension\":{\"kind\":\"region\"}")
                    .count(),
                2
            );
            assert_eq!(
                report
                    .events
                    .matches("\"dimension\":{\"kind\":\"branch\",\"side\":\"taken\"}")
                    .count(),
                2
            );
            assert!(
                report.events.contains("\"verdict\":\"failed\"")
                    && report.events.matches("\"observation\":").count() == 2
                    && report.events.matches("\"stdout\":").count() == 2
                    && report.events.matches("\"stderr\":").count() == 2,
                "structured failure must retain both child observations: {}",
                report.events
            );
            assert!(
                report.events.contains("tests::double::doubles_two")
                    && report
                        .events
                        .contains("proptests::double::doubles_every_small_value"),
                "child evidence must retain both exact filters: {}",
                report.events
            );
            assert_eq!(report.summary.matches("coverage report").count(), 2);
            assert_eq!(
                report.summary.matches("count=0").count(),
                6,
                "{}",
                report.summary
            );
            for finding in [
                ":7:9-7:14 uncovered line count=0",
                ":7:9-7:14 uncovered region count=0",
                ":6:8-6:25 uncovered branch taken count=0",
            ] {
                assert_eq!(report.summary.matches(finding).count(), 2);
            }
            assert_eq!(report_paths.len(), 2);
            assert_ne!(report_paths.first(), report_paths.get(1));
            assert_eq!(requests.len(), 2);
        }
    }

    mod finalize_owned_result_with {
        use crate::cli::Mode;
        use crate::evidence::{self, PlanlessGitStage};
        use crate::failure::{ExitStatus, FailureClass};
        use crate::git::command::{CancellableRunner, Completion, Runner};
        use crate::git::{command, postflight, snapshot};
        use crate::model::repository::{AbsolutePath, ObjectId};
        use crate::model::task::JobLimit;
        #[cfg(unix)]
        use crate::pipeline::CleanupRetentionReason;
        use crate::pipeline::{
            BeforeReportFailure, CleanupAfterFailure, CleanupAttempt, CleanupEvidence,
            CleanupRefusal, Error, EvidenceAfterFailure, EvidenceFailureCleanup, OwnedRoot,
            PrimaryFailure, RenderedRun, Report, ReportedFailure, ReportedRunFailure, Request,
            RunFailure, before_report, before_report_git, before_report_probe,
            cleanup_after_unverified_failure, finalize_before_report_failure_with,
            finalize_owned_result_with, finalize_owned_run_result_with,
            finalize_owned_run_result_with_evidence, finalize_terminal_report, finalized_result,
            probe_with_capture, reported_before_report_cleanup_failure,
            reported_before_report_failure,
        };
        use crate::process::{Cancellation, ProcessExecutor, StdoutCapture};
        use crate::scheduler::RunnerFailure;
        use core::cell::Cell;
        use core::error::{self, Error as _};
        use core::num::NonZeroUsize;
        use core::ptr;
        #[cfg(unix)]
        use std::fs;
        use std::io;
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt as _;
        use std::path::{Path, PathBuf};
        use tempfile::{Builder, TempDir};

        /// A Git boundary that cancellation must close before dispatch.
        #[derive(Debug)]
        struct NeverRuns;

        #[expect(
            clippy::missing_trait_methods,
            clippy::panic,
            clippy::panic_in_result_fn,
            reason = "the strict cleanup fixture refuses every pre-interrupted Git dispatch"
        )]
        impl Runner for NeverRuns {
            fn run(&self, _arguments: &[&str]) -> Result<Completion, command::Error> {
                panic!("the pre-interrupted Git boundary must start no child")
            }

            fn run_with_index(
                &self,
                _index_file: &Path,
                arguments: &[&str],
            ) -> Result<Completion, command::Error> {
                self.run(arguments)
            }
        }

        /// Opens one descriptor-pinned fixture root.
        fn owned_fixture(parent: &Path) -> OwnedRoot {
            let directory = Builder::new()
                .tempdir_in(parent)
                .expect("the owned root must exist");
            #[cfg(unix)]
            fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
                .expect("the owned root must have owner-only permissions");
            OwnedRoot::capture(directory).expect("the owned root identity must be captured")
        }

        /// A deterministic cleanup refusal after relinquishing the
        /// owned fixture directory.
        fn refuse_cleanup(owned: TempDir) -> io::Result<()> {
            drop(owned.keep());
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the cleanup witness refused removal",
            ))
        }

        /// Deletes the lexical root before the real cleanup attempt.
        #[cfg(unix)]
        fn delete_then_refuse_cleanup(owned: TempDir) -> io::Result<()> {
            let path = owned.path().to_path_buf();
            fs::remove_dir(&path)?;
            owned.close()
        }

        /// Replaces the lexical root before the real cleanup attempt.
        #[cfg(unix)]
        fn replace_then_refuse_cleanup(owned: TempDir) -> io::Result<()> {
            let path = owned.path().to_path_buf();
            fs::remove_dir(&path)?;
            fs::write(&path, b"foreign replacement")?;
            owned.close()
        }

        #[cfg(unix)]
        #[test]
        fn renders_every_retention_refusal() {
            let reasons: [CleanupRetentionReason; 6] = [
                CleanupRetentionReason::Missing,
                CleanupRetentionReason::Replaced,
                CleanupRetentionReason::WrongType {
                    actual: "regular file",
                },
                CleanupRetentionReason::WrongOwner {
                    expected: 10,
                    actual: 20,
                },
                CleanupRetentionReason::WrongMode {
                    expected: 0o700,
                    actual: 0o755,
                },
                CleanupRetentionReason::Inspection {
                    detail: "descriptor closed".to_owned(),
                },
            ];
            let expected = [
                "the invocation-owned output root is absent",
                "the invocation-owned output root was replaced",
                "the invocation-owned output root is a regular file, not the retained directory",
                "the invocation-owned output root has owner 20, not 10",
                "the invocation-owned output root has mode 0o755, not 0o700",
                "the invocation-owned output root could not be revalidated: descriptor closed",
            ];

            assert_eq!(reasons.map(|reason| reason.to_string()), expected);
            assert_eq!(
                CleanupRetentionReason::UnsupportedPlatform.to_string(),
                "the platform cannot prove the retained invocation-owned output root"
            );
        }

        /// One exact pre-start cancellation primary for cleanup controls.
        fn pre_plan_refusal() -> Error {
            let cancellation = Cancellation::new();
            cancellation.interrupt();
            probe_with_capture(
                &ProcessExecutor,
                Path::new("/workspace"),
                "sh",
                vec!["-c".to_owned(), "exit 0".to_owned()],
                StdoutCapture::Diagnostic,
                &cancellation,
            )
            .expect_err("pre-start cancellation must refuse the child")
        }

        /// The raw caller inputs retained by one taskless report.
        fn request() -> Request {
            Request {
                selector: Some("HEAD".to_owned()),
                functions: Vec::new(),
                all_functions: false,
                mode: Mode::Mutation.into(),
                jobs: JobLimit::new(NonZeroUsize::MIN).expect("one job must be valid"),
                fail_fast: false,
                verbose: false,
            }
        }

        /// One exact source-authored probe failure.
        fn before_report_failure() -> RunFailure {
            before_report_probe(pre_plan_refusal())
        }

        /// One exact source-authored Git failure for cleanup controls.
        fn before_report_git_failure() -> RunFailure {
            let cancellation = Cancellation::new();
            cancellation.interrupt();
            let git = CancellableRunner::new(&NeverRuns, &cancellation);
            let seeded = git.run(&["rev-parse", "--show-toplevel"]);
            assert!(matches!(seeded, Err(command::Error::Cancelled { .. })));
            before_report_git(
                PlanlessGitStage::Preflight,
                git.cancellation_failure()
                    .expect("the exact Git cancellation must remain sticky"),
            )
        }

        /// Deterministically refuses terminal evidence composition.
        fn refuse_evidence(
            _request: &Request,
            _failure: &BeforeReportFailure,
            _retained: Vec<AbsolutePath>,
        ) -> Result<Report, evidence::Error> {
            Err(evidence::Error::UnsupportedSchemaVersion {
                version: "refused by the terminal evidence witness".to_owned(),
            })
        }

        /// Refuses one retained path projection without reading the filesystem.
        fn refuse_retained_path(_path: &Path) -> Result<AbsolutePath, Error> {
            Err(Error::Directory {
                directory: "refused retained path".to_owned(),
            })
        }

        /// One already-terminal error that cannot become a new primary.
        fn reported_primary() -> Error {
            let primary = PrimaryFailure::from_error(Error::Directory {
                directory: "relative".to_owned(),
            })
            .expect("the directory refusal must become a primary");
            Error::ReportedFailure {
                failure: Box::new(ReportedFailure {
                    primary,
                    report: Report {
                        events: "{\"event\":\"invocation_failure\"}\n".to_owned(),
                        summary: "fixture report\n".to_owned(),
                        status: ExitStatus::Failed(FailureClass::Repository),
                    },
                }),
            }
        }

        /// Replaces one valid source proof with an already-terminal primary.
        fn nested_before_report_failure() -> Option<BeforeReportFailure> {
            let RunFailure::BeforeReport(mut failure) = before_report_failure() else {
                return None;
            };
            failure.primary = reported_primary();
            Some(*failure)
        }

        #[test]
        fn preserves_cleanup_when_retained_path_projection_refuses() {
            let RunFailure::BeforeReport(failure) = before_report_failure() else {
                return;
            };
            let source = io::Error::new(io::ErrorKind::PermissionDenied, "cleanup refused");

            let error = finalize_before_report_failure_with::<()>(
                PathBuf::from("relative"),
                *failure,
                &request(),
                CleanupAttempt::Refused {
                    source,
                    retention: Ok(()),
                },
                before_report,
                refuse_retained_path,
            )
            .expect_err("a refused retained-path projection must preserve cleanup");

            assert!(matches!(error, Error::CleanupAfterFailure { .. }));
        }

        #[test]
        fn preserves_already_terminal_primaries_at_both_report_boundaries() {
            let removed = reported_before_report_failure(
                nested_before_report_failure()
                    .expect("the removed fixture must carry source-authored evidence"),
                &request(),
                Vec::new(),
                EvidenceFailureCleanup::Removed,
                before_report,
            );
            let retained = reported_before_report_cleanup_failure(
                PathBuf::from("/retained"),
                "cleanup refused".to_owned(),
                nested_before_report_failure()
                    .expect("the retained fixture must carry source-authored evidence"),
                &request(),
                AbsolutePath::parse("/retained").expect("the retained path must parse"),
                CleanupRefusal::from_error(&io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "cleanup refused",
                )),
                before_report,
            );

            assert!(matches!(removed, Error::ReportedFailure { .. }));
            assert!(matches!(retained, Error::ReportedFailure { .. }));
        }

        #[test]
        fn reports_the_exact_refused_path_and_detail() {
            let parent = tempfile::tempdir().expect("the fixture parent must exist");
            let owned = owned_fixture(parent.path());
            let path = owned.path().to_path_buf();

            let finalized = finalize_owned_result_with(owned, Ok(()), Box::new(refuse_cleanup))
                .expect("a completed value must remain available for terminal evidence");
            let refusal = finalized
                .cleanup
                .into_retained()
                .expect("a refused cleanup must retain its exact root");

            assert_eq!(refusal.path, path);
            assert_eq!(refusal.retained.to_string(), path.display().to_string());
            assert_eq!(refusal.detail, "the cleanup witness refused removal");
            assert!(
                path.exists(),
                "a refused cleanup must leave the exact reported path"
            );
        }

        #[test]
        fn finalizes_pre_plan_cancellation_once_without_terminal_evidence() {
            let parent = tempfile::tempdir().expect("the fixture parent must exist");
            let removed_owned = owned_fixture(parent.path());
            let removed_path = removed_owned.path().to_path_buf();
            let primary = pre_plan_refusal();
            let cleanup_calls: Cell<usize> = Cell::new(0);

            let removed = finalize_owned_result_with::<()>(
                removed_owned,
                Err(primary.clone()),
                Box::new(|directory| {
                    cleanup_calls.set(cleanup_calls.get() + 1);
                    directory.close()
                }),
            )
            .expect_err("pre-plan cancellation must remain the primary");

            assert_eq!(removed, primary);
            assert_eq!(cleanup_calls.get(), 1);
            assert!(!removed_path.exists());
            assert!(removed.terminal_report().is_none());

            let retained_owned = owned_fixture(parent.path());
            let retained_path = retained_owned.path().to_path_buf();
            let combined = finalize_owned_result_with::<()>(
                retained_owned,
                Err(primary),
                Box::new(refuse_cleanup),
            )
            .expect_err("cleanup refusal must combine with cancellation");

            assert!(matches!(&combined, Error::CleanupAfterFailure { .. }));
            if let Error::CleanupAfterFailure { failure } = &combined {
                assert_eq!(failure.path(), retained_path);
                assert_eq!(failure.primary().class(), FailureClass::Tooling);
                assert!(
                    failure
                        .primary()
                        .to_string()
                        .contains("was cancelled after interruption")
                );
            }
            assert!(combined.terminal_report().is_none());
            assert!(retained_path.exists());
        }

        #[test]
        fn reports_one_removed_planless_failure_after_exactly_one_close() {
            let parent = tempfile::tempdir().expect("the fixture parent must exist");
            let owned = owned_fixture(parent.path());
            let path = owned.path().to_path_buf();
            let calls: Cell<u8> = Cell::new(0);

            let error = finalize_owned_run_result_with::<()>(
                owned,
                Err(before_report_failure()),
                &request(),
                |root| {
                    assert_eq!(calls.replace(1), 0);
                    root.close()
                },
            )
            .expect_err("the primary must retain taskless evidence");

            assert!(matches!(&error, Error::ReportedFailure { .. }));
            let Error::ReportedFailure { failure } = &error else {
                return;
            };
            assert_eq!(calls.get(), 1);
            assert!(!path.exists());
            assert_eq!(failure.primary().class(), FailureClass::Tooling);
            assert!(failure.report().events.contains("\"stage\":\"probe\""));
            assert!(
                failure
                    .report()
                    .events
                    .contains("\"retained_artifacts\":[]")
            );
            assert_eq!(error.class(), FailureClass::Tooling);
            assert_eq!(error.terminal_report(), Some(failure.report()));
            assert_eq!(error.to_string(), failure.primary().to_string());
        }

        #[test]
        fn removes_owned_artifacts_for_an_ordinary_run_failure() {
            let parent = tempfile::tempdir().expect("the fixture parent must exist");
            let owned = owned_fixture(parent.path());
            let path = owned.path().to_path_buf();
            let ordinary = RunFailure::Ordinary(Error::Directory {
                directory: "relative".to_owned(),
            });

            let error = finalize_owned_run_result_with::<()>(
                owned,
                Err(ordinary),
                &request(),
                TempDir::close,
            )
            .expect_err("the ordinary failure must remain primary");

            assert!(matches!(error, Error::Directory { .. }));
            assert!(!path.exists());
        }

        #[cfg(unix)]
        #[test]
        fn applies_the_one_close_truth_table_to_git_cancellation() {
            let parent = tempfile::tempdir().expect("the fixture parent must exist");
            let calls: Cell<u8> = Cell::new(0);
            let removed_owned = owned_fixture(parent.path());
            let removed_path = removed_owned.path().to_path_buf();
            let removed = finalize_owned_run_result_with::<()>(
                removed_owned,
                Err(before_report_git_failure()),
                &request(),
                |root| {
                    assert_eq!(calls.replace(1), 0);
                    root.close()
                },
            )
            .expect_err("removed Git cancellation must retain one taskless report");
            assert!(matches!(&removed, Error::ReportedFailure { .. }));
            let Error::ReportedFailure { failure } = &removed else {
                return;
            };
            assert_eq!(calls.get(), 1);
            assert!(!removed_path.exists());
            assert!(
                failure
                    .report()
                    .events
                    .contains("\"stage\":\"git_preflight\"")
            );
            assert!(
                failure
                    .report()
                    .events
                    .contains("\"retained_artifacts\":[]")
            );

            let retained_owned = owned_fixture(parent.path());
            let retained_path = retained_owned.path().to_path_buf();
            let retained = finalize_owned_run_result_with::<()>(
                retained_owned,
                Err(before_report_git_failure()),
                &request(),
                refuse_cleanup,
            )
            .expect_err("verified retention must attach one Git report");
            assert!(matches!(
                &retained,
                Error::CleanupAfterReportedFailure { .. }
            ));
            let Error::CleanupAfterReportedFailure {
                failure: retained_failure,
            } = &retained
            else {
                return;
            };
            assert_eq!(
                retained_failure.report().status,
                ExitStatus::Failed(FailureClass::Repository)
            );
            assert_eq!(
                retained_failure
                    .report()
                    .events
                    .matches(&retained_path.display().to_string())
                    .count(),
                1
            );

            let missing_owned = owned_fixture(parent.path());
            let missing_path = missing_owned.path().to_path_buf();
            let missing = finalize_owned_run_result_with::<()>(
                missing_owned,
                Err(before_report_git_failure()),
                &request(),
                delete_then_refuse_cleanup,
            )
            .expect_err("unverified Git cleanup must withhold a report");
            assert!(matches!(missing, Error::CleanupAfterUnverified { .. }));
            assert!(missing.terminal_report().is_none());
            assert!(
                !missing
                    .to_string()
                    .contains(&missing_path.display().to_string())
            );

            let refused_owned = owned_fixture(parent.path());
            let refused_path = refused_owned.path().to_path_buf();
            let refused = finalize_owned_run_result_with_evidence::<()>(
                refused_owned,
                Err(before_report_git_failure()),
                &request(),
                TempDir::close,
                refuse_evidence,
            )
            .expect_err("Git evidence refusal must not emit a partial report");
            assert!(matches!(refused, Error::EvidenceAfterFailure { .. }));
            assert!(refused.terminal_report().is_none());
            assert!(!refused_path.exists());

            fs::remove_dir_all(&retained_path)
                .expect("the retained Git fixture root must be removable");
        }

        #[test]
        fn reports_one_verified_retained_root_before_the_cleanup_diagnostic() {
            let parent = tempfile::tempdir().expect("the fixture parent must exist");
            let owned = owned_fixture(parent.path());
            let path = owned.path().to_path_buf();

            let error = finalize_owned_run_result_with::<()>(
                owned,
                Err(before_report_failure()),
                &request(),
                refuse_cleanup,
            )
            .expect_err("verified retention must report before cleanup refusal");

            assert!(matches!(&error, Error::CleanupAfterReportedFailure { .. }));
            let Error::CleanupAfterReportedFailure { failure } = &error else {
                return;
            };
            assert_eq!(failure.primary().class(), FailureClass::Tooling);
            assert_eq!(
                failure.report().status,
                ExitStatus::Failed(FailureClass::Repository)
            );
            assert_eq!(
                failure
                    .report()
                    .events
                    .matches(&path.display().to_string())
                    .count(),
                1
            );
            assert_eq!(error.terminal_report(), Some(failure.report()));
            assert!(error.to_string().contains("also could not be removed"));
            assert!(error.source().is_some());
            assert!(path.exists());
        }

        #[cfg(unix)]
        #[test]
        fn withholds_a_report_when_cleanup_cannot_prove_retention() {
            let parent = tempfile::tempdir().expect("the fixture parent must exist");
            let owned = owned_fixture(parent.path());
            let path = owned.path().to_path_buf();

            let error = finalize_owned_run_result_with::<()>(
                owned,
                Err(before_report_failure()),
                &request(),
                delete_then_refuse_cleanup,
            )
            .expect_err("unverified cleanup must fail without partial evidence");

            assert!(matches!(error, Error::CleanupAfterUnverified { .. }));
            assert!(error.terminal_report().is_none());
            assert!(!error.to_string().contains(&path.display().to_string()));
            assert!(!path.exists());
        }

        #[test]
        fn withholds_partial_evidence_when_composition_refuses() {
            let parent = tempfile::tempdir().expect("the fixture parent must exist");
            let removed_owned = owned_fixture(parent.path());
            let removed_path = removed_owned.path().to_path_buf();

            let removed = finalize_owned_run_result_with_evidence::<()>(
                removed_owned,
                Err(before_report_failure()),
                &request(),
                TempDir::close,
                refuse_evidence,
            )
            .expect_err("evidence refusal must retain the primary");

            assert!(matches!(removed, Error::EvidenceAfterFailure { .. }));
            assert_eq!(removed.class(), FailureClass::Tooling);
            assert!(
                removed
                    .to_string()
                    .contains("terminal evidence could not be composed")
            );
            assert!(removed.source().is_some());
            assert!(removed.terminal_report().is_none());
            assert!(!removed_path.exists());

            let retained_owned = owned_fixture(parent.path());
            let retained_path = retained_owned.path().to_path_buf();
            let retained = finalize_owned_run_result_with_evidence::<()>(
                retained_owned,
                Err(before_report_failure()),
                &request(),
                refuse_cleanup,
                refuse_evidence,
            )
            .expect_err("cleanup and evidence refusals must remain path-free");

            assert!(matches!(retained, Error::EvidenceAfterFailure { .. }));
            assert_eq!(retained.class(), FailureClass::Repository);
            assert!(retained.source().is_some());
            assert!(retained.terminal_report().is_none());
            assert!(
                !retained
                    .to_string()
                    .contains(&retained_path.display().to_string())
            );
            assert!(retained_path.exists());
        }

        #[test]
        fn renders_rootless_evidence_refusal_without_implying_cleanup() {
            let primary = PrimaryFailure::from_error(Error::Directory {
                directory: "relative".to_owned(),
            })
            .expect("the directory refusal must become a primary");
            let error = Error::EvidenceAfterFailure {
                failure: Box::new(EvidenceAfterFailure {
                    primary,
                    evidence: evidence::Error::UnsupportedSchemaVersion {
                        version: "refused".to_owned(),
                    },
                    cleanup: EvidenceFailureCleanup::NotCreated,
                }),
            };

            assert_eq!(
                error.to_string(),
                "terminal evidence could not be composed before an invocation root existed: \
                 evidence schema version \"refused\" is not supported by this build"
            );
        }

        #[cfg(unix)]
        #[test]
        fn refuses_to_report_a_root_deleted_before_cleanup_refusal() {
            let parent = tempfile::tempdir().expect("the fixture parent must exist");
            let owned = owned_fixture(parent.path());
            let path = owned.path().to_path_buf();

            let error =
                finalize_owned_result_with(owned, Ok(()), Box::new(delete_then_refuse_cleanup))
                    .expect_err("an absent root cannot become retained evidence");

            assert_eq!(error.class(), FailureClass::Repository);
            assert_eq!(
                error.to_string(),
                "cleanup refused: entity not found, but the invocation-owned output root is \
                 absent"
            );
            assert!(error.terminal_report().is_none());
            assert!(matches!(&error, Error::CleanupUnverified { .. }));
            if let Error::CleanupUnverified { refusal, reason } = &error {
                assert_eq!(refusal.kind(), io::ErrorKind::NotFound);
                assert_eq!(reason, &CleanupRetentionReason::Missing);
            }
            assert!(!path.exists());
            assert!(!error.to_string().contains(&path.display().to_string()));
        }

        #[cfg(unix)]
        #[test]
        fn refuses_to_report_a_file_replacing_the_owned_root() {
            let parent = tempfile::tempdir().expect("the fixture parent must exist");
            let owned = owned_fixture(parent.path());
            let path = owned.path().to_path_buf();

            let error =
                finalize_owned_result_with(owned, Ok(()), Box::new(replace_then_refuse_cleanup))
                    .expect_err("a replacement file cannot become retained evidence");

            assert_eq!(error.class(), FailureClass::Repository);
            assert_eq!(
                error.to_string(),
                "cleanup refused: not a directory, but the invocation-owned output root is a \
                 regular file, not the retained directory"
            );
            assert!(error.terminal_report().is_none());
            assert!(matches!(&error, Error::CleanupUnverified { .. }));
            if let Error::CleanupUnverified { refusal, reason } = &error {
                assert_eq!(refusal.kind(), io::ErrorKind::NotADirectory);
                assert_eq!(
                    reason,
                    &CleanupRetentionReason::WrongType {
                        actual: "regular file",
                    }
                );
            }
            assert_eq!(
                fs::read(&path).expect("the replacement must remain readable"),
                b"foreign replacement"
            );
            assert!(!error.to_string().contains(&path.display().to_string()));
            fs::remove_file(path).expect("the replacement fixture must be removable");
        }

        #[cfg(unix)]
        #[test]
        fn refuses_to_name_a_deleted_root_beside_a_primary_refusal() {
            let parent = tempfile::tempdir().expect("the fixture parent must exist");
            let owned = owned_fixture(parent.path());
            let path = owned.path().to_path_buf();
            let primary = Error::Preflight {
                source: snapshot::Error::Git {
                    source: command::Error::Spawn {
                        arguments: vec!["status".to_owned()],
                        detail: "the nested git witness refused".to_owned(),
                    },
                },
            };

            let error = finalize_owned_result_with::<()>(
                owned,
                Err(primary.clone()),
                Box::new(delete_then_refuse_cleanup),
            )
            .expect_err("neither refusal may name the deleted root");

            assert_eq!(error.class(), FailureClass::Repository);
            assert_eq!(
                error.to_string(),
                "the invocation failed and cleanup refused: entity not found; the \
                 invocation-owned output root is absent"
            );
            let source = error.source().expect("the primary must remain the source");
            assert_eq!(source.to_string(), primary.to_string());
            let outer: &dyn error::Error = &error;
            assert!(!ptr::eq(outer, source));
            assert!(source.source().is_none());
            assert_eq!(
                [error.to_string(), source.to_string()],
                [
                    "the invocation failed and cleanup refused: entity not found; the \
                     invocation-owned output root is absent"
                        .to_owned(),
                    "git status could not run: the nested git witness refused".to_owned(),
                ]
            );
            assert!(error.terminal_report().is_none());
            assert!(matches!(&error, Error::CleanupAfterUnverified { .. }));
            if let Error::CleanupAfterUnverified { failure } = &error {
                assert_eq!(failure.refusal().kind(), io::ErrorKind::NotFound);
                assert_eq!(failure.reason(), &CleanupRetentionReason::Missing);
                assert_eq!(failure.primary().class(), primary.class());
            }
            assert!(!error.to_string().contains(&path.display().to_string()));
            assert!(!path.exists());
        }

        #[cfg(unix)]
        #[test]
        fn preserves_a_planned_value_beside_unverified_cleanup() {
            let parent = tempfile::tempdir().expect("the fixture parent must exist");
            let owned = owned_fixture(parent.path());
            let path = owned.path().to_path_buf();

            let finalized = finalize_owned_run_result_with(
                owned,
                Ok("planned report inputs"),
                &request(),
                delete_then_refuse_cleanup,
            )
            .expect("planned inputs must survive path-free cleanup refusal");

            assert_eq!(finalized.value, "planned report inputs");
            assert!(matches!(
                finalized.cleanup,
                CleanupEvidence::Unverified {
                    reason: CleanupRetentionReason::Missing,
                    ..
                }
            ));
            assert!(!path.exists());
        }

        #[test]
        fn retains_a_precompletion_refusal_when_cleanup_also_refuses() {
            let parent = tempfile::tempdir().expect("the fixture parent must exist");
            let owned = owned_fixture(parent.path());
            let path = owned.path().to_path_buf();
            let primary = Error::Preflight {
                source: snapshot::Error::Git {
                    source: command::Error::Spawn {
                        arguments: vec!["status".to_owned()],
                        detail: "the nested git witness refused".to_owned(),
                    },
                },
            };

            let error = finalize_owned_result_with::<()>(
                owned,
                Err(primary.clone()),
                Box::new(refuse_cleanup),
            )
            .expect_err("both refusals must be retained");

            assert_eq!(error.class(), FailureClass::Repository);
            assert_eq!(
                error.to_string(),
                format!(
                    "the invocation failed and its output root {} also could not be removed: \
                     the cleanup witness refused removal",
                    path.display()
                )
            );
            let source = error.source().expect("the primary must remain the source");
            assert_eq!(source.to_string(), primary.to_string());
            let outer: &dyn error::Error = &error;
            assert!(!ptr::eq(outer, source));
            assert!(source.source().is_none());
            let reporter_chain = [error.to_string(), source.to_string()];
            assert_eq!(
                reporter_chain,
                [
                    format!(
                        "the invocation failed and its output root {} also could not be removed: \
                         the cleanup witness refused removal",
                        path.display()
                    ),
                    "git status could not run: the nested git witness refused".to_owned(),
                ]
            );
            if let Error::CleanupAfterFailure { failure } = &error {
                assert_eq!(failure.path(), path);
                assert_eq!(failure.detail(), "the cleanup witness refused removal");
                assert_eq!(failure.primary().class(), primary.class());
                assert_eq!(failure.primary().to_string(), primary.to_string());
            }
            assert!(matches!(error, Error::CleanupAfterFailure { .. }));
            assert!(
                path.exists(),
                "the refused root must remain at its exact path"
            );
        }

        #[test]
        fn combines_a_retained_path_construction_refusal_with_cleanup() {
            let error = finalized_result(
                PathBuf::from("relative"),
                Ok(()),
                CleanupAttempt::Refused {
                    source: io::Error::new(io::ErrorKind::PermissionDenied, "denied"),
                    retention: Ok(()),
                },
            )
            .expect_err("a relative retained root must fail closed");

            let failure = error
                .cleanup_failure()
                .expect("the retained-path refusal must remain combined");
            assert_eq!(failure.path(), PathBuf::from("relative"));
            assert_eq!(failure.detail(), "denied");
            assert_eq!(failure.primary().class(), FailureClass::Repository);
            assert_eq!(
                failure.primary().to_string(),
                "the directory relative is not a usable absolute path"
            );
            assert!(error.terminal_report().is_none());
        }

        #[test]
        fn attaches_a_retained_cleanup_refusal_to_the_terminal_report() {
            let parent = tempfile::tempdir().expect("the fixture parent must exist");
            let owned = owned_fixture(parent.path());
            let path = owned.path().to_path_buf();
            let finalized = finalize_owned_result_with(owned, Ok(()), Box::new(refuse_cleanup))
                .expect("cleanup refusal must retain terminal inputs");
            let report = Report {
                events: "terminal evidence\n".to_owned(),
                summary: "terminal summary\n".to_owned(),
                status: ExitStatus::Success,
            };

            let error = finalize_terminal_report(
                finalized.cleanup,
                RenderedRun {
                    report,
                    execution: None,
                    postflight: None,
                },
            )
            .expect_err("retained cleanup must fail with terminal evidence");

            assert!(matches!(&error, Error::Cleanup { path: actual, .. } if actual == &path));
            let terminal = error
                .terminal_report()
                .expect("cleanup refusal must expose terminal evidence");
            assert_eq!(terminal.events, "terminal evidence\n");
            assert_eq!(terminal.summary, "terminal summary\n");
            assert_eq!(
                terminal.status,
                ExitStatus::Failed(FailureClass::Repository)
            );
        }

        #[test]
        fn retains_execution_and_postflight_refusals_beside_one_terminal_report() {
            let recorded = ObjectId::parse("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
                .expect("the recorded object ID must parse");
            let found = ObjectId::parse("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
                .expect("the found object ID must parse");
            let execution = PrimaryFailure::from_error(Error::CoverageReports {
                source: RunnerFailure::new(
                    FailureClass::Internal,
                    "coverage report collection refused",
                ),
            })
            .expect("a report-collection refusal is a primary failure");
            let postflight = postflight::Error::Stale {
                drift: postflight::Drift::Head { recorded, found },
            };
            let report = Report {
                events: "combined V4 evidence\n".to_owned(),
                summary: "terminal summary\n".to_owned(),
                status: ExitStatus::Failed(FailureClass::Repository),
            };

            let error = finalize_terminal_report(
                CleanupEvidence::Removed {
                    path: PathBuf::from("/removed"),
                },
                RenderedRun {
                    report,
                    execution: Some(execution.clone()),
                    postflight: Some(postflight.clone()),
                },
            )
            .expect_err("both post-plan refusals must survive successful cleanup");

            assert!(matches!(&error, Error::ReportedRunFailure { .. }));
            let Error::ReportedRunFailure { failure } = &error else {
                return;
            };
            assert_eq!(failure.execution.as_ref(), Some(&execution));
            assert_eq!(failure.postflight.as_ref(), Some(&postflight));
            assert_eq!(failure.class(), FailureClass::Repository);
            assert_eq!(failure.report().events, "combined V4 evidence\n");
            assert_eq!(error.terminal_report(), Some(failure.report()));
            assert!(
                error
                    .to_string()
                    .contains("a recorded input drifted during the invocation")
            );

            let execution_only = Error::ReportedRunFailure {
                failure: Box::new(ReportedRunFailure {
                    execution: Some(execution),
                    postflight: None,
                    report: failure.report().clone(),
                }),
            };
            assert_eq!(execution_only.class(), FailureClass::Internal);
            assert_eq!(
                execution_only.to_string(),
                "coverage report collection refused"
            );

            let missing_cause = Error::ReportedRunFailure {
                failure: Box::new(ReportedRunFailure {
                    execution: None,
                    postflight: None,
                    report: failure.report().clone(),
                }),
            };
            assert_eq!(missing_cause.class(), FailureClass::Internal);
            assert_eq!(
                missing_cause.to_string(),
                "the planned invocation failed without a cause"
            );
        }

        #[test]
        fn retains_terminal_evidence_when_cleanup_retention_is_unverified() {
            let refusal_source =
                io::Error::new(io::ErrorKind::NotFound, "the cleanup root disappeared");
            let report = Report {
                events: "path-free V4 evidence\n".to_owned(),
                summary: "terminal summary\n".to_owned(),
                status: ExitStatus::Success,
            };

            let error = finalize_terminal_report(
                CleanupEvidence::Unverified {
                    refusal: CleanupRefusal::from_error(&refusal_source),
                    reason: CleanupRetentionReason::Missing,
                },
                RenderedRun {
                    report,
                    execution: None,
                    postflight: None,
                },
            )
            .expect_err("unverified cleanup must retain path-free terminal evidence");

            assert!(matches!(
                &error,
                Error::CleanupUnverifiedReported {
                    reason: CleanupRetentionReason::Missing,
                    ..
                }
            ));
            assert_eq!(error.class(), FailureClass::Repository);
            assert_eq!(
                error.to_string(),
                "cleanup refused: entity not found, but the invocation-owned output root is absent"
            );
            let terminal = error
                .terminal_report()
                .expect("unverified cleanup must expose its terminal evidence");
            assert_eq!(terminal.events, "path-free V4 evidence\n");
            assert_eq!(
                terminal.status,
                ExitStatus::Failed(FailureClass::Repository)
            );
        }

        #[test]
        fn returns_the_success_only_after_one_successful_cleanup() {
            let parent = tempfile::tempdir().expect("the fixture parent must exist");
            let owned = owned_fixture(parent.path());
            let path = owned.path().to_path_buf();
            let calls = Cell::<u8>::new(0);

            let finalized = finalize_owned_result_with(
                owned,
                Ok("report"),
                Box::new(|root| {
                    assert_eq!(calls.replace(1), 0);
                    root.close()
                }),
            )
            .expect("successful phases and cleanup must finalize");

            assert_eq!(finalized.value, "report");
            let removed = finalized
                .cleanup
                .into_removed()
                .expect("successful cleanup must record a removed root");
            assert_eq!(removed, path);
            assert_eq!(calls.get(), 1);
            assert!(
                !path.exists(),
                "the successful cleanup must remove the root"
            );
            assert!(matches!(
                CleanupEvidence::Removed { path }.into_retained(),
                Err(CleanupEvidence::Removed { .. })
            ));
        }

        #[test]
        fn returns_the_primary_only_after_one_successful_cleanup() {
            let parent = tempfile::tempdir().expect("the fixture parent must exist");
            let owned = owned_fixture(parent.path());
            let path = owned.path().to_path_buf();
            let calls = Cell::<u8>::new(0);
            let primary = Error::Directory {
                directory: "relative".to_owned(),
            };

            let error = finalize_owned_result_with::<()>(
                owned,
                Err(primary.clone()),
                Box::new(|root| {
                    assert_eq!(calls.replace(1), 0);
                    root.close()
                }),
            )
            .expect_err("the primary refusal must survive successful cleanup");

            assert_eq!(error, primary);
            assert_eq!(calls.get(), 1);
            assert!(
                !path.exists(),
                "the successful cleanup must remove the root"
            );
        }

        #[test]
        fn refuses_to_nest_cleanup_failures() {
            let recursive = Error::CleanupAfterFailure {
                failure: Box::new(CleanupAfterFailure {
                    path: "/owned/first".into(),
                    detail: "first cleanup refused".to_owned(),
                    primary: PrimaryFailure::from_error(Error::Directory {
                        directory: "relative".to_owned(),
                    })
                    .expect("a directory refusal can precede cleanup"),
                }),
            };
            let primaries = [
                Error::Cleanup {
                    path: "/owned/cleanup".into(),
                    detail: "cleanup refused".to_owned(),
                    report: Box::new(Report {
                        events: String::new(),
                        summary: String::new(),
                        status: ExitStatus::Failed(FailureClass::Repository),
                    }),
                },
                recursive,
            ];

            for primary in primaries {
                let parent = tempfile::tempdir().expect("the fixture parent must exist");
                let owned = owned_fixture(parent.path());

                let error = finalize_owned_result_with::<()>(
                    owned,
                    Err(primary.clone()),
                    Box::new(refuse_cleanup),
                )
                .expect_err("cleanup failures must not nest recursively");

                assert_eq!(error, primary);

                let unverified = cleanup_after_unverified_failure(
                    CleanupRefusal::from_error(&io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "refused",
                    )),
                    CleanupRetentionReason::Missing,
                    primary.clone(),
                );
                assert_eq!(unverified, primary);
            }
        }

        #[test]
        fn permits_rendering_only_after_cleanup_refuses() {
            let parent = tempfile::tempdir().expect("the fixture parent must exist");
            let owned = owned_fixture(parent.path());
            let cleanup_complete = Cell::new(false);

            let finalized = finalize_owned_result_with(
                owned,
                Ok(()),
                Box::new(|root| {
                    cleanup_complete.set(true);
                    refuse_cleanup(root)
                }),
            )
            .expect("a cleanup-only refusal must retain the completed value");

            assert!(cleanup_complete.get());
            assert!(finalized.cleanup.removed_path().is_none());
            assert!(matches!(
                finalized.cleanup.into_removed(),
                Err(CleanupEvidence::Retained(_))
            ));
        }
    }

    mod terminalize {
        use crate::evidence::RunTermination;
        use crate::failure::{ExitStatus, FailureClass};
        use crate::pipeline::{
            finalize_owned_result, finalize_owned_result_with, owned_root,
            status_after_termination, terminal_termination, terminalize,
        };
        use crate::process::{Cancellation, materialize_cancellation_poison};
        use std::fs;
        use std::io;

        /// Retains one owned root while reporting a cleanup refusal.
        fn refuse_cleanup(root: tempfile::TempDir) -> io::Result<()> {
            drop(root.keep());
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "terminal cleanup refused",
            ))
        }

        #[test]
        fn maps_the_closed_cancellation_states_without_relabeling_fail_fast() {
            let open = Cancellation::new();
            let fail_fast = Cancellation::new();
            fail_fast.request();
            let interrupted = Cancellation::new();
            interrupted.interrupt();
            let upgraded = Cancellation::new();
            upgraded.request();
            upgraded.interrupt();

            assert_eq!(
                [
                    terminal_termination(&open),
                    terminal_termination(&fail_fast),
                    terminal_termination(&interrupted),
                    terminal_termination(&upgraded),
                ],
                [
                    RunTermination::Completed,
                    RunTermination::Completed,
                    RunTermination::Interrupted,
                    RunTermination::Interrupted,
                ]
            );
        }

        #[test]
        fn indeterminate_termination_fails_closed() {
            let passed = ExitStatus::Success;

            assert_eq!(
                status_after_termination(passed, RunTermination::Completed),
                passed
            );
            assert_eq!(
                status_after_termination(passed, RunTermination::Interrupted),
                passed
            );
            assert_eq!(
                status_after_termination(passed, RunTermination::Indeterminate),
                ExitStatus::Failed(FailureClass::Internal)
            );
        }

        #[test]
        fn keeps_a_post_snapshot_interrupt_out_of_terminal_evidence() {
            let owned = owned_root().expect("the invocation root must build");
            let cancellation = Cancellation::new();
            let finalized = finalize_owned_result(owned, Ok("complete"))
                .expect("cleanup must complete before terminalization");

            let terminalized = terminalize(finalized, &cancellation);
            cancellation.interrupt();

            assert_eq!(terminalized.value, "complete");
            assert_eq!(terminalized.termination, RunTermination::Completed);
            let path = terminalized
                .cleanup
                .into_removed()
                .expect("successful cleanup must remain removed");
            assert!(!path.exists());
            assert!(cancellation.interrupted());
        }

        #[test]
        fn refuses_poisoned_terminalization_only_after_cleanup() {
            let owned = owned_root().expect("the invocation root must build");
            let cancellation = Cancellation::new();
            materialize_cancellation_poison(&cancellation);
            let finalized = finalize_owned_result(owned, Ok(()))
                .expect("cleanup must complete before terminalization");
            let removed = finalized
                .cleanup
                .removed_path()
                .expect("successful cleanup must remain removed")
                .to_path_buf();

            let terminalized = terminalize(finalized, &cancellation);

            assert_eq!(terminalized.termination, RunTermination::Indeterminate);
            terminalized
                .cleanup
                .into_removed()
                .expect("poisoned cancellation must preserve removed cleanup");
            assert!(!removed.exists());
        }

        #[test]
        fn keeps_a_post_snapshot_interrupt_out_of_retained_evidence() {
            let owned = owned_root().expect("the invocation root must build");
            let path = owned.path().to_path_buf();
            let cancellation = Cancellation::new();
            let finalized =
                finalize_owned_result_with(owned, Ok("complete"), Box::new(refuse_cleanup))
                    .expect("the retained value must remain terminalizable");

            let terminalized = terminalize(finalized, &cancellation);
            cancellation.interrupt();

            assert_eq!(terminalized.value, "complete");
            assert_eq!(terminalized.termination, RunTermination::Completed);
            let refusal = terminalized
                .cleanup
                .into_retained()
                .expect("cleanup refusal must remain retained");
            assert_eq!(refusal.path, path);
            assert!(cancellation.interrupted());
            fs::remove_dir_all(path).expect("the retained fixture root must be removable");
        }

        #[test]
        fn combines_poisoned_terminalization_with_retained_cleanup() {
            let owned = owned_root().expect("the invocation root must build");
            let path = owned.path().to_path_buf();
            let cancellation = Cancellation::new();
            materialize_cancellation_poison(&cancellation);
            let finalized = finalize_owned_result_with(owned, Ok(()), Box::new(refuse_cleanup))
                .expect("the retained value must reach terminalization");

            let terminalized = terminalize(finalized, &cancellation);

            assert_eq!(terminalized.termination, RunTermination::Indeterminate);
            let failure = terminalized
                .cleanup
                .into_retained()
                .expect("cleanup refusal must remain retained");
            assert_eq!(failure.path, path);
            assert_eq!(failure.detail, "terminal cleanup refused");
            fs::remove_dir_all(path).expect("the retained fixture root must be removable");
        }
    }

    use crate::model::task::JobLimit;
    use crate::pipeline::Request;
    use core::num::NonZeroUsize;

    /// Runs one generated full-pipeline contract through the real public API.
    pub(super) fn property_run(
        jobs: u8,
        fail_fast: bool,
        verbose: bool,
        alternate_body: bool,
    ) -> super::Report {
        let repo = run::witness();
        let body = if alternate_body {
            "    value.wrapping_add(value)"
        } else {
            CORRECT_CHANGE
        };
        run::write(&repo, &LIBRARY.replace(ORIGINAL_BODY, body));
        let mut request = run::request();
        request.jobs = JobLimit::new(
            NonZeroUsize::new(usize::from(jobs)).expect("generated jobs must be non-zero"),
        )
        .expect("generated jobs must fit the scheduler");
        request.fail_fast = fail_fast;
        request.verbose = verbose;
        run::run(&request, repo.path()).expect("the generated pipeline run must complete")
    }

    /// Runs both composable function-selection shapes through the public API.
    pub(super) fn property_function_runs(repeats: u8) -> [super::Report; 2] {
        let queries = vec!["double".to_owned(); usize::from(repeats)];
        let direct_repo = run::witness();
        let mut direct_request = run::request();
        direct_request.selector = None;
        direct_request.functions = queries.clone();
        let direct = run::run(&direct_request, direct_repo.path())
            .expect("the generated function-only run must complete");

        let combined_repo = run::witness();
        run::write(
            &combined_repo,
            &LIBRARY.replace(ORIGINAL_BODY, CORRECT_CHANGE),
        );
        let mut combined_request = run::request();
        combined_request.functions = queries;
        let combined = run::run(&combined_request, combined_repo.path())
            .expect("the generated changed-function run must complete");
        [direct, combined]
    }

    /// Runs exhaustive success and every selection-specific discovery refusal.
    pub(super) fn property_selection_runs(
        fail_fast: bool,
        verbose: bool,
    ) -> (super::Report, super::Error) {
        let configured = |mut request: Request| {
            request.fail_fast = fail_fast;
            request.verbose = verbose;
            request
        };

        let exhaustive_repo = run::witness();
        let exhaustive = run::run(
            &configured(Request {
                selector: None,
                all_functions: true,
                ..run::request()
            }),
            exhaustive_repo.path(),
        )
        .expect("the generated exhaustive run must complete");

        let unsupported_repo = run::packaged(MANIFEST, "pub fn caf\u{e9}() {}\n");
        let unsupported = run::run(
            &configured(Request {
                selector: None,
                all_functions: true,
                ..run::request()
            }),
            unsupported_repo.path(),
        )
        .expect_err("unsupported exhaustive current discovery must refuse");

        (exhaustive, unsupported)
    }
}

#[cfg(test)]
#[expect(
    clippy::inline_modules,
    reason = "property contracts stay inline with the production function they verify"
)]
mod proptests {

    mod nextest_runner {
        mod task_runner {
            mod run {
                use crate::failure::FailureClass;
                use crate::model::task::{
                    Capture, ExternalCommand, Observation, TaskFailure, TerminalState, Withheld,
                };
                use crate::pipeline::tests::nextest_runner::task_runner::run::freshness_fixture::{
                    RUN, TargetState, file_parent_fixture, fixture, fixture_in,
                };
                use crate::pipeline::tests::nextest_runner::task_runner::run::scoped_fixture::{
                    ScopedCase, fixture as scoped_fixture,
                };
                use crate::scheduler::TaskRunner;
                use proptest::collection::vec;
                use proptest::prelude::*;
                use std::fs;
                use std::io::ErrorKind;
                #[cfg(unix)]
                use std::os::unix::fs::symlink;
                use tempfile::Builder;

                /// The declared bound for preserved-byte property fixtures.
                const MAX_PAYLOAD_BYTES: usize = 128;

                /// All byte strings within the fixture's declared in-memory bound.
                fn payload_valid_broad() -> BoxedStrategy<Vec<u8>> {
                    vec(any::<u8>(), 0..=MAX_PAYLOAD_BYTES).boxed()
                }

                /// Empty payloads and strings immediately inside and at the fixture bound.
                fn payload_valid_biased() -> BoxedStrategy<Vec<u8>> {
                    prop_oneof![Just(Vec::new()), vec(any::<u8>(), 127..=MAX_PAYLOAD_BYTES)].boxed()
                }

                /// Payload bytes are unconstrained; invalid cases vary the target state.
                fn payload_valid() -> BoxedStrategy<Vec<u8>> {
                    prop_oneof![80 => payload_valid_biased(), 20 => payload_valid_broad()].boxed()
                }

                /// Fixture-only lowercase names of length 1..=16 bound path setup cost.
                ///
                /// Fresh cases vary the temporary root prefix while preserving planned
                /// task leaves. Link cases vary the exact stored missing-destination path.
                /// This raw fixture model does not restrict production path admission.
                fn fixture_name_valid() -> BoxedStrategy<String> {
                    prop_oneof![80 => "[a-z]|[a-z]{15,16}", 20 => "[a-z]{1,16}"].boxed()
                }

                proptest! {
                    #[test]
                    #[expect(clippy::expect_used, reason = "the explicit property assertions pin the task verdict and child count")]
                    fn runs_every_generated_fresh_target(name in fixture_name_valid()) {
                        let root = Builder::new().prefix(&format!("rti-fresh-{name}-")).tempdir()?;
                        let fixture = fixture_in(root, TargetState::Fresh, b"")?;
                        let target = &fixture.target;
                        let arguments = vec![
                            "nextest".to_owned(),
                            "run".to_owned(),
                            "--message-format".to_owned(),
                            "libtest-json-plus".to_owned(),
                            "--message-format-version".to_owned(),
                            "0.1".to_owned(),
                            "--ignore-default-filter".to_owned(),
                            "--no-fail-fast".to_owned(),
                            "-E".to_owned(),
                            "package(=alpha) & ((binary_id(=alpha) & test(=tests::double::doubles_two)))".to_owned(),
                            "--package".to_owned(),
                            "alpha".to_owned(),
                            "--config-file".to_owned(),
                            fixture.owned.join("rust-test-isolator-nextest.toml").to_string_lossy().into_owned(),
                            "--target-dir".to_owned(),
                            target.to_string_lossy().into_owned(),
                            "--target".to_owned(),
                            "x86_64-unknown-linux-gnu".to_owned(),
                            "--cargo-profile".to_owned(),
                            "test".to_owned(),
                            "--locked".to_owned(),
                        ];
                        let expected = TerminalState::Passed {
                            observation: Observation::captured(
                                Capture::new(RUN, 464).expect("fixed run capture"),
                                Capture::empty(),
                            )
                            .with_command(ExternalCommand::new("cargo".to_owned(), arguments)),
                        };
                        prop_assert!(!target.exists());

                        let result = TaskRunner::run(&fixture.runner, &fixture.selected, &fixture.cancellation);

                        prop_assert_eq!(result.expect("completed task"), expected);
                        prop_assert_eq!(*fixture.runner.executor.calls.lock().expect("calls"), 2);
                        prop_assert!(!target.exists());
                    }

                    #[test]
                    #[expect(clippy::expect_used, reason = "the explicit property assertions pin the task verdict and child count")]
                    fn preserves_generated_existing_target_refusal(bytes in payload_valid()) {
                        let fixture = fixture(TargetState::ExistingFile, &bytes)?;

                        let result = TaskRunner::run(&fixture.runner, &fixture.selected, &fixture.cancellation);

                        let failure = result.expect_err("existing target refused");
                        prop_assert_eq!(failure.class, FailureClass::Tooling);
                        prop_assert_eq!(failure.detail.to_string(), "task target already exists");
                        prop_assert_eq!(*fixture.runner.executor.calls.lock().expect("calls"), 0);
                        prop_assert_eq!(fs::read(&fixture.target)?, bytes);
                    }

                    #[test]
                    #[expect(clippy::expect_used, reason = "the explicit property assertions pin task admission and preserved payload")]
                    fn refuses_every_occupied_target_before_requested_cancellation(bytes in payload_valid()) {
                        let fixture = fixture(TargetState::ExistingFile, &bytes)?;
                        fixture.cancellation.request();

                        let result = TaskRunner::run(&fixture.runner, &fixture.selected, &fixture.cancellation);

                        let failure = result.expect_err("existing target refused");
                        prop_assert_eq!(failure.class, FailureClass::Tooling);
                        prop_assert_eq!(failure.detail.to_string(), "task target already exists");
                        prop_assert_eq!(*fixture.runner.executor.calls.lock().expect("calls"), 0);
                        prop_assert_eq!(fs::read(&fixture.target)?, bytes);
                    }

                    #[test]
                    #[expect(clippy::expect_used, reason = "the explicit property assertions pin the task verdict and child count")]
                    fn preserves_existing_directories_for_every_generated_payload(bytes in payload_valid()) {
                        let fixture = fixture(TargetState::ExistingDirectory, &bytes)?;

                        let result = TaskRunner::run(&fixture.runner, &fixture.selected, &fixture.cancellation);

                        let failure = result.expect_err("existing target refused");
                        prop_assert_eq!(failure.class, FailureClass::Tooling);
                        prop_assert_eq!(failure.detail.to_string(), "task target already exists");
                        prop_assert_eq!(*fixture.runner.executor.calls.lock().expect("calls"), 0);
                        prop_assert_eq!(fs::read(fixture.target.join("unrelated"))?, bytes);
                    }

                    #[test]
                    #[expect(clippy::expect_used, reason = "the explicit property assertions pin the task verdict and child count")]
                    fn preserves_every_file_parent_without_starting_a_child(bytes in payload_valid()) {
                        let fixture = file_parent_fixture(&bytes)?;
                        let source = fs::symlink_metadata(&fixture.target).expect_err("file parent");

                        let failure = TaskRunner::run(&fixture.runner, &fixture.selected, &fixture.cancellation).expect_err("target lookup refused");

                        prop_assert_eq!(source.kind(), ErrorKind::NotADirectory);
                        prop_assert_eq!(failure.class, FailureClass::Tooling);
                        prop_assert_eq!(failure.detail.to_string(), source.to_string());
                        prop_assert_eq!(*fixture.runner.executor.calls.lock().expect("calls"), 0);
                        prop_assert_eq!(fs::read(fixture.owned)?, bytes);
                    }
                }

                #[cfg(unix)]
                proptest! {
                    #[test]
                    #[expect(clippy::expect_used, reason = "the explicit property assertions pin the task refusal and preserved link target")]
                    fn preserves_every_dangling_symlink_without_starting_a_child(name in fixture_name_valid()) {
                        let fixture = fixture(TargetState::Fresh, b"")?;
                        let target = &fixture.target;
                        let missing = fixture.owned.join(format!("missing-{name}"));
                        symlink(&missing, target)?;
                        prop_assert!(!missing.exists());
                        prop_assert_eq!(&fs::read_link(target)?, &missing);

                        let result = TaskRunner::run(&fixture.runner, &fixture.selected, &fixture.cancellation);

                        let failure = result.expect_err("existing target refused");
                        prop_assert_eq!(failure.class, FailureClass::Tooling);
                        prop_assert_eq!(failure.detail.to_string(), "task target already exists");
                        prop_assert_eq!(*fixture.runner.executor.calls.lock().expect("calls"), 0);
                        prop_assert_eq!(&fs::read_link(target)?, &missing);
                        prop_assert!(!missing.exists());
                    }
                }

                proptest! {
                    #[test]
                    #[expect(clippy::expect_used, reason = "owning property assertions pin every arranged scoped terminal case and child request")]
                    fn preserves_scoped_task_transitions_for_generated_contract_leaves(reverse in any::<bool>(), package in "[a-z]{1,12}", leaf in "[a-z]{1,20}") {
                        let mut cases = [
                            ScopedCase::Passed,
                            ScopedCase::MissingRoot,
                            ScopedCase::Cancelled,
                            ScopedCase::SpawnFailed,
                            ScopedCase::MalformedList,
                            ScopedCase::FailedRun,
                        ];
                        if reverse {
                            cases.reverse();
                        }
                        for case in cases {
                            let fixture = scoped_fixture(case, &package, &leaf)?;

                            let result = TaskRunner::run(&fixture.runner, &fixture.selected, &fixture.cancellation);

                            let actual = match &result {
                                Ok(TerminalState::Passed { .. }) => Some(ScopedCase::Passed),
                                Ok(TerminalState::Withheld { reason: Withheld::Cancelled }) => Some(ScopedCase::Cancelled),
                                Ok(TerminalState::Failed { failure, .. }) => match failure {
                                    TaskFailure::RunnerFailure { .. } => Some(ScopedCase::MalformedList),
                                    TaskFailure::ChildExit { .. } => Some(ScopedCase::FailedRun),
                                    TaskFailure::ZeroTestsSelected
                                    | TaskFailure::SkippedRequiredTests { .. }
                                    | TaskFailure::UncoveredItems { .. }
                                    | TaskFailure::MutationFailures { .. } => None,
                                },
                                Err(failure) if failure.class == FailureClass::Internal
                                    && failure.detail.to_string().contains("owns no output root") => Some(ScopedCase::MissingRoot),
                                Err(failure) if failure.class == FailureClass::Tooling => Some(ScopedCase::SpawnFailed),
                                _ => None,
                            };
                            prop_assert_eq!(actual, Some(case), "{:?}", result);
                            let requests = fixture.runner.executor.requests.lock().expect("requests");
                            let expected = match case {
                                ScopedCase::MissingRoot | ScopedCase::Cancelled => 0,
                                ScopedCase::SpawnFailed | ScopedCase::MalformedList => 1,
                                ScopedCase::Passed | ScopedCase::FailedRun => 2,
                            };
                            prop_assert_eq!(requests.len(), expected);
                            for request in requests.iter() {
                                prop_assert_eq!(request.program.as_str(), "cargo");
                                prop_assert_eq!(request.directory.as_path(), fixture.workspace.as_path());
                                prop_assert!(!request.arguments.iter().any(|argument| argument == "--workspace"));
                                for pair in &fixture.argument_pairs {
                                    prop_assert!(request.arguments.windows(2).any(|arguments| arguments == pair));
                                }
                                prop_assert!(request.arguments.iter().any(|argument| argument == "--locked"));
                                let filter = request.arguments.windows(2)
                                    .find(|pair| pair.first().is_some_and(|argument| argument == "-E"))
                                    .and_then(|pair| pair.get(1)).expect("exact filter");
                                prop_assert!(fixture.filter_fragments.iter().all(|fragment| filter.contains(fragment)));
                                for pair in &fixture.environment_pairs {
                                    prop_assert!(request.environment.iter().any(|entry| entry == pair));
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    mod cleanup_retention_reason {
        mod from {
            mod owned_root_retention_error {
                use crate::pipeline::CleanupRetentionReason;
                use crate::process::OwnedRootRetentionError;
                #[cfg(unix)]
                use crate::process::artifact_mode_value;
                #[cfg(unix)]
                use core::ops::Range;
                use proptest::prelude::*;
                #[cfg(unix)]
                use rustix::fs::RawMode;

                #[cfg(unix)]
                proptest! {
                    #[test]
                    fn preserves_every_generated_refusal(
                        kind in Range::<u8> { start: 0, end: 6 },
                        expected_bits in any::<u16>(),
                        actual_bits in any::<u16>(),
                        detail in "[a-z ]{1,32}",
                    ) {
                        let expected_mode = RawMode::from(expected_bits & 0o7777);
                        let actual = RawMode::from(actual_bits & 0o7777);
                        let source = match kind {
                            0 => OwnedRootRetentionError::Missing,
                            1 => OwnedRootRetentionError::Replaced,
                            2 => OwnedRootRetentionError::WrongType {
                                actual: "regular file",
                            },
                            3 => OwnedRootRetentionError::WrongOwner {
                                expected: artifact_mode_value(expected_mode),
                                actual: artifact_mode_value(actual),
                            },
                            4 => OwnedRootRetentionError::WrongMode {
                                expected: expected_mode,
                                actual,
                            },
                            _ => OwnedRootRetentionError::Inspection {
                                detail: detail.clone(),
                            },
                        };

                        let converted = CleanupRetentionReason::from(source);

                        let expected_reason = match kind {
                            0 => CleanupRetentionReason::Missing,
                            1 => CleanupRetentionReason::Replaced,
                            2 => CleanupRetentionReason::WrongType {
                                actual: "regular file",
                            },
                            3 => CleanupRetentionReason::WrongOwner {
                                expected: artifact_mode_value(expected_mode),
                                actual: artifact_mode_value(actual),
                            },
                            4 => CleanupRetentionReason::WrongMode {
                                expected: artifact_mode_value(expected_mode),
                                actual: artifact_mode_value(actual),
                            },
                            _ => CleanupRetentionReason::Inspection { detail },
                        };
                        prop_assert_eq!(converted, expected_reason);
                    }
                }

                #[cfg(not(unix))]
                proptest! {
                    #[test]
                    fn preserves_the_only_generated_refusal(
                        source in Just(OwnedRootRetentionError::UnsupportedPlatform),
                    ) {
                        let converted = CleanupRetentionReason::from(source);

                        prop_assert_eq!(
                            converted,
                            CleanupRetentionReason::UnsupportedPlatform,
                        );
                    }
                }
            }
        }
    }

    mod from_dispatch {
        use crate::pipeline::tests::from_dispatch::{exercise, exercise_mode_attempt_passed};
        use proptest::prelude::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(1))]

            #[test]
            fn composes_every_dispatch_shape_for_every_generated_rotation(
                _rotate in any::<bool>(),
                detail in "[a-z]{1,8}",
            ) {
                exercise();
                exercise_mode_attempt_passed(&detail);
            }
        }
    }

    #[expect(
        clippy::expect_used,
        reason = "the property fixture materializes a statically valid one-job limit"
    )]
    mod current_directory_failure {
        use crate::cli::Mode;
        use crate::model::selection::{Error as SelectionError, MAX_FUNCTION_QUERY_BYTES};
        use crate::model::task::JobLimit;
        use crate::pipeline::tests::from_dispatch::exercise;
        use crate::pipeline::{Error, Request, current_directory_failure};
        use core::num::NonZeroUsize;
        use proptest::prelude::*;
        use std::io;

        const MIN_EXTRA: usize = 1;

        fn request(functions: Vec<String>) -> Request {
            Request {
                selector: None,
                functions,
                all_functions: false,
                mode: Mode::Test.into(),
                jobs: JobLimit::new(NonZeroUsize::MIN).expect("one job must be valid"),
                fail_fast: false,
                verbose: false,
            }
        }

        fn error_kind(case: u8) -> (io::ErrorKind, &'static str) {
            match case {
                0 => (io::ErrorKind::NotFound, "entity not found"),
                1 => (io::ErrorKind::PermissionDenied, "permission denied"),
                2 => (io::ErrorKind::AlreadyExists, "entity already exists"),
                _ => (io::ErrorKind::InvalidInput, "invalid input parameter"),
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(1))]

            #[test]
            fn covers_every_private_mode_summary_dispatch(_rotate in any::<bool>()) {
                exercise();
            }
        }

        proptest! {
            #[test]
            fn retains_every_generated_bounded_request(
                case in u8::MIN..4,
                function in "[a-z][a-z0-9_]{0,15}",
            ) {
                let request = request(vec![format!("module::{function}")]);
                let (kind, detail) = error_kind(case);

                let error = current_directory_failure(&request, kind);

                prop_assert_eq!(
                    error.to_string(),
                    format!("the current directory could not be read: {detail}")
                );
                prop_assert!(error.terminal_report().is_some());
            }

            #[test]
            fn refuses_every_generated_query_overflow_without_evidence(extra in MIN_EXTRA..=128) {
                let length = MAX_FUNCTION_QUERY_BYTES.wrapping_add(extra);
                let request = request(vec!["a".repeat(length)]);
                let expected_limit = u32::try_from(MAX_FUNCTION_QUERY_BYTES)
                    .expect("the configured query-byte limit must fit in u32");
                let expected_length = u64::try_from(length)
                    .expect("the generated overflowing query length must fit in u64");

                let error = current_directory_failure(&request, io::ErrorKind::NotFound);

                prop_assert!(matches!(
                    &error,
                    Error::Selection {
                        source: SelectionError::TooLong {
                            domain: "function query",
                            limit,
                            length: observed,
                        }
                    } if *limit == expected_limit && *observed == expected_length
                ), "an oversized request must retain the exact selection refusal");
                prop_assert!(error.terminal_report().is_none());
            }
        }
    }

    #[expect(
        clippy::expect_used,
        reason = "the property fixture materializes a statically valid one-job limit"
    )]
    mod run {
        use crate::cli::{Mode, Workflow};
        use crate::failure::{ExitStatus, FailureClass};
        use crate::model::selection::{Error as SelectionError, MAX_FUNCTION_QUERY_BYTES};
        use crate::model::task::JobLimit;
        #[cfg(unix)]
        use crate::pipeline::tests::run::property_combined_attempt_branches;
        #[cfg(unix)]
        use crate::pipeline::tests::run::property_combined_empty_selection;
        #[cfg(unix)]
        use crate::pipeline::tests::run::property_combined_render_failures;
        #[cfg(unix)]
        use crate::pipeline::tests::run::{
            exercise_completed_listing_path_refusal, exercise_listing_cancellation_causes,
            exercise_listing_cancellation_path_refusal, exercise_started_listing_cancellation,
        };
        #[cfg(unix)]
        use crate::pipeline::tests::run::{
            listing_failure_witness, mutation_request_with_jobs, run as stable_run,
        };
        use crate::pipeline::tests::{
            coverage_tool_versions::{exercise_combined_probe, exercise_coverage_probe_outcomes},
            from_dispatch::exercise_mode_attempt_passed,
            property_function_runs, property_run, property_selection_runs,
            run::exercise_listing_presentations,
            run::exercise_private_render_contract,
            run::property_contract_scenario_matrix,
        };
        use crate::pipeline::{
            Error, MutationSkip, Request, RunFailure, before_report_preflight,
            combined_selection_label, configuration_from, run, run_with_cleanup_and_root,
        };
        use crate::process::{Cancellation, ProcessExecutor};
        use crate::source::config::Activity;
        use crate::source::index::Index;
        use core::cell::Cell;
        use core::num::NonZeroUsize;
        use core::ops::Range;
        use proptest::collection::vec;
        use proptest::prelude::*;
        use std::path::Path;

        proptest! {
            #[test]
            fn preserves_each_generated_detail_for_every_ordinary_child_stage(detail in "[a-z]{1,12}") {
                use crate::evidence::PlanlessChildStage;
                use crate::pipeline::tests::run::ordinary_child_refusal_projection::{event, expected};
                use crate::pipeline::before_report_child;

                for (stage, label) in [
                    (PlanlessChildStage::Metadata, "metadata"),
                    (PlanlessChildStage::Probe, "probe"),
                    (PlanlessChildStage::ContractMapping, "contract_mapping"),
                ] {
                    let primary = Error::Tooling { detail: detail.clone() };
                    let expected = expected(label, &detail);

                    let failure = before_report_child(stage, primary);
                    let observed = event(&failure);

                    prop_assert_eq!(observed.get("failure"), Some(&expected));
                }
            }
        }

        proptest! {
            #[test]
            fn preserves_each_generated_payload_for_every_cause_and_lifecycle(payload in "[a-z]{0,12}") {
                use crate::pipeline::tests::run::child_cancellation_projection::{event, expected_request, expected_state, primary};
                use crate::pipeline::{PrePlanCancellationCause, before_report_probe};

                for (cause, label) in [
                    (PrePlanCancellationCause::FailFast, "fail_fast"),
                    (PrePlanCancellationCause::Interrupt, "interrupt"),
                    (PrePlanCancellationCause::Poisoned, "poisoned"),
                ] {
                    for reaped in [false, true] {
                        let primary = primary(cause, reaped, &payload);
                        let request = expected_request();
                        let state = expected_state(reaped, &payload);

                        let failure = before_report_probe(primary);
                        let observed = event(&failure);

                        prop_assert_eq!(observed.pointer("/failure/kind").and_then(serde_json::Value::as_str), Some("child_cancellation"));
                        prop_assert_eq!(observed.pointer("/failure/stage").and_then(serde_json::Value::as_str), Some("probe"));
                        prop_assert_eq!(observed.pointer("/failure/cause").and_then(serde_json::Value::as_str), Some(label));
                        prop_assert_eq!(observed.pointer("/failure/request"), Some(&request));
                        prop_assert_eq!(observed.pointer("/failure/state"), Some(&state));
                        prop_assert!(observed.pointer("/failure/children").is_none());
                    }
                }
            }
        }

        proptest! {
            #[test]
            fn scopes_each_generated_owner_or_legacy_workspace(name in prop::option::of("[a-z][a-z0-9_]{0,10}")) {
                use crate::model::function::PackageName;
                use crate::pipeline::{fixture_build_configuration, inventory_request};
                use std::path::Path;

                let package = name.as_deref().map(|owner| PackageName::parse(owner).expect("generated package"));

                let request = inventory_request(Path::new("/workspace"), Path::new("/owned"), &fixture_build_configuration(), package.as_ref());

                let actual = request.arguments.windows(2).filter(|pair| pair.first().is_some_and(|argument| argument == "--package")).map(|pair| pair.get(1).expect("argument pair").clone()).collect::<Vec<_>>();
                prop_assert_eq!(actual, name.into_iter().collect::<Vec<_>>());
                prop_assert_eq!(request.arguments.iter().any(|argument| argument == "--workspace"), package.is_none());
            }
        }

        proptest! {
            #[test]
            fn preserves_every_prior_owner_before_a_generated_later_refusal(
                prior_count in usize::MIN..4, failure_kind in u8::MIN..4,
            ) {
                use crate::pipeline::tests::helper_boundaries::{Replay, inventory_versions, success};
                use crate::model::function::PackageName;
                use crate::pipeline::{fixture_build_configuration, inventory_for_run};
                use crate::process::Cancellation;
                use std::collections::BTreeSet;
                use std::path::Path;
                use crate::pipeline::tests::helper_boundaries::child;
                use crate::model::task::FailedExit;
                use crate::process::{Completion, Error as ProcessError};
                use core::num::NonZeroU8;
                use crate::pipeline::tests::run::inventory_for_run::{document, event, package};

                let mut packages = (0..prior_count).map(|index| PackageName::parse(&format!("p{index}")).expect("owner")).collect::<Vec<_>>();
                packages.push(PackageName::parse("z").expect("last owner"));
                let mut answers = (0..prior_count).map(|index| Ok(success(&document(&format!("p{index}"))))).collect::<Vec<_>>();
                answers.push(match failure_kind {
                    0 => Ok(success("not inventory")),
                    1 => Ok(child("", 0, "runner failed", Completion::Failed { exit: FailedExit::Code { code: NonZeroU8::MIN } })),
                    2 => Err(ProcessError::Spawn { command: "cargo nextest list --package z".to_owned(), detail: "cannot start".to_owned() }),
                    _ => Ok(success(&if prior_count == 0 { "not inventory".to_owned() } else { document("p0") })),
                });
                let executor = Replay::new(answers);

                let failure = inventory_for_run(&executor, Path::new("/workspace"), Path::new("/owned"),
                    &inventory_versions(), &fixture_build_configuration(), &Cancellation::new(), packages.iter().collect::<BTreeSet<_>>())
                    .expect_err("the last owner must refuse");
                let observed = event(&failure);

                let completed = observed.pointer("/failure/children").and_then(serde_json::Value::as_array)
                    .map_or_else(Vec::new, |children| children.iter().map(package).map(str::to_owned).collect::<Vec<_>>());
                let mut expected = (0..prior_count).map(|index| format!("p{index}")).collect::<Vec<_>>();
                if failure_kind != 2 { expected.push("z".to_owned()); }
                prop_assert_eq!(completed, expected);
                prop_assert_eq!(observed.pointer("/failure/cause").and_then(serde_json::Value::as_str), Some("open"));
                if failure_kind == 3 && prior_count > 0 {
                    prop_assert!(observed.pointer("/failure/detail").and_then(serde_json::Value::as_str)
                        .expect("inventory refusal diagnostic").contains("duplicate test identity"));
                }
            }

            #[test]
            fn retains_each_reaped_cancelled_payload_beside_the_completed_owner(payload in "[a-z]{1,16}") {
                use crate::evidence::PlanlessChildStage;
                use crate::pipeline::before_report_child_after;
                use crate::process::Cancellation;
                use crate::pipeline::tests::run::inventory_for_run::{document, event, package, reaped_owner_cancellation};

                let cancellation = Cancellation::new();
                let (primary, prior) = reaped_owner_cancellation(&payload, &cancellation);
                let prior_output = document("alpha");

                let failure = before_report_child_after(
                    PlanlessChildStage::Probe, primary, Some(&prior),
                );
                let observed = event(&failure);

                prop_assert_eq!(observed.pointer("/failure/state/kind").and_then(serde_json::Value::as_str), Some("started_and_reaped"));
                prop_assert_eq!(observed.pointer("/failure/cause").and_then(serde_json::Value::as_str), Some("interrupt"));
                prop_assert_eq!(observed.pointer("/failure/state/child/stdout/retained").and_then(serde_json::Value::as_str), Some(payload.as_str()));
                prop_assert_eq!(observed.pointer("/failure/state/child/stderr/retained").and_then(serde_json::Value::as_str), Some("stopped"));
                prop_assert_eq!(observed.pointer("/failure/state/child/completion/exit").and_then(serde_json::Value::as_str), Some("exit code 1"));
                let children = observed.pointer("/failure/children").and_then(serde_json::Value::as_array).expect("prior owner");
                prop_assert_eq!(children.iter().map(package).collect::<Vec<_>>(), vec!["alpha"]);
                prop_assert_eq!(observed.pointer("/failure/children/0/child/stdout/retained").and_then(serde_json::Value::as_str), Some(prior_output.as_str()));
                prop_assert_eq!(observed.pointer("/failure/request/arguments").and_then(serde_json::Value::as_array)
                    .and_then(|arguments| arguments.last()).and_then(serde_json::Value::as_str), Some("beta"));
            }

            #[test]
            fn retains_each_generated_owner_before_exact_before_start_cancellation(owner in "[a-m][a-z]{0,6}") {
                use crate::pipeline::tests::helper_boundaries::{Replay, inventory_versions, success};
                use crate::model::function::PackageName;
                use crate::pipeline::{fixture_build_configuration, inventory_for_run};
                use crate::process::Cancellation;
                use std::collections::BTreeSet;
                use std::path::Path;
                use crate::pipeline::tests::run::inventory_for_run::{CancelAfterFirst, document, event, package};

                let alpha = PackageName::parse(&owner).expect("owner");
                let beta = PackageName::parse("z").expect("last owner");
                let cancellation = Cancellation::new();
                let executor = CancelAfterFirst::new(Replay::new(vec![Ok(success(&document(&owner)))]), &cancellation);

                let failure = inventory_for_run(&executor, Path::new("/workspace"), Path::new("/owned"),
                    &inventory_versions(), &fixture_build_configuration(), &cancellation, BTreeSet::from([&alpha, &beta]))
                    .expect_err("the second owner must not start");
                let observed = event(&failure);

                prop_assert_eq!(observed.pointer("/failure/kind").and_then(serde_json::Value::as_str), Some("child_cancellation"));
                prop_assert_eq!(observed.pointer("/failure/cause").and_then(serde_json::Value::as_str), Some("interrupt"));
                prop_assert_eq!(observed.pointer("/failure/state/kind").and_then(serde_json::Value::as_str), Some("before_start"));
                let children = observed.pointer("/failure/children").and_then(serde_json::Value::as_array).expect("prior owner");
                prop_assert_eq!(children.iter().map(package).collect::<Vec<_>>(), vec![owner.as_str()]);
            }
        }

        const MIN_JOBS: u8 = 1;
        const MIN_OVERFLOW: usize = 1;
        const MAX_JOBS: u8 = 2;
        const MIN_REPEATS: u8 = 1;
        const MAX_REPEATS: u8 = 5;
        #[cfg(unix)]
        const MIN_MUTATION_JOBS: usize = 1;
        #[cfg(unix)]
        const MAX_MUTATION_JOBS: usize = 2;

        fn request(functions: Vec<String>) -> Request {
            Request {
                selector: Some("HEAD".to_owned()),
                functions,
                all_functions: false,
                mode: Mode::Test.into(),
                jobs: JobLimit::new(NonZeroUsize::MIN).expect("one job must be valid"),
                fail_fast: false,
                verbose: false,
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(1))]

            #[test]
            fn mode_attempt_passed_preserves_generated_refusals(detail in "[a-z]{1,12}") {
                exercise_mode_attempt_passed(&detail);
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(ProptestConfig::with_cases(1))]

            #[test]
            fn renders_a_generated_empty_combined_run(documentation in "[a-z]{1,16}") {
                property_combined_empty_selection(&documentation);
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(ProptestConfig::with_cases(1))]

            #[test]
            fn renders_generated_combined_failures(fail_fast in any::<bool>()) {
                property_combined_render_failures(fail_fast);
            }
        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(ProptestConfig::with_cases(1))]

            #[test]
            fn preserves_generated_combined_attempt_refusals(
                fail_fast in any::<bool>(),
                verbose in any::<bool>(),
            ) {
                property_combined_attempt_branches(fail_fast, verbose);
            }
        }

        proptest! {
            #[test]
            fn preserves_generated_combined_selection_labels(
                selector in "[a-z]{1,16}",
                functions in vec("[a-z]{1,8}", 0..4),
            ) {
                let mut request = request(functions.clone());
                request.mode = Workflow::CoverageMutation;
                request.selector = Some(selector.clone());
                prop_assert_eq!(combined_selection_label(&request), selector);

                request.selector = None;
                prop_assert_eq!(
                    combined_selection_label(&request),
                    format!("{} function query(s)", functions.len())
                );

                request.all_functions = true;
                prop_assert_eq!(
                    combined_selection_label(&request),
                    "all current production functions"
                );
            }

            #[test]
            fn preserves_generated_combined_probe_outcomes(directory in "[a-z]{1,12}") {
                let path = format!("/workspace/{directory}");
                exercise_combined_probe(&path, None);
                exercise_combined_probe(&path, Some("cargo --version"));
                exercise_combined_probe(&path, Some("cargo mutants --version"));
            }

            #[test]
            fn preserves_each_generated_coverage_probe_refusal(directory in "[a-z]{1,12}") {
                exercise_coverage_probe_outcomes(&format!("/workspace/{directory}"));
            }

            #[test]
            fn run_failure_primary_preserves_generated_refusal_details(detail in "[a-z]{1,12}") {
                for source_proven in [false, true] {
                    let primary = Error::Tooling { detail: detail.clone() };
                    let failure = if source_proven {
                        before_report_preflight(primary)
                    } else {
                        RunFailure::Ordinary(primary)
                    };
                    prop_assert!(matches!(
                        failure.primary(),
                        Error::Tooling { detail: found } if found == &detail
                    ), "the refusal must retain its generated detail");
                }
            }

            #[test]
            fn run_failure_source_evidence_preserves_generated_origins(detail in "[a-z]{1,12}") {
                let ordinary = RunFailure::Ordinary(Error::Tooling {
                    detail: detail.clone(),
                });
                let sourced = before_report_preflight(Error::Tooling { detail });

                prop_assert!(ordinary.source_evidence().is_none());
                prop_assert!(sourced.source_evidence().is_some());
            }

            #[test]
            fn run_failure_into_primary_failure_preserves_generated_details(detail in "[a-z]{1,12}") {
                for source_proven in [false, true] {
                    let primary = Error::Tooling { detail: detail.clone() };
                    let failure = if source_proven {
                        before_report_preflight(primary)
                    } else {
                        RunFailure::Ordinary(primary)
                    };
                    let converted = failure.into_primary_failure()
                        .expect("generated tooling refusals must remain primary failures");

                    prop_assert_eq!(converted.class(), FailureClass::Tooling);
                    prop_assert!(converted.to_string().contains(&detail));
                }
            }

            #[test]
            fn mutation_skip_names_every_generated_order(
                rotate in Range::<usize> { start: 0, end: 4 }
            ) {
                let mut cases = [
                    (MutationSkip::CoverageFailed, "coverage_failed"),
                    (MutationSkip::Interrupted, "interrupted"),
                    (MutationSkip::InputDrift, "input_drift"),
                    (MutationSkip::SetupRefused, "mutation_refused"),
                ];
                cases.rotate_left(rotate);

                for (reason, expected) in cases {
                    prop_assert_eq!(reason.name(), expected);
                }
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(4))]

            #[test]
            #[cfg(unix)]
            fn preserves_generated_completed_listing_when_presentation_refuses(
                target_index in any::<u64>(),
                payload in "[A-Za-z0-9]{1,32}",
            ) {
                exercise_completed_listing_path_refusal(target_index, &payload);
            }

            #[test]
            #[cfg(unix)]
            fn preserves_generated_listing_cancellation_evidence(
                target_index in any::<u64>(),
                payload in "[A-Za-z0-9]{1,32}",
            ) {
                exercise_listing_cancellation_causes(target_index);
                exercise_started_listing_cancellation(&payload);
                exercise_listing_cancellation_path_refusal();
            }

            #[test]
            fn verifies_equivalent_changes_across_run_options(
                jobs in MIN_JOBS..=MAX_JOBS,
                fail_fast in any::<bool>(),
                verbose in any::<bool>(),
                alternate_body in any::<bool>(),
            ) {
                exercise_private_render_contract();
                let report = property_run(jobs, fail_fast, verbose, alternate_body);

                prop_assert_eq!(report.status, ExitStatus::Success);
                prop_assert!(report.events.contains("\"verdict\":\"passed\""));
                prop_assert!(report.events.contains("\"termination\":\"completed\""));
            }

            #[test]
            fn preserves_exhaustive_and_refused_selection_paths(
                fail_fast in any::<bool>(),
                verbose in any::<bool>(),
            ) {
                let (exhaustive, refusal) = property_selection_runs(fail_fast, verbose);

                prop_assert_eq!(exhaustive.status, ExitStatus::Success);
                prop_assert!(exhaustive.events.contains("\"kind\":\"all-functions\""));
                prop_assert!(refusal.to_string().contains("unsupported production function"));
                let report = refusal
                    .terminal_report()
                    .expect("the generated exhaustive refusal must retain evidence");
                prop_assert!(report.events.contains("\"kind\":\"all-functions\""));
            }

            #[test]
            fn every_reported_test_atom_remains_inactive_for_production_discovery(
                repeats in MIN_REPEATS..MAX_REPEATS,
                suffix in "[a-z][a-z0-9]{0,12}",
            ) {
                let feature = format!("feature_{suffix}");
                let custom = format!("custom_{suffix}");
                let output = format!(
                    "debug_assertions\n{}unix\ntarget_os=\"linux\"\nfeature=\"{feature}\"\n\
                     custom_key=\"{custom}\"\n",
                    "test\n".repeat(usize::from(repeats)),
                );
                let configuration = configuration_from(&output);
                prop_assert_eq!(configuration.name_activity("test"), Activity::Inactive);
                prop_assert_eq!(
                    configuration.pair_activity("target_os", "linux"),
                    Activity::Active,
                );
                prop_assert_eq!(
                    configuration.pair_activity("feature", &feature),
                    Activity::Active,
                );
                prop_assert_eq!(
                    configuration.pair_activity("custom_key", &custom),
                    Activity::Unknown,
                );

                let source = format!(
                    "struct Owner;\n#[cfg(test)]\nimpl Owner {{ pub fn fixture_{suffix}(&self) {{}} }}\n"
                );
                let Ok(index) = Index::parse(&source, &configuration) else {
                    return Err(TestCaseError::fail(
                        "the generated test-only impl must parse",
                    ));
                };
                let functions = index.functions();
                prop_assert_eq!(functions.len(), 1);
                let Some(function) = functions.first() else {
                    return Err(TestCaseError::fail(
                        "the generated inactive method must remain classified",
                    ));
                };
                prop_assert_eq!(function.activity, Activity::Inactive);
            }

            #[test]
            fn verifies_both_function_selection_shapes_and_normalizes_duplicates(
                repeats in MIN_REPEATS..MAX_REPEATS,
            ) {
                let [direct, combined] = property_function_runs(repeats);

                prop_assert_eq!(direct.status, ExitStatus::Success);
                prop_assert_eq!(combined.status, ExitStatus::Success);
                prop_assert!(direct.events.contains("\"kind\":\"functions\""));
                prop_assert!(combined.events.contains("\"kind\":\"changed-functions\""));
                prop_assert_eq!(direct.events.matches("\"original\":\"double\"").count(), 2);
                prop_assert_eq!(combined.events.matches("\"original\":\"double\"").count(), 2);
            }

            #[test]
            fn refuses_every_generated_unbounded_request_before_root_creation(
                extra in MIN_OVERFLOW..=128,
            ) {
                let length = MAX_FUNCTION_QUERY_BYTES.wrapping_add(extra);
                let request = request(vec!["a".repeat(length)]);
                let expected_limit = u32::try_from(MAX_FUNCTION_QUERY_BYTES)
                    .expect("the configured query-byte limit must fit in u32");
                let expected_length = u64::try_from(length)
                    .expect("the generated overflowing query length must fit in u64");

                let result = run(&request, Path::new("/unused"));

                prop_assert!(matches!(
                    result,
                    Err(Error::Selection {
                        source: SelectionError::TooLong {
                            domain: "function query",
                            limit,
                            length: observed,
                        }
                    }) if limit == expected_limit && observed == expected_length
                ), "an oversized request must refuse before root creation");
            }

            #[test]
            fn reports_every_generated_owned_root_refusal_without_cleanup(
                detail in "[a-z][a-z ]{0,31}",
            ) {
                let request = request(Vec::new());
                let cleanup_called = Cell::new(false);

                let result = run_with_cleanup_and_root(
                    ProcessExecutor,
                    &request,
                    Path::new("/workspace"),
                    &Cancellation::new(),
                    Box::new(|_root| {
                        cleanup_called.set(true);
                        Ok(())
                    }),
                    Err(Error::OwnedRoot {
                        detail: detail.clone(),
                    }),
                );
                let error = result.err();

                prop_assert_eq!(
                    error.as_ref().map(ToString::to_string),
                    Some(format!(
                        "the invocation-owned output root could not be created: {detail}"
                    ))
                );
                prop_assert!(!cleanup_called.get());
                prop_assert!(
                    error
                        .as_ref()
                        .and_then(Error::terminal_report)
                        .is_some()
                );
            }

        }

        #[cfg(unix)]
        proptest! {
            #![proptest_config(ProptestConfig::with_cases(1))]

            #[test]
            fn presents_initial_listing_refusal_for_generated_job_limits(
                jobs in MIN_MUTATION_JOBS..=MAX_MUTATION_JOBS,
            ) {
                let (repo, expected) = listing_failure_witness(1);

                let result = stable_run(&mutation_request_with_jobs(jobs), repo.path());

                let error = result.expect_err("the generated initial listing must refuse");
                let report = error
                    .terminal_report()
                    .expect("the initial listing refusal must retain terminal evidence");

                prop_assert!(report.events.contains(expected), "{}", report.events);
            }

            #[test]
            fn presents_global_listing_refusal_for_generated_job_limits(
                jobs in MIN_MUTATION_JOBS..=MAX_MUTATION_JOBS,
            ) {
                let (repo, expected) = listing_failure_witness(2);

                let result = stable_run(&mutation_request_with_jobs(jobs), repo.path());

                let error = result.expect_err("the generated global listing must refuse");
                let report = error
                    .terminal_report()
                    .expect("the global listing refusal must retain terminal evidence");

                prop_assert!(report.events.contains(expected), "{}", report.events);
            }

            #[test]
            fn presents_target_listing_refusal_for_generated_job_limits(
                jobs in MIN_MUTATION_JOBS..=MAX_MUTATION_JOBS,
            ) {
                let (repo, expected) = listing_failure_witness(3);

                let result = stable_run(&mutation_request_with_jobs(jobs), repo.path());

                let error = result.expect_err("the generated target listing must refuse");
                let report = error
                    .terminal_report()
                    .expect("the target listing refusal must retain terminal evidence");

                prop_assert!(report.events.contains(expected), "{}", report.events);
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(1))]

            #[test]
            fn preserves_every_generated_listing_kind(index in any::<u64>()) {
                exercise_listing_presentations(index);
            }

            #[test]
            fn preserves_every_source_proven_private_stage(start in any::<usize>()) {
                let executed = property_contract_scenario_matrix(start);
                #[cfg(unix)]
                let expected = (4, 4);
                #[cfg(not(unix))]
                let expected = (4, 3);

                prop_assert_eq!(executed, expected);
            }
        }
    }
}
