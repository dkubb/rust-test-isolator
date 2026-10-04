//! Exact cargo-mutants listing projection.

#![expect(clippy::implicit_return, reason = "the adapter uses expression tails")]
#![expect(clippy::question_mark_used, reason = "fallible model construction")]
#![allow(clippy::missing_docs_in_private_items, reason = "raw pinned schema")]
#![expect(clippy::std_instead_of_alloc, reason = "the crate always links std")]
#![expect(
    clippy::arbitrary_source_item_ordering,
    clippy::pattern_type_mismatch,
    clippy::single_call_fn,
    reason = "items follow the pinned schema; private raw names are self-describing"
)]

use crate::adapters::nextest;
use crate::contracts::selection::{self, IGNORE_DEFAULT_FILTER};
use crate::coverage::TargetSpan;
use crate::dependency_seed::Artifacts;
use crate::failure::FailureClass;
use crate::git::blob::{self, TreeSources};
use crate::model::contract::TestId;
use crate::model::function::{FunctionKey, Identifier, PackageName, TargetFunction};
use crate::model::mutation::MutationCandidate;
use crate::model::repository::{
    AbsolutePath, BuildConfiguration, InvocationArtifactPath, ObjectId, RepositoryPath,
};
use crate::model::task::{
    Diagnostic, ExternalCommand, FailedExit, MutationApplicability, MutationEvidence,
    MutationFailure, MutationFailureKind, MutationFailures, Observation, SourceLocation,
    SourcePosition, Task, TaskFailure, TaskId, TaskOutcome, TaskScope, TerminalState, Withheld,
};
use crate::plan::{MutationPlan, task_root_digest, task_root_name};
#[cfg(test)]
use crate::process::default_execute_artifact_cancellable;
use crate::process::{
    self, ArtifactCancellation, ArtifactCancellationEvidence, ArtifactExecutor, ArtifactRequest,
    ArtifactResult, Cancellation, CancellationCause, CancellationSnapshot, ChildExecution,
    ChildRequest, ChildResult, Completion, GeneratedArtifactCancellation, GeneratedArtifactRequest,
    GeneratedArtifactResult, OwnedArtifactPath, PartialArtifact, ProcessArtifactExecutor,
    StdoutCapture, cargo_environment,
};
use crate::scheduler::{RunnerFailure, TaskRunner, run_all_with_cancellation};
use core::error;
use core::fmt;
use core::iter::once;
use core::mem;
use core::num::NonZeroU64;
use serde::{Deserialize, Deserializer};
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// The program every cargo-mutants invocation runs through.
pub const PROGRAM: &str = "cargo";

/// The stable toolchain whose exact rustc report planning accepted.
pub const STABLE_TOOLCHAIN: &str = "1.98.1";

/// The explicit per-mutant test budget proven by the Stage 0 fixture.
pub const MUTANT_TIMEOUT_SECONDS: u16 = 120;

/// The fixed cargo-mutants concurrency inside each scheduled mutation task.
const INNER_JOB_LIMIT: &str = "1";

/// The common cargo-mutants axes every listing and execution reproduces.
fn cargo_mutants_arguments(configuration: &BuildConfiguration) -> Vec<String> {
    vec![
        "mutants".to_owned(),
        "--no-config".to_owned(),
        "--profile".to_owned(),
        configuration.profile.name().to_owned(),
        format!("--cargo-arg=--target={}", configuration.target),
        "--cargo-arg=--locked".to_owned(),
    ]
}

/// The complete-output limit for each cargo-mutants listing.
pub const LISTING_ARTIFACT_LIMIT_BYTES: u64 = 16 * 1024 * 1024;

/// The statically non-zero listing-artifact allowance.
const LISTING_ARTIFACT_LIMIT: NonZeroU64 = {
    let Some(limit) = NonZeroU64::new(LISTING_ARTIFACT_LIMIT_BYTES) else {
        panic!("the listing artifact limit must be non-zero");
    };
    limit
};

/// The invocation-wide allowance shared by all mutation listings.
pub const LISTING_AGGREGATE_LIMIT_BYTES: u64 = 64 * 1024 * 1024;

/// The complete-output limit for one mutation outcome document.
const OUTCOME_ARTIFACT_LIMIT_BYTES: u64 = 16 * 1024 * 1024;

/// The statically non-zero outcome-document allowance.
const OUTCOME_ARTIFACT_LIMIT: NonZeroU64 = {
    let Some(limit) = NonZeroU64::new(OUTCOME_ARTIFACT_LIMIT_BYTES) else {
        panic!("the outcome artifact limit must be non-zero");
    };
    limit
};

/// The environment variable that pins the proven stable toolchain.
pub const TOOLCHAIN_VARIABLE: &str = "RUSTUP_TOOLCHAIN";

/// Why one mutation listing child stopped.
#[expect(
    clippy::exhaustive_enums,
    reason = "listing cancellation is closed by the invocation authority"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListingCancellationCause {
    /// Fail-fast cancellation closed listing admission.
    FailFast,
    /// Caller interruption closed listing admission.
    Interrupt,
    /// Cancellation poison forced fail-closed listing admission.
    Poisoned,
}

impl fmt::Display for ListingCancellationCause {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FailFast => write!(f, "fail-fast cancellation"),
            Self::Interrupt => write!(f, "interruption"),
            Self::Poisoned => write!(f, "poisoned cancellation authority"),
        }
    }
}

/// Exact shared evidence from one cancelled mutation listing child.
///
/// Clones share one affine process carrier. Public callers can inspect the
/// request, optional reaped child, partial coordinates, and finalized budget
/// charge without gaining descriptor, root-token, or construction authority.
#[derive(Debug, Clone)]
pub struct ListingCancellation {
    /// The deterministic listing phase that owned this request.
    kind: ListingKind,
    /// The exact cause observed immediately after lifecycle finalization.
    cause: ListingCancellationCause,
    /// The sole process-owned streamed cancellation evidence.
    evidence: Arc<ArtifactCancellation>,
}

/// Exact evidence from one completed listing whose later projection refused.
///
/// Construction stays inside this adapter so callers cannot pair a request,
/// completed artifact, listing phase, and later cause that did not arise from
/// the same acquisition path. Clones share the original affine artifact
/// result, including its retained complete-output reader.
#[derive(Debug, Clone)]
pub struct CompletedListingRefusal {
    /// The deterministic listing phase that completed.
    kind: ListingKind,
    /// The exact root-bound request admitted to the child boundary.
    request: Box<ArtifactRequest>,
    /// The original bounded result and complete-output capability.
    result: Arc<ArtifactResult>,
    /// The refusal reached only after the child completed.
    source: Box<Error>,
}

impl CompletedListingRefusal {
    /// Binds one post-completion refusal to the child that enabled it.
    fn new(
        kind: ListingKind,
        request: ArtifactRequest,
        result: Arc<ArtifactResult>,
        source: Error,
    ) -> Self {
        Self {
            kind,
            request: Box::new(request),
            result,
            source: Box::new(source),
        }
    }

    /// The exact listing phase that owned the completed child.
    #[inline]
    #[must_use]
    pub(crate) const fn kind(&self) -> ListingKind {
        self.kind
    }

    /// The exact root-bound request admitted to the listing boundary.
    #[inline]
    #[must_use]
    pub(crate) const fn request(&self) -> &ArtifactRequest {
        &self.request
    }

    /// The original bounded child and complete-output artifact.
    #[inline]
    #[must_use]
    pub(crate) fn result(&self) -> &ArtifactResult {
        &self.result
    }

    /// The later refusal reached after the listing child completed.
    #[inline]
    #[must_use]
    pub(crate) const fn source(&self) -> &Error {
        &self.source
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "inequality is exactly request, cause, and shared completion identity"
)]
impl PartialEq for CompletedListingRefusal {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.request == other.request
            && self.source == other.source
            && Arc::ptr_eq(&self.result, &other.result)
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the marker methods add no behavior to completed-listing identity"
)]
impl Eq for CompletedListingRefusal {}

/// One constructively paired mutation-listing cancellation state.
pub(crate) enum ListingCancellationState<'evidence> {
    /// Cancellation closed admission before the listing child started.
    BeforeStart,
    /// The listing child was reaped with its descriptor-authorized prefix.
    StartedAndReaped {
        /// The exact constructively reaped child evidence.
        child: &'evidence ChildResult,
        /// The descriptor-authorized committed stdout prefix.
        partial: &'evidence PartialArtifact,
    },
}

impl ListingCancellation {
    /// Binds streamed evidence to the immediate closed cancellation snapshot.
    #[expect(
        clippy::unreachable,
        reason = "a cancelled artifact constructively proves closed cancellation"
    )]
    fn new(
        kind: ListingKind,
        evidence: ArtifactCancellation,
        snapshot: CancellationSnapshot,
    ) -> Self {
        let cause = match snapshot {
            CancellationSnapshot::Requested(CancellationCause::FailFast) => {
                ListingCancellationCause::FailFast
            }
            CancellationSnapshot::Requested(CancellationCause::Interrupt) => {
                ListingCancellationCause::Interrupt
            }
            CancellationSnapshot::Poisoned => ListingCancellationCause::Poisoned,
            CancellationSnapshot::Open => {
                unreachable!("cancelled listing evidence requires closed cancellation")
            }
        };
        Self {
            kind,
            cause,
            evidence: Arc::new(evidence),
        }
    }

    /// The exact listing phase that owned this cancellation.
    #[inline]
    #[must_use]
    pub(crate) const fn kind(&self) -> ListingKind {
        self.kind
    }

    /// The exact typed cause observed for this cancellation.
    #[inline]
    #[must_use]
    pub const fn cause(&self) -> ListingCancellationCause {
        self.cause
    }

    /// The exact root-bound request admitted to the listing boundary.
    #[inline]
    #[must_use]
    pub fn request(&self) -> &ArtifactRequest {
        self.evidence.request()
    }

    /// The constructively reaped child, absent only before start.
    #[inline]
    #[must_use]
    pub fn child(&self) -> Option<&ChildResult> {
        self.evidence.child()
    }

    /// The descriptor-authorized prefix coordinates, absent before start.
    #[inline]
    #[must_use]
    pub fn partial(&self) -> Option<&PartialArtifact> {
        self.evidence.partial()
    }

    /// Borrows the sole constructively paired cancellation state.
    pub(crate) fn state(&self) -> ListingCancellationState<'_> {
        match self.evidence.evidence() {
            ArtifactCancellationEvidence::BeforeStart => ListingCancellationState::BeforeStart,
            ArtifactCancellationEvidence::StartedAndReaped { child, partial } => {
                ListingCancellationState::StartedAndReaped { child, partial }
            }
        }
    }

    /// The aggregate charge retained after cancellation finalization.
    #[inline]
    #[must_use]
    pub fn aggregate_used_bytes(&self) -> u64 {
        self.evidence.aggregate_used_bytes()
    }
}

/// Constructs one source-authored listing cancellation for owner-local tests.
#[cfg(test)]
pub(crate) fn cancelled_listing_for_test(
    kind: ListingKind,
    evidence: ArtifactCancellation,
    cancellation: &Cancellation,
) -> Error {
    Error::Cancelled {
        failure: ListingCancellation::new(kind, evidence, cancellation.snapshot()),
    }
}

/// Constructs one source-authored completed listing refusal for owner-local
/// presentation tests.
#[cfg(test)]
pub(crate) fn completed_listing_for_test(
    kind: ListingKind,
    request: ArtifactRequest,
    result: Arc<ArtifactResult>,
    source: Error,
) -> Error {
    Error::CompletedListing {
        failure: CompletedListingRefusal::new(kind, request, result, source),
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "inequality is exactly shared cancellation-evidence identity"
)]
impl PartialEq for ListingCancellation {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.cause == other.cause
            && Arc::ptr_eq(&self.evidence, &other.evidence)
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the marker methods add no behavior to cancellation identity"
)]
impl Eq for ListingCancellation {}

/// One refusal while projecting a machine-readable mutant list.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// One deterministic listing artifact projection is invalid.
    ArtifactPath {
        /// The exact path-model refusal.
        detail: String,
    },
    /// The supplied executor has the wrong aggregate listing budget.
    ArtifactBudget {
        /// The required aggregate byte limit.
        expected: u64,
        /// The supplied aggregate byte limit.
        found: u64,
    },
    /// One mutation listing child was cancelled with exact evidence.
    Cancelled {
        /// The typed cause and shared affine artifact evidence.
        failure: ListingCancellation,
    },
    /// A completed listing reached a later refusal with exact evidence.
    CompletedListing {
        /// The exact completed request, result, phase, and later cause.
        failure: CompletedListingRefusal,
    },
    /// One candidate mapped to more than one target.
    Ambiguous {
        /// The candidate's exact cargo-mutants identity.
        candidate: String,
    },
    /// One candidate could not enter the validated model.
    Candidate {
        /// The candidate name, when the document supplied one.
        name: String,
        /// The violated model invariant.
        detail: String,
    },
    /// One candidate name appeared twice in a proposed selection.
    DuplicateSelection {
        /// The duplicated exact cargo-mutants identity.
        candidate: String,
    },
    /// One target appeared twice in a projection request.
    DuplicateTarget {
        /// The repeated structured target.
        qualified: String,
    },
    /// A planned contract set could not be rendered exactly.
    ContractSelection {
        /// The exact projection refusal.
        detail: String,
    },
    /// An empty exact regular expression would select all candidates.
    EmptySelection,
    /// The invocation root and repository overlap.
    InvalidTopology {
        /// The exact overlap.
        detail: &'static str,
    },
    /// The listing child exited unsuccessfully.
    Failed {
        /// The unsuccessful exit.
        exit: FailedExit,
        /// Both bounded child streams.
        observation: Box<Observation>,
        /// The exact listing request.
        request: Box<ArtifactRequest>,
    },
    /// Standard output did not match the pinned listing schema.
    Parse {
        /// The rendered schema failure.
        detail: String,
    },
    /// An outcome document did not match the pinned schema.
    OutcomeParse {
        /// The rendered schema refusal.
        detail: String,
    },
    /// Parsed outcomes do not account for the selected candidate set.
    OutcomeAccounting {
        /// The exact total-accounting refusal.
        detail: String,
    },
    /// An outcome document names an unsupported cargo-mutants version.
    OutcomeVersion {
        /// The reported version.
        found: String,
    },
    /// Raw execution evidence belongs to another planned task.
    OutcomeTask {
        /// The task selected for parsing.
        expected: Box<TaskId>,
        /// The task retained with the raw evidence.
        found: Box<TaskId>,
    },
    /// Outcome parsing or accounting refused after a child completed.
    ObservedOutcome {
        /// The exact post-child refusal.
        source: Box<Self>,
        /// The completed child's exact request and bounded streams.
        observation: Box<Observation>,
    },
    /// A cargo-mutants child could not run.
    Process {
        /// The typed process-boundary failure.
        source: process::Error,
    },
    /// A second listing did not reproduce the intended candidate set.
    Projection {
        /// The attributed candidates intended for execution.
        intended: Box<AttributedListing>,
        /// The complete second listing and child provenance.
        proof: Box<Listing>,
    },
    /// One invocation-owned projection artifact could not be written exactly.
    ProjectionArtifact {
        /// The canonical invocation-relative artifact path.
        path: RepositoryPath,
        /// The typed artifact refusal.
        source: Box<process::ArtifactCause>,
    },
    /// One invocation-owned target-span projection could not be prepared.
    ProjectionInput {
        /// The exact preparation refusal.
        detail: String,
    },
    /// The captured after tree has no UTF-8 source for a target.
    Source {
        /// The missing repository-relative path.
        path: RepositoryPath,
    },
    /// The captured after-tree source could not be read from Git.
    SourceRead {
        /// The exact Git source-read refusal.
        source: blob::Error,
    },
    /// One target span could not be derived from captured bytes.
    Target {
        /// The target's structured identity.
        function: Box<FunctionKey>,
        /// The exact conversion refusal.
        detail: String,
    },
    /// A target-specific second listing differed from its intended set.
    TargetProjection {
        /// The names intended for this target.
        intended: Box<[String]>,
        /// The complete second listing and child provenance.
        proof: Box<Listing>,
        /// The structured target being projected.
        target: Box<FunctionKey>,
    },
    /// One listed candidate mapped to no target.
    Unattributed {
        /// The candidate's exact cargo-mutants identity.
        candidate: String,
    },
    /// A proven candidate names a target outside the request.
    UnrequestedTarget {
        /// The foreign structured target.
        qualified: String,
    },
    /// A task identity is not a member of the sealed mutation plan.
    UnplannedTask {
        /// The refused identity.
        task: Box<TaskId>,
    },
}

impl Error {
    /// The broad failure class this exact refusal belongs to.
    pub(crate) const fn class(&self) -> FailureClass {
        match self {
            Self::CompletedListing { failure } => failure.source().class(),
            Self::ObservedOutcome { source, .. } => source.class(),
            Self::ContractSelection { .. }
            | Self::DuplicateSelection { .. }
            | Self::DuplicateTarget { .. }
            | Self::EmptySelection => FailureClass::Contract,
            Self::Ambiguous { .. }
            | Self::Candidate { .. }
            | Self::Source { .. }
            | Self::Target { .. }
            | Self::Unattributed { .. }
            | Self::UnrequestedTarget { .. } => FailureClass::Discovery,
            Self::SourceRead { source } => source.class(),
            Self::ArtifactBudget { .. }
            | Self::ArtifactPath { .. }
            | Self::InvalidTopology { .. }
            | Self::OutcomeTask { .. }
            | Self::UnplannedTask { .. } => FailureClass::Internal,
            Self::Cancelled { .. }
            | Self::Failed { .. }
            | Self::OutcomeAccounting { .. }
            | Self::OutcomeParse { .. }
            | Self::OutcomeVersion { .. }
            | Self::Parse { .. }
            | Self::Process { .. }
            | Self::ProjectionArtifact { .. }
            | Self::ProjectionInput { .. }
            | Self::Projection { .. }
            | Self::TargetProjection { .. } => FailureClass::Tooling,
        }
    }
}

/// Clones the exact observation retained by one reaped listing child.
fn listing_child_observation(child: &ChildResult) -> Observation {
    child.observation.clone()
}

#[expect(
    clippy::too_many_lines,
    reason = "the closed mutation refusal display preserves every variant"
)]
impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ArtifactPath { detail } => {
                write!(f, "mutation listing artifact path is invalid: {detail}")
            }
            Self::ArtifactBudget { expected, found } => write!(
                f,
                "mutation listing aggregate budget is {found} bytes, expected {expected}"
            ),
            Self::Ambiguous { candidate } => {
                write!(
                    f,
                    "cargo-mutants candidate `{candidate}` maps to multiple targets"
                )
            }
            Self::Candidate { name, detail } => {
                write!(f, "cargo-mutants candidate `{name}` is invalid: {detail}")
            }
            Self::Cancelled { failure } => write!(
                f,
                "mutation listing {} stopped by {}",
                failure.request().child().rendered(),
                failure.cause()
            ),
            Self::CompletedListing { failure } => write!(f, "{}", failure.source()),
            Self::DuplicateSelection { candidate } => {
                write!(f, "cargo-mutants candidate `{candidate}` is selected twice")
            }
            Self::DuplicateTarget { qualified } => {
                write!(f, "mutation target {qualified} was requested twice")
            }
            Self::ContractSelection { detail } => {
                write!(f, "mutation contract selection is invalid: {detail}")
            }
            Self::EmptySelection => write!(f, "an exact mutation selection cannot be empty"),
            Self::InvalidTopology { detail } => {
                write!(f, "mutation artifact topology is invalid: {detail}")
            }
            Self::Failed { exit, request, .. } => {
                write!(f, "{} exited with {exit}", request.child().rendered())
            }
            Self::Parse { detail } => write!(f, "cargo-mutants listing is invalid: {detail}"),
            Self::OutcomeParse { detail } => {
                write!(f, "cargo-mutants outcomes are invalid: {detail}")
            }
            Self::OutcomeAccounting { detail } => {
                write!(f, "mutation outcome accounting failed: {detail}")
            }
            Self::OutcomeVersion { found } => write!(
                f,
                "cargo-mutants outcomes report unsupported version {found}"
            ),
            Self::OutcomeTask { expected, found } => write!(
                f,
                "mutation outcome task {found} differs from expected task {expected}"
            ),
            Self::ObservedOutcome { source, .. } => write!(f, "{source}"),
            Self::Process { source } => write!(f, "cargo-mutants child could not run: {source}"),
            Self::Projection { intended, proof } => write!(
                f,
                "mutation selection projected {} intended candidates to {} listed candidates",
                intended.candidates().len(),
                proof.candidates().len()
            ),
            Self::ProjectionArtifact { path, source } => write!(
                f,
                "cannot write mutation target-span projection {path}: {source}"
            ),
            Self::ProjectionInput { detail } => {
                write!(f, "mutation target-span projection is invalid: {detail}")
            }
            Self::Source { path } => {
                write!(f, "captured after tree has no UTF-8 source for {path}")
            }
            Self::SourceRead { source } => write!(f, "{source}"),
            Self::Target { function, detail } => {
                write!(
                    f,
                    "mutation target {} is invalid: {detail}",
                    function.qualified()
                )
            }
            Self::TargetProjection {
                intended,
                proof,
                target,
            } => write!(
                f,
                "mutation target {} projected {} candidates to {} listed candidates",
                target.qualified(),
                intended.len(),
                proof.candidates().len()
            ),
            Self::Unattributed { candidate } => {
                write!(f, "cargo-mutants candidate `{candidate}` maps to no target")
            }
            Self::UnrequestedTarget { qualified } => {
                write!(f, "mutation candidate target {qualified} was not requested")
            }
            Self::UnplannedTask { task } => {
                write!(f, "mutation task {task} is not in the sealed plan")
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
            Self::CompletedListing { failure } => Some(failure.source()),
            Self::ObservedOutcome { source, .. } => Some(source),
            Self::Process { source } => Some(source),
            Self::ProjectionArtifact { source, .. } => Some(source.as_ref()),
            Self::SourceRead { source } => Some(source),
            Self::Ambiguous { .. }
            | Self::ArtifactBudget { .. }
            | Self::ArtifactPath { .. }
            | Self::Cancelled { .. }
            | Self::Candidate { .. }
            | Self::ContractSelection { .. }
            | Self::DuplicateSelection { .. }
            | Self::DuplicateTarget { .. }
            | Self::EmptySelection
            | Self::InvalidTopology { .. }
            | Self::Failed { .. }
            | Self::OutcomeAccounting { .. }
            | Self::OutcomeParse { .. }
            | Self::OutcomeTask { .. }
            | Self::OutcomeVersion { .. }
            | Self::Parse { .. }
            | Self::ProjectionInput { .. }
            | Self::Projection { .. }
            | Self::Source { .. }
            | Self::Target { .. }
            | Self::TargetProjection { .. }
            | Self::Unattributed { .. }
            | Self::UnplannedTask { .. }
            | Self::UnrequestedTarget { .. } => None,
        }
    }
}

/// One validated candidate reported by cargo-mutants 27.1.0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    diff: String,
    projection: MutationCandidate,
}

impl Candidate {
    /// The structured projection outcome accounting must reproduce.
    #[inline]
    #[must_use]
    pub const fn projection(&self) -> &MutationCandidate {
        &self.projection
    }

    /// The owning package, file, function, and full source span.
    #[inline]
    #[must_use]
    pub const fn attribution(
        &self,
    ) -> (&PackageName, &RepositoryPath, &Identifier, SourceLocation) {
        self.projection.attribution()
    }

    /// The remaining pinned-schema evidence.
    #[inline]
    #[must_use]
    pub fn evidence(&self) -> (&str, &str, &str, &str) {
        let (return_type, replacement, genre) = self.projection.evidence();
        (return_type, replacement, genre, &self.diff)
    }

    /// The exact mutated source span.
    #[inline]
    #[must_use]
    pub const fn mutation_span(&self) -> SourceLocation {
        self.projection.mutation_span()
    }

    /// The exact candidate name accepted by cargo-mutants selection.
    #[inline]
    #[must_use]
    pub fn name(&self) -> &str {
        self.projection.name()
    }

    /// Whether every structured attribution field names this target.
    #[inline]
    #[must_use]
    pub fn matches(&self, target: &TargetFunction, location: SourceLocation) -> bool {
        self.projection.matches(target, location)
    }
}

/// Renders exact candidate names as one anchored cargo-mutants regex.
///
/// This remains a projection until a second machine-readable listing
/// proves it selects exactly the intended candidate set.
///
/// # Errors
///
/// Returns an error for an empty selection or a duplicate name.
#[inline]
pub fn exact_regex(names: &[&str]) -> Result<String, Error> {
    if names.is_empty() {
        return Err(Error::EmptySelection);
    }
    let mut seen = BTreeSet::new();
    for name in names {
        if !seen.insert(*name) {
            return Err(Error::DuplicateSelection {
                candidate: (*name).to_owned(),
            });
        }
    }
    Ok(render_exact_regex(names))
}

/// Renders a non-empty set of distinct candidate names after its
/// carrier established both preconditions.
fn render_exact_regex(names: &[&str]) -> String {
    let escaped = names.iter().map(|name| escape(name)).collect::<Vec<_>>();
    format!("^(?:{})$", escaped.join("|"))
}

/// Escapes only regular-expression metacharacters cargo-mutants
/// 27.1.0 interprets; escaping `<` or `>` would change their meaning.
fn escape(name: &str) -> String {
    let mut escaped = String::new();
    for character in name.chars() {
        if matches!(
            character,
            '\\' | '.'
                | '+'
                | '*'
                | '?'
                | '('
                | ')'
                | '|'
                | '['
                | ']'
                | '{'
                | '}'
                | '^'
                | '$'
                | '#'
                | '&'
                | '-'
                | '~'
        ) {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

/// Root-bound provenance for one complete listing artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ListingArtifact {
    path: OwnedArtifactPath,
    total_bytes: u64,
}

impl ListingArtifact {
    /// The exact create-new path minted by the listing executor.
    #[inline]
    #[must_use]
    pub(crate) const fn path(&self) -> &OwnedArtifactPath {
        &self.path
    }

    /// The complete byte count parsed from the retained reader.
    #[inline]
    #[must_use]
    #[cfg(test)]
    pub(crate) const fn total_bytes(&self) -> u64 {
        self.total_bytes
    }
}

/// One successful exact listing with its complete child evidence.
#[derive(Debug, Clone)]
pub struct Listing {
    artifact: ListingArtifact,
    candidates: Vec<Candidate>,
    completed: Arc<ArtifactResult>,
    kind: ListingKind,
    reported_names: Vec<String>,
    request: ArtifactRequest,
}

impl Listing {
    /// The root-bound complete-artifact provenance.
    #[inline]
    #[must_use]
    pub(crate) const fn artifact(&self) -> &ListingArtifact {
        &self.artifact
    }

    /// Candidates in cargo-mutants' reported order.
    #[inline]
    #[must_use]
    pub fn candidates(&self) -> &[Candidate] {
        &self.candidates
    }

    /// The exact listing request.
    #[inline]
    #[must_use]
    pub const fn request(&self) -> &ArtifactRequest {
        &self.request
    }

    /// The complete successful child result.
    #[inline]
    #[must_use]
    pub fn result(&self) -> &ChildResult {
        self.completed.child()
    }

    /// Attaches one later projection refusal to this completed listing.
    fn refusal_parts(&self) -> (ListingKind, ArtifactRequest, Arc<ArtifactResult>) {
        (self.kind, self.request.clone(), Arc::clone(&self.completed))
    }

    /// Binds one later refusal to this exact completed listing.
    fn refusal(&self, source: Error) -> Error {
        let (kind, request, result) = self.refusal_parts();
        Error::CompletedListing {
            failure: CompletedListingRefusal::new(kind, request, result, source),
        }
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the retained file capability has no semantic equality beyond its proven projections"
)]
impl PartialEq for Listing {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.artifact == other.artifact
            && self.candidates == other.candidates
            && self.kind == other.kind
            && self.reported_names == other.reported_names
            && self.request == other.request
            && self.result() == other.result()
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the marker methods add no behavior to listing equality"
)]
impl Eq for Listing {}

/// One listing whose candidates each map to exactly one target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttributedListing {
    after_tree: ObjectId,
    listing: Listing,
    projections: Vec<ProjectionSpan>,
}

/// One attributed candidate's source and validated inclusive line range.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProjectionSpan {
    target: FunctionKey,
    file: RepositoryPath,
    first_line: u32,
    last_line: u32,
    source: Arc<str>,
}

/// One mutation projection bounded before every allocation-growing append.
struct ProjectionDocument {
    document: String,
    limit: usize,
}

impl ProjectionDocument {
    /// Starts one empty document at the pinned listing-artifact limit.
    fn new() -> Self {
        Self {
            document: String::new(),
            limit: usize::try_from(LISTING_ARTIFACT_LIMIT_BYTES).unwrap_or(usize::MAX),
        }
    }

    /// Appends one complete fragment sequence after one exact bound proof.
    fn push_fragments<const N: usize>(&mut self, fragments: [&str; N]) -> Result<(), Error> {
        let additional = fragments
            .iter()
            .try_fold(usize::default(), |length, fragment| {
                length.checked_add(fragment.len())
            });
        let within_limit = additional
            .and_then(|fragment_length| self.document.len().checked_add(fragment_length))
            .is_some_and(|required| required <= self.limit);
        if !within_limit {
            return Err(Error::ProjectionInput {
                detail: format!(
                    "the target-span projection exceeds its {}-byte limit",
                    self.limit
                ),
            });
        }
        for fragment in fragments {
            self.document.push_str(fragment);
        }
        Ok(())
    }

    /// Appends one file header without constructing a second path-sized buffer.
    fn push_file_header(&mut self, path: &str) -> Result<(), Error> {
        self.push_fragments([
            "diff --git a/",
            path,
            " b/",
            path,
            "\n--- a/",
            path,
            "\n+++ b/",
            path,
            "\n",
        ])
    }

    /// Appends one bounded hunk header.
    fn push_hunk_header(&mut self, first: u32, line_count: u32) -> Result<(), Error> {
        let first_text = first.to_string();
        let line_count_text = line_count.to_string();
        self.push_fragments([
            "@@ -",
            &first_text,
            ",0 +",
            &first_text,
            ",",
            &line_count_text,
            " @@\n",
        ])
    }

    /// Appends one complete inserted line after one exact bound proof.
    fn push_line(&mut self, line: &str) -> Result<(), Error> {
        self.push_fragments(["+", line, "\n"])
    }

    /// Appends one contiguous union of validated captured target spans.
    fn push_hunk(&mut self, span: &ProjectionSpan, last: u32) -> Result<(), Error> {
        // The merged union is within this shared source's validated line range.
        let first = span.first_line;
        let line_count = last.wrapping_sub(first).wrapping_add(1);
        self.push_hunk_header(first, line_count)?;

        let offset = usize::try_from(first.wrapping_sub(1)).unwrap_or(usize::MAX);
        let count = usize::try_from(line_count).unwrap_or(usize::MAX);
        for line in span.source.lines().skip(offset).take(count) {
            self.push_line(line)?;
        }
        Ok(())
    }

    /// Consumes the completely bounded projection.
    fn into_string(self) -> String {
        self.document
    }
}

impl AttributedListing {
    /// The captured tree whose target bytes established attribution.
    #[inline]
    #[must_use]
    pub const fn after_tree(&self) -> ObjectId {
        self.after_tree
    }

    /// Every candidate paired with its sole structured target.
    #[inline]
    #[must_use]
    pub fn candidates(&self) -> impl ExactSizeIterator<Item = (&FunctionKey, &Candidate)> + Clone {
        self.projections
            .iter()
            .map(|projection| &projection.target)
            .zip(self.listing.candidates())
    }

    /// The exact raw listing and child provenance.
    #[inline]
    #[must_use]
    pub const fn listing(&self) -> &Listing {
        &self.listing
    }
}

/// One attributed candidate set proven exact by its complete listing evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selection {
    attributed: AttributedListing,
    proof: SelectionProof,
}

/// The closed proof for a global mutation candidate selection.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SelectionProof {
    /// The complete initial listing attributed no candidate to any target.
    Empty,
    /// A second exact listing reproduced every attributed candidate.
    Exact {
        listing: Box<Listing>,
        projection: OwnedArtifactPath,
        regex: String,
    },
}

impl Selection {
    /// The captured attribution and original listing provenance.
    #[inline]
    #[must_use]
    pub const fn attributed(&self) -> &AttributedListing {
        &self.attributed
    }

    /// The second listing that proved a non-empty selection exact.
    #[inline]
    #[must_use]
    pub const fn global_proof(&self) -> Option<&Listing> {
        match &self.proof {
            SelectionProof::Empty => None,
            SelectionProof::Exact { listing, .. } => Some(listing),
        }
    }

    /// The anchored expression accepted by the second listing.
    #[inline]
    #[must_use]
    pub fn global_regex(&self) -> Option<&str> {
        match &self.proof {
            SelectionProof::Empty => None,
            SelectionProof::Exact { regex, .. } => Some(regex),
        }
    }
}

/// One target's explicit empty or independently proven candidate set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetSelection {
    file: RepositoryPath,
    names: Vec<String>,
    proof: TargetProof,
    target: FunctionKey,
}

/// The inseparable projections required by one non-empty execution.
struct ExecutionProjection<'selection> {
    file: &'selection RepositoryPath,
    path: &'selection OwnedArtifactPath,
    regex: &'selection str,
}

/// Evidence behind one target-specific candidate set.
#[derive(Debug, Clone, PartialEq, Eq)]
enum TargetProof {
    /// This target has no candidates and therefore no selection child.
    Empty,
    /// This target's exact regex reproduced every intended candidate.
    Exact {
        listing: Box<Listing>,
        projection: OwnedArtifactPath,
        regex: String,
    },
}

impl TargetSelection {
    /// The paired proof inputs required by one non-empty execution.
    #[inline]
    fn execution_projection(&self) -> Option<ExecutionProjection<'_>> {
        match &self.proof {
            TargetProof::Empty => None,
            TargetProof::Exact {
                projection, regex, ..
            } => Some(ExecutionProjection {
                file: &self.file,
                path: projection,
                regex,
            }),
        }
    }

    /// The exact candidate names in this target-specific set.
    #[inline]
    #[must_use]
    pub fn names(&self) -> &[String] {
        &self.names
    }

    /// The second listing, absent only for an explicit empty set.
    #[inline]
    #[must_use]
    pub const fn proof(&self) -> Option<&Listing> {
        match &self.proof {
            TargetProof::Empty => None,
            TargetProof::Exact { listing, .. } => Some(listing),
        }
    }

    /// The proven regex, absent only for an explicit empty set.
    #[inline]
    #[must_use]
    pub fn regex(&self) -> Option<&str> {
        match &self.proof {
            TargetProof::Empty => None,
            TargetProof::Exact { regex, .. } => Some(regex),
        }
    }

    /// The invocation-owned target-span projection paired with this proof.
    #[inline]
    #[must_use]
    const fn projection(&self) -> Option<&OwnedArtifactPath> {
        match &self.proof {
            TargetProof::Empty => None,
            TargetProof::Exact { projection, .. } => Some(projection),
        }
    }

    /// The structured target this set belongs to.
    #[inline]
    #[must_use]
    pub const fn target(&self) -> &FunctionKey {
        &self.target
    }
}

/// Every requested target paired with its own candidate proof.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetSelections {
    source: Selection,
    targets: Vec<TargetSelection>,
    configuration: BuildConfiguration,
}

impl TargetSelections {
    /// The effective Cargo axes proven by every listing request.
    #[inline]
    #[must_use]
    pub const fn configuration(&self) -> &BuildConfiguration {
        &self.configuration
    }
    /// Finds one target's explicit candidate set.
    #[inline]
    #[must_use]
    pub fn get(&self, target: &FunctionKey) -> Option<&TargetSelection> {
        self.targets.iter().find(|found| found.target() == target)
    }

    /// The global listing proof these target projections partition.
    #[inline]
    #[must_use]
    pub const fn source(&self) -> &Selection {
        &self.source
    }

    /// Every target set in request order, including empty sets.
    #[inline]
    #[must_use]
    pub fn targets(&self) -> &[TargetSelection] {
        &self.targets
    }

    /// Requires one executor to own every retained listing artifact.
    pub(crate) fn require_executor(&self, executor: &ProcessArtifactExecutor) -> Result<(), Error> {
        let source = once(self.source.attributed().listing().artifact())
            .chain(self.source.global_proof().map(Listing::artifact));
        let proofs = self
            .targets
            .iter()
            .filter_map(TargetSelection::proof)
            .map(Listing::artifact);
        if let Some(artifact) = source
            .chain(proofs)
            .find(|artifact| !executor.owns(artifact.path()))
        {
            return Err(Error::ArtifactPath {
                detail: format!(
                    "mutation listing artifact {} belongs to another executor instance",
                    artifact.path().relative()
                ),
            });
        }
        let global_projection = match &self.source.proof {
            SelectionProof::Empty => None,
            SelectionProof::Exact { projection, .. } => Some(projection),
        };
        let projections = global_projection
            .into_iter()
            .chain(self.targets.iter().filter_map(TargetSelection::projection));
        if let Some(projection) = projections
            .into_iter()
            .find(|projection| !executor.owns(projection))
        {
            return Err(Error::ProjectionInput {
                detail: format!(
                    "mutation target projection {} belongs to another executor instance",
                    projection.relative()
                ),
            });
        }
        Ok(())
    }

    /// Derives the sole repository proven by every retained listing child.
    fn workspace(&self) -> Result<AbsolutePath, Error> {
        let initial = self.source.attributed().listing();
        let initial_directory = &initial.request().child().directory;
        let initial_text = initial_directory
            .to_str()
            .ok_or_else(|| Error::ArtifactPath {
                detail: "initial mutation listing directory is not UTF-8".to_owned(),
            })?;
        let workspace =
            AbsolutePath::parse(initial_text).map_err(|source| Error::ArtifactPath {
                detail: format!(
                    "initial mutation listing directory {} is invalid: {source}",
                    initial_directory.display()
                ),
            })?;
        if let Some(proof) = self.source.global_proof() {
            require_listing_workspace("global", proof, initial_directory)?;
        }
        for (index, target) in self.targets.iter().enumerate() {
            if let Some(proof) = target.proof() {
                require_listing_workspace(&format!("target-{index}"), proof, initial_directory)?;
            }
        }
        Ok(workspace)
    }
}

/// Requires one retained listing child to use the initial repository.
fn require_listing_workspace(
    boundary: &str,
    listing: &Listing,
    expected: &Path,
) -> Result<(), Error> {
    let actual = &listing.request().child().directory;
    if actual != expected {
        return Err(Error::ArtifactPath {
            detail: format!(
                "{boundary} mutation listing directory {} differs from initial directory {}",
                actual.display(),
                expected.display()
            ),
        });
    }
    Ok(())
}

/// One exact plan task paired with its class filter and mutant proof.
///
/// Fields are private and the sole constructor resolves the task, its
/// selected target, and the full [`TargetSelections`] authority from one
/// sealed [`MutationPlan`]. A caller therefore cannot pair an arbitrary
/// task, candidate subset, or contract class with an input, or detach later
/// outcome execution from the executor, root, and budget that proved every
/// retained listing artifact.
#[derive(Debug, PartialEq, Eq)]
struct ExecutionInput<'plan> {
    task: &'plan Task,
    selection: &'plan TargetSelection,
    authority: &'plan TargetSelections,
    filterset: String,
}

/// The raw evidence from one planned mutation task.
#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "both variants retain one affine task identity without an allocation"
)]
enum Execution {
    /// A proven empty candidate set starts no child.
    Empty {
        /// The exact planned task that had no candidates.
        task: TaskId,
    },
    /// One child completed and left an uninterpreted outcome document.
    Completed {
        /// The exact planned task that ran.
        task: Box<TaskId>,
        /// The affine generated request, child, and retained reader.
        result: Box<GeneratedArtifactResult>,
    },
}

impl Execution {
    /// The observation retained by this execution path.
    #[inline]
    #[must_use]
    fn observation(&self) -> Observation {
        match self {
            Self::Empty { .. } => Observation::blank(),
            Self::Completed { result, .. } => {
                let request = result.request().child();
                result
                    .child()
                    .observation
                    .clone()
                    .with_command(ExternalCommand::new(
                        request.program.clone(),
                        request.arguments.clone(),
                    ))
            }
        }
    }
}

/// Exact evidence from one admitted mutation task that observed cancellation.
#[derive(Debug)]
enum ExecutionCancellation {
    /// Cancellation won before an empty or nonempty task minted a request.
    BeforeRequest {
        /// The exact admitted task that started no child.
        task: TaskId,
    },
    /// A minted one-shot generated request reached cancellation.
    Generated {
        /// The exact admitted task that minted the request.
        task: TaskId,
        /// The consumed request, child, artifact, and budget evidence.
        evidence: Box<GeneratedArtifactCancellation>,
    },
}

/// One cancellable generated-artifact execution boundary.
type GeneratedExecution = fn(
    &ProcessArtifactExecutor,
    GeneratedArtifactRequest,
    &Cancellation,
) -> Result<
    ChildExecution<GeneratedArtifactResult, GeneratedArtifactCancellation>,
    process::Error,
>;

impl ExecutionCancellation {
    /// Whether this evidence belongs to the admitted task and executor.
    fn belongs_to(&self, expected: &TaskId, executor: &ProcessArtifactExecutor) -> bool {
        match self {
            Self::BeforeRequest { task } => task == expected,
            Self::Generated { task, evidence } => task == expected && evidence.belongs_to(executor),
        }
    }
}

/// One planned class bound to its raw, parsed, and judged evidence.
///
/// This carrier deliberately does not implement [`Clone`]. Its sole
/// constructor verifies the exact originating task before admitting
/// either the empty or completed evidence path.
#[derive(Debug)]
pub(crate) struct Analysis {
    task: TaskId,
    evidence: AnalysisEvidence,
    report: ClassReport,
}

/// One immutable human presentation derived from a sealed task analysis.
///
/// The report clones only presentation coordinates. The affine execution,
/// retained artifact reader, accounting evidence, executor, and cleanup
/// authority remain on the originating [`Analysis`] and [`MutationRun`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TaskReport {
    /// The exact task whose sealed analysis determined this report.
    task: TaskId,
    /// The only two execution presentations a sealed analysis can produce.
    execution: ReportExecution,
    /// The immutable class verdict rendered by this report.
    report: ClassReport,
}

/// The closed presentation coordinates for one sealed analysis.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ReportExecution {
    /// A proven empty candidate set started no child.
    Empty,
    /// One completed child retained a complete outcome artifact.
    Completed {
        /// The exact rendered child command.
        command: String,
        /// The root-derived output path used only for presentation.
        path: PathBuf,
        /// The validated relative output coordinate used for provenance.
        relative: RepositoryPath,
        /// The exact descriptor-observed artifact size.
        total_bytes: u64,
    },
}

impl TaskReport {
    /// The exact task whose sealed analysis determined this report.
    #[inline]
    #[must_use]
    #[cfg(test)]
    pub(crate) const fn task(&self) -> &TaskId {
        &self.task
    }

    /// Renders this report in canonical human order.
    #[inline]
    #[must_use]
    pub(crate) fn human(&self) -> String {
        let ReportExecution::Completed {
            command,
            path,
            total_bytes,
            ..
        } = &self.execution
        else {
            return format!(
                "rust-test-isolator: mutation task {}\n\
                 rust-test-isolator: mutation not applicable: no generated mutants; no child started\n",
                self.task
            );
        };
        let execution = format!(
            "rust-test-isolator: mutation command {command}\n\
             rust-test-isolator: mutation outcomes {} ({total_bytes} bytes)",
            path.display()
        );
        let (caught, missed, timed_out, unaccounted, unviable) = self.report.counts();
        let findings = [
            ("surviving", self.report.missed()),
            ("timed-out", self.report.timed_out()),
            ("unaccounted", self.report.unaccounted()),
            ("unviable", self.report.unviable()),
        ]
        .into_iter()
        .flat_map(|(kind, candidates)| {
            candidates.iter().map(move |candidate| {
                format!("rust-test-isolator: mutation {kind} {}\n", candidate.name())
            })
        })
        .collect::<Vec<_>>()
        .concat();
        let guidance = if timed_out == 0 {
            String::new()
        } else {
            format!(
                "rust-test-isolator: mutation test run exceeded {MUTANT_TIMEOUT_SECONDS} seconds; this should be unusual.\n\
                 rust-test-isolator: inspect the tests and the code under test, including unintended loops introduced by a mutation.\n\
                 rust-test-isolator: simplify or optimize the tests and optimize the code without losing coverage or effectiveness.\n"
            )
        };
        format!(
            "rust-test-isolator: mutation task {}\n\
             {execution}\n\
             rust-test-isolator: mutation result caught {caught}, surviving {missed}, timed-out {timed_out}, unaccounted {unaccounted}, unviable {unviable}\n\
             {findings}{guidance}",
            self.task
        )
    }
}

/// The evidence retained by one sealed task analysis.
#[derive(Debug)]
enum AnalysisEvidence {
    Empty {
        execution: Execution,
    },
    Completed {
        execution: Execution,
        #[cfg_attr(
            not(test),
            expect(
                dead_code,
                reason = "sealed analyses retain parsed outcomes without reprojecting them"
            )
        )]
        outcomes: Outcomes,
        accounted: AccountedOutcomes,
    },
}

impl Analysis {
    /// The exact unit or property task that owns every retained value.
    #[inline]
    #[must_use]
    #[cfg(test)]
    pub(crate) const fn task(&self) -> &TaskId {
        &self.task
    }

    /// Whether this exact task class passed its mutation policy.
    #[inline]
    #[must_use]
    #[cfg(test)]
    pub(crate) const fn passed(&self) -> bool {
        self.report.passed()
    }

    /// Derives this task's immutable human presentation without consuming it.
    #[inline]
    #[must_use]
    pub(crate) fn report(&self) -> TaskReport {
        let retained = match &self.evidence {
            AnalysisEvidence::Empty { execution }
            | AnalysisEvidence::Completed { execution, .. } => execution,
        };
        let execution = match retained {
            Execution::Empty { .. } => ReportExecution::Empty,
            Execution::Completed { result, .. } => ReportExecution::Completed {
                command: result.request().child().rendered(),
                path: result.request().output().path().to_path_buf(),
                relative: result.request().output().relative().clone(),
                total_bytes: result.artifact().total_bytes(),
            },
        };
        TaskReport {
            task: self.task.clone(),
            execution,
            report: self.report.clone(),
        }
    }

    /// Projects this task's retained evidence into one terminal state.
    #[inline]
    #[must_use]
    pub(crate) fn terminal(&self) -> TerminalState {
        let AnalysisEvidence::Completed {
            execution,
            accounted,
            ..
        } = &self.evidence
        else {
            return TerminalState::NotApplicable {
                reason: MutationApplicability::NoGeneratedMutants,
            };
        };
        let evidence =
            MutationEvidence::new(self.report.caught.clone(), self.report.unviable.clone());
        let raw_observation = execution.observation();
        let failures = gating_failures(accounted);
        let observation = raw_observation.with_mutation_evidence(evidence);
        match failures {
            None => TerminalState::Passed { observation },
            Some(findings) => TerminalState::Failed {
                observation,
                failure: TaskFailure::MutationFailures {
                    findings: Box::new(findings),
                },
            },
        }
    }
}

/// One complete mutation invocation before its tasks have run.
///
/// The runner consumes the sealed plan and the exact executor that acquired
/// its listing proofs. It deliberately implements neither [`Clone`] nor a
/// repeatable run method: every planned task can enter the scheduler once.
#[derive(Debug)]
pub(crate) struct MutationRunner {
    /// The canonical task plan and its complete listing authority.
    plan: MutationPlan,
    /// The sole root and aggregate-budget authority for this invocation.
    executor: ProcessArtifactExecutor,
    /// The sole repository derived from every retained listing child.
    workspace: AbsolutePath,
    /// Completed immutable dependencies copied into fresh private task targets.
    dependencies: Artifacts,
    /// Completed analyses keyed by canonical task identity.
    analyses: Mutex<BTreeMap<TaskId, Analysis>>,
}

/// One completed mutation invocation and its retained cleanup authority.
///
/// The exact plan and executor remain affine so a later cleanup owner can use
/// the same descriptor root and artifact provenance. Outcomes account for
/// every planned task; analyses exist only for tasks that reached analysis.
#[derive(Debug)]
pub(crate) struct MutationRun {
    /// The sealed plan whose tasks were scheduled.
    plan: MutationPlan,
    /// The sole root and aggregate-budget authority used by every phase.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "the affine run retains executor authority through final projection"
        )
    )]
    executor: ProcessArtifactExecutor,
    /// Every planned task in canonical identity order.
    outcomes: Vec<TaskOutcome>,
    /// Every completed analysis in canonical identity order.
    analyses: Vec<Analysis>,
}

/// One mutation report-collection refusal with every scheduled outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MutationRunFailure {
    /// Every exact task outcome collected before report storage refused.
    outcomes: Vec<TaskOutcome>,
    /// The exact bounded collection refusal.
    source: RunnerFailure,
}

impl MutationRunFailure {
    /// Separates retained task outcomes from their collection refusal.
    #[inline]
    #[must_use]
    pub(crate) fn into_parts(self) -> (Vec<TaskOutcome>, RunnerFailure) {
        (self.outcomes, self.source)
    }

    /// Builds one deterministic collection refusal for pipeline-boundary tests.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn for_test(outcomes: Vec<TaskOutcome>, source: RunnerFailure) -> Self {
        Self { outcomes, source }
    }
}

impl MutationRunner {
    /// Binds one sealed plan to the exact executor that proved its listings.
    #[inline]
    pub(crate) fn new(
        plan: MutationPlan,
        executor: ProcessArtifactExecutor,
        dependencies: Artifacts,
    ) -> Result<Self, Error> {
        let aggregate_limit = executor.aggregate_limit().get();
        if aggregate_limit != LISTING_AGGREGATE_LIMIT_BYTES {
            return Err(Error::ArtifactBudget {
                expected: LISTING_AGGREGATE_LIMIT_BYTES,
                found: aggregate_limit,
            });
        }
        plan.selections().require_executor(&executor)?;
        let workspace = plan.selections().workspace()?;
        let owned = plan
            .selections()
            .source()
            .attributed()
            .listing()
            .artifact()
            .path()
            .root();
        let overlap = if &workspace == owned {
            Some("the repository and invocation root are equal")
        } else if owned.starts_with(&workspace) {
            Some("the invocation root lies inside the repository")
        } else if workspace.starts_with(owned) {
            Some("the invocation root contains the repository")
        } else {
            None
        };
        if let Some(detail) = overlap {
            return Err(Error::InvalidTopology { detail });
        }
        Ok(Self {
            plan,
            executor,
            workspace,
            dependencies,
            analyses: Mutex::new(BTreeMap::new()),
        })
    }

    /// Runs every task exactly once under the sealed scheduling policy.
    ///
    /// # Errors
    ///
    /// Returns an internal refusal if a worker poisoned the analysis store.
    #[cfg(test)]
    #[inline]
    pub(crate) fn execute(self) -> Result<MutationRun, MutationRunFailure> {
        self.execute_with_cancellation(&Cancellation::new())
    }

    /// Runs every task once under one caller-owned cancellation authority.
    ///
    /// # Errors
    ///
    /// Returns an internal refusal if a worker poisoned the analysis store.
    #[inline]
    pub(crate) fn execute_with_cancellation(
        self,
        cancellation: &Cancellation,
    ) -> Result<MutationRun, MutationRunFailure> {
        /// The sole borrow that can admit tasks to one consuming run.
        #[derive(Debug)]
        struct MutationTaskAdapter<'runner> {
            /// The invocation whose plan and authorities each task borrows.
            runner: &'runner MutationRunner,
        }

        impl TaskRunner for MutationTaskAdapter<'_> {
            fn run(
                &self,
                task: &Task,
                cancellation: &Cancellation,
            ) -> Result<TerminalState, RunnerFailure> {
                run_mutation_task(self.runner, task, cancellation)
            }
        }

        let adapter = MutationTaskAdapter { runner: &self };
        let outcomes = run_all_with_cancellation(self.plan.plan(), &adapter, cancellation);
        let Self {
            plan,
            executor,
            workspace: _workspace,
            dependencies: _dependencies,
            analyses,
        } = self;
        let completed_analyses = take_analyses(analyses).map_err(|source| MutationRunFailure {
            outcomes: outcomes.clone(),
            source,
        })?;
        Ok(MutationRun {
            plan,
            executor,
            outcomes,
            analyses: completed_analyses,
        })
    }
}

/// Runs one admitted mutation task through its sealed execution input.
fn run_mutation_task(
    runner: &MutationRunner,
    task: &Task,
    cancellation: &Cancellation,
) -> Result<TerminalState, RunnerFailure> {
    let input = execution_input(&runner.plan, task.id()).map_err(|error| runner_failure(&error))?;
    if input.selection.execution_projection().is_some() {
        let directory = task_root_name(task.id());
        // Register the task parent through the executor that owns its later
        // evidence. A zero-byte input charges no report budget and never
        // authorizes reuse of an existing unowned parent.
        let relative = RepositoryPath::invocation_artifact(
            InvocationArtifactPath::MutationDependencySeed(task_root_digest(task.id())),
        );
        if let Ok(marker) = runner
            .executor
            .write_input(relative, &[], OUTCOME_ARTIFACT_LIMIT)
        {
            let target = PathBuf::from(marker.root().to_string())
                .join(directory)
                .join("target");
            let _copied = runner.dependencies.copy_to(&target);
        }
    }
    let analysis = match input.run_and_analyze(&runner.executor, &runner.workspace, cancellation) {
        Ok(ChildExecution::Completed(analysis)) => analysis,
        Ok(ChildExecution::Cancelled(evidence)) => {
            return cancelled_terminal(task.id(), &runner.executor, &evidence);
        }
        Err(error) => return observed_error(&error),
    };
    retain_analysis(&runner.analyses, task.id(), analysis)
}

/// Retains one completed analysis exactly once.
fn retain_analysis(
    analyses: &Mutex<BTreeMap<TaskId, Analysis>>,
    task: &TaskId,
    completed: Analysis,
) -> Result<TerminalState, RunnerFailure> {
    let terminal = completed.terminal();
    let mut analysis_store = analyses
        .lock()
        .map_err(|_poisoned| analysis_store_failure())?;
    match analysis_store.entry(task.clone()) {
        Entry::Vacant(entry) => {
            entry.insert(completed);
            Ok(terminal)
        }
        Entry::Occupied(_) => Err(RunnerFailure::new(
            FailureClass::Internal,
            "a mutation task produced two analyses",
        )),
    }
}

/// Consumes the analysis store in canonical task order.
fn take_analyses(
    analyses: Mutex<BTreeMap<TaskId, Analysis>>,
) -> Result<Vec<Analysis>, RunnerFailure> {
    Ok(analyses
        .into_inner()
        .map_err(|_poisoned| analysis_store_failure())?
        .into_values()
        .collect())
}

impl MutationRun {
    /// The sealed plan whose tasks were scheduled.
    #[inline]
    #[must_use]
    pub(crate) const fn plan(&self) -> &MutationPlan {
        &self.plan
    }

    /// The exact executor retaining root and aggregate-budget authority.
    #[inline]
    #[must_use]
    #[cfg(test)]
    pub(crate) const fn executor(&self) -> &ProcessArtifactExecutor {
        &self.executor
    }

    /// Every planned task in canonical identity order.
    #[inline]
    #[must_use]
    pub(crate) fn outcomes(&self) -> &[TaskOutcome] {
        &self.outcomes
    }

    /// Every completed analysis in canonical identity order.
    #[inline]
    #[must_use]
    #[cfg(test)]
    pub(crate) fn analyses(&self) -> &[Analysis] {
        &self.analyses
    }

    /// Derives every completed report in canonical task identity order.
    #[inline]
    #[must_use]
    pub(crate) fn reports(&self) -> Vec<TaskReport> {
        self.analyses.iter().map(Analysis::report).collect()
    }
}

/// The one internal refusal for an inaccessible analysis store.
fn analysis_store_failure() -> RunnerFailure {
    RunnerFailure::new(
        FailureClass::Internal,
        "the mutation analysis lock was poisoned",
    )
}

/// Projects exact admitted cancellation evidence into the scheduler state.
fn cancelled_terminal(
    expected: &TaskId,
    executor: &ProcessArtifactExecutor,
    evidence: &ExecutionCancellation,
) -> Result<TerminalState, RunnerFailure> {
    if !evidence.belongs_to(expected, executor) {
        return Err(RunnerFailure::new(
            FailureClass::Internal,
            "mutation cancellation evidence lost task or executor authority",
        ));
    }
    Ok(TerminalState::Withheld {
        reason: Withheld::Cancelled,
    })
}

/// Converts one mutation refusal that has no complete observation.
fn runner_failure(error: &Error) -> RunnerFailure {
    RunnerFailure::new(error.class(), &error.to_string())
}

/// Preserves exact reaped evidence when task analysis refuses.
fn observed_error(error: &Error) -> Result<TerminalState, RunnerFailure> {
    let retained = match error {
        Error::Cancelled { failure } => failure.child().map(listing_child_observation),
        Error::CompletedListing { failure } => Some(failure.result().child().observation.clone()),
        Error::ObservedOutcome { observation, .. } | Error::Failed { observation, .. } => {
            Some((**observation).clone())
        }
        Error::Process {
            source: process::Error::ArtifactExecution { failure },
        } => Some(failure.child().observation.clone()),
        Error::Process {
            source: process::Error::GeneratedArtifact { failure },
        } => Some(failure.child().observation.clone()),
        Error::Ambiguous { .. }
        | Error::ArtifactBudget { .. }
        | Error::ArtifactPath { .. }
        | Error::Candidate { .. }
        | Error::ContractSelection { .. }
        | Error::DuplicateSelection { .. }
        | Error::DuplicateTarget { .. }
        | Error::EmptySelection
        | Error::InvalidTopology { .. }
        | Error::OutcomeAccounting { .. }
        | Error::OutcomeParse { .. }
        | Error::OutcomeTask { .. }
        | Error::OutcomeVersion { .. }
        | Error::Parse { .. }
        | Error::Process { .. }
        | Error::ProjectionArtifact { .. }
        | Error::ProjectionInput { .. }
        | Error::Projection { .. }
        | Error::Source { .. }
        | Error::SourceRead { .. }
        | Error::Target { .. }
        | Error::TargetProjection { .. }
        | Error::Unattributed { .. }
        | Error::UnplannedTask { .. }
        | Error::UnrequestedTarget { .. } => None,
    };
    let Some(observation) = retained else {
        return Err(runner_failure(error));
    };
    Ok(TerminalState::Failed {
        observation,
        failure: TaskFailure::RunnerFailure {
            class: error.class(),
            detail: Diagnostic::bounded(&error.to_string()),
        },
    })
}

impl ExecutionInput<'_> {
    /// The target-specific mutant proof shared by both task classes.
    #[inline]
    #[must_use]
    #[cfg(test)]
    const fn selection(&self) -> &TargetSelection {
        self.selection
    }

    /// The exact filter for only this task's contract class.
    #[inline]
    #[must_use]
    #[cfg(test)]
    fn filterset(&self) -> &str {
        &self.filterset
    }

    /// Builds the exact isolated child, or no child for an empty set.
    #[inline]
    fn request(
        &self,
        executor: &ProcessArtifactExecutor,
        workspace: &AbsolutePath,
    ) -> Option<GeneratedArtifactRequest> {
        let Some(projection) = self.selection.execution_projection() else {
            return None;
        };
        let relative = RepositoryPath::invocation_artifact(
            InvocationArtifactPath::MutationOutcome(task_root_digest(self.task.id())),
        );
        Some(
            executor.child_parent_generated_request(relative, OUTCOME_ARTIFACT_LIMIT, |output| {
                execution_request(
                    self.task,
                    &projection,
                    &self.filterset,
                    self.authority.configuration(),
                    workspace,
                    output.root(),
                )
            }),
        )
    }

    /// Executes the sealed request and retains its raw evidence.
    ///
    /// # Errors
    ///
    /// Returns an error when task directories cannot be prepared, the
    /// child cannot run, or its bounded outcome document cannot be
    /// read.
    #[inline]
    fn run(
        &self,
        executor: &ProcessArtifactExecutor,
        workspace: &AbsolutePath,
        cancellation: &Cancellation,
    ) -> Result<ChildExecution<Execution, ExecutionCancellation>, Error> {
        self.run_with(
            executor,
            workspace,
            cancellation,
            |artifact_executor, request, cancellation_token| {
                artifact_executor.execute_generated_cancellable(request, cancellation_token)
            },
        )
    }

    /// Runs through one exact generated execution boundary.
    fn run_with(
        &self,
        executor: &ProcessArtifactExecutor,
        workspace: &AbsolutePath,
        cancellation: &Cancellation,
        execute: GeneratedExecution,
    ) -> Result<ChildExecution<Execution, ExecutionCancellation>, Error> {
        if cancellation.requested() {
            return Ok(ChildExecution::Cancelled(
                ExecutionCancellation::BeforeRequest {
                    task: self.task.id().clone(),
                },
            ));
        }
        let Some(request) = self.request(executor, workspace) else {
            return Ok(empty_execution(self.task.id(), cancellation));
        };
        let result = match execute(executor, request, cancellation)
            .map_err(|source| Error::Process { source })?
        {
            ChildExecution::Completed(result) => result,
            ChildExecution::Cancelled(cancellation_evidence) => {
                return Ok(ChildExecution::Cancelled(
                    ExecutionCancellation::Generated {
                        task: self.task.id().clone(),
                        evidence: Box::new(cancellation_evidence),
                    },
                ));
            }
        };
        Ok(ChildExecution::Completed(Execution::Completed {
            task: Box::new(self.task.id().clone()),
            result: Box::new(result),
        }))
    }

    /// Runs and analyzes this exact sealed plan input without exposing
    /// raw execution evidence for another module to re-pair.
    ///
    /// # Errors
    ///
    /// Returns an error when execution, parsing, accounting, or
    /// judgment cannot preserve the planned task guarantees.
    #[inline]
    fn run_and_analyze(
        &self,
        executor: &ProcessArtifactExecutor,
        workspace: &AbsolutePath,
        cancellation: &Cancellation,
    ) -> Result<ChildExecution<Analysis, ExecutionCancellation>, Error> {
        let execution = match self.run(executor, workspace, cancellation)? {
            ChildExecution::Completed(execution) => execution,
            ChildExecution::Cancelled(evidence) => {
                return Ok(ChildExecution::Cancelled(evidence));
            }
        };
        self.analyze(execution).map(ChildExecution::Completed)
    }

    /// Seals raw execution, total accounting, and verdict to this task.
    ///
    /// # Errors
    ///
    /// Returns an error when the execution belongs to another task or
    /// its outcome evidence cannot be parsed, accounted, or judged.
    #[inline]
    fn analyze(&self, execution: Execution) -> Result<Analysis, Error> {
        let retained_observation = match &execution {
            Execution::Completed { .. } => Some(execution.observation()),
            Execution::Empty { .. } => None,
        };
        self.analyze_unobserved(execution)
            .map_err(|source| match retained_observation {
                Some(observation) => Error::ObservedOutcome {
                    source: Box::new(source),
                    observation: Box::new(observation),
                },
                None => source,
            })
    }

    /// Seals one execution before its post-child error carrier is attached.
    fn analyze_unobserved(&self, execution: Execution) -> Result<Analysis, Error> {
        let expected = self.task.id();
        let parsed = parse_outcomes(expected, &execution)?;
        let (evidence, report) = match parsed {
            None => (
                AnalysisEvidence::Empty { execution },
                judge_empty(self.selection)?,
            ),
            Some(outcomes) => {
                let accounted = account(self.selection, &outcomes)?;
                let report = judge(&accounted);
                (
                    AnalysisEvidence::Completed {
                        execution,
                        outcomes,
                        accounted,
                    },
                    report,
                )
            }
        };
        Ok(Analysis {
            task: expected.clone(),
            evidence,
            report,
        })
    }
}

/// Retains an empty task or cancellation observed after request construction.
fn empty_execution(
    task: &TaskId,
    cancellation: &Cancellation,
) -> ChildExecution<Execution, ExecutionCancellation> {
    if cancellation.requested() {
        return ChildExecution::Cancelled(ExecutionCancellation::BeforeRequest {
            task: task.clone(),
        });
    }
    ChildExecution::Completed(Execution::Empty { task: task.clone() })
}

/// Seals one planned class task to its filter and candidate proof.
///
/// # Errors
///
/// Returns an error when the identity is not in the plan or its
/// planned contract filter cannot be rendered.
#[inline]
fn execution_input<'plan>(
    plan: &'plan MutationPlan,
    id: &TaskId,
) -> Result<ExecutionInput<'plan>, Error> {
    let task = plan
        .plan()
        .tasks()
        .iter()
        .find(|task| task.id() == id)
        .ok_or_else(|| Error::UnplannedTask {
            task: Box::new(id.clone()),
        })?;
    bind_execution_input(task, id, plan.selection(id), &mut selection::render)
}

/// Binds one resolved task through injectable invariant boundaries.
fn bind_execution_input<'plan>(
    task: &'plan Task,
    id: &TaskId,
    proven: Option<(&'plan TargetSelection, &'plan TargetSelections)>,
    render: &mut dyn FnMut(&[&TestId]) -> Result<String, selection::Error>,
) -> Result<ExecutionInput<'plan>, Error> {
    let (selection, authority) = proven.ok_or_else(|| Error::UnplannedTask {
        task: Box::new(id.clone()),
    })?;
    let tests = match task.scope() {
        TaskScope::MutationUnit { unit } => unit.tests().collect::<Vec<_>>(),
        TaskScope::MutationProperty { property } => property.tests().collect::<Vec<_>>(),
        TaskScope::TestUnit { .. }
        | TaskScope::TestUnitAndProperty { .. }
        | TaskScope::CoverageUnit { .. }
        | TaskScope::CoverageProperty { .. } => {
            return Err(Error::UnplannedTask {
                task: Box::new(id.clone()),
            });
        }
    };
    let filterset = render(&tests).map_err(|source| Error::ContractSelection {
        detail: source.to_string(),
    })?;
    Ok(ExecutionInput {
        task,
        selection,
        authority,
        filterset,
    })
}

/// Builds the exact cargo-mutants child for one non-empty plan task.
///
/// Stops each mutated test run after its first failure and terminates
/// running tests so unrelated work cannot consume the mutant timeout.
fn execution_request(
    task: &Task,
    projection: &ExecutionProjection<'_>,
    filterset: &str,
    configuration: &BuildConfiguration,
    workspace: &AbsolutePath,
    owned: &AbsolutePath,
) -> ChildRequest {
    let root = PathBuf::from(owned.to_string()).join(task_root_name(task.id()));
    let target = root.join("target");
    let output = root.join("output");
    let nextest_configuration = nextest::isolated_configuration_path(Path::new(&owned.to_string()));
    let mut arguments = cargo_mutants_arguments(configuration);
    arguments.extend([
        "--jobs".to_owned(),
        INNER_JOB_LIMIT.to_owned(),
        "--package".to_owned(),
        task.id().target.target.package.text().to_owned(),
        "--test-tool".to_owned(),
        "nextest".to_owned(),
        "--timeout".to_owned(),
        MUTANT_TIMEOUT_SECONDS.to_string(),
        "--output".to_owned(),
        output.to_string_lossy().into_owned(),
        "--file".to_owned(),
        projection.file.to_string(),
        "--re".to_owned(),
        projection.regex.to_owned(),
        "--in-diff".to_owned(),
        projection.path.path().to_string_lossy().into_owned(),
        "--".to_owned(),
        "--config-file".to_owned(),
        nextest_configuration.to_string_lossy().into_owned(),
        IGNORE_DEFAULT_FILTER.to_owned(),
        "--max-fail=1:immediate".to_owned(),
        "-E".to_owned(),
        filterset.to_owned(),
    ]);
    ChildRequest {
        program: PROGRAM.to_owned(),
        arguments,
        directory: PathBuf::from(workspace.to_string()),
        environment: {
            let lockfile = PathBuf::from(owned.to_string()).join("Cargo.lock");
            let mut environment = cargo_environment(&target, &lockfile);
            environment.push((TOOLCHAIN_VARIABLE.to_owned(), STABLE_TOOLCHAIN.to_owned()));
            environment
        },
        stdout_capture: StdoutCapture::Diagnostic,
    }
}

/// Retains each candidate attributed to exactly one requested target.
/// Candidates for other functions are excluded from the attributed listing.
///
/// # Errors
///
/// Returns an error when captured source is absent, a target span is invalid,
/// a candidate claims a requested identity with a different span, or a
/// candidate maps to multiple requested targets.
#[inline]
pub fn attribute(
    mut listing: Listing,
    targets: &[TargetFunction],
    snapshot: &TreeSources<'_>,
) -> Result<AttributedListing, Error> {
    let mut sources: BTreeMap<RepositoryPath, Arc<str>> = BTreeMap::new();
    let mut prepared = Vec::with_capacity(targets.len());
    for target in targets {
        let path = &target.id().file;
        let source = match sources.entry(path.clone()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let source = match snapshot.after_source(path) {
                    Ok(Some(source)) => source,
                    Ok(None) => {
                        return Err(listing.refusal(Error::Source { path: path.clone() }));
                    }
                    Err(source) => {
                        return Err(listing.refusal(Error::SourceRead { source }));
                    }
                };
                entry.insert(Arc::from(source))
            }
        };
        let file = AbsolutePath::from_relative(path.clone());
        let span = match TargetSpan::of(file, source, target.id().span) {
            Ok(span) => span,
            Err(error) => {
                return Err(listing.refusal(Error::Target {
                    function: Box::new(target.key().clone()),
                    detail: error.to_string(),
                }));
            }
        };
        prepared.push((
            target,
            span.location,
            ProjectionSpan {
                target: target.key().clone(),
                file: path.clone(),
                first_line: span.first_line,
                last_line: span.last_line,
                source: Arc::clone(source),
            },
        ));
    }
    let candidates = mem::take(&mut listing.candidates);
    let mut projections = Vec::with_capacity(candidates.len());
    let mut retained = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        let mut matches = prepared
            .iter()
            .filter(|(target, location, _projection)| candidate.matches(target, *location));
        let Some((_target, _location, projection)) = matches.next() else {
            let (package, file, function, function_span) = candidate.attribution();
            let claims_target = prepared
                .iter()
                .any(|(target, target_location, _projection)| {
                    package == &target.key().target.package
                        && file == &target.id().file
                        && function == &target.key().name
                        && function_span.start() < target_location.end()
                        && target_location.start() < function_span.end()
                });
            if claims_target {
                return Err(listing.refusal(Error::Unattributed {
                    candidate: candidate.name().to_owned(),
                }));
            }
            continue;
        };
        if matches.next().is_some() {
            return Err(listing.refusal(Error::Ambiguous {
                candidate: candidate.name().to_owned(),
            }));
        }
        projections.push(projection.clone());
        retained.push(candidate);
    }
    listing.candidates = retained;
    Ok(AttributedListing {
        after_tree: snapshot.after_tree(),
        listing,
        projections,
    })
}

/// Renders one valid unified diff whose inserted lines are exactly the
/// requested function spans in the captured after tree.
fn projection_document<'projection>(
    projections: impl IntoIterator<Item = &'projection ProjectionSpan>,
) -> Result<String, Error> {
    let mut files: BTreeMap<&RepositoryPath, Vec<&ProjectionSpan>> = BTreeMap::new();
    for span in projections {
        files.entry(&span.file).or_default().push(span);
    }
    let mut document = ProjectionDocument::new();
    for (path, file_spans) in &mut files {
        file_spans.sort_by_key(|span| (span.first_line, span.last_line, &span.target));
        let path_text = path.to_string();
        document.push_file_header(&path_text)?;
        let mut remaining = file_spans.iter().copied().peekable();
        while let Some(starting_span) = remaining.next() {
            let mut last = starting_span.last_line;
            while let Some(span) = remaining.next_if(|span| {
                span.first_line <= last || last.checked_add(1) == Some(span.first_line)
            }) {
                last = last.max(span.last_line);
            }
            document.push_hunk(starting_span, last)?;
        }
    }
    Ok(document.into_string())
}

/// Creates one private invocation input exactly once.
fn prepare_projection(
    executor: &dyn ListingExecutor,
    relative: RepositoryPath,
    document: &str,
) -> Result<OwnedArtifactPath, Error> {
    executor
        .write_projection(
            relative.clone(),
            document.as_bytes(),
            LISTING_ARTIFACT_LIMIT,
        )
        .map_err(|source| Error::ProjectionArtifact {
            path: relative,
            source: Box::new(source),
        })
}

/// The closed deterministic artifact name for one listing phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ListingKind {
    Initial,
    Global,
    Target { index: u64 },
}

impl ListingKind {
    /// Projects one closed kind into its canonical relative path.
    fn relative(self) -> RepositoryPath {
        let artifact = match self {
            Self::Initial => InvocationArtifactPath::InitialMutationListing,
            Self::Global => InvocationArtifactPath::GlobalMutationListing,
            Self::Target { index } => InvocationArtifactPath::TargetMutationListing(index),
        };
        RepositoryPath::invocation_artifact(artifact)
    }
}

/// The private listing port implemented by the concrete production executor.
trait ListingExecutor: ArtifactExecutor {
    /// The exact aggregate allowance owned by this executor.
    fn listing_aggregate_limit(&self) -> NonZeroU64;

    /// Binds one invocation input beneath this executor's exact root.
    fn write_projection(
        &self,
        relative: RepositoryPath,
        document: &[u8],
        limit: NonZeroU64,
    ) -> Result<OwnedArtifactPath, process::ArtifactCause>;

    /// Mints one request under this executor's own root token.
    fn listing_request(
        &self,
        child: ChildRequest,
        stdout: RepositoryPath,
        limit: NonZeroU64,
    ) -> ArtifactRequest;

    /// Executes one listing through this port's cancellation boundary.
    fn execute_listing_cancellable(
        &self,
        request: &ArtifactRequest,
        cancellation: &Cancellation,
    ) -> Result<ChildExecution<ArtifactResult, ArtifactCancellation>, process::Error>;
}

impl ListingExecutor for ProcessArtifactExecutor {
    #[inline]
    fn listing_aggregate_limit(&self) -> NonZeroU64 {
        self.aggregate_limit()
    }

    #[inline]
    fn write_projection(
        &self,
        relative: RepositoryPath,
        document: &[u8],
        limit: NonZeroU64,
    ) -> Result<OwnedArtifactPath, process::ArtifactCause> {
        self.write_input(relative, document, limit)
    }

    #[inline]
    fn listing_request(
        &self,
        mut child: ChildRequest,
        stdout: RepositoryPath,
        limit: NonZeroU64,
    ) -> ArtifactRequest {
        child.environment = self.cargo_environment();
        self.request(child, stdout, limit)
    }

    #[inline]
    fn execute_listing_cancellable(
        &self,
        request: &ArtifactRequest,
        cancellation: &Cancellation,
    ) -> Result<ChildExecution<ArtifactResult, ArtifactCancellation>, process::Error> {
        self.execute_artifact_cancellable(request, cancellation)
    }
}

/// Acquires and proves every listing for one captured target set.
///
/// The caller-owned executor is borrowed through the initial, global,
/// and target-specific phases so every artifact shares one root and
/// aggregate allowance.
///
/// # Errors
///
/// Returns the first listing, attribution, or projection error and
/// starts no later phase.
#[inline]
pub fn acquire_selections(
    executor: &ProcessArtifactExecutor,
    directory: &Path,
    targets: &[TargetFunction],
    snapshot: &TreeSources<'_>,
    configuration: &BuildConfiguration,
) -> Result<TargetSelections, Error> {
    acquire_selections_with(executor, directory, targets, snapshot, configuration)
}

/// Acquires every listing under the caller's exact cancellation authority.
#[inline]
pub(crate) fn acquire_selections_cancellable(
    executor: &ProcessArtifactExecutor,
    directory: &Path,
    targets: &[TargetFunction],
    snapshot: &TreeSources<'_>,
    configuration: &BuildConfiguration,
    cancellation: &Cancellation,
) -> Result<TargetSelections, Error> {
    acquire_selections_with_cancellation(
        executor,
        directory,
        targets,
        snapshot,
        configuration,
        cancellation,
    )
}

/// Generic core retained only so deterministic fakes exercise ordering.
fn acquire_selections_with(
    executor: &dyn ListingExecutor,
    directory: &Path,
    targets: &[TargetFunction],
    snapshot: &TreeSources<'_>,
    configuration: &BuildConfiguration,
) -> Result<TargetSelections, Error> {
    acquire_selections_with_cancellation(
        executor,
        directory,
        targets,
        snapshot,
        configuration,
        &Cancellation::new(),
    )
}

/// Cancellable generic core retained so deterministic fakes exercise ordering.
fn acquire_selections_with_cancellation(
    executor: &dyn ListingExecutor,
    directory: &Path,
    targets: &[TargetFunction],
    snapshot: &TreeSources<'_>,
    configuration: &BuildConfiguration,
    cancellation: &Cancellation,
) -> Result<TargetSelections, Error> {
    let listing = list_with_cancellation(executor, directory, configuration, cancellation)?;
    let attributed = attribute(listing, targets, snapshot)?;
    if targets.is_empty() {
        return Err(attributed.listing().refusal(Error::EmptySelection));
    }
    let selection = prove_selection_with_cancellation(
        executor,
        directory,
        attributed,
        configuration,
        cancellation,
    )?;
    prove_targets_with_cancellation(
        executor,
        directory,
        selection,
        targets,
        configuration,
        cancellation,
    )
}

/// Proves an attributed candidate selection with a second exact list.
///
/// # Errors
///
/// Returns an error when selection rendering or the second child
/// fails, or when the full candidate sets differ in any field.
#[inline]
pub fn prove_selection(
    executor: &ProcessArtifactExecutor,
    directory: &Path,
    attributed: AttributedListing,
    configuration: &BuildConfiguration,
) -> Result<Selection, Error> {
    prove_selection_with(executor, directory, attributed, configuration)
}

/// Generic core retained only so deterministic fakes exercise projection.
fn prove_selection_with(
    executor: &dyn ListingExecutor,
    directory: &Path,
    attributed: AttributedListing,
    configuration: &BuildConfiguration,
) -> Result<Selection, Error> {
    prove_selection_with_cancellation(
        executor,
        directory,
        attributed,
        configuration,
        &Cancellation::new(),
    )
}

/// Cancellable generic core retained so deterministic fakes exercise projection.
fn prove_selection_with_cancellation(
    executor: &dyn ListingExecutor,
    directory: &Path,
    attributed: AttributedListing,
    configuration: &BuildConfiguration,
    cancellation: &Cancellation,
) -> Result<Selection, Error> {
    let names = attributed
        .candidates()
        .map(|(_target, candidate)| candidate.name())
        .collect::<Vec<_>>();
    if names.is_empty() {
        return Ok(Selection {
            attributed,
            proof: SelectionProof::Empty,
        });
    }
    let refuse = |source| attributed.listing().refusal(source);
    let regex = exact_regex(&names).map_err(&refuse)?;
    let projection = projection_document(&attributed.projections)
        .and_then(|document| {
            prepare_projection(
                executor,
                RepositoryPath::invocation_artifact(
                    InvocationArtifactPath::GlobalMutationProjection,
                ),
                &document,
            )
        })
        .map_err(&refuse)?;
    let files = attributed
        .candidates()
        .map(|(_target, candidate)| candidate.attribution().1)
        .collect::<BTreeSet<_>>();
    let mut arguments = cargo_mutants_arguments(configuration);
    arguments.push("--workspace".to_owned());
    arguments.extend(["--list".to_owned(), "--json".to_owned()]);
    for file in files {
        arguments.push("--file".to_owned());
        arguments.push(file.to_string());
    }
    arguments.push("--re".to_owned());
    arguments.push(regex.clone());
    arguments.push("--in-diff".to_owned());
    arguments.push(projection.path().to_string_lossy().into_owned());
    let proof = acquire_cancellable(
        executor,
        ChildRequest {
            program: "cargo".to_owned(),
            arguments,
            directory: directory.to_path_buf(),
            environment: Vec::new(),
            stdout_capture: StdoutCapture::Diagnostic,
        },
        ListingKind::Global,
        cancellation,
    )?;
    let intended = attributed
        .candidates()
        .map(|(_target, candidate)| (candidate.name(), candidate))
        .collect::<BTreeMap<_, _>>();
    let projected = proof
        .candidates()
        .iter()
        .map(|candidate| (candidate.name(), candidate))
        .collect::<BTreeMap<_, _>>();
    if proof.reported_names.len() != intended.len() || intended != projected {
        let (kind, request, result) = proof.refusal_parts();
        let source = Error::Projection {
            intended: Box::new(attributed),
            proof: Box::new(proof),
        };
        return Err(Error::CompletedListing {
            failure: CompletedListingRefusal::new(kind, request, result, source),
        });
    }
    Ok(Selection {
        attributed,
        proof: SelectionProof::Exact {
            listing: Box::new(proof),
            projection,
            regex,
        },
    })
}

/// Proves every requested target's own candidate projection.
///
/// Empty target sets are explicit and start no child. Every non-empty
/// set runs its own second listing; a global proof cannot authorize a
/// narrower task regex.
///
/// # Errors
///
/// Returns an error for duplicate or foreign targets, a failed child,
/// or any target-specific candidate mismatch.
#[inline]
pub fn prove_targets(
    executor: &ProcessArtifactExecutor,
    directory: &Path,
    source: Selection,
    targets: &[TargetFunction],
    configuration: &BuildConfiguration,
) -> Result<TargetSelections, Error> {
    prove_targets_with(executor, directory, source, targets, configuration)
}

/// Generic core retained only so deterministic fakes exercise projection.
fn prove_targets_with(
    executor: &dyn ListingExecutor,
    directory: &Path,
    source: Selection,
    targets: &[TargetFunction],
    configuration: &BuildConfiguration,
) -> Result<TargetSelections, Error> {
    prove_targets_with_cancellation(
        executor,
        directory,
        source,
        targets,
        configuration,
        &Cancellation::new(),
    )
}

/// Cancellable generic core retained so deterministic fakes exercise projection.
fn prove_targets_with_cancellation(
    executor: &dyn ListingExecutor,
    directory: &Path,
    source: Selection,
    targets: &[TargetFunction],
    configuration: &BuildConfiguration,
    cancellation: &Cancellation,
) -> Result<TargetSelections, Error> {
    let refusal_listing = match &source.proof {
        SelectionProof::Empty => source.attributed().listing(),
        SelectionProof::Exact { listing, .. } => listing,
    };
    let mut requested = BTreeSet::new();
    for target in targets {
        if !requested.insert(target.key()) {
            return Err(refusal_listing.refusal(Error::DuplicateTarget {
                qualified: target.key().qualified(),
            }));
        }
    }
    for (target, _candidate) in source.attributed().candidates() {
        if !requested.contains(target) {
            return Err(refusal_listing.refusal(Error::UnrequestedTarget {
                qualified: target.qualified(),
            }));
        }
    }
    let mut proven = Vec::with_capacity(targets.len());
    for (target_index, target) in (0..).zip(targets) {
        proven.push(prove_target_with_cancellation(
            executor,
            directory,
            &source,
            target,
            target_index,
            configuration,
            cancellation,
        )?);
    }
    Ok(TargetSelections {
        source,
        targets: proven,
        configuration: configuration.clone(),
    })
}

/// Proves one requested target's exact candidate and span projection.
fn prove_target_with_cancellation(
    executor: &dyn ListingExecutor,
    directory: &Path,
    source: &Selection,
    target: &TargetFunction,
    target_index: u64,
    configuration: &BuildConfiguration,
    cancellation: &Cancellation,
) -> Result<TargetSelection, Error> {
    let global_proof = match &source.proof {
        SelectionProof::Empty => {
            return Ok(TargetSelection {
                file: target.id().file.clone(),
                names: Vec::new(),
                proof: TargetProof::Empty,
                target: target.key().clone(),
            });
        }
        SelectionProof::Exact { listing, .. } => listing,
    };
    let intended = source
        .attributed()
        .candidates()
        .filter(|(found, _candidate)| *found == target.key())
        .map(|(_found, candidate)| (candidate.name(), candidate))
        .collect::<BTreeMap<_, _>>();
    let names = intended
        .keys()
        .map(|name| (*name).to_owned())
        .collect::<Vec<_>>();
    if names.is_empty() {
        return Ok(TargetSelection {
            file: target.id().file.clone(),
            names,
            proof: TargetProof::Empty,
            target: target.key().clone(),
        });
    }
    let name_refs = names.iter().map(String::as_str).collect::<Vec<_>>();
    let regex = render_exact_regex(&name_refs);
    let refuse = |cause| global_proof.refusal(cause);
    let projection = projection_document(
        source
            .attributed
            .projections
            .iter()
            .filter(|projection| &projection.target == target.key()),
    )
    .and_then(|document| {
        prepare_projection(
            executor,
            RepositoryPath::invocation_artifact(InvocationArtifactPath::TargetMutationProjection(
                target_index,
            )),
            &document,
        )
    })
    .map_err(&refuse)?;
    let child = target_listing_request(configuration, target, &regex, &projection, directory);
    let proof = acquire_cancellable(
        executor,
        child,
        ListingKind::Target {
            index: target_index,
        },
        cancellation,
    )?;
    let projected = proof
        .candidates()
        .iter()
        .map(|candidate| (candidate.name(), candidate))
        .collect::<BTreeMap<_, _>>();
    if proof.reported_names.len() != intended.len() || intended != projected {
        let (kind, request, result) = proof.refusal_parts();
        let cause = Error::TargetProjection {
            intended: names.into_boxed_slice(),
            proof: Box::new(proof),
            target: Box::new(target.key().clone()),
        };
        return Err(Error::CompletedListing {
            failure: CompletedListingRefusal::new(kind, request, result, cause),
        });
    }
    Ok(TargetSelection {
        file: target.id().file.clone(),
        names,
        proof: TargetProof::Exact {
            listing: Box::new(proof),
            projection,
            regex,
        },
        target: target.key().clone(),
    })
}

/// Builds the target relisting with its paired candidate and span constraints.
fn target_listing_request(
    configuration: &BuildConfiguration,
    target: &TargetFunction,
    regex: &str,
    projection: &OwnedArtifactPath,
    directory: &Path,
) -> ChildRequest {
    let mut arguments = cargo_mutants_arguments(configuration);
    arguments.extend([
        "--package".to_owned(),
        target.key().target.package.text().to_owned(),
        "--list".to_owned(),
        "--json".to_owned(),
        "--file".to_owned(),
        target.id().file.to_string(),
        "--re".to_owned(),
        regex.to_owned(),
        "--in-diff".to_owned(),
        projection.path().to_string_lossy().into_owned(),
    ]);
    ChildRequest {
        program: "cargo".to_owned(),
        arguments,
        directory: directory.to_path_buf(),
        environment: Vec::new(),
        stdout_capture: StdoutCapture::Diagnostic,
    }
}

/// Runs the pinned machine-readable cargo-mutants listing command.
///
/// # Errors
///
/// Returns an error when the child cannot run, exits unsuccessfully,
/// or reports a listing outside the pinned schema.
#[inline]
pub fn list(
    executor: &ProcessArtifactExecutor,
    directory: &Path,
    configuration: &BuildConfiguration,
) -> Result<Listing, Error> {
    list_with(executor, directory, configuration)
}

/// Generic core retained only so deterministic fakes exercise acquisition.
fn list_with(
    executor: &dyn ListingExecutor,
    directory: &Path,
    configuration: &BuildConfiguration,
) -> Result<Listing, Error> {
    list_with_cancellation(executor, directory, configuration, &Cancellation::new())
}

/// Cancellable generic core retained so deterministic fakes exercise acquisition.
fn list_with_cancellation(
    executor: &dyn ListingExecutor,
    directory: &Path,
    configuration: &BuildConfiguration,
    cancellation: &Cancellation,
) -> Result<Listing, Error> {
    let mut arguments = cargo_mutants_arguments(configuration);
    arguments.push("--workspace".to_owned());
    arguments.extend(["--list".to_owned(), "--json".to_owned()]);
    acquire_cancellable(
        executor,
        ChildRequest {
            program: "cargo".to_owned(),
            arguments,
            directory: directory.to_path_buf(),
            environment: Vec::new(),
            stdout_capture: StdoutCapture::Diagnostic,
        },
        ListingKind::Initial,
        cancellation,
    )
}

/// Executes and projects one exact listing request.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "ordinary generic seam is exercised by unit fakes")
)]
fn acquire(
    executor: &dyn ListingExecutor,
    child: ChildRequest,
    kind: ListingKind,
) -> Result<Listing, Error> {
    acquire_cancellable(executor, child, kind, &Cancellation::new())
}

/// Executes and projects one exact listing request under cancellation.
fn acquire_cancellable(
    executor: &dyn ListingExecutor,
    child: ChildRequest,
    kind: ListingKind,
    cancellation: &Cancellation,
) -> Result<Listing, Error> {
    acquire_with_cancellation(
        executor,
        child,
        kind,
        kind.relative(),
        LISTING_ARTIFACT_LIMIT,
        cancellation,
    )
}

/// Executes one listing from independently proven inputs under cancellation.
fn acquire_with_cancellation(
    executor: &dyn ListingExecutor,
    child: ChildRequest,
    kind: ListingKind,
    artifact: RepositoryPath,
    limit: NonZeroU64,
    cancellation: &Cancellation,
) -> Result<Listing, Error> {
    let aggregate_limit = executor.listing_aggregate_limit().get();
    if aggregate_limit != LISTING_AGGREGATE_LIMIT_BYTES {
        return Err(Error::ArtifactBudget {
            expected: LISTING_AGGREGATE_LIMIT_BYTES,
            found: aggregate_limit,
        });
    }
    let request = executor.listing_request(child, artifact, limit);
    let execution = executor
        .execute_listing_cancellable(&request, cancellation)
        .map_err(|source| Error::Process { source })?;
    let result = match execution {
        ChildExecution::Completed(result) => Arc::new(result),
        ChildExecution::Cancelled(cancelled) => {
            return Err(Error::Cancelled {
                failure: ListingCancellation::new(kind, cancelled, cancellation.snapshot()),
            });
        }
    };
    if let Completion::Failed { exit } = result.child().completion {
        let source = Error::Failed {
            exit,
            observation: Box::new(result.child().observation.clone()),
            request: Box::new(request.clone()),
        };
        return Err(Error::CompletedListing {
            failure: CompletedListingRefusal::new(kind, request, result, source),
        });
    }
    let parsed = match parse_reader(result.stdout().reader()) {
        Ok(parsed) => parsed,
        Err(source) => {
            return Err(Error::CompletedListing {
                failure: CompletedListingRefusal::new(kind, request, result, source),
            });
        }
    };
    Ok(Listing {
        artifact: ListingArtifact {
            path: request.stdout().clone(),
            total_bytes: result.stdout().total_bytes(),
        },
        candidates: parsed.candidates,
        completed: Arc::clone(&result),
        kind,
        reported_names: parsed.reported_names,
        request,
    })
}

/// Parses one complete cargo-mutants 27.1.0 list document.
///
/// # Errors
///
/// Returns an error when the JSON differs from the pinned schema or
/// any candidate violates the validated source model.
#[inline]
pub fn parse(json: &str) -> Result<Vec<Candidate>, Error> {
    parse_reader(json.as_bytes()).map(|parsed| parsed.candidates)
}

/// Every reported name plus the function-attributed candidate subset.
struct ParsedListing {
    candidates: Vec<Candidate>,
    reported_names: Vec<String>,
}

/// Parses one listing from its complete retained reader capability.
fn parse_reader(reader: impl Read) -> Result<ParsedListing, Error> {
    let listed =
        serde_json::from_reader::<_, Vec<RawListedCandidate>>(reader).map_err(|source| {
            Error::Parse {
                detail: source.to_string(),
            }
        })?;
    let reported_names = listed
        .iter()
        .map(RawListedCandidate::name)
        .map(str::to_owned)
        .collect();
    let candidates = listed
        .into_iter()
        .filter_map(|entry| match entry {
            RawListedCandidate::Attributed(raw) => Some(Candidate::try_from(raw)),
            RawListedCandidate::NonFunction(_raw) => None,
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ParsedListing {
        candidates,
        reported_names,
    })
}

/// One closed cargo-mutants 27.1.0 outcome state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
enum OutcomeSummary {
    /// The unmutated baseline passed.
    Success,
    /// The selected tests caught the mutant.
    CaughtMutant,
    /// The mutant survived the selected tests.
    MissedMutant,
    /// The explicit test budget expired.
    Timeout,
    /// The mutant did not compile.
    Unviable,
}

/// One baseline or structured mutant outcome before total accounting.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Outcome {
    candidate: Option<MutationCandidate>,
    summary: OutcomeSummary,
}

impl Outcome {
    /// The structured mutant, absent only for the baseline.
    #[inline]
    #[must_use]
    const fn candidate(&self) -> Option<&MutationCandidate> {
        self.candidate.as_ref()
    }

    /// The tool-reported state.
    #[inline]
    #[must_use]
    const fn summary(&self) -> OutcomeSummary {
        self.summary
    }
}

/// One structurally valid pinned outcome document.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Outcomes {
    items: Vec<Outcome>,
    total_mutants: u64,
    success: u64,
    missed: u64,
    caught: u64,
    timeout: u64,
    unviable: u64,
}

/// One explicitly identified accounted candidate and its state.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AccountedOutcome {
    candidate: MutationCandidate,
    summary: AccountedSummary,
}

/// One planned candidate's explicit accounted state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AccountedSummary {
    Caught,
    Missed,
    TimedOut,
    Unviable,
    Unaccounted,
}

/// One outcome per selected candidate in canonical name order.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AccountedOutcomes {
    entries: Vec<AccountedOutcome>,
}

impl AccountedOutcomes {
    /// The identified states in canonical selected-name order.
    #[inline]
    #[must_use]
    fn entries(&self) -> &[AccountedOutcome] {
        &self.entries
    }
}

impl AccountedOutcome {
    /// The exact structured candidate this state accounts for.
    #[inline]
    #[must_use]
    const fn candidate(&self) -> &MutationCandidate {
        &self.candidate
    }

    /// The candidate's tool-reported state.
    #[inline]
    #[must_use]
    const fn summary(&self) -> AccountedSummary {
        self.summary
    }
}

/// One private mutation-class verdict with located evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ClassReport {
    caught: Vec<MutationCandidate>,
    missed: Vec<MutationCandidate>,
    timed_out: Vec<MutationCandidate>,
    unaccounted: Vec<MutationCandidate>,
    unviable: Vec<MutationCandidate>,
}

#[cfg_attr(not(test), expect(dead_code, reason = "sealed by a later atom"))]
impl ClassReport {
    /// Whether this class has no survivor, timeout, or missing outcome.
    #[inline]
    #[must_use]
    const fn passed(&self) -> bool {
        self.missed.is_empty() && self.timed_out.is_empty() && self.unaccounted.is_empty()
    }

    /// Caught, missed, timed-out, unaccounted, and unviable counts.
    #[inline]
    #[must_use]
    const fn counts(&self) -> (usize, usize, usize, usize, usize) {
        (
            self.caught.len(),
            self.missed.len(),
            self.timed_out.len(),
            self.unaccounted.len(),
            self.unviable.len(),
        )
    }

    /// Surviving mutants that fail this class.
    #[inline]
    #[must_use]
    fn missed(&self) -> &[MutationCandidate] {
        &self.missed
    }

    /// Timed-out mutants that fail this class.
    #[inline]
    #[must_use]
    fn timed_out(&self) -> &[MutationCandidate] {
        &self.timed_out
    }

    /// Planned mutants omitted from an otherwise consistent report.
    #[inline]
    #[must_use]
    fn unaccounted(&self) -> &[MutationCandidate] {
        &self.unaccounted
    }

    /// Non-gating unviable mutants retained for later reporting.
    #[inline]
    #[must_use]
    fn unviable(&self) -> &[MutationCandidate] {
        &self.unviable
    }
}

/// Projects canonical accounted entries into non-empty gating evidence.
fn gating_failures(accounted: &AccountedOutcomes) -> Option<MutationFailures> {
    let mut findings = accounted.entries().iter().filter_map(|entry| {
        let kind = match entry.summary() {
            AccountedSummary::Missed => MutationFailureKind::Surviving,
            AccountedSummary::TimedOut => MutationFailureKind::TimedOut,
            AccountedSummary::Unaccounted => MutationFailureKind::Unaccounted,
            AccountedSummary::Caught | AccountedSummary::Unviable => return None,
        };
        Some(MutationFailure {
            candidate: entry.candidate().clone(),
            kind,
        })
    });
    let first = findings.next()?;
    Some(MutationFailures::new(first, findings.collect()))
}

/// Applies the ratified policy to one totally accounted class.
#[inline]
fn judge(accounted: &AccountedOutcomes) -> ClassReport {
    let mut report = ClassReport {
        caught: Vec::new(),
        missed: Vec::new(),
        timed_out: Vec::new(),
        unaccounted: Vec::new(),
        unviable: Vec::new(),
    };
    for entry in accounted.entries() {
        let candidate = entry.candidate().clone();
        match entry.summary() {
            AccountedSummary::Caught => report.caught.push(candidate),
            AccountedSummary::Missed => report.missed.push(candidate),
            AccountedSummary::TimedOut => report.timed_out.push(candidate),
            AccountedSummary::Unaccounted => report.unaccounted.push(candidate),
            AccountedSummary::Unviable => report.unviable.push(candidate),
        }
    }
    report
}

/// Produces the vacuous zero-mutant report only for an empty proof.
///
/// # Errors
///
/// Returns an error if the target proof contains any candidate.
#[inline]
fn judge_empty(selection: &TargetSelection) -> Result<ClassReport, Error> {
    if !selection.names().is_empty() || selection.proof().is_some() {
        return Err(accounting(
            "only an empty target proof has an empty verdict",
        ));
    }
    Ok(ClassReport {
        caught: Vec::new(),
        missed: Vec::new(),
        timed_out: Vec::new(),
        unaccounted: Vec::new(),
        unviable: Vec::new(),
    })
}

/// Accounts every structured outcome against one target proof.
///
/// # Errors
///
/// Returns an error for an empty proof, missing or duplicate baseline,
/// structured candidate drift, duplicate or illegal outcomes, or
/// inconsistent counters. Missing planned candidates become explicit
/// unaccounted findings.
#[inline]
fn account(selection: &TargetSelection, outcomes: &Outcomes) -> Result<AccountedOutcomes, Error> {
    let proof = selection.proof().ok_or_else(|| Error::OutcomeAccounting {
        detail: "an empty candidate set has no outcome document".to_owned(),
    })?;
    let selected = selection
        .names()
        .iter()
        .map(|name| {
            proof
                .candidates()
                .iter()
                .find(|candidate| candidate.name() == name)
                .ok_or_else(|| accounting("a selected name has no proven candidate"))
        })
        .collect::<Result<Vec<_>, Error>>()?;
    if selected.len() != proof.candidates().len() {
        return Err(accounting("the target proof has an unselected candidate"));
    }
    let mut summaries = vec![None; selected.len()];
    for outcome in &outcomes.items {
        let Some(candidate) = outcome.candidate() else {
            if outcome.summary() == OutcomeSummary::Timeout {
                return Err(accounting(&format!(
                    "the baseline test run exceeded {MUTANT_TIMEOUT_SECONDS} seconds; this should be unusual. \
                     Inspect the tests and the code under test. \
                     Simplify or optimize the tests and optimize the code without losing coverage or effectiveness."
                )));
            }
            if outcome.summary() != OutcomeSummary::Success {
                return Err(accounting("the baseline did not report Success"));
            }
            continue;
        };
        let Some(slot) = selected
            .iter()
            .zip(&mut summaries)
            .find_map(|(expected, slot)| (expected.projection() == candidate).then_some(slot))
        else {
            return Err(accounting(&format!(
                "outcome candidate `{}` differs from every selected projection",
                candidate.name()
            )));
        };
        let summary = match outcome.summary() {
            OutcomeSummary::CaughtMutant => AccountedSummary::Caught,
            OutcomeSummary::MissedMutant => AccountedSummary::Missed,
            OutcomeSummary::Timeout => AccountedSummary::TimedOut,
            OutcomeSummary::Unviable => AccountedSummary::Unviable,
            OutcomeSummary::Success => {
                return Err(accounting(
                    "a mutant reported the baseline-only Success state",
                ));
            }
        };
        if slot.replace(summary).is_some() {
            return Err(accounting(&format!(
                "selected candidate `{}` has multiple outcomes",
                candidate.name()
            )));
        }
    }
    let baseline = outcomes
        .items
        .iter()
        .filter(|outcome| outcome.candidate().is_none())
        .count();
    if baseline != 1 {
        return Err(accounting("the outcome document must contain one baseline"));
    }
    let counted = count_summaries(&summaries);
    let reported = [
        outcomes.caught,
        outcomes.missed,
        outcomes.timeout,
        outcomes.unviable,
    ]
    .map(|count| usize::try_from(count).ok());
    if outcomes.success != 0
        || usize::try_from(outcomes.total_mutants).ok() != Some(selected.len())
        || reported != counted.map(Some)
    {
        return Err(accounting(
            "reported counters differ from structured outcomes",
        ));
    }
    let entries = selected
        .into_iter()
        .zip(summaries)
        .map(|(candidate, summary)| AccountedOutcome {
            candidate: candidate.projection().clone(),
            summary: summary.unwrap_or(AccountedSummary::Unaccounted),
        })
        .collect();
    Ok(AccountedOutcomes { entries })
}

/// Builds one stable accounting refusal.
fn accounting(detail: &str) -> Error {
    Error::OutcomeAccounting {
        detail: detail.to_owned(),
    }
}

/// Counts each closed mutant state in report order.
fn count_summaries(summaries: &[Option<AccountedSummary>]) -> [usize; 4] {
    [
        AccountedSummary::Caught,
        AccountedSummary::Missed,
        AccountedSummary::TimedOut,
        AccountedSummary::Unviable,
    ]
    .map(|state| {
        summaries
            .iter()
            .filter(|summary| **summary == Some(state))
            .count()
    })
}

/// Parses structured outcomes from one retained raw execution.
///
/// An empty execution has no outcome document. Completed execution
/// evidence is borrowed so parsing cannot replace its generated request,
/// reaped child, or descriptor-authorized artifact.
///
/// # Errors
///
/// Returns an error for unknown fields, states, shapes, versions, or
/// invalid structured candidate evidence.
#[inline]
fn parse_outcomes(expected: &TaskId, execution: &Execution) -> Result<Option<Outcomes>, Error> {
    let found = match execution {
        Execution::Empty { task } => task,
        Execution::Completed { task, .. } => task.as_ref(),
    };
    if found != expected {
        return Err(Error::OutcomeTask {
            expected: Box::new(expected.clone()),
            found: Box::new(found.clone()),
        });
    }
    match execution {
        Execution::Empty { .. } => Ok(None),
        Execution::Completed { result, .. } => {
            let mut reader = result.artifact().reader();
            let raw = read_raw_outcomes(&mut reader)?;
            if raw.cargo_mutants_version != "27.1.0" {
                return Err(Error::OutcomeVersion {
                    found: raw.cargo_mutants_version,
                });
            }
            let items = raw
                .outcomes
                .into_iter()
                .map(|outcome| {
                    let candidate = match outcome.scenario {
                        RawScenario::Baseline => None,
                        RawScenario::Mutant(candidate) => Some((*candidate).try_into()?),
                    };
                    Ok(Outcome {
                        candidate,
                        summary: outcome.summary,
                    })
                })
                .collect::<Result<Vec<_>, Error>>()?;
            Ok(Some(Outcomes {
                items,
                total_mutants: raw.total_mutants,
                success: raw.success,
                missed: raw.missed,
                caught: raw.caught,
                timeout: raw.timeout,
                unviable: raw.unviable,
            }))
        }
    }
}

/// One reader that can restore retained evidence after schema parsing.
trait OutcomeDocument: Read + Seek {}

impl<Document> OutcomeDocument for Document where Document: Read + Seek {}

/// Parses and rewinds one retained outcome document.
fn read_raw_outcomes(reader: &mut dyn OutcomeDocument) -> Result<RawOutcomes, Error> {
    let parsed = serde_json::from_reader::<_, RawOutcomes>(&mut *reader).map_err(|source| {
        Error::OutcomeParse {
            detail: source.to_string(),
        }
    });
    let rewound = reader.rewind().map_err(|source| Error::OutcomeParse {
        detail: source.to_string(),
    });
    let raw = parsed?;
    rewound?;
    Ok(raw)
}

impl TryFrom<RawCandidate> for Candidate {
    type Error = Error;

    #[inline]
    fn try_from(raw: RawCandidate) -> Result<Self, Self::Error> {
        let invalid = |detail: String| Error::Candidate {
            name: raw.name.clone(),
            detail,
        };
        let function_span = raw.function.span.validated().map_err(&invalid)?;
        let mutation_span = raw.span.validated().map_err(&invalid)?;
        if function_span.start() > mutation_span.start()
            || mutation_span.end() > function_span.end()
        {
            return Err(invalid(
                "mutation span lies outside its function".to_owned(),
            ));
        }
        let file = RepositoryPath::parse(&raw.file).map_err(|error| invalid(error.to_string()))?;
        let function = Identifier::parse(&raw.function.function_name)
            .map_err(|error| invalid(error.to_string()))?;
        let package =
            PackageName::parse(&raw.package).map_err(|error| invalid(error.to_string()))?;
        Ok(Self {
            diff: raw.diff,
            projection: MutationCandidate::new(
                file,
                function,
                function_span,
                raw.genre,
                mutation_span,
                raw.name,
                package,
                raw.replacement,
                raw.function.return_type,
            ),
        })
    }
}

impl TryFrom<RawOutcomeCandidate> for MutationCandidate {
    type Error = Error;

    #[inline]
    fn try_from(raw: RawOutcomeCandidate) -> Result<Self, Self::Error> {
        Candidate::try_from(RawCandidate {
            diff: String::new(),
            file: raw.file,
            function: raw.function,
            genre: raw.genre,
            name: raw.name,
            package: raw.package,
            replacement: raw.replacement,
            span: raw.span,
        })
        .map(|candidate| candidate.projection)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[expect(dead_code, reason = "unused fields pin the complete schema")]
struct RawOutcomes {
    cargo_mutants_version: String,
    caught: u64,
    end_time: String,
    missed: u64,
    outcomes: Vec<RawOutcome>,
    start_time: String,
    success: u64,
    timeout: u64,
    total_mutants: u64,
    unviable: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[expect(dead_code, reason = "unused fields pin the complete schema")]
struct RawOutcome {
    diff_path: Option<String>,
    log_path: String,
    phase_results: Vec<RawPhaseResult>,
    scenario: RawScenario,
    summary: OutcomeSummary,
}

#[derive(Debug, Deserialize)]
enum RawScenario {
    Baseline,
    Mutant(Box<RawOutcomeCandidate>),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawOutcomeCandidate {
    file: String,
    function: RawFunction,
    genre: String,
    name: String,
    package: String,
    replacement: String,
    span: RawSpan,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[expect(dead_code, reason = "unused fields pin the complete schema")]
struct RawPhaseResult {
    argv: Vec<String>,
    duration: serde_json::Number,
    phase: RawPhase,
    process_status: RawProcessStatus,
}

#[derive(Debug, Deserialize)]
enum RawPhase {
    Build,
    Test,
}

#[derive(Debug, Deserialize)]
#[expect(dead_code, reason = "the failure code pins the complete schema")]
enum RawProcessStatus {
    Success,
    Timeout,
    Failure(i32),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(untagged)]
enum RawListedCandidate {
    Attributed(RawCandidate),
    NonFunction(RawNonFunctionCandidate),
}

impl RawListedCandidate {
    /// The exact external candidate name, regardless of attribution shape.
    fn name(&self) -> &str {
        match self {
            Self::Attributed(raw) => &raw.name,
            Self::NonFunction(raw) => &raw.name,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[expect(
    dead_code,
    reason = "unused fields pin the complete non-function schema"
)]
struct RawNonFunctionCandidate {
    diff: String,
    file: String,
    function: (),
    genre: String,
    name: String,
    package: String,
    replacement: String,
    span: RawSpan,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCandidate {
    diff: String,
    file: String,
    function: RawFunction,
    genre: String,
    name: String,
    package: String,
    replacement: String,
    span: RawSpan,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFunction {
    #[serde(deserialize_with = "function_item_name")]
    function_name: String,
    return_type: String,
    span: RawSpan,
}

fn function_item_name<'de, DeserializerType>(
    deserializer: DeserializerType,
) -> Result<String, DeserializerType::Error>
where
    DeserializerType: Deserializer<'de>,
{
    let qualified = String::deserialize(deserializer)?;
    Ok(qualified
        .rsplit_once("::")
        .map_or(qualified.as_str(), |(_owner, item)| item)
        .to_owned())
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSpan {
    end: RawPosition,
    start: RawPosition,
}

impl RawSpan {
    #[inline]
    fn validated(self) -> Result<SourceLocation, String> {
        let start = SourcePosition::new(self.start.line, self.start.column)
            .map_err(|error| error.to_string())?;
        let end = SourcePosition::new(self.end.line, self.end.column)
            .map_err(|error| error.to_string())?;
        SourceLocation::new(start, end).map_err(|error| error.to_string())
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPosition {
    column: u64,
    line: u64,
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    clippy::unwrap_in_result,
    reason = "tests fail by panicking; the harness reports the message"
)]
mod tests {
    /// Arranges an absent donor under the real listing authority for cold fallback.
    pub(super) fn cold_dependencies(plan: &MutationPlan) -> Artifacts {
        let root = PathBuf::from(
            plan.selections()
                .source()
                .attributed()
                .listing()
                .artifact()
                .path()
                .root()
                .to_string(),
        );
        Artifacts::new(root.join("missing-dependency-donor"), root, Vec::new())
    }
    fn global_projection(selection: &Selection) -> Option<&OwnedArtifactPath> {
        match &selection.proof {
            SelectionProof::Empty => None,
            SelectionProof::Exact { projection, .. } => Some(projection),
        }
    }
    use super::{
        AttributedListing, Candidate, Error as MutationError, Execution, ListingExecutor,
        OutcomeSummary, RawCandidate, RawFunction, RawPosition, RawSpan, Selection, SelectionProof,
        TargetSelections, account, attribute, bind_execution_input, exact_regex, execution_input,
        gating_failures, parse, parse_outcomes,
    };
    use crate::contracts::inventory::{SUPPORTED_RUNNER, parse as parse_inventory};
    use crate::contracts::map::{ContractMap, map_all};
    use crate::contracts::public::Contracts;
    use crate::dependency_seed::Artifacts;
    use crate::git::blob::TreeSources;
    use crate::git::command::{Completion as GitCompletion, Error as GitError, Runner};
    use crate::model::function::{
        CargoTarget, CfgActivity, ExplicitInputs, FunctionId, FunctionKey, Identifier, ModulePath,
        Owner, PackageName, SourceRange, TargetFunction, TargetKind, TargetName, Visibility,
    };
    use crate::model::repository::{
        AbsolutePath, BuildConfiguration, FeatureSelection, ObjectId, Profile, RepositoryPath,
        TargetTriple, ToolName, ToolProbe, ToolVersions, Version,
    };
    use crate::model::task::{Capture, FailedExit, JobLimit, Observation, TerminalState};
    use crate::plan::{MutationPlan, plan_mutation};
    use crate::process::{
        ArtifactCancellation, ArtifactCause, ArtifactExecutor, ArtifactRequest, ArtifactResult,
        CancellableChildExecution, Cancellation, CancellationSnapshot, ChildExecution,
        ChildRequest, ChildResult, Completion, Error, Executor, OwnedArtifactPath,
        ProcessArtifactExecutor, ProcessExecutor, StdoutCapture, default_execute_cancellable,
        materialize_cancellation_poison,
    };
    use core::cell::RefCell;
    use core::error::Error as _;
    use core::num::{NonZeroI32, NonZeroU8, NonZeroU64, NonZeroUsize};
    use core::ptr;
    use core::slice::from_ref;
    use std::collections::BTreeMap;
    use std::env;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use tempfile::{TempDir, tempdir};

    /// The fixed effective Cargo axes used by mutation adapter fixtures.
    pub(super) fn configuration() -> BuildConfiguration {
        BuildConfiguration {
            target: TargetTriple::parse("x86_64-unknown-linux-gnu").expect("the target must parse"),
            profile: Profile::Test,
            features: FeatureSelection::Default,
        }
    }

    #[test]
    fn pinned_cargo_mutants_accepts_the_effective_configuration_axes() {
        let mut arguments = super::cargo_mutants_arguments(&configuration());
        arguments.push("--version".to_owned());
        let request = ChildRequest {
            program: "cargo".to_owned(),
            arguments,
            directory: env::current_dir().expect("the test directory must resolve"),
            environment: Vec::new(),
            stdout_capture: StdoutCapture::Diagnostic,
        };

        let result = ProcessExecutor
            .execute(&request)
            .expect("the pinned cargo-mutants command must run");

        assert_eq!(result.completion, Completion::Succeeded);
        assert_eq!(
            result.observation.stdout().retained(),
            "cargo-mutants 27.1.0\n"
        );
    }

    /// Runs one fixture listing under the fixed effective configuration.
    fn list(
        executor: &dyn ListingExecutor,
        directory: &Path,
    ) -> Result<super::Listing, MutationError> {
        super::list_with(executor, directory, &configuration())
    }

    /// Proves one fixture selection under the fixed effective configuration.
    fn prove_selection(
        executor: &dyn ListingExecutor,
        directory: &Path,
        attributed: AttributedListing,
    ) -> Result<super::Selection, MutationError> {
        super::prove_selection_with(executor, directory, attributed, &configuration())
    }

    /// Proves fixture targets under the fixed effective configuration.
    fn prove_targets(
        executor: &dyn ListingExecutor,
        directory: &Path,
        source: super::Selection,
        targets: &[TargetFunction],
    ) -> Result<TargetSelections, MutationError> {
        super::prove_targets_with(executor, directory, source, targets, &configuration())
    }

    /// Projects retained child evidence only through the production boundary.
    pub(in crate::adapters::mutation) fn retained_observation(
        error: &MutationError,
    ) -> Option<Observation> {
        match super::observed_error(error) {
            Ok(TerminalState::Failed { observation, .. }) => Some(observation),
            Ok(_) | Err(_) => None,
        }
    }

    /// Exercises every retained and unretained task-failure observation shape.
    pub(in crate::adapters::mutation) fn exercise_observed_error_projection() {
        let (_owned, executor) = artifact_executor(super::LISTING_AGGREGATE_LIMIT_BYTES);
        let request = executor.request(
            ChildRequest {
                program: "cargo".to_owned(),
                arguments: vec!["mutants".to_owned()],
                directory: PathBuf::from("/workspace"),
                environment: Vec::new(),
                stdout_capture: StdoutCapture::Diagnostic,
            },
            RepositoryPath::parse("mutation/listings/cancelled.json")
                .expect("the cancellation path must parse"),
            NonZeroU64::MIN,
        );

        let before = Cancellation::new();
        before.request();
        let before_error = super::cancelled_listing_for_test(
            super::ListingKind::Initial,
            ArtifactCancellation::before_start_for_test(request.clone(), 0),
            &before,
        );
        assert!(retained_observation(&before_error).is_none());

        let reaped = Cancellation::new();
        reaped.request();
        let reaped_error = super::cancelled_listing_for_test(
            super::ListingKind::Initial,
            ArtifactCancellation::started_and_reaped_for_test(
                request,
                ChildResult {
                    completion: Completion::Succeeded,
                    observation: Observation::blank(),
                },
                0,
                tempfile::tempfile().expect("the retained descriptor must open"),
                0,
            ),
            &reaped,
        );
        assert_eq!(
            retained_observation(&reaped_error),
            Some(Observation::blank())
        );

        let failed = MutationError::Failed {
            exit: FailedExit::Code {
                code: NonZeroU8::MIN,
            },
            observation: Box::new(Observation::blank()),
            request: Box::new(
                list(&Fake::new("[]"), Path::new("/workspace"))
                    .expect("the empty listing must complete")
                    .request()
                    .clone(),
            ),
        };
        assert_eq!(retained_observation(&failed), Some(Observation::blank()));
        let observed = MutationError::ObservedOutcome {
            source: Box::new(MutationError::EmptySelection),
            observation: Box::new(Observation::blank()),
        };
        assert_eq!(retained_observation(&observed), Some(Observation::blank()));

        let artifact_error = super::acquire_with_cancellation(
            &Fake::new("[]"),
            ChildRequest {
                program: "cargo".to_owned(),
                arguments: vec!["mutants".to_owned()],
                directory: PathBuf::from("/workspace"),
                environment: Vec::new(),
                stdout_capture: StdoutCapture::Diagnostic,
            },
            super::ListingKind::Initial,
            RepositoryPath::parse("mutation/listings/limited.json")
                .expect("the limited path must parse"),
            NonZeroU64::MIN,
            &Cancellation::new(),
        )
        .expect_err("the listing must exceed its local artifact budget");
        assert!(matches!(
            artifact_error,
            MutationError::Process {
                source: Error::ArtifactExecution { .. },
            }
        ));
        assert!(retained_observation(&artifact_error).is_some());

        plan_mutation::preserves_a_reaped_generated_artifact_observation();
        assert!(retained_observation(&MutationError::EmptySelection).is_none());
    }

    pub(super) const ATTRIBUTION_JSON: &str = r#"[{"diff":"patch","file":"alpha/src/lib.rs","function":{"function_name":"double_until","return_type":"-> u64","span":{"start":{"line":1,"column":1},"end":{"line":3,"column":2}}},"genre":"FnValue","name":"alpha/src/lib.rs:2:5: replace double_until -> u64 with 0","package":"alpha","replacement":"0","span":{"start":{"line":2,"column":5},"end":{"line":2,"column":6}}}]"#;
    pub(super) const JSON: &str = r#"[{"diff":"patch","file":"alpha/src/lib.rs","function":{"function_name":"double_until","return_type":"-> u64","span":{"start":{"line":4,"column":1},"end":{"line":10,"column":2}}},"genre":"FnValue","name":"alpha/src/lib.rs:6:5: replace double_until -> u64 with 0","package":"alpha","replacement":"0","span":{"start":{"line":6,"column":5},"end":{"line":9,"column":10}}}]"#;
    const NON_FUNCTION_JSON: &str = r#"[{"diff":"patch","file":"alpha/src/lib.rs","function":null,"genre":"BinaryOperator","name":"alpha/src/lib.rs:2:16: replace * with +","package":"alpha","replacement":"+","span":{"start":{"line":2,"column":16},"end":{"line":2,"column":17}}}]"#;
    const QUALIFIED_JSON: &str = r#"[{"diff":"patch","file":"alpha/src/lib.rs","function":{"function_name":"<impl fmt::Display for Error>::fmt","return_type":"-> fmt::Result","span":{"start":{"line":4,"column":1},"end":{"line":10,"column":2}}},"genre":"FnValue","name":"alpha/src/lib.rs:6:5: replace fmt -> fmt::Result with Ok(Default::default())","package":"alpha","replacement":"Ok(Default::default())","span":{"start":{"line":6,"column":5},"end":{"line":9,"column":10}}}]"#;
    const SOURCE: &str = "pub fn double_until() -> u64 {\n    0\n}\n";
    const INVENTORY: &str = r#"{"test-count":4,"rust-suites":{"alpha":{"package-name":"alpha","binary-id":"alpha","binary-name":"alpha","kind":"lib","status":"listed","testcases":{"tests::double_until::example":{"ignored":false,"filter-match":{"status":"matches"}},"proptests::double_until::holds":{"ignored":false,"filter-match":{"status":"matches"}},"tests::untouched::example":{"ignored":false,"filter-match":{"status":"matches"}},"proptests::untouched::holds":{"ignored":false,"filter-match":{"status":"matches"}}}}}}"#;
    const OUTCOMES: &[u8] = include_bytes!("../../fixture-harness/fixtures/mutants/outcomes.json");
    const ONE_OUTCOME: &[u8] = br#"{"cargo_mutants_version":"27.1.0","caught":1,"end_time":"end","missed":0,"outcomes":[{"diff_path":null,"log_path":"log/baseline.log","phase_results":[],"scenario":"Baseline","summary":"Success"},{"diff_path":"diff/mutant.diff","log_path":"log/mutant.log","phase_results":[],"scenario":{"Mutant":{"file":"alpha/src/lib.rs","function":{"function_name":"double_until","return_type":"-> u64","span":{"end":{"column":2,"line":3},"start":{"column":1,"line":1}}},"genre":"FnValue","name":"alpha/src/lib.rs:2:5: replace double_until -> u64 with 0","package":"alpha","replacement":"0","span":{"end":{"column":6,"line":2},"start":{"column":5,"line":2}}}},"summary":"CaughtMutant"}],"start_time":"start","success":0,"timeout":0,"total_mutants":1,"unviable":0}"#;

    fn raw_candidate() -> RawCandidate {
        RawCandidate {
            diff: "patch".to_owned(),
            file: "alpha/src/lib.rs".to_owned(),
            function: RawFunction {
                function_name: "double_until".to_owned(),
                return_type: "-> u64".to_owned(),
                span: RawSpan {
                    start: RawPosition { line: 4, column: 1 },
                    end: RawPosition {
                        line: 10,
                        column: 2,
                    },
                },
            },
            genre: "FnValue".to_owned(),
            name: "alpha/src/lib.rs:6:5: replace double_until -> u64 with 0".to_owned(),
            package: "alpha".to_owned(),
            replacement: "0".to_owned(),
            span: RawSpan {
                start: RawPosition { line: 6, column: 5 },
                end: RawPosition {
                    line: 9,
                    column: 10,
                },
            },
        }
    }

    mod completed_listing_refusal {
        mod partial_eq {
            #[expect(
                clippy::panic,
                reason = "the fixture rejects every foreign completed-evidence variant"
            )]
            mod eq {
                use super::super::super::{Fake, MutationError, list};
                use crate::adapters::mutation::{CompletedListingRefusal, ListingKind};
                use crate::process::ArtifactRequest;
                use std::path::{Path, PathBuf};

                fn completed_parse_failure() -> CompletedListingRefusal {
                    let error = list(&Fake::new("{"), Path::new("/workspace"))
                        .expect_err("the malformed completed listing must refuse");
                    let MutationError::CompletedListing { failure } = error else {
                        panic!("the parse refusal must retain completed listing evidence");
                    };
                    failure
                }

                #[test]
                fn preserves_reflexivity() {
                    let failure = completed_parse_failure();

                    assert_eq!(failure, failure.clone());
                }

                #[test]
                fn distinguishes_the_listing_phase() {
                    let failure = completed_parse_failure();

                    let mut changed_kind = failure.clone();
                    changed_kind.kind = ListingKind::Global;

                    assert_ne!(failure, changed_kind);
                }

                #[test]
                fn distinguishes_the_request() {
                    let failure = completed_parse_failure();

                    let mut changed_request = failure.clone();
                    let mut child = failure.request().child().clone();
                    child.directory = PathBuf::from("/other-workspace");
                    *changed_request.request = ArtifactRequest::new(
                        child,
                        failure.request().stdout().clone(),
                        failure.request().limit(),
                    );

                    assert_ne!(failure, changed_request);
                }

                #[test]
                fn distinguishes_the_source() {
                    let failure = completed_parse_failure();

                    let mut changed_source = failure.clone();
                    *changed_source.source = MutationError::Parse {
                        detail: "another schema refusal".to_owned(),
                    };

                    assert_ne!(failure, changed_source);
                }

                #[test]
                fn distinguishes_shared_result_identity() {
                    let failure = completed_parse_failure();

                    let mut changed_result = failure.clone();
                    changed_result.result = completed_parse_failure().result;

                    assert_ne!(failure, changed_result);
                }
            }
        }
    }

    mod listing_cancellation {
        mod partial_eq {
            mod eq {
                use super::super::super::cancelled_listing;
                use crate::adapters::mutation::{ListingCancellationCause, ListingKind};

                #[test]
                fn preserves_reflexivity() {
                    let failure = cancelled_listing(ListingCancellationCause::FailFast);

                    assert_eq!(failure, failure.clone());
                }

                #[test]
                fn distinguishes_the_listing_phase() {
                    let failure = cancelled_listing(ListingCancellationCause::FailFast);

                    let mut changed_kind = failure.clone();
                    changed_kind.kind = ListingKind::Global;

                    assert_ne!(failure, changed_kind);
                }

                #[test]
                fn constructs_every_cause() {
                    let expected = [
                        ListingCancellationCause::FailFast,
                        ListingCancellationCause::Interrupt,
                        ListingCancellationCause::Poisoned,
                    ];

                    let found = expected
                        .map(cancelled_listing)
                        .map(|failure| failure.cause());

                    assert_eq!(found, expected);
                }

                #[test]
                fn distinguishes_the_cause() {
                    let failure = cancelled_listing(ListingCancellationCause::FailFast);

                    let mut changed_cause = failure.clone();
                    changed_cause.cause = ListingCancellationCause::Interrupt;

                    assert_ne!(failure, changed_cause);
                }

                #[test]
                fn distinguishes_shared_evidence_identity() {
                    let failure = cancelled_listing(ListingCancellationCause::FailFast);

                    let mut changed_evidence = failure.clone();
                    changed_evidence.evidence =
                        cancelled_listing(ListingCancellationCause::FailFast).evidence;

                    assert_ne!(failure, changed_evidence);
                }
            }
        }
    }

    pub(in crate::adapters::mutation) mod error_display {
        use super::{Fake, MutationError, attributed, list, retained_observation};
        use crate::adapters::mutation::{
            ListingCancellationCause, ListingKind, completed_listing_for_test,
        };
        use crate::git::blob::Error as BlobError;
        use crate::model::repository::RepositoryPath;
        use crate::model::task::{FailedExit, Observation, TaskDiscriminator, TaskId};
        use crate::process::ArtifactCause;
        use crate::process::Error as ProcessError;
        use core::num::NonZeroU8;
        use std::path::Path;
        use std::sync::Arc;

        #[test]
        fn renders_listing_artifact_configuration_refusals() {
            let path = MutationError::ArtifactPath {
                detail: "reason".to_owned(),
            };
            let budget = MutationError::ArtifactBudget {
                expected: 64,
                found: 32,
            };

            assert_eq!(
                path.to_string(),
                "mutation listing artifact path is invalid: reason"
            );
            assert_eq!(
                budget.to_string(),
                "mutation listing aggregate budget is 32 bytes, expected 64"
            );
        }

        #[test]
        fn renders_an_invalid_artifact_topology() {
            let error = MutationError::InvalidTopology { detail: "reason" };

            assert_eq!(
                error.to_string(),
                "mutation artifact topology is invalid: reason"
            );
        }

        #[test]
        fn renders_an_invalid_candidate() {
            let error = MutationError::Candidate {
                name: "candidate".to_owned(),
                detail: "reason".to_owned(),
            };

            let rendered = error.to_string();

            assert_eq!(
                rendered,
                "cargo-mutants candidate `candidate` is invalid: reason"
            );
        }

        #[test]
        fn renders_an_invalid_listing() {
            let error = MutationError::Parse {
                detail: "reason".to_owned(),
            };

            let rendered = error.to_string();

            assert_eq!(rendered, "cargo-mutants listing is invalid: reason");
        }

        #[test]
        fn renders_a_duplicate_selection() {
            let error = MutationError::DuplicateSelection {
                candidate: "candidate".to_owned(),
            };

            let rendered = error.to_string();

            assert_eq!(
                rendered,
                "cargo-mutants candidate `candidate` is selected twice"
            );
        }

        #[test]
        fn renders_an_empty_selection() {
            let error = MutationError::EmptySelection;

            let rendered = error.to_string();

            assert_eq!(rendered, "an exact mutation selection cannot be empty");
        }

        #[test]
        fn renders_an_unsuccessful_listing() {
            let executor = Fake::new("[]");
            let listing = list(&executor, Path::new("/workspace"))
                .expect("the empty listing request must build");
            let error = MutationError::Failed {
                exit: FailedExit::Code {
                    code: NonZeroU8::new(2).expect("the exit must be non-zero"),
                },
                observation: Box::new(Observation::blank()),
                request: Box::new(listing.request().clone()),
            };

            assert_eq!(retained_observation(&error), Some(Observation::blank()));
            let rendered = error.to_string();

            assert_eq!(
                rendered,
                "cargo mutants --no-config --profile test --cargo-arg=--target=x86_64-unknown-linux-gnu --cargo-arg=--locked --workspace --list --json exited with exit code 2"
            );
        }

        #[test]
        fn renders_a_process_failure() {
            let error = MutationError::Process {
                source: ProcessError::Spawn {
                    command: "cargo mutants --list --json".to_owned(),
                    detail: "missing".to_owned(),
                },
            };

            let rendered = error.to_string();

            assert_eq!(
                rendered,
                "cargo-mutants child could not run: cargo mutants --list --json could not run: missing"
            );
        }

        #[test]
        fn renders_an_ambiguous_candidate() {
            let error = MutationError::Ambiguous {
                candidate: "candidate".to_owned(),
            };

            let rendered = error.to_string();

            assert_eq!(
                rendered,
                "cargo-mutants candidate `candidate` maps to multiple targets"
            );
        }

        #[test]
        fn renders_missing_captured_source() {
            let error = MutationError::Source {
                path: RepositoryPath::parse("alpha/src/lib.rs")
                    .expect("the repository path must parse"),
            };

            let rendered = error.to_string();

            assert_eq!(
                rendered,
                "captured after tree has no UTF-8 source for alpha/src/lib.rs"
            );
        }

        #[test]
        fn renders_an_invalid_target() {
            let error = MutationError::Target {
                function: Box::new(super::target("double_until").key().clone()),
                detail: "reason".to_owned(),
            };

            let rendered = error.to_string();

            assert_eq!(rendered, "mutation target double_until is invalid: reason");
        }

        #[test]
        fn renders_an_unattributed_candidate() {
            let error = MutationError::Unattributed {
                candidate: "candidate".to_owned(),
            };

            let rendered = error.to_string();

            assert_eq!(
                rendered,
                "cargo-mutants candidate `candidate` maps to no target"
            );
        }

        #[test]
        fn renders_a_selection_projection_failure() {
            let proof = list(&Fake::new("[]"), Path::new("/workspace"))
                .expect("the empty proof listing must build");
            let error = MutationError::Projection {
                intended: Box::new(attributed()),
                proof: Box::new(proof),
            };

            let rendered = error.to_string();

            assert_eq!(
                rendered,
                "mutation selection projected 1 intended candidates to 0 listed candidates"
            );
        }

        #[test]
        fn renders_a_duplicate_target() {
            let error = MutationError::DuplicateTarget {
                qualified: "double_until".to_owned(),
            };

            let rendered = error.to_string();

            assert_eq!(rendered, "mutation target double_until was requested twice");
        }

        #[test]
        fn renders_a_target_projection_failure() {
            let proof = list(&Fake::new("[]"), Path::new("/workspace"))
                .expect("the empty proof listing must build");
            let error = MutationError::TargetProjection {
                intended: vec!["candidate".to_owned()].into_boxed_slice(),
                proof: Box::new(proof),
                target: Box::new(super::target("double_until").key().clone()),
            };

            let rendered = error.to_string();

            assert_eq!(
                rendered,
                "mutation target double_until projected 1 candidates to 0 listed candidates"
            );
        }

        #[test]
        fn renders_an_unrequested_target() {
            let error = MutationError::UnrequestedTarget {
                qualified: "double_until".to_owned(),
            };

            let rendered = error.to_string();

            assert_eq!(
                rendered,
                "mutation candidate target double_until was not requested"
            );
        }

        #[test]
        fn renders_contract_and_outcome_refusals() {
            let contract = MutationError::ContractSelection {
                detail: "contract".to_owned(),
            };
            let accounting = MutationError::OutcomeAccounting {
                detail: "accounting".to_owned(),
            };
            let parse = MutationError::OutcomeParse {
                detail: "document".to_owned(),
            };
            let version = MutationError::OutcomeVersion {
                found: "28.0.0".to_owned(),
            };

            assert_eq!(
                contract.to_string(),
                "mutation contract selection is invalid: contract"
            );
            assert_eq!(
                accounting.to_string(),
                "mutation outcome accounting failed: accounting"
            );
            assert_eq!(
                parse.to_string(),
                "cargo-mutants outcomes are invalid: document"
            );
            assert_eq!(
                version.to_string(),
                "cargo-mutants outcomes report unsupported version 28.0.0"
            );
        }

        #[test]
        fn renders_task_and_observed_outcome_refusals() {
            let expected = TaskId {
                target: super::target("double_until").key().clone(),
                discriminator: TaskDiscriminator::MutationUnit,
            };
            let found = TaskId {
                target: super::target("double_until").key().clone(),
                discriminator: TaskDiscriminator::MutationProperty,
            };
            let task = MutationError::OutcomeTask {
                expected: Box::new(expected.clone()),
                found: Box::new(found),
            };
            let observed = MutationError::ObservedOutcome {
                source: Box::new(MutationError::OutcomeTask {
                    expected: Box::new(expected.clone()),
                    found: Box::new(expected.clone()),
                }),
                observation: Box::new(Observation::blank()),
            };
            let unplanned = MutationError::UnplannedTask {
                task: Box::new(expected),
            };

            assert!(task.to_string().contains("differs from expected task"));
            assert!(observed.to_string().contains("differs from expected task"));
            assert!(unplanned.to_string().contains("is not in the sealed plan"));
        }

        #[test]
        fn renders_source_and_projection_input_refusals() {
            let path =
                RepositoryPath::parse("alpha/src/lib.rs").expect("the source path must parse");
            let source_read = MutationError::SourceRead {
                source: BlobError::Listing {
                    path,
                    detail: "malformed".to_owned(),
                },
            };
            let input = MutationError::ProjectionInput {
                detail: "invalid range".to_owned(),
            };
            let artifact = MutationError::ProjectionArtifact {
                path: RepositoryPath::parse("projection.diff")
                    .expect("the projection path must parse"),
                source: Box::new(ArtifactCause::Io {
                    operation: "write",
                    detail: "refused".to_owned(),
                }),
            };

            assert!(source_read.to_string().contains("malformed"));
            assert_eq!(
                input.to_string(),
                "mutation target-span projection is invalid: invalid range"
            );
            assert_eq!(
                artifact.to_string(),
                "cannot write mutation target-span projection projection.diff: write failed: refused"
            );
        }

        #[test]
        fn delegates_completed_and_observed_listing_refusals() {
            let listing = list(&Fake::new("[]"), Path::new("/workspace"))
                .expect("the empty listing must build");
            let completed = completed_listing_for_test(
                ListingKind::Global,
                listing.request().clone(),
                Arc::clone(&listing.completed),
                MutationError::Parse {
                    detail: "malformed".to_owned(),
                },
            );
            let cancelled = MutationError::Cancelled {
                failure: super::cancelled_listing(ListingCancellationCause::FailFast),
            };

            assert_eq!(
                completed.to_string(),
                "cargo-mutants listing is invalid: malformed"
            );
            assert!(cancelled.to_string().contains("stopped by fail-fast"));
        }

        /// Exercises every closed display arm from the exact owner contract.
        pub(in crate::adapters::mutation) fn exercise_all() {
            renders_listing_artifact_configuration_refusals();
            renders_an_invalid_artifact_topology();
            renders_an_invalid_candidate();
            renders_an_invalid_listing();
            renders_a_duplicate_selection();
            renders_an_empty_selection();
            renders_an_unsuccessful_listing();
            renders_a_process_failure();
            renders_an_ambiguous_candidate();
            renders_missing_captured_source();
            renders_an_invalid_target();
            renders_an_unattributed_candidate();
            renders_a_selection_projection_failure();
            renders_a_duplicate_target();
            renders_a_target_projection_failure();
            renders_an_unrequested_target();
            renders_contract_and_outcome_refusals();
            renders_task_and_observed_outcome_refusals();
            renders_source_and_projection_input_refusals();
            delegates_completed_and_observed_listing_refusals();
        }
    }

    pub(in crate::adapters::mutation) mod error {
        pub(in crate::adapters::mutation) mod class {
            use super::super::{Fake, MutationError, list, retained_observation};
            use crate::adapters::mutation::{ListingKind, completed_listing_for_test};
            use crate::failure::FailureClass;
            use crate::git::blob::Error as BlobError;
            use crate::model::repository::RepositoryPath;
            use crate::model::task::Observation;
            use crate::process::ArtifactCause;
            use std::path::Path;
            use std::sync::Arc;

            pub(in crate::adapters::mutation) fn exercise(detail: &str) {
                let input = MutationError::ProjectionInput {
                    detail: detail.to_owned(),
                };
                let artifact = MutationError::ProjectionArtifact {
                    path: RepositoryPath::parse("projection.diff")
                        .expect("the projection path must parse"),
                    source: Box::new(ArtifactCause::Io {
                        operation: "write invocation input",
                        detail: detail.to_owned(),
                    }),
                };

                assert_eq!(input.class(), FailureClass::Tooling);
                assert_eq!(artifact.class(), FailureClass::Tooling);

                let listing = list(&Fake::new("[]"), Path::new("/workspace"))
                    .expect("the empty listing must build");
                let completed = completed_listing_for_test(
                    ListingKind::Global,
                    listing.request().clone(),
                    Arc::clone(&listing.completed),
                    MutationError::Candidate {
                        name: "candidate".to_owned(),
                        detail: detail.to_owned(),
                    },
                );
                let observed = MutationError::ObservedOutcome {
                    source: Box::new(MutationError::EmptySelection),
                    observation: Box::new(Observation::blank()),
                };
                let source_read = MutationError::SourceRead {
                    source: BlobError::Listing {
                        path: RepositoryPath::parse("alpha/src/lib.rs")
                            .expect("the source path must parse"),
                        detail: detail.to_owned(),
                    },
                };
                let internal = MutationError::ArtifactPath {
                    detail: detail.to_owned(),
                };

                assert_eq!(completed.class(), FailureClass::Discovery);
                assert_eq!(observed.class(), FailureClass::Contract);
                assert_eq!(source_read.class(), FailureClass::Tooling);
                assert_eq!(internal.class(), FailureClass::Internal);
                assert!(retained_observation(&completed).is_some());
                assert_eq!(retained_observation(&observed), Some(Observation::blank()));
                assert!(retained_observation(&source_read).is_none());
                assert!(retained_observation(&internal).is_none());
            }

            #[test]
            fn classifies_a_target_span_projection_refusal_as_tooling() {
                exercise("projection refused");
            }
        }

        pub(in crate::adapters::mutation) mod fmt {
            pub(in crate::adapters::mutation) mod display {
                pub(in crate::adapters::mutation) mod fmt {
                    use super::super::super::super::{MutationError, error_display};
                    use crate::model::repository::RepositoryPath;
                    use crate::process::ArtifactCause;
                    use std::sync::Once;

                    pub(in crate::adapters::mutation) fn exercise(detail: &str) {
                        static CLOSED_VARIANTS: Once = Once::new();
                        CLOSED_VARIANTS.call_once(error_display::exercise_all);
                        let input = MutationError::ProjectionInput {
                            detail: detail.to_owned(),
                        };
                        let artifact = MutationError::ProjectionArtifact {
                            path: RepositoryPath::parse("projection.diff")
                                .expect("the projection path must parse"),
                            source: Box::new(ArtifactCause::Io {
                                operation: "write invocation input",
                                detail: detail.to_owned(),
                            }),
                        };

                        assert_eq!(
                            input.to_string(),
                            format!("mutation target-span projection is invalid: {detail}")
                        );
                        assert_eq!(
                            artifact.to_string(),
                            format!(
                                "cannot write mutation target-span projection projection.diff: \
                                 write invocation input failed: {detail}"
                            )
                        );
                    }

                    #[test]
                    fn renders_a_target_span_projection_refusal() {
                        exercise("projection refused");
                    }
                }
            }
        }

        #[expect(
            clippy::module_inception,
            reason = "the contract path mirrors the exact Rust source identity"
        )]
        pub(in crate::adapters::mutation) mod error {
            #[expect(
                clippy::module_inception,
                reason = "the contract path mirrors the exact Rust source identity"
            )]
            pub(in crate::adapters::mutation) mod error {
                pub(in crate::adapters::mutation) mod source {
                    use super::super::super::super::{Fake, MutationError, list};
                    use crate::adapters::mutation::{ListingKind, completed_listing_for_test};
                    use crate::git::blob::Error as BlobError;
                    use crate::model::repository::RepositoryPath;
                    use crate::model::task::Observation;
                    use crate::process::ArtifactCause;
                    use crate::process::Error as ProcessError;
                    use core::error::Error as _;
                    use std::path::Path;
                    use std::sync::Arc;

                    pub(in crate::adapters::mutation) fn exercise(detail: &str) {
                        let input = MutationError::ProjectionInput {
                            detail: detail.to_owned(),
                        };
                        let artifact = MutationError::ProjectionArtifact {
                            path: RepositoryPath::parse("projection.diff")
                                .expect("the projection path must parse"),
                            source: Box::new(ArtifactCause::Io {
                                operation: "write invocation input",
                                detail: detail.to_owned(),
                            }),
                        };

                        assert!(input.source().is_none());
                        assert!(matches!(
                            artifact.source(),
                            Some(source) if source.to_string()
                                == format!("write invocation input failed: {detail}")
                        ));

                        let listing = list(&Fake::new("[]"), Path::new("/workspace"))
                            .expect("the empty listing must build");
                        let completed = completed_listing_for_test(
                            ListingKind::Global,
                            listing.request().clone(),
                            Arc::clone(&listing.completed),
                            MutationError::Parse {
                                detail: detail.to_owned(),
                            },
                        );
                        let observed = MutationError::ObservedOutcome {
                            source: Box::new(MutationError::OutcomeParse {
                                detail: detail.to_owned(),
                            }),
                            observation: Box::new(Observation::blank()),
                        };
                        let source_read = MutationError::SourceRead {
                            source: BlobError::Listing {
                                path: RepositoryPath::parse("alpha/src/lib.rs")
                                    .expect("the source path must parse"),
                                detail: detail.to_owned(),
                            },
                        };
                        let process = MutationError::Process {
                            source: ProcessError::Spawn {
                                command: "cargo mutants --list --json".to_owned(),
                                detail: detail.to_owned(),
                            },
                        };

                        assert!(completed.source().is_some());
                        assert!(observed.source().is_some());
                        assert!(source_read.source().is_some());
                        assert!(process.source().is_some());
                    }

                    #[test]
                    fn exposes_the_process_failure() {
                        let error = MutationError::Process {
                            source: ProcessError::Spawn {
                                command: "cargo mutants --list --json".to_owned(),
                                detail: "missing".to_owned(),
                            },
                        };

                        let source = error.source().map(ToString::to_string);

                        assert_eq!(
                            source,
                            Some("cargo mutants --list --json could not run: missing".to_owned())
                        );
                    }

                    #[test]
                    fn rejects_a_target_span_projection_without_a_source() {
                        exercise("projection refused");
                    }
                }
            }
        }
    }

    mod exact_regex {
        use super::{MutationError, exact_regex};

        #[test]
        fn anchors_names_and_escapes_only_metacharacters() {
            let regex = exact_regex(&["a/b.rs:1:2: replace * with -> in f"])
                .expect("the exact name must render");

            assert_eq!(regex, "^(?:a/b\\.rs:1:2: replace \\* with \\-> in f)$");
        }

        #[test]
        fn refuses_an_empty_selection() {
            let result = exact_regex(&[]);

            assert_eq!(result, Err(MutationError::EmptySelection));
        }

        #[test]
        fn refuses_a_duplicate_selection() {
            let result = exact_regex(&["candidate", "candidate"]);

            assert!(matches!(
                result,
                Err(MutationError::DuplicateSelection { .. })
            ));
        }
    }

    /// A cheap listing provider retaining the caller's real artifact authority.
    #[cfg(unix)]
    #[derive(Debug)]
    struct ListingFixture<'executor>(&'executor ProcessArtifactExecutor);

    #[cfg(unix)]
    impl Executor for ListingFixture<'_> {
        fn execute(&self, request: &ChildRequest) -> Result<ChildResult, Error> {
            self.0.execute(request)
        }

        #[inline]
        fn execute_cancellable(
            &self,
            request: &ChildRequest,
            cancellation: &Cancellation,
        ) -> Result<CancellableChildExecution, Error> {
            self.0.execute_cancellable(request, cancellation)
        }
    }

    #[cfg(unix)]
    impl ArtifactExecutor for ListingFixture<'_> {
        fn execute_artifact(&self, request: &ArtifactRequest) -> Result<ArtifactResult, Error> {
            self.0.execute_artifact(request)
        }
    }

    #[cfg(unix)]
    impl ListingExecutor for ListingFixture<'_> {
        fn listing_aggregate_limit(&self) -> NonZeroU64 {
            self.0.aggregate_limit()
        }

        fn write_projection(
            &self,
            relative: RepositoryPath,
            document: &[u8],
            limit: NonZeroU64,
        ) -> Result<OwnedArtifactPath, ArtifactCause> {
            self.0.write_input(relative, document, limit)
        }

        fn listing_request(
            &self,
            mut child: ChildRequest,
            stdout: RepositoryPath,
            limit: NonZeroU64,
        ) -> ArtifactRequest {
            assert_eq!(child.program, "cargo");
            assert_eq!(child.arguments.first().map(String::as_str), Some("mutants"));
            // Substitute the provider before minting the request: the retained
            // command must describe the native child that actually streamed JSON.
            child.program = "cat".to_owned();
            child.arguments = vec![
                child
                    .directory
                    .join(".cargo/listing.json")
                    .to_string_lossy()
                    .into_owned(),
            ];
            self.0.listing_request(child, stdout, limit)
        }

        fn execute_listing_cancellable(
            &self,
            request: &ArtifactRequest,
            cancellation: &Cancellation,
        ) -> Result<ChildExecution<ArtifactResult, ArtifactCancellation>, Error> {
            self.0.execute_artifact_cancellable(request, cancellation)
        }
    }

    #[derive(Debug)]
    pub(super) struct Fake {
        _fixture: TempDir,
        owned: TempDir,
        executor: ProcessArtifactExecutor,
        cancellation_ordinal: Option<usize>,
        exit: Option<NonZeroU8>,
        failure_ordinal: usize,
        output: String,
        projection_writable: bool,
        requests: RefCell<Vec<ArtifactRequest>>,
        source: PathBuf,
        listing_sources: Option<BTreeMap<RepositoryPath, PathBuf>>,
        stderr: String,
    }

    impl Fake {
        pub(super) fn new(output: &str) -> Self {
            Self::with_completion(output, "", None)
        }

        pub(super) fn failed(output: &str, stderr: &str, exit: NonZeroU8) -> Self {
            Self::with_completion(output, stderr, Some(exit))
        }

        fn with_read_only_projection(output: &str) -> Self {
            Self {
                projection_writable: false,
                ..Self::new(output)
            }
        }

        fn failing_at(output: &str, stderr: &str, exit: NonZeroU8, ordinal: usize) -> Self {
            Self {
                failure_ordinal: ordinal,
                ..Self::with_completion(output, stderr, Some(exit))
            }
        }

        fn cancelling_at(output: &str, ordinal: usize) -> Self {
            Self {
                cancellation_ordinal: Some(ordinal),
                ..Self::new(output)
            }
        }

        fn with_completion(output: &str, stderr: &str, exit: Option<NonZeroU8>) -> Self {
            Self::with_limit_and_completion(
                output,
                stderr,
                exit,
                super::LISTING_AGGREGATE_LIMIT_BYTES,
            )
        }

        fn with_limit(output: &str, limit: u64) -> Self {
            Self::with_limit_and_completion(output, "", None, limit)
        }

        fn with_limit_and_completion(
            output: &str,
            stderr: &str,
            exit: Option<NonZeroU8>,
            limit: u64,
        ) -> Self {
            let (owned, executor) = artifact_executor(limit);
            let fixture = tempdir().expect("the listing fixture root must build");
            let source = fixture.path().join("listing.json");
            fs::write(&source, output).expect("the listing fixture must be writable");
            Self {
                _fixture: fixture,
                owned,
                executor,
                cancellation_ordinal: None,
                exit,
                failure_ordinal: 0,
                output: output.to_owned(),
                projection_writable: true,
                requests: RefCell::new(Vec::new()),
                source,
                listing_sources: None,
                stderr: stderr.to_owned(),
            }
        }

        fn result(&self) -> ChildResult {
            let stdout_total = u64::try_from(self.output.len()).expect("stdout length must fit");
            let stderr_total = u64::try_from(self.stderr.len()).expect("stderr length must fit");
            ChildResult {
                completion: self
                    .exit
                    .map_or(Completion::Succeeded, |exit| Completion::Failed {
                        exit: FailedExit::Code { code: exit },
                    }),
                observation: Observation::captured(
                    Capture::new(&self.output, stdout_total).expect("stdout capture must build"),
                    Capture::new(&self.stderr, stderr_total).expect("stderr capture must build"),
                ),
            }
        }
    }

    impl Executor for Fake {
        fn execute(&self, _request: &ChildRequest) -> Result<ChildResult, Error> {
            Ok(self.result())
        }

        #[inline]
        fn execute_cancellable(
            &self,
            request: &ChildRequest,
            cancellation: &Cancellation,
        ) -> Result<CancellableChildExecution, Error> {
            default_execute_cancellable(self, request, cancellation)
        }
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "the deterministic test port asserts its root-bound request projection"
    )]
    impl ArtifactExecutor for Fake {
        fn execute_artifact(&self, request: &ArtifactRequest) -> Result<ArtifactResult, Error> {
            let ordinal = self.requests.borrow().len();
            self.requests.borrow_mut().push(request.clone());
            let exit = self
                .exit
                .filter(|_exit| ordinal == self.failure_ordinal)
                .map_or(0, NonZeroU8::get)
                .to_string();
            let source = self
                .listing_sources
                .as_ref()
                .map_or(&self.source, |sources| {
                    sources
                        .get(request.stdout().relative())
                        .expect("a configured listing must have its exact fixture source")
                });
            let child = ChildRequest {
                program: "sh".to_owned(),
                arguments: vec![
                    "-c".to_owned(),
                    "cat \"$1\"; printf '%s' \"$2\" >&2; exit \"$3\"".to_owned(),
                    "listing".to_owned(),
                    source.to_string_lossy().into_owned(),
                    self.stderr.clone(),
                    exit,
                ],
                directory: env::current_dir().expect("the current directory must exist"),
                environment: Vec::new(),
                stdout_capture: StdoutCapture::Diagnostic,
            };
            let actual =
                self.executor
                    .request(child, request.stdout().relative().clone(), request.limit());
            assert_eq!(actual.stdout(), request.stdout());
            self.executor.execute_artifact(&actual)
        }
    }

    impl ListingExecutor for Fake {
        fn listing_aggregate_limit(&self) -> NonZeroU64 {
            self.executor.aggregate_limit()
        }

        fn write_projection(
            &self,
            relative: RepositoryPath,
            document: &[u8],
            limit: NonZeroU64,
        ) -> Result<OwnedArtifactPath, ArtifactCause> {
            if !self.projection_writable {
                return Err(ArtifactCause::Io {
                    operation: "write injected projection",
                    detail: "the projection writer refused".to_owned(),
                });
            }
            self.executor.write_input(relative, document, limit)
        }

        fn listing_request(
            &self,
            child: ChildRequest,
            stdout: RepositoryPath,
            limit: NonZeroU64,
        ) -> ArtifactRequest {
            self.executor.request(child, stdout, limit)
        }

        fn execute_listing_cancellable(
            &self,
            request: &ArtifactRequest,
            cancellation: &Cancellation,
        ) -> Result<ChildExecution<ArtifactResult, ArtifactCancellation>, Error> {
            if self.cancellation_ordinal == Some(self.requests.borrow().len()) {
                cancellation.request();
            }
            super::default_execute_artifact_cancellable(
                self,
                request,
                cancellation,
                self.executor.used_bytes(),
            )
        }
    }

    #[derive(Debug)]
    pub(super) struct RefusingFake {
        _owned: TempDir,
        executor: ProcessArtifactExecutor,
        source: Error,
    }

    impl RefusingFake {
        pub(super) fn new(source: Error) -> Self {
            let (owned, executor) = artifact_executor(super::LISTING_AGGREGATE_LIMIT_BYTES);
            Self {
                _owned: owned,
                executor,
                source,
            }
        }
    }

    impl Executor for RefusingFake {
        fn execute(&self, _request: &ChildRequest) -> Result<ChildResult, Error> {
            Err(self.source.clone())
        }

        #[inline]
        fn execute_cancellable(
            &self,
            request: &ChildRequest,
            cancellation: &Cancellation,
        ) -> Result<CancellableChildExecution, Error> {
            default_execute_cancellable(self, request, cancellation)
        }
    }

    impl ArtifactExecutor for RefusingFake {
        fn execute_artifact(&self, _request: &ArtifactRequest) -> Result<ArtifactResult, Error> {
            Err(self.source.clone())
        }
    }

    impl ListingExecutor for RefusingFake {
        fn listing_aggregate_limit(&self) -> NonZeroU64 {
            self.executor.aggregate_limit()
        }

        fn write_projection(
            &self,
            relative: RepositoryPath,
            document: &[u8],
            limit: NonZeroU64,
        ) -> Result<OwnedArtifactPath, ArtifactCause> {
            self.executor.write_input(relative, document, limit)
        }

        fn listing_request(
            &self,
            child: ChildRequest,
            stdout: RepositoryPath,
            limit: NonZeroU64,
        ) -> ArtifactRequest {
            self.executor.request(child, stdout, limit)
        }

        fn execute_listing_cancellable(
            &self,
            request: &ArtifactRequest,
            cancellation: &Cancellation,
        ) -> Result<ChildExecution<ArtifactResult, ArtifactCancellation>, Error> {
            super::default_execute_artifact_cancellable(
                self,
                request,
                cancellation,
                self.executor.used_bytes(),
            )
        }
    }

    pub(super) fn artifact_executor(limit: u64) -> (TempDir, ProcessArtifactExecutor) {
        let owned = tempdir().expect("the owned root must build");
        #[cfg(unix)]
        fs::set_permissions(owned.path(), fs::Permissions::from_mode(0o700))
            .expect("the owned root mode must restrict");
        let root = AbsolutePath::parse(
            owned
                .path()
                .to_str()
                .expect("the owned root must be valid UTF-8"),
        )
        .expect("the owned root must parse");
        let executor = ProcessArtifactExecutor::new(
            root,
            NonZeroU64::new(limit).expect("the artifact limit must be non-zero"),
        )
        .expect("the concrete artifact executor must open");
        (owned, executor)
    }

    #[expect(
        clippy::panic,
        reason = "listing tests reject every unexpected completed-evidence variant"
    )]
    pub(in crate::adapters::mutation) mod list {
        use super::{Fake, JSON, MutationError, RefusingFake, list, retained_observation};
        use crate::failure::FailureClass;
        use crate::model::repository::AbsolutePath;
        use crate::model::task::{FailedExit, MAX_CAPTURE_BYTES};
        use crate::process::{
            ArtifactCause, ArtifactRequest, ChildRequest, Error as ProcessError,
            ProcessArtifactExecutor, StdoutCapture,
        };
        use core::error::Error as _;
        use core::iter::repeat_n;
        use core::num::{NonZeroU8, NonZeroU64};
        use std::env;
        use std::fs;
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt as _;
        use std::path::PathBuf;
        use tempfile::tempdir;

        fn child() -> ChildRequest {
            ChildRequest {
                program: "cargo".to_owned(),
                arguments: vec!["mutants".to_owned()],
                directory: PathBuf::from("/workspace"),
                environment: Vec::new(),
                stdout_capture: StdoutCapture::Diagnostic,
            }
        }

        pub(in crate::adapters::mutation) fn exercise_listing_equality(suffix: &str) {
            let listing = super::listed();
            assert_eq!(listing, listing.clone());
            assert_ne!(listing, super::listed());

            let mut changed_candidates = listing.clone();
            changed_candidates.candidates.clear();
            assert_ne!(listing, changed_candidates);

            let mut changed_kind = listing.clone();
            changed_kind.kind = super::super::ListingKind::Global;
            assert_ne!(listing, changed_kind);

            let mut changed_names = listing.clone();
            changed_names.reported_names.push(suffix.to_owned());
            assert_ne!(listing, changed_names);

            let mut changed_request = listing.clone();
            let mut child = listing.request().child().clone();
            child.directory = PathBuf::from(format!("/other-workspace/{suffix}"));
            changed_request.request = ArtifactRequest::new(
                child,
                listing.request().stdout().clone(),
                listing.request().limit(),
            );
            assert_ne!(listing, changed_request);

            let mut changed_result = listing.clone();
            changed_result.completed =
                list(&Fake::new("[]"), PathBuf::from("/workspace").as_path())
                    .expect("the alternate listing must complete")
                    .completed;
            assert_ne!(listing, changed_result);
        }

        pub(in crate::adapters::mutation) fn exercise_external_candidate_names(
            name: &str,
            copies: usize,
            reverse: bool,
        ) {
            let mut entries: Vec<serde_json::Value> = serde_json::from_str(super::ATTRIBUTION_JSON)
                .expect("the attributed fixture must parse");
            let mut non_functions: Vec<serde_json::Value> =
                serde_json::from_str(super::NON_FUNCTION_JSON)
                    .expect("the non-function fixture must parse");
            let mut non_function = non_functions
                .pop()
                .expect("one non-function fixture must exist");
            *non_function
                .get_mut("name")
                .expect("the name field must exist") = serde_json::Value::String(name.to_owned());
            entries.extend(repeat_n(non_function, copies));
            let mut expected_names =
                vec!["alpha/src/lib.rs:2:5: replace double_until -> u64 with 0".to_owned()];
            expected_names.extend(repeat_n(name.to_owned(), copies));
            if reverse {
                entries.reverse();
                expected_names.reverse();
            }
            let document = serde_json::to_string(&entries).expect("the listing must serialize");

            let listing = super::list(&Fake::new(&document), PathBuf::from("/workspace").as_path())
                .expect("the mixed external listing must complete");

            assert_eq!(listing.candidates.len(), 1);
            assert_eq!(listing.reported_names, expected_names);
        }

        #[test]
        fn retains_the_exact_non_function_name() {
            exercise_external_candidate_names("alpha/src/lib.rs:2:16: replace * with +", 1, false);
        }

        #[test]
        fn production_entry_refuses_the_wrong_aggregate_budget() {
            exercise_production_entry_refusal();
        }

        pub(in crate::adapters::mutation) fn exercise_production_entry_refusal() {
            let found = super::super::LISTING_AGGREGATE_LIMIT_BYTES
                .checked_sub(1)
                .expect("the wrong budget must remain non-zero");
            let (_owned, executor) = super::artifact_executor(found);

            let result = super::super::list(
                &executor,
                PathBuf::from("/workspace").as_path(),
                &super::configuration(),
            );

            assert_eq!(
                result,
                Err(MutationError::ArtifactBudget {
                    expected: super::super::LISTING_AGGREGATE_LIMIT_BYTES,
                    found,
                })
            );
        }

        #[cfg(unix)]
        #[test]
        fn parses_a_complete_listing_larger_than_the_diagnostic_capture() {
            let owned = tempdir().expect("the owned root must build");
            fs::set_permissions(owned.path(), fs::Permissions::from_mode(0o700))
                .expect("the owned root mode must restrict");
            let root = AbsolutePath::parse(
                owned
                    .path()
                    .to_str()
                    .expect("the owned root must be valid UTF-8"),
            )
            .expect("the owned root must parse");
            let executor = ProcessArtifactExecutor::new(
                root.clone(),
                NonZeroU64::new(64 * 1024 * 1024).expect("the aggregate limit is non-zero"),
            )
            .expect("the concrete artifact executor must open");
            let leading = MAX_CAPTURE_BYTES
                .checked_add(1)
                .expect("the oversized prefix must fit");
            let request = ChildRequest {
                program: "sh".to_owned(),
                arguments: vec![
                    "-c".to_owned(),
                    format!("printf '%*s' {leading} ''; printf '%s' \"$1\""),
                    "listing".to_owned(),
                    JSON.to_owned(),
                ],
                directory: env::current_dir().expect("the current directory must exist"),
                environment: Vec::new(),
                stdout_capture: StdoutCapture::Diagnostic,
            };

            let listing =
                super::super::acquire(&executor, request, super::super::ListingKind::Initial)
                    .expect("the complete oversized listing must parse");

            let expected_total = leading
                .checked_add(JSON.len())
                .and_then(|total| u64::try_from(total).ok())
                .expect("the exact artifact total must fit");
            let artifact = owned.path().join("mutation/listings/initial.json");
            assert!(listing.result().observation.stdout().is_truncated());
            assert_eq!(listing.candidates().len(), 1);
            assert_eq!(listing.artifact().path().root(), &root);
            assert_eq!(
                listing.artifact().path().relative().to_string(),
                "mutation/listings/initial.json"
            );
            assert_eq!(listing.artifact().total_bytes(), expected_total);
            assert_eq!(
                fs::metadata(&artifact)
                    .expect("the artifact must remain present")
                    .len(),
                expected_total
            );
        }

        #[cfg(unix)]
        #[test]
        fn accepts_an_exact_sixteen_mebibyte_listing() {
            let (owned, executor) =
                super::artifact_executor(super::super::LISTING_AGGREGATE_LIMIT_BYTES);
            let fixture = tempdir().expect("the listing fixture root must build");
            let source = fixture.path().join("exact-limit.json");
            let limit = usize::try_from(super::super::LISTING_ARTIFACT_LIMIT_BYTES)
                .expect("the listing limit must fit memory");
            let mut document = vec![b' '; limit.checked_sub(2).expect("the limit must fit JSON")];
            document.extend_from_slice(b"[]");
            fs::write(&source, &document).expect("the exact-limit listing must be writable");
            let request = ChildRequest {
                program: "cat".to_owned(),
                arguments: vec![source.to_string_lossy().into_owned()],
                directory: env::current_dir().expect("the current directory must exist"),
                environment: Vec::new(),
                stdout_capture: StdoutCapture::Diagnostic,
            };

            let listing =
                super::super::acquire(&executor, request, super::super::ListingKind::Initial)
                    .expect("the exact-limit listing must parse");

            assert!(listing.candidates().is_empty());
            assert_eq!(
                listing.artifact().total_bytes(),
                super::super::LISTING_ARTIFACT_LIMIT_BYTES
            );
            assert_eq!(
                fs::metadata(owned.path().join("mutation/listings/initial.json"))
                    .expect("the exact-limit artifact must remain present")
                    .len(),
                super::super::LISTING_ARTIFACT_LIMIT_BYTES
            );
        }

        #[test]
        fn refuses_the_wrong_aggregate_budget_before_request_or_spawn() {
            let found = super::super::LISTING_AGGREGATE_LIMIT_BYTES
                .checked_sub(1)
                .expect("the wrong budget must remain non-zero");
            let executor = Fake::with_limit(JSON, found);

            let result = list(&executor, PathBuf::from("/workspace").as_path());

            assert_eq!(
                result,
                Err(MutationError::ArtifactBudget {
                    expected: super::super::LISTING_AGGREGATE_LIMIT_BYTES,
                    found,
                })
            );
            assert!(executor.requests.borrow().is_empty());
            assert!(
                !executor
                    .owned
                    .path()
                    .join("mutation/listings/initial.json")
                    .exists()
            );
        }

        #[test]
        fn refuses_reusing_the_same_create_new_listing_path() {
            let executor = Fake::new(JSON);
            let directory = PathBuf::from("/workspace");
            let first = list(&executor, &directory).expect("the first listing must succeed");

            let second = list(&executor, &directory);

            assert!(matches!(
                second,
                Err(MutationError::Process {
                    source: ProcessError::ArtifactSetup {
                        cause: ArtifactCause::Existing { path },
                        ..
                    }
                }) if path == first.artifact().path().path()
            ));
            assert_eq!(executor.requests.borrow().len(), 2);
        }

        #[test]
        fn retains_the_exact_listing_request_and_child_result() {
            let directory = PathBuf::from("/workspace");
            let executor = Fake::new(JSON);
            let expected = ChildRequest {
                program: "cargo".to_owned(),
                arguments: vec![
                    "mutants".to_owned(),
                    "--no-config".to_owned(),
                    "--profile".to_owned(),
                    "test".to_owned(),
                    "--cargo-arg=--target=x86_64-unknown-linux-gnu".to_owned(),
                    "--cargo-arg=--locked".to_owned(),
                    "--workspace".to_owned(),
                    "--list".to_owned(),
                    "--json".to_owned(),
                ],
                directory,
                environment: Vec::new(),
                stdout_capture: StdoutCapture::Diagnostic,
            };

            let listing =
                list(&executor, &expected.directory).expect("the pinned document must list");

            let requests = executor.requests.borrow();
            let executed = requests.first().expect("one listing must execute");
            assert_eq!(
                listing.request().child().rendered(),
                "cargo mutants --no-config --profile test --cargo-arg=--target=x86_64-unknown-linux-gnu --cargo-arg=--locked --workspace --list --json"
            );
            assert_eq!(requests.len(), 1);
            assert_eq!(executed.child(), &expected);
            assert_eq!(listing.request().child(), &expected);
            assert_eq!(
                listing.request().limit().get(),
                super::super::LISTING_ARTIFACT_LIMIT_BYTES
            );
            assert_eq!(listing.artifact().path(), listing.request().stdout());
            assert_eq!(
                listing.artifact().total_bytes(),
                u64::try_from(JSON.len()).expect("the listing length must fit")
            );
            assert_eq!(listing.result().observation.stdout().retained(), JSON);
            assert_eq!(listing.candidates().len(), 1);
        }

        #[test]
        fn retains_an_unsuccessful_exit_and_both_streams() {
            let code = NonZeroU8::new(2).expect("the exit must be non-zero");
            let exit = FailedExit::Code { code };
            let executor = Fake::failed("out", "err", code);
            let directory = PathBuf::from("/workspace");
            let request = ChildRequest {
                program: "cargo".to_owned(),
                arguments: vec![
                    "mutants".to_owned(),
                    "--no-config".to_owned(),
                    "--profile".to_owned(),
                    "test".to_owned(),
                    "--cargo-arg=--target=x86_64-unknown-linux-gnu".to_owned(),
                    "--cargo-arg=--locked".to_owned(),
                    "--workspace".to_owned(),
                    "--list".to_owned(),
                    "--json".to_owned(),
                ],
                directory: directory.clone(),
                environment: Vec::new(),
                stdout_capture: StdoutCapture::Diagnostic,
            };

            let result = list(&executor, &directory);
            let expected_request = executor
                .requests
                .borrow()
                .first()
                .expect("one listing must execute")
                .clone();
            assert_eq!(expected_request.child(), &request);

            let Err(MutationError::CompletedListing { failure }) = result else {
                return;
            };
            let MutationError::Failed {
                exit: found_exit,
                observation,
                request: found_request,
            } = failure.source()
            else {
                panic!("the completed listing cause must be a failed exit");
            };
            let command = failure
                .result()
                .child()
                .observation
                .command()
                .expect("the physical listing command must be retained");
            assert_eq!(failure.kind(), super::super::ListingKind::Initial);
            assert_eq!(*found_exit, exit);
            assert_eq!(failure.request(), &expected_request);
            assert_eq!(found_request.as_ref(), &expected_request);
            assert_eq!(observation.stdout().retained(), "out");
            assert_eq!(observation.stderr().retained(), "err");
            assert_eq!(failure.result().child().observation, **observation);
            assert_eq!(command.program(), "sh");
            assert_eq!(
                command.arguments(),
                &[
                    "-c",
                    "cat \"$1\"; printf '%s' \"$2\" >&2; exit \"$3\"",
                    "listing",
                    executor.source.to_str().expect("the path must be UTF-8"),
                    "err",
                    "2",
                ]
            );
        }

        #[test]
        fn retains_a_process_failure() {
            let source = ProcessError::Spawn {
                command: "cargo mutants --list --json".to_owned(),
                detail: "missing".to_owned(),
            };
            let executor = RefusingFake::new(source.clone());

            let result = list(&executor, PathBuf::from("/workspace").as_path());

            assert_eq!(result, Err(MutationError::Process { source }));
        }

        #[test]
        fn refuses_invalid_successful_output() {
            let executor = Fake::new("{");

            let result = list(&executor, PathBuf::from("/workspace").as_path());

            let error = result.expect_err("the completed malformed listing must refuse");
            let MutationError::CompletedListing { failure } = error else {
                panic!("the malformed listing must retain its completed child");
            };
            assert_eq!(failure.kind(), super::super::ListingKind::Initial);
            assert_eq!(
                failure.request().child().directory,
                PathBuf::from("/workspace")
            );
            assert_eq!(failure.result().stdout().total_bytes(), 1);
            assert_eq!(
                failure.source(),
                &MutationError::Parse {
                    detail: "invalid type: map, expected a sequence at line 1 column 1".to_owned(),
                }
            );
        }

        #[test]
        fn retains_parse_refusals_for_every_completed_listing_phase() {
            let target_index = u64::from(u32::MAX)
                .checked_add(1)
                .expect("the first unbounded target index must fit u64");
            let target_path = format!("mutation/listings/target-{target_index}.json");
            let cases = [
                (
                    super::super::ListingKind::Initial,
                    "mutation/listings/initial.json",
                ),
                (
                    super::super::ListingKind::Global,
                    "mutation/listings/global.json",
                ),
                (
                    super::super::ListingKind::Target {
                        index: target_index,
                    },
                    target_path.as_str(),
                ),
            ];

            for (kind, expected_path) in cases {
                let executor = Fake::new("{");
                let expected = child();
                let error = super::super::acquire(&executor, expected.clone(), kind)
                    .expect_err("the malformed completed listing must refuse");
                let MutationError::CompletedListing { failure } = error else {
                    panic!("the parse refusal must retain completed listing evidence");
                };

                assert_eq!(failure.kind(), kind);
                assert_eq!(failure.request().child(), &expected);
                assert_eq!(
                    failure.request().stdout().relative().to_string(),
                    expected_path
                );
                assert_eq!(failure.result().stdout().total_bytes(), 1);
                assert!(matches!(failure.source(), MutationError::Parse { .. }));
            }
        }

        #[test]
        fn retains_a_completed_listing_for_candidate_model_projection() {
            let malformed = JSON.replacen(r#""package":"alpha""#, r#""package":"1alpha""#, 1);
            let executor = Fake::new(&malformed);

            let error = list(&executor, PathBuf::from("/workspace").as_path())
                .expect_err("the invalid candidate must refuse after listing completion");
            assert_eq!(error.class(), FailureClass::Discovery);
            assert_eq!(
                retained_observation(&error)
                    .expect("the completed child observation must remain")
                    .stdout()
                    .retained(),
                malformed
            );
            assert_eq!(
                error
                    .source()
                    .expect("the later candidate refusal must remain exposed")
                    .to_string(),
                error.to_string()
            );
            let MutationError::CompletedListing { failure } = error else {
                panic!("the candidate refusal must retain completed listing evidence");
            };

            assert_eq!(failure.kind(), super::super::ListingKind::Initial);
            assert_eq!(
                failure.result().stdout().total_bytes(),
                u64::try_from(malformed.len()).expect("the fixture length must fit")
            );
            assert!(matches!(failure.source(), MutationError::Candidate { .. }));
        }
    }

    #[cfg(unix)]
    mod process_artifact_executor {
        mod listing_executor {
            mod listing_request {
                use crate::adapters::mutation::ListingExecutor as _;
                use crate::adapters::mutation::tests::artifact_executor;
                use crate::model::repository::RepositoryPath;
                use crate::process::{ChildRequest, StdoutCapture};
                use core::num::NonZeroU64;
                use std::path::PathBuf;

                #[test]
                fn binds_the_child_to_the_executor_environment_and_root() {
                    let (directory, executor) = artifact_executor(16);
                    let relative = RepositoryPath::parse("listing.json")
                        .expect("the artifact path must parse");
                    let child = ChildRequest {
                        program: "cargo".to_owned(),
                        arguments: vec!["mutants".to_owned()],
                        directory: PathBuf::from("/workspace"),
                        environment: vec![("FOREIGN".to_owned(), "value".to_owned())],
                        stdout_capture: StdoutCapture::Diagnostic,
                    };
                    let limit = NonZeroU64::new(8).expect("8 is non-zero");

                    let request = executor.listing_request(child.clone(), relative.clone(), limit);

                    let mut expected_child = child;
                    expected_child.environment = vec![
                        (
                            "CARGO_TARGET_DIR".to_owned(),
                            directory
                                .path()
                                .join("target")
                                .to_string_lossy()
                                .into_owned(),
                        ),
                        (
                            "CARGO_BUILD_BUILD_DIR".to_owned(),
                            directory
                                .path()
                                .join("target")
                                .to_string_lossy()
                                .into_owned(),
                        ),
                        (
                            "CARGO_RESOLVER_LOCKFILE_PATH".to_owned(),
                            directory
                                .path()
                                .join("Cargo.lock")
                                .to_string_lossy()
                                .into_owned(),
                        ),
                    ];
                    let expected = executor.request(expected_child, relative, limit);

                    assert_eq!(request, expected);
                }
            }

            mod listing_aggregate_limit {
                use crate::adapters::mutation::ListingExecutor as _;
                use crate::adapters::mutation::tests::artifact_executor;
                use core::num::NonZeroU64;

                #[test]
                fn returns_the_executor_aggregate_limit() {
                    let (_directory, executor) = artifact_executor(16);

                    let limit = executor.listing_aggregate_limit();

                    assert_eq!(limit, NonZeroU64::new(16).expect("16 is non-zero"));
                }
            }

            mod execute_listing_cancellable {
                use crate::adapters::mutation::ListingExecutor as _;
                use crate::adapters::mutation::tests::artifact_executor;
                use crate::model::repository::RepositoryPath;
                use crate::process::{
                    ArtifactCancellationEvidence, ArtifactRequest, Cancellation, ChildExecution,
                    ChildRequest, Completion, ProcessArtifactExecutor, StdoutCapture,
                };
                use core::num::NonZeroU64;
                use std::fs;
                use std::path::PathBuf;

                fn request(
                    executor: &ProcessArtifactExecutor,
                    program: &str,
                    arguments: Vec<String>,
                    directory: PathBuf,
                ) -> ArtifactRequest {
                    let relative = RepositoryPath::parse("listing.json")
                        .expect("the artifact path must parse");
                    let child = ChildRequest {
                        program: program.to_owned(),
                        arguments,
                        directory,
                        environment: Vec::new(),
                        stdout_capture: StdoutCapture::Diagnostic,
                    };
                    executor.request(
                        child,
                        relative,
                        NonZeroU64::new(16).expect("16 is non-zero"),
                    )
                }

                #[test]
                fn preserves_a_pre_start_cancellation_without_spawning() {
                    let (directory, executor) = artifact_executor(16);
                    let request = request(
                        &executor,
                        "must-not-run",
                        vec!["--unused".to_owned()],
                        directory.path().to_path_buf(),
                    );
                    let cancellation = Cancellation::new();
                    cancellation.request();

                    let outcome = executor
                        .execute_listing_cancellable(&request, &cancellation)
                        .map(|execution| match execution {
                            ChildExecution::Completed(_result) => None,
                            ChildExecution::Cancelled(evidence) => Some((
                                evidence.request().clone(),
                                matches!(
                                    evidence.evidence(),
                                    ArtifactCancellationEvidence::BeforeStart
                                ),
                                evidence.belongs_to(&executor),
                                evidence.aggregate_used_bytes(),
                            )),
                        })
                        .map_err(|error| error.to_string());
                    let state = (
                        executor.used_bytes(),
                        directory.path().join("listing.json").exists(),
                    );

                    assert_eq!(outcome, Ok(Some((request, true, true, 0))));
                    assert_eq!(state, (0, false));
                }

                #[test]
                fn preserves_a_completed_artifact_execution() {
                    let (directory, executor) = artifact_executor(16);
                    let request = request(
                        &executor,
                        "/usr/bin/printf",
                        vec!["%s".to_owned(), "listing".to_owned()],
                        directory.path().to_path_buf(),
                    );

                    let outcome = executor
                        .execute_listing_cancellable(&request, &Cancellation::new())
                        .map(|execution| match execution {
                            ChildExecution::Completed(result) => {
                                Some((result.child().completion, result.stdout().total_bytes()))
                            }
                            ChildExecution::Cancelled(_evidence) => None,
                        })
                        .map_err(|error| error.to_string());
                    let state = (
                        executor.used_bytes(),
                        fs::read(directory.path().join("listing.json"))
                            .map_err(|error| error.to_string()),
                    );

                    assert_eq!(outcome, Ok(Some((Completion::Succeeded, 7))));
                    assert_eq!(state, (7, Ok(b"listing".to_vec())));
                }
            }

            mod write_projection {
                use crate::adapters::mutation::ListingExecutor as _;
                use crate::adapters::mutation::tests::artifact_executor;
                use crate::model::repository::RepositoryPath;
                use crate::process::ArtifactCause;
                use core::num::NonZeroU64;
                use std::fs;

                #[test]
                fn forwards_the_complete_document_to_the_owned_input() {
                    let (directory, executor) = artifact_executor(16);
                    let relative = RepositoryPath::parse("projection.diff")
                        .expect("the projection path must parse");
                    let expected_path = directory.path().join("projection.diff");
                    let limit = NonZeroU64::new(4).expect("the local limit must be non-zero");

                    let result = executor.write_projection(relative.clone(), b"diff", limit);

                    assert_eq!(
                        result.map(|path| (path.relative().clone(), path.path().to_path_buf())),
                        Ok((relative, expected_path.clone()))
                    );
                    assert_eq!(
                        fs::read(expected_path).expect("the input must be readable"),
                        b"diff"
                    );
                    assert_eq!(executor.used_bytes(), 4);
                }

                #[test]
                fn propagates_the_input_refusal_without_creating_or_charging() {
                    let (directory, executor) = artifact_executor(16);
                    let relative = RepositoryPath::parse("projection.diff")
                        .expect("the projection path must parse");

                    let result = executor.write_projection(relative, b"diff", NonZeroU64::MIN);

                    assert_eq!(
                        result,
                        Err(ArtifactCause::Limit {
                            limit: 1,
                            observed: Some(4)
                        })
                    );
                    assert_eq!(executor.used_bytes(), 0);
                    assert!(!directory.path().join("projection.diff").exists());
                }
            }
        }
    }

    pub(in crate::adapters::mutation) mod attributed_listing {
        pub(in crate::adapters::mutation) mod candidates {
            use crate::adapters::mutation::tests::{
                ATTRIBUTION_JSON, attributed, attributed_sources_on, empty_attributed, target,
                target_with_span,
            };
            use crate::adapters::mutation::{AttributedListing, Candidate, parse};
            use crate::model::function::FunctionKey;
            use serde_json::Value;
            use std::path::Path;

            pub(in crate::adapters::mutation) fn fixture(
                suffixes: &[String],
                reverse: bool,
            ) -> (AttributedListing, Vec<(FunctionKey, Candidate)>) {
                let mut templates: Vec<Value> = serde_json::from_str(ATTRIBUTION_JSON)
                    .expect("the candidate template must parse");
                let template = templates
                    .pop()
                    .expect("the template contains one candidate");
                let mut source = String::new();
                let mut targets = Vec::new();
                let mut entries = Vec::new();
                for (index, suffix) in suffixes.iter().enumerate() {
                    let name = format!("candidate_{suffix}_{index}");
                    let body = format!("pub fn {name}() -> u64 {{\n    0\n}}\n");
                    let start = u32::try_from(source.len()).expect("the fixture offset must fit");
                    let length =
                        u32::try_from(body.len().checked_sub(1).expect("the body is nonempty"))
                            .expect("the fixture length must fit");
                    targets.push(target_with_span(&name, start, length));
                    source.push_str(&body);
                    let first = u32::try_from(index)
                        .expect("the fixture index must fit")
                        .checked_mul(3)
                        .expect("the fixture line must fit")
                        .checked_add(1)
                        .expect("the fixture line must fit");
                    let mutation = first.checked_add(1).expect("the mutation line must fit");
                    let last = first.checked_add(2).expect("the final line must fit");
                    let mut entry = template.clone();
                    *entry
                        .pointer_mut("/function/function_name")
                        .expect("the function name exists") = Value::String(name.clone());
                    *entry
                        .pointer_mut("/function/span/start/line")
                        .expect("the first line exists") = Value::from(first);
                    *entry
                        .pointer_mut("/function/span/end/line")
                        .expect("the last line exists") = Value::from(last);
                    *entry
                        .pointer_mut("/span/start/line")
                        .expect("the mutation start exists") = Value::from(mutation);
                    *entry
                        .pointer_mut("/span/end/line")
                        .expect("the mutation end exists") = Value::from(mutation);
                    *entry.get_mut("name").expect("the external name exists") = Value::String(
                        format!("alpha/src/lib.rs:{mutation}:5: replace {name} -> u64 with 0"),
                    );
                    *entry.get_mut("diff").expect("the diff exists") =
                        Value::String(format!("patch-{suffix}-{index}"));
                    entries.push(entry);
                }
                let ordered_document = Value::Array(entries.clone()).to_string();
                let mut expected: Vec<_> = targets
                    .iter()
                    .map(|target| target.key().clone())
                    .zip(
                        parse(&ordered_document)
                            .expect("the expected complete candidates must parse"),
                    )
                    .collect();
                if reverse {
                    entries.reverse();
                    expected.reverse();
                }
                let document = Value::Array(entries).to_string();
                let attributed =
                    attributed_sources_on(Path::new("/workspace"), &source, &targets, &document);
                (attributed, expected)
            }

            #[test]
            fn returns_no_pairs_for_an_empty_listing() {
                let attributed = empty_attributed();

                let result = attributed.candidates().collect::<Vec<_>>();

                assert_eq!(result, Vec::new());
            }

            #[test]
            fn pairs_the_only_candidate_with_its_complete_target() {
                let attributed = attributed();
                let expected = parse(ATTRIBUTION_JSON).expect("the expected candidate must parse");
                let target = target("double_until");

                let result = attributed.candidates().collect::<Vec<_>>();

                assert_eq!(
                    result,
                    expected
                        .iter()
                        .map(|candidate| (target.key(), candidate))
                        .collect::<Vec<_>>()
                );
            }

            #[test]
            fn keeps_distinct_target_candidate_pairs_in_reported_order() {
                let (attributed, expected) = fixture(
                    &["zeta".to_owned(), "alpha".to_owned(), "middle".to_owned()],
                    true,
                );

                let result = attributed
                    .candidates()
                    .map(|(target, candidate)| (target.clone(), candidate.clone()))
                    .collect::<Vec<_>>();

                assert_eq!(result, expected);
            }
        }
    }

    mod listing {
        mod partial_eq {
            mod eq {
                use crate::adapters::mutation::tests::list::exercise_listing_equality;

                #[test]
                fn compares_every_proven_projection() {
                    exercise_listing_equality("another-name");
                }
            }
        }
    }

    mod parse {
        use super::{Candidate, JSON, MutationError, NON_FUNCTION_JSON, QUALIFIED_JSON, parse};
        use crate::model::task::SourcePosition;

        #[test]
        fn refuses_a_structurally_valid_candidate_with_an_invalid_position() {
            let document = JSON.replace(r#""line":4"#, r#""line":0"#);

            assert!(matches!(
                parse(&document),
                Err(MutationError::Candidate { .. })
            ));
        }

        #[test]
        fn validates_every_pinned_listing_field() {
            let candidates = parse(JSON).expect("the pinned document must parse");

            let candidate: &Candidate = candidates.first().expect("one candidate must exist");
            assert_eq!(candidates.len(), 1);
            assert_eq!(
                candidate.name(),
                "alpha/src/lib.rs:6:5: replace double_until -> u64 with 0"
            );
            assert_eq!(candidate.attribution().0.text(), "alpha");
            assert_eq!(candidate.attribution().1.to_string(), "alpha/src/lib.rs");
            assert_eq!(candidate.attribution().2.text(), "double_until");
            assert_eq!(
                candidate.projection().attribution(),
                candidate.attribution()
            );
            assert_eq!(candidate.projection().name(), candidate.name());
            assert_eq!(
                candidate.projection().evidence(),
                ("-> u64", "0", "FnValue")
            );
            assert_eq!(
                candidate.projection().mutation_span(),
                candidate.mutation_span()
            );
            assert_eq!(
                candidate.mutation_span().start(),
                SourcePosition::new(6, 5).expect("the expected position must build")
            );
            assert_eq!(candidate.evidence(), ("-> u64", "0", "FnValue", "patch"));
        }

        #[test]
        fn refuses_malformed_json() {
            let result = parse("{");

            assert_eq!(
                result,
                Err(MutationError::Parse {
                    detail: "invalid type: map, expected a sequence at line 1 column 1".to_owned(),
                })
            );
        }

        #[test]
        fn refuses_a_non_string_function_name() {
            let malformed = JSON.replace(
                r#""function_name":"double_until""#,
                r#""function_name":null"#,
            );

            let result = parse(&malformed);

            assert!(matches!(result, Err(MutationError::Parse { .. })));
        }

        #[test]
        fn skips_a_structurally_valid_non_function_candidate() {
            let candidates = parse(NON_FUNCTION_JSON);

            assert_eq!(candidates, Ok(Vec::new()));
        }

        #[test]
        fn projects_a_trait_method_to_its_item_identifier() {
            let candidates = parse(QUALIFIED_JSON).expect("the qualified method must project");

            let candidate = candidates.first().expect("one candidate must exist");
            assert_eq!(candidate.attribution().2.text(), "fmt");
        }
    }

    mod candidate_try_from {
        use super::{Candidate, MutationError, raw_candidate};

        #[test]
        fn refuses_an_invalid_function_span_start() {
            let mut raw = raw_candidate();
            raw.function.span.start.line = 0;

            let result = Candidate::try_from(raw);

            assert_eq!(
                result,
                Err(MutationError::Candidate {
                    name: "alpha/src/lib.rs:6:5: replace double_until -> u64 with 0".to_owned(),
                    detail: "source position 0:1 is outside one through 4294967295".to_owned(),
                })
            );
        }

        #[test]
        fn refuses_an_invalid_mutation_span_end() {
            let mut raw = raw_candidate();
            raw.span.end.column = 0;

            let result = Candidate::try_from(raw);

            assert_eq!(
                result,
                Err(MutationError::Candidate {
                    name: "alpha/src/lib.rs:6:5: replace double_until -> u64 with 0".to_owned(),
                    detail: "source position 9:0 is outside one through 4294967295".to_owned(),
                })
            );
        }

        #[test]
        fn refuses_a_reversed_span() {
            let mut raw = raw_candidate();
            raw.span.start.line = 9;
            raw.span.start.column = 10;

            let result = Candidate::try_from(raw);

            assert_eq!(
                result,
                Err(MutationError::Candidate {
                    name: "alpha/src/lib.rs:6:5: replace double_until -> u64 with 0".to_owned(),
                    detail: "source location 9:10-9:10 must have its start before its end"
                        .to_owned(),
                })
            );
        }

        #[test]
        fn refuses_a_mutation_outside_its_function() {
            let mut raw = raw_candidate();
            raw.span.end.line = 11;

            let result = Candidate::try_from(raw);

            assert_eq!(
                result,
                Err(MutationError::Candidate {
                    name: "alpha/src/lib.rs:6:5: replace double_until -> u64 with 0".to_owned(),
                    detail: "mutation span lies outside its function".to_owned(),
                })
            );
        }

        #[test]
        fn refuses_an_invalid_file() {
            let mut raw = raw_candidate();
            raw.file.clear();

            let result = Candidate::try_from(raw);

            assert_eq!(
                result,
                Err(MutationError::Candidate {
                    name: "alpha/src/lib.rs:6:5: replace double_until -> u64 with 0".to_owned(),
                    detail: "path segment must not be empty".to_owned(),
                })
            );
        }

        #[test]
        fn refuses_an_invalid_function_name() {
            let mut raw = raw_candidate();
            raw.function.function_name = "1st".to_owned();

            let result = Candidate::try_from(raw);

            assert_eq!(
                result,
                Err(MutationError::Candidate {
                    name: "alpha/src/lib.rs:6:5: replace double_until -> u64 with 0".to_owned(),
                    detail: "identifier is malformed: an identifier does not start with a digit"
                        .to_owned(),
                })
            );
        }

        #[test]
        fn refuses_an_invalid_package_name() {
            let mut raw = raw_candidate();
            raw.package = "1pkg".to_owned();

            let result = Candidate::try_from(raw);

            assert_eq!(
                result,
                Err(MutationError::Candidate {
                    name: "alpha/src/lib.rs:6:5: replace double_until -> u64 with 0".to_owned(),
                    detail: "package name is malformed: a name starts with an ASCII letter"
                        .to_owned(),
                })
            );
        }
    }

    fn target_at_path_with_span(path: &str, name: &str, start: u32, length: u32) -> TargetFunction {
        let key = FunctionKey {
            target: CargoTarget {
                package: PackageName::parse("alpha").expect("the package must parse"),
                name: TargetName::parse("alpha").expect("the target must parse"),
                kind: TargetKind::Library,
            },
            module_path: ModulePath::default(),
            owner: Owner::Free,
            name: Identifier::parse(name).expect("the name must parse"),
        };
        let id = FunctionId {
            key,
            file: RepositoryPath::parse(path).expect("the path must parse"),
            span: SourceRange::new(start, length).expect("the span must build"),
        };
        TargetFunction::new(
            id,
            Visibility::PublicContract,
            ExplicitInputs::Present,
            &CfgActivity::Active,
        )
        .expect("the active target must build")
    }

    pub(super) fn target_with_span(name: &str, start: u32, length: u32) -> TargetFunction {
        target_at_path_with_span("alpha/src/lib.rs", name, start, length)
    }

    pub(super) fn target(name: &str) -> TargetFunction {
        let length = SOURCE
            .len()
            .wrapping_sub(1)
            .try_into()
            .expect("the source length must fit");
        target_with_span(name, 0, length)
    }

    mod candidate_matches {
        use super::{ATTRIBUTION_JSON, parse, target};
        use crate::model::task::{SourceLocation, SourcePosition};

        #[test]
        fn matches_every_structured_target_field() {
            let candidates = parse(ATTRIBUTION_JSON).expect("the attribution fixture must parse");
            let candidate = candidates.first().expect("one candidate must exist");
            let target = target("double_until");
            let location = SourceLocation::new(
                SourcePosition::new(1, 1).expect("the start must build"),
                SourcePosition::new(3, 2).expect("the end must build"),
            )
            .expect("the location must build");

            let matches = candidate.matches(&target, location);

            assert!(matches);
            assert!(candidate.projection().matches(&target, location));
        }
    }

    mod candidate_projection {
        use super::{Candidate, raw_candidate};

        #[test]
        fn separates_listing_evidence_and_refuses_shared_field_drift() {
            let baseline =
                Candidate::try_from(raw_candidate()).expect("the baseline candidate must build");
            let mutations: &[fn(&mut super::RawCandidate)] = &[
                |raw| raw.file = "alpha/src/other.rs".to_owned(),
                |raw| raw.function.function_name = "other".to_owned(),
                |raw| raw.function.span.end.line = 11,
                |raw| raw.genre = "FnOperator".to_owned(),
                |raw| raw.name = "other candidate".to_owned(),
                |raw| raw.package = "beta".to_owned(),
                |raw| raw.replacement = "1".to_owned(),
                |raw| raw.function.return_type = "-> i64".to_owned(),
                |raw| raw.span.start.column = 6,
            ];

            for mutate in mutations {
                let mut raw = raw_candidate();
                mutate(&mut raw);
                let changed = Candidate::try_from(raw).expect("the changed candidate must build");

                assert_ne!(changed.projection(), baseline.projection());
            }

            let mut raw = raw_candidate();
            raw.diff = "other patch".to_owned();
            let listing_only = Candidate::try_from(raw).expect("the listing candidate must build");
            assert_eq!(listing_only.projection(), baseline.projection());
            assert_ne!(listing_only.evidence(), baseline.evidence());
        }
    }

    #[derive(Debug)]
    pub(super) struct Captured;

    #[expect(
        clippy::missing_trait_methods,
        reason = "the source fixture intentionally retains the cancellable defaults"
    )]
    impl Runner for Captured {
        fn run(&self, arguments: &[&str]) -> Result<GitCompletion, GitError> {
            let stdout = if arguments.first() == Some(&"ls-tree") {
                let path = arguments
                    .last()
                    .and_then(|argument| argument.strip_prefix(":(top,literal)"))
                    .expect("the exact-path listing must carry a root-relative literal path");
                format!("100644 blob {}\t{path}\0", tree())
            } else {
                SOURCE.to_owned()
            };
            Ok(GitCompletion::Succeeded { stdout })
        }

        fn run_with_index(
            &self,
            _index_file: &Path,
            arguments: &[&str],
        ) -> Result<GitCompletion, GitError> {
            self.run(arguments)
        }
    }

    #[derive(Debug)]
    struct CapturedSource<'source>(&'source str);

    #[expect(
        clippy::missing_trait_methods,
        reason = "the source fixture intentionally retains the cancellable defaults"
    )]
    impl Runner for CapturedSource<'_> {
        fn run(&self, arguments: &[&str]) -> Result<GitCompletion, GitError> {
            let stdout = if arguments.first() == Some(&"ls-tree") {
                let path = arguments
                    .last()
                    .and_then(|argument| argument.strip_prefix(":(top,literal)"))
                    .expect("the exact-path listing must carry a root-relative literal path");
                format!("100644 blob {}\t{path}\0", tree())
            } else {
                self.0.to_owned()
            };
            Ok(GitCompletion::Succeeded { stdout })
        }

        fn run_with_index(
            &self,
            _index_file: &Path,
            arguments: &[&str],
        ) -> Result<GitCompletion, GitError> {
            self.run(arguments)
        }
    }

    #[derive(Debug)]
    pub(super) struct Missing;

    #[expect(
        clippy::missing_trait_methods,
        reason = "the source fixture intentionally retains the cancellable defaults"
    )]
    impl Runner for Missing {
        fn run(&self, arguments: &[&str]) -> Result<GitCompletion, GitError> {
            if arguments.first() == Some(&"ls-tree") {
                Ok(GitCompletion::Succeeded {
                    stdout: String::new(),
                })
            } else {
                Ok(GitCompletion::Refused {
                    code: NonZeroI32::new(128).expect("the exit must be non-zero"),
                    stderr: "missing".to_owned(),
                })
            }
        }

        fn run_with_index(
            &self,
            _index_file: &Path,
            arguments: &[&str],
        ) -> Result<GitCompletion, GitError> {
            self.run(arguments)
        }
    }

    pub(super) fn listed() -> super::Listing {
        list(&Fake::new(ATTRIBUTION_JSON), Path::new("/workspace"))
            .expect("the exact listing must build")
    }

    /// Proves one refusal delegates through one exact completed listing carrier.
    #[expect(
        clippy::panic,
        reason = "the strict evidence oracle rejects every foreign refusal variant"
    )]
    fn completed_listing_source<'error>(
        error: &'error MutationError,
        kind: super::ListingKind,
        request: &ArtifactRequest,
        result: &Arc<ArtifactResult>,
    ) -> &'error MutationError {
        let MutationError::CompletedListing { failure } = error else {
            panic!("the refusal must retain completed listing evidence");
        };
        assert_eq!(failure.kind(), kind);
        assert_eq!(failure.request(), request);
        assert!(ptr::eq(failure.result(), result.as_ref()));
        assert_eq!(error.class(), failure.source().class());
        assert_eq!(error.to_string(), failure.source().to_string());
        assert_eq!(
            error
                .source()
                .expect("the completed refusal source must remain exposed")
                .to_string(),
            failure.source().to_string()
        );
        assert_eq!(
            retained_observation(error).expect("the completed listing observation must remain"),
            result.child().observation
        );
        failure.source()
    }

    /// Proves one refusal delegates through the exact initial listing carrier.
    pub(super) fn completed_initial_source<'error>(
        error: &'error MutationError,
        request: &ArtifactRequest,
        result: &Arc<ArtifactResult>,
    ) -> &'error MutationError {
        completed_listing_source(error, super::ListingKind::Initial, request, result)
    }

    /// Proves one refusal delegates through the exact global listing carrier.
    pub(super) fn completed_global_source<'error>(
        error: &'error MutationError,
        request: &ArtifactRequest,
        result: &Arc<ArtifactResult>,
    ) -> &'error MutationError {
        completed_listing_source(error, super::ListingKind::Global, request, result)
    }

    #[expect(
        clippy::panic,
        reason = "the strict cancellation witness must reject every foreign error variant"
    )]
    pub(super) fn cancelled_listing(
        expected: super::ListingCancellationCause,
    ) -> super::ListingCancellation {
        let cancellation = Cancellation::new();
        match expected {
            super::ListingCancellationCause::FailFast => cancellation.request(),
            super::ListingCancellationCause::Interrupt => cancellation.interrupt(),
            super::ListingCancellationCause::Poisoned => {
                materialize_cancellation_poison(&cancellation);
            }
        }
        let error = super::list_with_cancellation(
            &Fake::new(JSON),
            Path::new("/workspace"),
            &configuration(),
            &cancellation,
        )
        .expect_err("closed cancellation must refuse listing admission");

        assert!(retained_observation(&error).is_none());
        assert_eq!(
            error.to_string(),
            format!(
                "mutation listing cargo mutants --no-config --profile test --cargo-arg=--target=x86_64-unknown-linux-gnu --cargo-arg=--locked --workspace --list --json stopped by {expected}"
            )
        );
        let MutationError::Cancelled { failure } = error else {
            panic!("closed cancellation must retain listing evidence");
        };
        assert_eq!(failure.cause(), expected);
        assert_eq!(failure, failure.clone());
        failure
    }

    #[test]
    fn projects_a_reaped_listing_child_observation() {
        let child = ChildResult {
            completion: Completion::Succeeded,
            observation: Observation::blank(),
        };

        assert_eq!(
            super::listing_child_observation(&child),
            Observation::blank()
        );
    }

    #[test]
    #[should_panic(expected = "cancelled listing evidence requires closed cancellation")]
    fn rejects_open_cancellation_beside_cancelled_listing_evidence() {
        let failure = cancelled_listing(super::ListingCancellationCause::FailFast);
        let evidence = Arc::try_unwrap(failure.evidence)
            .expect("the unshared cancellation evidence must unwrap");

        let _invalid = super::ListingCancellation::new(
            super::ListingKind::Initial,
            evidence,
            CancellationSnapshot::Open,
        );
    }

    pub(super) fn tree() -> ObjectId {
        ObjectId::parse("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").expect("the tree must parse")
    }

    pub(super) fn attributed() -> AttributedListing {
        attributed_on(Path::new("/workspace"))
    }

    /// Builds one exact attributed fixture at the requested workspace.
    pub(super) fn attributed_on(directory: &Path) -> AttributedListing {
        attributed_from_on(ATTRIBUTION_JSON, directory)
    }

    /// Attributes a supplied listing to the captured fixture source.
    pub(super) fn attributed_from_on(document: &str, directory: &Path) -> AttributedListing {
        let git = Captured;
        let snapshot = TreeSources::new(&git, tree(), tree());
        let listing = list(&Fake::new(document), directory).expect("the exact listing must build");
        attribute(listing, from_ref(&target("double_until")), &snapshot)
            .expect("the exact candidate must attribute")
    }

    /// Builds one attributed fixture from an independently captured source.
    fn attributed_source_on(
        directory: &Path,
        source: &str,
        target: &TargetFunction,
        document: &str,
    ) -> AttributedListing {
        attributed_sources_on(directory, source, from_ref(target), document)
    }

    /// Builds one attributed fixture for several independently captured spans.
    fn attributed_sources_on(
        directory: &Path,
        source: &str,
        targets: &[TargetFunction],
        document: &str,
    ) -> AttributedListing {
        let git = CapturedSource(source);
        let snapshot = TreeSources::new(&git, tree(), tree());
        let listing = list(&Fake::new(document), directory).expect("the listing must build");
        attribute(listing, targets, &snapshot)
            .expect("the candidates must attribute to the captured source")
    }

    /// Builds an admitted initial listing that retains a duplicate candidate.
    pub(super) fn duplicated_attributed_on(directory: &Path) -> AttributedListing {
        let git = Captured;
        let snapshot = TreeSources::new(&git, tree(), tree());
        let duplicate = duplicate_listing(ATTRIBUTION_JSON);
        let listing =
            list(&Fake::new(&duplicate), directory).expect("the duplicate listing must build");
        attribute(listing, from_ref(&target("double_until")), &snapshot)
            .expect("both exact candidates must attribute")
    }

    /// Duplicates the sole candidate in one single-candidate listing.
    pub(super) fn duplicate_listing(document: &str) -> String {
        let candidate = document
            .strip_prefix('[')
            .and_then(|body| body.strip_suffix(']'))
            .expect("the listing fixture must be an array");
        format!("[{candidate},{candidate}]")
    }

    /// Gives two candidates distinct external names within the same function.
    pub(super) fn two_named_listing() -> String {
        let second_document = ATTRIBUTION_JSON.replace(":2:5:", ":2:6:");
        let first = ATTRIBUTION_JSON
            .strip_suffix(']')
            .expect("the array must end");
        let second = second_document
            .strip_prefix('[')
            .expect("the array must start");
        format!("{first},{second}")
    }

    /// Preserves the external name while changing the structured candidate.
    pub(super) fn same_name_different_candidate() -> String {
        ATTRIBUTION_JSON.replace(r#""replacement":"0""#, r#""replacement":"1""#)
    }

    /// Combines the function and same-line non-function listing fixtures.
    pub(super) fn mixed_listing() -> String {
        let attributed = ATTRIBUTION_JSON
            .strip_suffix(']')
            .expect("the attributed fixture must be an array");
        let non_function = NON_FUNCTION_JSON
            .strip_prefix('[')
            .expect("the non-function fixture must be an array");
        format!("{attributed},{non_function}")
    }

    pub(super) fn empty_attributed() -> AttributedListing {
        empty_attributed_on(Path::new("/workspace"))
    }

    /// Builds one empty attributed fixture at the requested workspace.
    pub(super) fn empty_attributed_on(directory: &Path) -> AttributedListing {
        let git = Captured;
        let snapshot = TreeSources::new(&git, tree(), tree());
        let listing = list(&Fake::new("[]"), directory).expect("the empty listing must build");
        attribute(listing, &[], &snapshot).expect("the empty attribution must build")
    }

    pub(super) fn selection() -> super::Selection {
        selection_on(Path::new("/workspace"))
    }

    /// Builds one exact global selection at the requested workspace.
    pub(super) fn selection_on(directory: &Path) -> super::Selection {
        prove_selection(
            &Fake::new(ATTRIBUTION_JSON),
            directory,
            attributed_on(directory),
        )
        .expect("the global selection must prove")
    }

    pub(super) fn selections(targets: &[TargetFunction]) -> TargetSelections {
        prove_targets(
            &Fake::new(ATTRIBUTION_JSON),
            Path::new("/workspace"),
            selection(),
            targets,
        )
        .expect("the target selections must prove")
    }

    /// Builds one sealed execution request through a single listing authority.
    pub(super) fn execution_request_at(directory: &Path) -> Result<ChildRequest, MutationError> {
        let executor = Fake::new(ATTRIBUTION_JSON);
        let targets = vec![target("double_until")];
        let git = Captured;
        let snapshot = TreeSources::new(&git, tree(), tree());
        let selections = super::acquire_selections_with(
            &executor,
            directory,
            &targets,
            &snapshot,
            &configuration(),
        )?;
        let plan = plan_mutation(
            &targets,
            &contracts(&targets),
            &mutation_versions(),
            selections,
            JobLimit::new(NonZeroUsize::MIN).expect("one job must be valid"),
            false,
        )
        .expect("the mutation plan must build");
        let task = plan.plan().tasks().first().expect("the unit task");
        let input = execution_input(&plan, task.id())?;
        let workspace = AbsolutePath::parse(
            directory
                .to_str()
                .expect("the generated workspace must be UTF-8"),
        )
        .expect("the generated workspace must be absolute");
        let request = input
            .request(&executor.executor, &workspace)
            .expect("the exact candidate must execute");
        Ok(request.child().clone())
    }

    #[expect(
        clippy::panic,
        reason = "acquisition tests reject every unexpected completed-evidence variant"
    )]
    pub(super) mod acquire_selections {
        use super::{
            ATTRIBUTION_JSON, Captured, Fake, MutationError, execution_request_at,
            retained_observation, target, target_with_span, tree,
        };
        use crate::git::blob::TreeSources;
        use crate::model::task::FailedExit;
        use crate::process::{
            ArtifactCause, ArtifactRequest, Cancellation, ChildRequest, Error as ProcessError,
            StdoutCapture,
        };
        use core::num::NonZeroU8;
        use std::env;
        use std::fs;
        use std::path::{Path, PathBuf};
        use tempfile::tempdir;

        #[test]
        fn carries_the_exact_aggregate_budget_into_execution_requests() {
            execution_request_at(Path::new("/workspace"))
                .expect("the acquired authority must mint an execution request");
        }

        #[test]
        fn production_entry_refuses_the_wrong_aggregate_budget() {
            let found = super::super::LISTING_AGGREGATE_LIMIT_BYTES
                .checked_sub(1)
                .expect("the wrong budget must remain non-zero");
            let (_owned, executor) = super::artifact_executor(found);
            let git = Captured;
            let snapshot = TreeSources::new(&git, tree(), tree());
            let targets = vec![target("double_until")];

            let result = super::super::acquire_selections(
                &executor,
                Path::new("/workspace"),
                &targets,
                &snapshot,
                &super::configuration(),
            );

            assert_eq!(
                result,
                Err(MutationError::ArtifactBudget {
                    expected: super::super::LISTING_AGGREGATE_LIMIT_BYTES,
                    found,
                })
            );
        }

        #[test]
        fn carries_one_executor_through_every_ordered_listing_proof() {
            let git = Captured;
            let snapshot = TreeSources::new(&git, tree(), tree());
            let executor = Fake::new(ATTRIBUTION_JSON);
            let targets = vec![target("untouched"), target("double_until")];

            let selections = super::super::acquire_selections_with(
                &executor,
                Path::new("/workspace"),
                &targets,
                &snapshot,
                &super::configuration(),
            )
            .expect("the complete listing sequence must prove");

            let requests = executor.requests.borrow();
            let paths = requests
                .iter()
                .map(|request| request.stdout().relative().to_string())
                .collect::<Vec<_>>();
            assert_eq!(
                paths,
                [
                    "mutation/listings/initial.json",
                    "mutation/listings/global.json",
                    "mutation/listings/target-1.json",
                ]
            );
            assert!(requests.windows(2).all(|pair| matches!(pair, [left, right]
                        if left.stdout().root() == right.stdout().root())));
            assert_eq!(selections.targets().len(), 2);
            let mut proven = selections.targets().iter();
            let empty = proven.next().expect("the empty target must remain");
            let selected = proven.next().expect("the selected target must remain");
            let selected_target = targets.get(1).expect("the selected target must exist");
            assert!(empty.proof().is_none());
            assert_eq!(selected.target(), selected_target.key());
            assert_eq!(
                selected
                    .proof()
                    .expect("the selected target must retain its proof")
                    .artifact()
                    .path(),
                requests
                    .get(2)
                    .expect("the target request must remain")
                    .stdout()
            );
        }

        #[test]
        fn cancellation_short_circuits_each_ordered_listing_without_parsing() {
            let expected_paths = [
                "mutation/listings/initial.json",
                "mutation/listings/global.json",
                "mutation/listings/target-0.json",
            ];
            for cancellation_ordinal in 0..expected_paths.len() {
                let git = Captured;
                let snapshot = TreeSources::new(&git, tree(), tree());
                let executor = Fake::cancelling_at(ATTRIBUTION_JSON, cancellation_ordinal);
                let cancellation = Cancellation::new();
                let targets = vec![target("double_until")];

                let error = super::super::acquire_selections_with_cancellation(
                    &executor,
                    Path::new("/workspace"),
                    &targets,
                    &snapshot,
                    &super::configuration(),
                    &cancellation,
                )
                .expect_err("the selected listing boundary must cancel");

                assert!(matches!(&error, MutationError::Cancelled { .. }));
                if let MutationError::Cancelled { failure } = error {
                    assert_eq!(
                        failure.cause(),
                        super::super::ListingCancellationCause::FailFast
                    );
                    assert_eq!(
                        failure.request().stdout().relative().to_string(),
                        *expected_paths
                            .get(cancellation_ordinal)
                            .expect("the cancellation ordinal must name one boundary")
                    );
                    assert!(failure.child().is_none());
                    assert!(failure.partial().is_none());
                    assert_eq!(
                        failure.aggregate_used_bytes(),
                        executor.executor.used_bytes()
                    );
                }
                assert_eq!(executor.requests.borrow().len(), cancellation_ordinal);
                for (ordinal, path) in expected_paths.iter().enumerate() {
                    assert_eq!(
                        executor.owned.path().join(path).exists(),
                        ordinal < cancellation_ordinal
                    );
                }
            }
        }

        #[test]
        fn starts_no_projection_child_for_an_empty_listing() {
            let git = Captured;
            let snapshot = TreeSources::new(&git, tree(), tree());
            let executor = Fake::new("[]");
            let targets = vec![target("untouched")];

            let result = super::super::acquire_selections_with(
                &executor,
                Path::new("/workspace"),
                &targets,
                &snapshot,
                &super::configuration(),
            );

            let selections = result
                .expect("the complete initial listing proves the target generated no mutants");
            assert_eq!(
                selections
                    .workspace()
                    .expect("the initial request must prove the workspace")
                    .relative()
                    .to_string(),
                "workspace"
            );
            assert_eq!(selections.targets().len(), 1);
            assert!(selections.targets().first().is_some_and(|selection| {
                selection.names().is_empty()
                    && selection.proof().is_none()
                    && selection.regex().is_none()
            }));
            let requests = executor.requests.borrow();
            assert_eq!(requests.len(), 1);
            assert_eq!(
                requests
                    .first()
                    .expect("the initial request must remain")
                    .stdout()
                    .relative()
                    .to_string(),
                "mutation/listings/initial.json"
            );
            assert!(
                executor
                    .owned
                    .path()
                    .join("mutation/listings/initial.json")
                    .is_file()
            );
            assert!(
                !executor
                    .owned
                    .path()
                    .join("mutation/listings/global.json")
                    .exists()
            );
        }

        #[test]
        fn binds_an_empty_selection_refusal_to_the_initial_listing() {
            let selection = super::super::prove_selection_with(
                &Fake::new("[]"),
                Path::new("/workspace"),
                super::empty_attributed(),
                &super::configuration(),
            )
            .expect("the empty initial listing must prove candidate absence");

            let error = selection
                .global_proof()
                .unwrap_or_else(|| selection.attributed().listing())
                .refusal(MutationError::EmptySelection);

            assert!(matches!(
                error,
                MutationError::CompletedListing { failure }
                    if failure.kind() == super::super::ListingKind::Initial
                        && matches!(failure.source(), MutationError::EmptySelection)
            ));
        }

        #[test]
        fn stops_after_the_initial_listing_has_no_requested_candidates() {
            let git = Captured;
            let snapshot = TreeSources::new(&git, tree(), tree());
            let executor = Fake::new(ATTRIBUTION_JSON);

            let result = super::super::acquire_selections_with(
                &executor,
                Path::new("/workspace"),
                &[],
                &snapshot,
                &super::configuration(),
            );

            assert!(matches!(
                result,
                Err(MutationError::CompletedListing { failure })
                    if failure.kind() == super::super::ListingKind::Initial
                        && matches!(failure.source(), MutationError::EmptySelection)
            ));
            assert_eq!(executor.requests.borrow().len(), 1);
        }

        fn set_listing_directory(listing: &mut super::super::Listing, directory: PathBuf) {
            let request = listing.request().clone();
            let mut child = request.child().clone();
            child.directory = directory;
            listing.request =
                ArtifactRequest::new(child, request.stdout().clone(), request.limit());
        }

        fn workspace_with_initial_directory(directory: PathBuf) -> Result<(), MutationError> {
            let mut selections = super::selections(&[target("double_until")]);
            set_listing_directory(&mut selections.source.attributed.listing, directory);

            selections.workspace().map(|_| ())
        }

        #[test]
        fn refuses_a_relative_initial_listing_directory() {
            let error = workspace_with_initial_directory(PathBuf::from("workspace"))
                .expect_err("the initial workspace must be absolute");

            assert!(matches!(error, MutationError::ArtifactPath { .. }));
        }

        #[cfg(unix)]
        #[test]
        fn refuses_a_non_utf8_initial_listing_directory() {
            use std::ffi::OsString;
            use std::os::unix::ffi::OsStringExt as _;

            let error =
                workspace_with_initial_directory(PathBuf::from(OsString::from_vec(vec![0xff])))
                    .expect_err("the initial workspace must be UTF-8");

            assert!(matches!(error, MutationError::ArtifactPath { .. }));
        }

        #[test]
        fn accepts_one_workspace_shared_by_every_listing_proof() {
            let selections = super::selections(&[target("double_until")]);

            let workspace = selections
                .workspace()
                .expect("every retained listing uses the same workspace");

            assert_eq!(workspace.relative().to_string(), "workspace");
        }

        #[test]
        fn refuses_a_global_listing_from_another_workspace() {
            let mut selections = super::selections(&[target("double_until")]);
            let super::super::SelectionProof::Exact { listing, .. } = &mut selections.source.proof
            else {
                panic!("the fixture global proof must be exact");
            };
            set_listing_directory(listing, PathBuf::from("/other"));

            let error = selections
                .workspace()
                .expect_err("the global proof must share the initial workspace");

            assert!(matches!(error, MutationError::ArtifactPath { .. }));
        }

        #[test]
        fn refuses_a_target_listing_from_another_workspace() {
            let mut selections = super::selections(&[target("double_until")]);
            let super::super::TargetProof::Exact { listing, .. } = &mut selections
                .targets
                .first_mut()
                .expect("the fixture target selection must exist")
                .proof
            else {
                panic!("the fixture target proof must be exact");
            };
            set_listing_directory(listing, PathBuf::from("/other"));

            let error = selections
                .workspace()
                .expect_err("the target proof must share the initial workspace");

            assert!(matches!(error, MutationError::ArtifactPath { .. }));
        }

        pub(in crate::adapters::mutation) fn exercise_workspace_and_empty_acquisition() {
            starts_no_projection_child_for_an_empty_listing();
            stops_after_the_initial_listing_has_no_requested_candidates();
            stops_when_the_initial_candidate_claims_a_different_target_span();
            stops_at_the_first_failed_listing_and_retains_exact_artifacts();
            cancellation_short_circuits_each_ordered_listing_without_parsing();
            refuses_a_relative_initial_listing_directory();
            #[cfg(unix)]
            refuses_a_non_utf8_initial_listing_directory();
            accepts_one_workspace_shared_by_every_listing_proof();
            refuses_a_global_listing_from_another_workspace();
            refuses_a_target_listing_from_another_workspace();
        }

        pub(in crate::adapters::mutation) fn exercise_listing_refusals(reverse: bool) {
            let mut cases: [fn(); 2] = [
                production_entry_refuses_the_wrong_aggregate_budget,
                refuses_malformed_initial_listing,
            ];
            if reverse {
                cases.reverse();
            }
            for case in cases {
                case();
            }
        }

        fn refuses_malformed_initial_listing() {
            let git = Captured;
            let snapshot = TreeSources::new(&git, tree(), tree());
            let executor = Fake::new("{");
            let targets = vec![target("double_until")];

            let error = super::super::acquire_selections_with(
                &executor,
                Path::new("/workspace"),
                &targets,
                &snapshot,
                &super::configuration(),
            )
            .expect_err("the malformed initial listing must refuse");

            assert!(matches!(
                error,
                MutationError::CompletedListing { failure }
                    if failure.kind() == super::super::ListingKind::Initial
                        && matches!(failure.source(), MutationError::Parse { .. })
            ));
        }

        #[test]
        fn stops_when_the_initial_candidate_claims_a_different_target_span() {
            let git = Captured;
            let snapshot = TreeSources::new(&git, tree(), tree());
            let executor = Fake::new(ATTRIBUTION_JSON);
            let targets = vec![target_with_span("double_until", 0, 1)];

            let result = super::super::acquire_selections_with(
                &executor,
                Path::new("/workspace"),
                &targets,
                &snapshot,
                &super::configuration(),
            );

            assert!(matches!(
                result,
                Err(MutationError::CompletedListing { failure })
                    if failure.kind() == super::super::ListingKind::Initial
                        && matches!(failure.source(), MutationError::Unattributed { .. })
            ));
            assert_eq!(executor.requests.borrow().len(), 1);
        }

        #[test]
        fn stops_at_the_first_failed_listing_and_retains_exact_artifacts() {
            let expected_paths = [
                "mutation/listings/initial.json",
                "mutation/listings/global.json",
                "mutation/listings/target-0.json",
            ];
            let code = NonZeroU8::new(7).expect("the exit must be non-zero");
            for failure_ordinal in 0..expected_paths.len() {
                let git = Captured;
                let snapshot = TreeSources::new(&git, tree(), tree());
                let executor = Fake::failing_at(ATTRIBUTION_JSON, "stopped", code, failure_ordinal);
                let targets = vec![target("double_until")];

                let result = super::super::acquire_selections_with(
                    &executor,
                    Path::new("/workspace"),
                    &targets,
                    &snapshot,
                    &super::configuration(),
                );

                let requests = executor.requests.borrow();
                assert_eq!(requests.len(), failure_ordinal + 1);
                let error = result.expect_err("the configured listing must fail");
                let MutationError::CompletedListing { failure } = error else {
                    panic!("the failed listing must retain completed evidence");
                };
                let MutationError::Failed {
                    exit,
                    observation,
                    request,
                } = failure.source()
                else {
                    panic!("the completed listing cause must be a failed exit");
                };
                let expected_kind = match failure_ordinal {
                    0 => super::super::ListingKind::Initial,
                    1 => super::super::ListingKind::Global,
                    _ => super::super::ListingKind::Target { index: 0 },
                };
                assert_eq!(failure.kind(), expected_kind);
                assert_eq!(*exit, FailedExit::Code { code });
                assert_eq!(
                    request.as_ref(),
                    requests
                        .get(failure_ordinal)
                        .expect("the failing request must remain")
                );
                assert_eq!(failure.request(), request.as_ref());
                assert_eq!(observation.stdout().retained(), ATTRIBUTION_JSON);
                assert_eq!(observation.stderr().retained(), "stopped");
                assert_eq!(failure.result().child().observation, **observation);
                for (ordinal, path) in expected_paths.iter().enumerate() {
                    assert_eq!(
                        executor.owned.path().join(path).exists(),
                        ordinal <= failure_ordinal
                    );
                }
            }
        }

        #[cfg(unix)]
        #[test]
        fn accumulates_the_exact_listing_budget_across_one_executor() {
            let (owned, executor) =
                super::artifact_executor(super::super::LISTING_AGGREGATE_LIMIT_BYTES);
            let fixture = tempdir().expect("the listing fixture root must build");
            let exact = fixture.path().join("exact.json");
            let small = fixture.path().join("small.json");
            let limit = usize::try_from(super::super::LISTING_ARTIFACT_LIMIT_BYTES)
                .expect("the listing limit must fit memory");
            let mut document = vec![b' '; limit.checked_sub(2).expect("JSON must fit")];
            document.extend_from_slice(b"[]");
            fs::write(&exact, document).expect("the exact listing must be writable");
            fs::write(&small, b"[]").expect("the crossing listing must be writable");
            let request = |source: &Path| ChildRequest {
                program: "cat".to_owned(),
                arguments: vec![source.to_string_lossy().into_owned()],
                directory: env::current_dir().expect("the current directory must exist"),
                environment: Vec::new(),
                stdout_capture: StdoutCapture::Diagnostic,
            };
            let accepted = [
                super::super::ListingKind::Initial,
                super::super::ListingKind::Global,
                super::super::ListingKind::Target { index: 0 },
                super::super::ListingKind::Target { index: 1 },
            ];

            for kind in accepted {
                let listing = super::super::acquire(&executor, request(&exact), kind)
                    .expect("the exact listing must consume its shared allowance");
                assert_eq!(
                    listing.artifact().total_bytes(),
                    super::super::LISTING_ARTIFACT_LIMIT_BYTES
                );
            }
            let result = super::super::acquire(
                &executor,
                request(&small),
                super::super::ListingKind::Target { index: 2 },
            );

            let error = result.expect_err("the crossing listing must fail");
            assert!(retained_observation(&error).is_some());
            assert!(matches!(
                error,
                MutationError::Process {
                    source: ProcessError::ArtifactExecution { .. },
                }
            ));
            if let MutationError::Process {
                source: ProcessError::ArtifactExecution { failure },
            } = error
            {
                assert_eq!(
                    failure.cause(),
                    &ArtifactCause::AggregateLimit {
                        limit: super::super::LISTING_AGGREGATE_LIMIT_BYTES,
                        observed: Some(
                            super::super::LISTING_AGGREGATE_LIMIT_BYTES
                                .checked_add(2)
                                .expect("the attempted aggregate must fit")
                        ),
                    }
                );
                assert_eq!(failure.partial().total_bytes(), 0);
                assert_eq!(
                    fs::metadata(failure.partial().path())
                        .expect("the refused artifact must remain")
                        .len(),
                    0
                );
            }
            assert_eq!(
                fs::read_dir(owned.path().join("mutation/listings"))
                    .expect("the listing directory must remain")
                    .count(),
                5
            );
        }
    }

    mod completed_listing_refusals {
        use crate::adapters::mutation::tests::{
            Fake, JSON, attributed_on, configuration, retained_observation, selection_on, target,
        };
        use crate::adapters::mutation::{
            Error as MutationError, ListingKind, list_with, prove_selection_with,
            prove_targets_with,
        };
        use crate::failure::FailureClass;
        use crate::model::task::FailedExit;
        use crate::process::Completion;
        use core::error::Error as _;
        use core::num::NonZeroU8;
        use proptest::prelude::*;
        use std::path::PathBuf;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(4))]

            #[test]
            fn retains_every_post_completion_class_for_generated_workspaces(
                segment in "[a-z][a-z0-9]{0,7}"
            ) {
                let directory = PathBuf::from(format!("/workspace/{segment}"));
                for class in ["failed", "parse", "projection", "target-projection"] {
                    let (observed, expected_kind) = match class {
                        "failed" => (
                            list_with(
                                &Fake::failed(
                                    "out",
                                    "err",
                                    NonZeroU8::new(2).expect("the exit must be non-zero"),
                                ),
                                &directory,
                                &configuration(),
                            )
                            .map(|_listing| ()),
                            ListingKind::Initial,
                        ),
                        "parse" => (
                            list_with(&Fake::new("{"), &directory, &configuration())
                                .map(|_listing| ()),
                            ListingKind::Initial,
                        ),
                        "projection" => (
                            prove_selection_with(
                                &Fake::new(JSON),
                                &directory,
                                attributed_on(&directory),
                                &configuration(),
                            )
                            .map(|_selection| ()),
                            ListingKind::Global,
                        ),
                        _ => (
                            prove_targets_with(
                                &Fake::new(JSON),
                                &directory,
                                selection_on(&directory),
                                &[target("double_until")],
                                &configuration(),
                            )
                            .map(|_selections| ()),
                            ListingKind::Target { index: 0 },
                        ),
                    };
                    let error = match observed {
                        Err(error) => error,
                        result => {
                            prop_assert!(false, "{class} returned {result:?}");
                            continue;
                        }
                    };
                    prop_assert_eq!(error.class(), FailureClass::Tooling);
                    prop_assert!(retained_observation(&error).is_some());
                    prop_assert!(!error.to_string().is_empty());
                    prop_assert!(error.source().is_some());
                    let MutationError::CompletedListing { failure } = error else {
                        prop_assert!(false, "{class} lost completed-listing evidence");
                        continue;
                    };
                    let source_matches = match (class, failure.source()) {
                        (
                            "failed",
                            MutationError::Failed {
                                exit: FailedExit::Code { code },
                                ..
                            },
                        ) => code.get() == 2,
                        ("parse", MutationError::Parse { .. })
                        | ("projection", MutationError::Projection { .. })
                        | (
                            "target-projection",
                            MutationError::TargetProjection { .. },
                        ) => true,
                        _ => false,
                    };

                    prop_assert_eq!(failure.kind(), expected_kind);
                    prop_assert_eq!(&failure.request().child().directory, &directory);
                    prop_assert_eq!(
                        failure.result().stdout().path(),
                        failure.request().stdout().path()
                    );
                    prop_assert_eq!(
                        failure.result().child().completion,
                        if class == "failed" {
                            Completion::Failed {
                                exit: FailedExit::Code {
                                    code: NonZeroU8::new(2)
                                        .expect("the exit must be non-zero"),
                                },
                            }
                        } else {
                            Completion::Succeeded
                        }
                    );
                    prop_assert!(source_matches, "wrong retained cause for {class}");
                }
            }
        }
    }

    fn contracts(targets: &[TargetFunction]) -> ContractMap {
        let inventory = parse_inventory(
            INVENTORY,
            &Version::parse(SUPPORTED_RUNNER).expect("the runner version must parse"),
        )
        .expect("the inventory must parse");
        let module = targets
            .iter()
            .map(|target| {
                (
                    target.key().clone(),
                    Visibility::PublicContract,
                    target.explicit_inputs(),
                )
            })
            .collect::<Vec<_>>();
        map_all(targets, &module, &inventory).expect("both classes must map")
    }

    #[test]
    fn mutation_planning_omits_a_non_applicable_property_task() {
        let selected_target = target("double_until");
        let targets = vec![selected_target.clone()];
        let complete = contracts(&targets);
        let unit = complete
            .get(selected_target.key())
            .expect("the target must map")
            .unit()
            .clone();
        let mapped = ContractMap::fixture(vec![(
            selected_target.key().clone(),
            Contracts::UnitOnly { unit },
        )]);

        let plan = plan_mutation(
            &targets,
            &mapped,
            &mutation_versions(),
            selections(&targets),
            JobLimit::new(NonZeroUsize::MIN).expect("one mutation job must be valid"),
            false,
        )
        .expect("the unit-only mutation plan must build");

        let task = plan
            .plan()
            .tasks()
            .first()
            .expect("one mutation task must be planned");
        assert_eq!(plan.plan().len(), 1);
        assert_eq!(task.id().discriminator.name(), "mutation-unit");
    }

    fn mutation_versions() -> ToolVersions {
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
        .expect("the tool table must build")
    }

    pub(super) mod attribute {
        use super::{
            ATTRIBUTION_JSON, Candidate, Captured, Missing, MutationError, RawPosition, SOURCE,
            attribute, completed_initial_source, listed, raw_candidate, target, target_with_span,
            tree,
        };
        use crate::failure::FailureClass;
        use crate::git::blob::TreeSources;
        use crate::git::command::{Completion as GitCompletion, Error as GitError, Runner};
        use core::error::Error as _;
        use core::slice::from_ref;
        use std::path::Path;
        use std::sync::Arc;

        type CandidateChange = fn(&mut super::super::RawCandidate);

        #[derive(Debug)]
        struct RefusingSource;

        #[expect(
            clippy::missing_trait_methods,
            reason = "the source fixture intentionally retains the cancellable defaults"
        )]
        impl Runner for RefusingSource {
            fn run(&self, arguments: &[&str]) -> Result<GitCompletion, GitError> {
                Err(GitError::Spawn {
                    arguments: arguments.iter().map(ToString::to_string).collect(),
                    detail: "source unavailable".to_owned(),
                })
            }

            fn run_with_index(
                &self,
                _index_file: &Path,
                arguments: &[&str],
            ) -> Result<GitCompletion, GitError> {
                self.run(arguments)
            }
        }

        #[test]
        fn retains_one_to_one_attribution_and_provenance() {
            let git = Captured;
            let snapshot = TreeSources::new(&git, tree(), tree());
            let target = target("double_until");

            let attributed = attribute(listed(), from_ref(&target), &snapshot)
                .expect("the exact candidate must attribute");

            let pair = attributed.candidates().next().expect("one pair must exist");
            assert_eq!(attributed.after_tree(), tree());
            assert_eq!(pair.0, target.key());
            assert_eq!(
                attributed
                    .listing()
                    .result()
                    .observation
                    .stdout()
                    .retained(),
                ATTRIBUTION_JSON
            );
        }

        #[test]
        fn skips_a_candidate_outside_the_requested_targets() {
            let git = Captured;
            let snapshot = TreeSources::new(&git, tree(), tree());

            let result = attribute(listed(), &[], &snapshot);

            let attributed = result.expect("the unrelated candidate must be skipped");
            assert_eq!(attributed.candidates().len(), 0);
            assert!(attributed.listing().candidates().is_empty());
        }

        #[test]
        fn skips_a_disjoint_same_named_function_in_the_same_file() {
            let git = Captured;
            let snapshot = TreeSources::new(&git, tree(), tree());
            let requested = target_with_span("double_until", 0, 1);
            let mut raw = raw_candidate();
            raw.function.span.start = super::super::RawPosition { line: 2, column: 1 };
            raw.function.span.end = super::super::RawPosition { line: 3, column: 2 };
            raw.span.start = super::super::RawPosition { line: 2, column: 1 };
            raw.span.end = super::super::RawPosition { line: 2, column: 2 };
            let candidate = Candidate::try_from(raw).expect("the disjoint candidate must build");
            let mut listing = listed();
            listing.candidates = vec![candidate];

            let attributed = attribute(listing, from_ref(&requested), &snapshot)
                .expect("a disjoint same-named function must be unrelated");

            assert!(attributed.candidates().next().is_none());
            assert!(attributed.listing().candidates().is_empty());
        }

        #[test]
        fn skips_candidates_touching_each_target_boundary() {
            let git = Captured;
            let snapshot = TreeSources::new(&git, tree(), tree());
            let cases = [
                (
                    target_with_span("double_until", 0, 1),
                    RawPosition { line: 1, column: 2 },
                    RawPosition { line: 1, column: 3 },
                ),
                (
                    target_with_span("double_until", 10, 1),
                    RawPosition { line: 1, column: 1 },
                    RawPosition {
                        line: 1,
                        column: 11,
                    },
                ),
            ];

            for (requested, start, end) in cases {
                let mut raw = raw_candidate();
                raw.function.span.start = start;
                raw.function.span.end = end;
                raw.span.start = start;
                raw.span.end = end;
                let candidate =
                    Candidate::try_from(raw).expect("the touching candidate must build");
                let mut listing = listed();
                listing.candidates = vec![candidate];

                let attributed = attribute(listing, from_ref(&requested), &snapshot)
                    .expect("a boundary-touching same-named function must be unrelated");

                assert!(attributed.candidates().next().is_none());
                assert!(attributed.listing().candidates().is_empty());
            }
        }

        #[test]
        fn skips_every_partial_target_identity_match() {
            let git = Captured;
            let snapshot = TreeSources::new(&git, tree(), tree());
            let requested = target("double_until");
            let cases: &[(&str, CandidateChange)] = &[
                ("package", |raw| raw.package = "beta".to_owned()),
                ("file", |raw| raw.file = "alpha/src/other.rs".to_owned()),
                ("function", |raw| {
                    raw.function.function_name = "other".to_owned();
                }),
            ];

            for (field, change) in cases {
                let mut raw = raw_candidate();
                raw.function.span.start.line = 1;
                raw.function.span.end.line = 3;
                raw.function.span.end.column = 2;
                raw.span.start.line = 2;
                raw.span.end.line = 2;
                raw.span.end.column = 6;
                change(&mut raw);
                let candidate = Candidate::try_from(raw).expect("the candidate must build");
                let mut listing = listed();
                listing.candidates = vec![candidate];

                let attributed = attribute(listing, from_ref(&requested), &snapshot)
                    .expect("a partial identity must be unrelated");

                assert_eq!(attributed.candidates().len(), 0, "field {field}");
            }
        }

        #[test]
        fn refuses_a_candidate_claiming_a_target_with_a_different_span() {
            let git = Captured;
            let snapshot = TreeSources::new(&git, tree(), tree());
            let requested = target_with_span("double_until", 0, 1);
            let listing = listed();
            let expected_request = listing.request().clone();
            let expected_result = Arc::clone(&listing.completed);

            let error = attribute(listing, from_ref(&requested), &snapshot)
                .expect_err("the wrong-span attribution must refuse");
            let source = completed_initial_source(&error, &expected_request, &expected_result);

            assert!(matches!(source, MutationError::Unattributed { .. }));
        }

        #[test]
        fn refuses_a_candidate_with_multiple_targets() {
            let git = Captured;
            let snapshot = TreeSources::new(&git, tree(), tree());
            let duplicate = target("double_until");
            let listing = listed();
            let expected_request = listing.request().clone();
            let expected_result = Arc::clone(&listing.completed);

            let error = attribute(listing, &[duplicate.clone(), duplicate], &snapshot)
                .expect_err("ambiguous attribution must refuse");
            let source = completed_initial_source(&error, &expected_request, &expected_result);

            assert_eq!(
                source,
                &MutationError::Ambiguous {
                    candidate: "alpha/src/lib.rs:2:5: replace double_until -> u64 with 0"
                        .to_owned(),
                }
            );
        }

        #[test]
        fn refuses_missing_captured_source() {
            let git = Missing;
            let snapshot = TreeSources::new(&git, tree(), tree());
            let target = target("double_until");
            let listing = listed();
            let expected_request = listing.request().clone();
            let expected_result = Arc::clone(&listing.completed);

            let error = attribute(listing, from_ref(&target), &snapshot)
                .expect_err("missing captured source must refuse");
            let source = completed_initial_source(&error, &expected_request, &expected_result);

            assert_eq!(
                source,
                &MutationError::Source {
                    path: target.id().file.clone(),
                }
            );
        }

        #[test]
        fn retains_a_git_source_read_refusal_instead_of_claiming_absence() {
            let git = RefusingSource;
            let snapshot = TreeSources::new(&git, tree(), tree());
            let requested = target("double_until");
            let listing = listed();
            let expected_request = listing.request().clone();
            let expected_result = Arc::clone(&listing.completed);

            let error = attribute(listing, from_ref(&requested), &snapshot)
                .expect_err("the refused Git source read must remain distinct from absence");
            let source = completed_initial_source(&error, &expected_request, &expected_result);

            assert_eq!(error.class(), FailureClass::Tooling);
            assert!(source.to_string().contains("source unavailable"));
            assert!(
                source
                    .source()
                    .expect("the Git source-read refusal must remain exposed")
                    .to_string()
                    .contains("source unavailable")
            );
            assert!(matches!(source, MutationError::SourceRead { .. }));
        }

        #[test]
        fn refuses_a_target_span_outside_captured_source() {
            let git = Captured;
            let snapshot = TreeSources::new(&git, tree(), tree());
            let length = SOURCE
                .len()
                .wrapping_add(1)
                .try_into()
                .expect("the fixture length must fit");
            let target = target_with_span("double_until", 0, length);
            let listing = listed();
            let expected_request = listing.request().clone();
            let expected_result = Arc::clone(&listing.completed);

            let error = attribute(listing, from_ref(&target), &snapshot)
                .expect_err("an invalid target span must refuse");
            let source = completed_initial_source(&error, &expected_request, &expected_result);

            assert_eq!(
                source,
                &MutationError::Target {
                    function: Box::new(target.key().clone()),
                    detail: format!(
                        "the owned span 0..{} does not address the current /alpha/src/lib.rs",
                        SOURCE.len().wrapping_add(1)
                    ),
                }
            );
        }

        /// Exercises every source and identity boundary inherited by the
        /// property contract for global candidate attribution.
        pub(in crate::adapters::mutation) fn run_contract_scenarios() {
            retains_one_to_one_attribution_and_provenance();
            skips_a_candidate_outside_the_requested_targets();
            skips_a_disjoint_same_named_function_in_the_same_file();
            skips_candidates_touching_each_target_boundary();
            skips_every_partial_target_identity_match();
            refuses_a_candidate_claiming_a_target_with_a_different_span();
            refuses_a_candidate_with_multiple_targets();
            refuses_missing_captured_source();
            retains_a_git_source_read_refusal_instead_of_claiming_absence();
            refuses_a_target_span_outside_captured_source();
        }
    }

    pub(super) mod prove_selection {
        use super::{
            TargetFunction, attributed_source_on, attributed_sources_on, duplicated_attributed_on,
            target_at_path_with_span, target_with_span,
        };
        use crate::process::{
            ArtifactCause, ChildRequest, Completion, Executor as _, ProcessExecutor, StdoutCapture,
        };
        use std::fs;
        use tempfile::tempdir;
        pub(super) fn candidate(
            path: &str,
            function: &str,
            first_line: u32,
            last_line: u32,
            end_column: usize,
        ) -> serde_json::Value {
            let mut listing: Vec<serde_json::Value> = serde_json::from_str(super::ATTRIBUTION_JSON)
                .expect("the baseline listing fixture must parse");
            let mut value = listing.pop().expect("the fixture contains one candidate");
            let start_column: u32 = 1;
            let end_mutation_column: u32 = 2;
            for (pointer, replacement) in [
                ("/file", path.into()),
                ("/function/function_name", function.into()),
                ("/function/span/start/line", first_line.into()),
                ("/function/span/end/line", last_line.into()),
                ("/function/span/end/column", end_column.into()),
                (
                    "/name",
                    format!("{path}:{first_line}:1: replace {function} -> u64 with 0").into(),
                ),
                ("/span/start/line", first_line.into()),
                ("/span/start/column", start_column.into()),
                ("/span/end/line", first_line.into()),
                ("/span/end/column", end_mutation_column.into()),
            ] {
                *value
                    .pointer_mut(pointer)
                    .expect("the candidate field must exist") = replacement;
            }
            value
        }

        fn projection_limit_fixture(line_length: usize) -> (String, TargetFunction, String) {
            let line = "x".repeat(line_length);
            let length = u32::try_from(line.len()).expect("the source length must fit u32");
            let mut source = line;
            source.push('\n');
            let document = serde_json::Value::Array(vec![candidate(
                "alpha/src/lib.rs",
                "double_until",
                1,
                1,
                line_length.wrapping_add(1),
            )])
            .to_string();
            (
                source,
                target_with_span("double_until", 0, length),
                document,
            )
        }

        fn single_line_projection_fixed_length(path: &str, first_line: u32) -> usize {
            format!(
                "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -{first_line},0 +{first_line},1 @@\n+\n"
            )
            .len()
        }
        use super::{
            ATTRIBUTION_JSON, Fake, JSON, MutationError, RefusingFake, attributed,
            completed_initial_source, empty_attributed, prove_selection,
        };
        use crate::process::Error as ProcessError;
        use std::path::Path;
        use std::sync::Arc;

        pub(in crate::adapters::mutation) fn exercise_external_name_truth_table(directory: &Path) {
            let two = super::two_named_listing();
            let duplicate = super::duplicate_listing(ATTRIBUTION_JSON);
            let changed = super::same_name_different_candidate();
            for (initial, proof) in [
                (two.as_str(), duplicate.as_str()),
                (ATTRIBUTION_JSON, changed.as_str()),
            ] {
                let result = prove_selection(
                    &Fake::new(proof),
                    directory,
                    super::attributed_from_on(initial, directory),
                );
                assert!(matches!(
                    result,
                    Err(MutationError::CompletedListing { failure })
                        if failure.kind() == super::super::ListingKind::Global
                            && matches!(failure.source(), MutationError::Projection { .. })
                ));
            }
        }

        #[test]
        fn refuses_duplicate_names_and_changed_candidates_with_matching_external_names() {
            exercise_external_name_truth_table(Path::new("/workspace"));
        }

        #[test]
        fn production_entry_refuses_the_wrong_aggregate_budget() {
            let found = super::super::LISTING_AGGREGATE_LIMIT_BYTES
                .checked_sub(1)
                .expect("the wrong budget must remain non-zero");
            let (_owned, executor) = super::artifact_executor(found);

            let result = super::super::prove_selection(
                &executor,
                Path::new("/workspace"),
                attributed(),
                &super::configuration(),
            );

            assert_eq!(
                result,
                Err(MutationError::ArtifactBudget {
                    expected: super::super::LISTING_AGGREGATE_LIMIT_BYTES,
                    found,
                })
            );
        }

        #[test]
        fn proves_the_exact_selection_with_a_second_listing() {
            let executor = Fake::new(ATTRIBUTION_JSON);

            let selection = prove_selection(&executor, Path::new("/workspace"), attributed())
                .expect("the second listing must prove the selection");

            assert_eq!(
                selection.global_regex(),
                Some("^(?:alpha/src/lib\\.rs:2:5: replace double_until \\-> u64 with 0)$")
            );
            let proof = selection
                .global_proof()
                .expect("a non-empty selection has a proof");
            let projection = super::global_projection(&selection)
                .expect("a non-empty selection has a span projection");
            assert_eq!(
                proof.request().child().rendered(),
                format!(
                    "cargo mutants --no-config --profile test --cargo-arg=--target=x86_64-unknown-linux-gnu --cargo-arg=--locked --workspace --list --json --file alpha/src/lib.rs --re {} --in-diff {}",
                    selection
                        .global_regex()
                        .expect("a non-empty selection has a regex"),
                    projection.path().display()
                )
            );
            assert_eq!(
                proof.artifact().path().relative().to_string(),
                "mutation/listings/global.json"
            );
            assert_eq!(proof.artifact().path(), proof.request().stdout());
            assert_eq!(
                fs::read_to_string(projection.path()).expect("the projection must remain readable"),
                "diff --git a/alpha/src/lib.rs b/alpha/src/lib.rs\n\
                 --- a/alpha/src/lib.rs\n\
                 +++ b/alpha/src/lib.rs\n\
                 @@ -1,0 +1,3 @@\n\
                 +pub fn double_until() -> u64 {\n\
                 +    0\n\
                 +}\n"
            );
            assert_eq!(selection.attributed().candidates().len(), 1);
            assert_eq!(proof.candidates().len(), 1);
        }

        #[test]
        fn renders_each_ordered_union_of_exact_target_spans_once() {
            const SOURCE: &str = "a0\na1\na2\na3\na4\na5\na6\n";
            let targets = [
                target_at_path_with_span("alpha/src/lib.rs", "first", 0, 8),
                target_at_path_with_span("alpha/src/lib.rs", "contained", 3, 5),
                target_at_path_with_span("alpha/src/lib.rs", "overlap", 6, 5),
                target_at_path_with_span("alpha/src/lib.rs", "adjacent", 12, 2),
                target_at_path_with_span("alpha/src/lib.rs", "disjoint", 18, 2),
                target_at_path_with_span("zeta/src/lib.rs", "later_file", 3, 2),
            ];
            let document = serde_json::Value::Array(vec![
                candidate("zeta/src/lib.rs", "later_file", 2, 2, 3),
                candidate("alpha/src/lib.rs", "disjoint", 7, 7, 3),
                candidate("alpha/src/lib.rs", "adjacent", 5, 5, 3),
                candidate("alpha/src/lib.rs", "overlap", 3, 4, 3),
                candidate("alpha/src/lib.rs", "contained", 2, 3, 3),
                candidate("alpha/src/lib.rs", "first", 1, 3, 3),
            ])
            .to_string();
            let attributed =
                attributed_sources_on(Path::new("/workspace"), SOURCE, &targets, &document);
            let executor = Fake::new(&document);

            let selection = prove_selection(&executor, Path::new("/workspace"), attributed)
                .expect("every exact target-span union must prove");
            let projection = super::global_projection(&selection)
                .expect("the non-empty selection must retain its projection");
            let actual = fs::read_to_string(projection.path())
                .expect("the target-span union must remain readable");

            assert_eq!(
                actual,
                "diff --git a/alpha/src/lib.rs b/alpha/src/lib.rs\n\
                 --- a/alpha/src/lib.rs\n\
                 +++ b/alpha/src/lib.rs\n\
                 @@ -1,0 +1,5 @@\n\
                 +a0\n\
                 +a1\n\
                 +a2\n\
                 +a3\n\
                 +a4\n\
                 @@ -7,0 +7,1 @@\n\
                 +a6\n\
                 diff --git a/zeta/src/lib.rs b/zeta/src/lib.rs\n\
                 --- a/zeta/src/lib.rs\n\
                 +++ b/zeta/src/lib.rs\n\
                 @@ -2,0 +2,1 @@\n\
                 +a1\n"
            );
        }

        #[test]
        fn refuses_a_second_listing_with_different_candidates() {
            let executor = Fake::new(JSON);

            let result = prove_selection(&executor, Path::new("/workspace"), attributed());

            assert!(matches!(
                result,
                Err(MutationError::CompletedListing { failure })
                    if failure.kind() == super::super::ListingKind::Global
                        && matches!(failure.source(), MutationError::Projection { .. })
            ));
        }

        #[test]
        fn refuses_duplicate_candidates_from_the_second_listing() {
            let duplicate = super::duplicate_listing(ATTRIBUTION_JSON);
            let executor = Fake::new(&duplicate);

            let result = prove_selection(&executor, Path::new("/workspace"), attributed());

            assert!(matches!(
                result,
                Err(MutationError::CompletedListing { failure })
                    if failure.kind() == super::super::ListingKind::Global
                        && matches!(failure.source(), MutationError::Projection { .. })
            ));
        }

        #[test]
        fn refuses_a_non_function_candidate_from_the_external_selection() {
            let attributed = attributed();
            let expected_names = attributed
                .candidates()
                .map(|(_target, candidate)| candidate.name().to_owned())
                .collect::<Vec<_>>();
            let mixed = super::mixed_listing();

            let error = prove_selection(&Fake::new(&mixed), Path::new("/workspace"), attributed)
                .expect_err("the complete external selection must refuse the extra candidate");

            assert!(matches!(
                error,
                MutationError::CompletedListing { failure }
                    if failure.kind() == super::super::ListingKind::Global
                        && matches!(
                            failure.source(),
                            MutationError::Projection { intended, proof }
                                if intended
                                    .candidates()
                                    .map(|(_target, candidate)| candidate.name())
                                    .eq(expected_names.iter().map(String::as_str))
                                    && proof.reported_names.len() == 2
                                    && proof.candidates().len() == 1
                        )
            ));
        }

        #[test]
        fn proves_an_empty_global_selection_without_a_child() {
            let executor = Fake::new("[]");
            let attributed = empty_attributed();

            let selection = prove_selection(&executor, Path::new("/workspace"), attributed)
                .expect("the complete initial listing proves no candidates were generated");

            assert!(selection.global_proof().is_none());
            assert!(selection.global_regex().is_none());
            assert!(selection.attributed().candidates().next().is_none());
            assert!(executor.requests.borrow().is_empty());
        }

        #[test]
        fn refuses_reusing_the_same_create_new_projection_path() {
            exercise_reused_global_projection(Path::new("/workspace"));
        }

        pub(in crate::adapters::mutation) fn exercise_reused_global_projection(directory: &Path) {
            let executor = Fake::new(ATTRIBUTION_JSON);

            prove_selection(&executor, directory, super::attributed_on(directory))
                .expect("the first span projection must prove");
            let attributed = super::attributed_on(directory);
            let expected_request = attributed.listing().request().clone();
            let expected_result = Arc::clone(&attributed.listing().completed);
            let requests_before = executor.requests.borrow().clone();
            let bytes_before = executor.executor.used_bytes();
            let projection_path = executor
                .owned
                .path()
                .join("mutation-projection-global.diff");
            let document_before =
                fs::read(&projection_path).expect("the original projection must exist");

            let error = prove_selection(&executor, directory, attributed)
                .expect_err("the same projection path must not be reused");

            let source = completed_initial_source(&error, &expected_request, &expected_result);
            assert_eq!(
                source,
                &MutationError::ProjectionArtifact {
                    path: super::RepositoryPath::parse("mutation-projection-global.diff")
                        .expect("the exact projection path must parse"),
                    source: Box::new(ArtifactCause::Existing {
                        path: projection_path.clone()
                    }),
                }
            );
            assert_eq!(*executor.requests.borrow(), requests_before);
            assert_eq!(executor.executor.used_bytes(), bytes_before);
            assert_eq!(
                fs::read(projection_path).expect("the original projection must remain"),
                document_before
            );
        }

        #[test]
        fn refuses_an_unwritable_global_projection_before_starting_a_child() {
            exercise_unwritable_global_projection(Path::new("/workspace"));
        }

        pub(in crate::adapters::mutation) fn exercise_unwritable_global_projection(
            directory: &Path,
        ) {
            let executor = Fake::with_read_only_projection(ATTRIBUTION_JSON);
            let attributed = super::attributed_on(directory);
            let expected_request = attributed.listing().request().clone();
            let expected_result = Arc::clone(&attributed.listing().completed);

            let result = prove_selection(&executor, directory, attributed);

            let error = result.expect_err("the projection write must refuse");
            let cause = completed_initial_source(&error, &expected_request, &expected_result);
            assert_eq!(
                cause,
                &MutationError::ProjectionArtifact {
                    path: super::RepositoryPath::parse("mutation-projection-global.diff")
                        .expect("the exact projection path must parse"),
                    source: Box::new(ArtifactCause::Io {
                        operation: "write injected projection",
                        detail: "the projection writer refused".to_owned(),
                    }),
                }
            );
            assert!(executor.requests.borrow().is_empty());
            assert_eq!(executor.executor.used_bytes(), 0);
            assert!(
                !executor
                    .owned
                    .path()
                    .join("mutation-projection-global.diff")
                    .exists()
            );
        }

        /// Exercises the public proof boundary against an independently
        /// generated contiguous source span.
        pub(in crate::adapters::mutation) fn exercise_contiguous_target_span(
            directory: &Path,
            prefix_count: u8,
            selected_count: u8,
            suffix_count: u8,
        ) {
            use core::fmt::Write as _;

            let prefix = (0..prefix_count)
                .map(|index| format!("prefix_{index}"))
                .collect::<Vec<_>>();
            let selected = (0..selected_count)
                .map(|index| format!("selected_{index}"))
                .collect::<Vec<_>>();
            let suffix = (0..suffix_count)
                .map(|index| format!("suffix_{index}"))
                .collect::<Vec<_>>();
            let prefix_text = prefix.join("\n");
            let selected_text = selected.join("\n");
            let mut source = [prefix.as_slice(), selected.as_slice(), suffix.as_slice()]
                .concat()
                .join("\n");
            source.push('\n');
            let first_line = prefix_count
                .checked_add(1)
                .expect("the generated first line must fit");
            let last_line = prefix_count
                .checked_add(selected_count)
                .expect("the generated last line must fit");
            let start = u32::try_from(
                prefix_text
                    .len()
                    .checked_add(usize::from(prefix_count > 0))
                    .expect("the generated prefix byte count must fit"),
            )
            .expect("the generated prefix byte count must fit u32");
            let length = u32::try_from(selected_text.len())
                .expect("the generated selected byte count must fit");
            let target = target_with_span("double_until", start, length);
            let end_column = selected
                .last()
                .expect("a selected line exists")
                .len()
                .checked_add(1)
                .expect("the fixture column fits usize");
            let document = serde_json::Value::Array(vec![candidate(
                "alpha/src/lib.rs",
                "double_until",
                u32::from(first_line),
                u32::from(last_line),
                end_column,
            )])
            .to_string();
            let attributed = attributed_source_on(directory, &source, &target, &document);
            let executor = Fake::new(&document);

            let selection = prove_selection(&executor, directory, attributed)
                .expect("the generated target span must prove");
            let projection =
                super::global_projection(&selection).expect("the generated projection must exist");
            let observed = fs::read_to_string(projection.path())
                .expect("the generated projection must remain readable");
            let mut additions = String::new();
            for line in &selected {
                writeln!(&mut additions, "+{line}")
                    .expect("the generated expected line must render");
            }
            let expected = format!(
                "diff --git a/alpha/src/lib.rs b/alpha/src/lib.rs\n\
                 --- a/alpha/src/lib.rs\n\
                 +++ b/alpha/src/lib.rs\n\
                 @@ -{first_line},0 +{first_line},{selected_count} @@\n\
                 {additions}"
            );

            assert_eq!(observed, expected);
        }

        pub(in crate::adapters::mutation) fn exercise_target_span_union(
            endpoints: &[(u8, u8)],
            reverse: bool,
        ) {
            use core::fmt::Write as _;

            let mut source = String::new();
            let line_count: u8 = 16;
            for line in 0..line_count {
                writeln!(source, "L{line:02}").expect("the fixture source must render");
            }
            let mut selected = [false; 16];
            let mut targets = Vec::new();
            let mut candidates = Vec::new();
            for (index, &(left, right)) in endpoints.iter().enumerate() {
                let first = left.min(right);
                let last = left.max(right);
                let name = format!("target_{index}");
                targets.push(target_at_path_with_span(
                    "alpha/src/lib.rs",
                    &name,
                    u32::from(first).wrapping_mul(4),
                    u32::from(last.wrapping_sub(first))
                        .wrapping_mul(4)
                        .wrapping_add(3),
                ));
                candidates.push(candidate(
                    "alpha/src/lib.rs",
                    &name,
                    u32::from(first).wrapping_add(1),
                    u32::from(last).wrapping_add(1),
                    4,
                ));
                for line in first..=last {
                    *selected
                        .get_mut(usize::from(line))
                        .expect("the generated line is in bounds") = true;
                }
            }
            if reverse {
                targets.reverse();
                candidates.reverse();
            }
            let document = serde_json::Value::Array(candidates).to_string();
            let directory = Path::new("/workspace/generated-union");
            let attributed = attributed_sources_on(directory, &source, &targets, &document);
            let executor = Fake::new(&document);
            let mut expected = String::from(
                "diff --git a/alpha/src/lib.rs b/alpha/src/lib.rs\n\
                 --- a/alpha/src/lib.rs\n\
                 +++ b/alpha/src/lib.rs\n",
            );
            let mut lines = selected.iter().enumerate().peekable();
            while let Some((offset, included)) = lines.next() {
                if !included {
                    continue;
                }
                let mut additions = format!("+L{offset:02}\n");
                let mut count: usize = 1;
                while lines
                    .peek()
                    .is_some_and(|(_, next_selected)| **next_selected)
                {
                    let (next, _) = lines.next().expect("the selected line was peeked");
                    writeln!(additions, "+L{next:02}").expect("the fixture line must render");
                    count = count.wrapping_add(1);
                }
                let first = offset.wrapping_add(1);
                writeln!(expected, "@@ -{first},0 +{first},{count} @@")
                    .expect("the fixture hunk must render");
                expected.push_str(&additions);
            }

            let result = prove_selection(&executor, directory, attributed);

            let selection = result.expect("every exact generated span union must prove");
            let projection = super::global_projection(&selection)
                .expect("the generated union must retain its projection");
            let observed = fs::read_to_string(projection.path())
                .expect("the generated projection must remain readable");
            assert_eq!(observed, expected);
        }

        #[test]
        fn admits_a_projection_at_the_pinned_limit() {
            exercise_accepted_projection_limit(0);
        }

        pub(in crate::adapters::mutation) fn exercise_accepted_projection_limit(slack: u8) {
            let limit = usize::try_from(super::super::LISTING_ARTIFACT_LIMIT_BYTES)
                .expect("the projection limit must fit memory");
            let fixed = "diff --git a/alpha/src/lib.rs b/alpha/src/lib.rs\n\
                         --- a/alpha/src/lib.rs\n\
                         +++ b/alpha/src/lib.rs\n\
                         @@ -1,0 +1,1 @@\n"
                .len()
                .checked_add(2)
                .expect("the line framing must fit");
            let line_length = limit
                .checked_sub(fixed)
                .and_then(|length| length.checked_sub(usize::from(slack)))
                .expect("the exact-limit source line must remain non-empty");
            let (source, target, document) = projection_limit_fixture(line_length);
            let attributed = attributed_source_on(
                Path::new("/workspace/exact-limit"),
                &source,
                &target,
                &document,
            );
            let executor = Fake::new(&document);

            let selection =
                prove_selection(&executor, Path::new("/workspace/exact-limit"), attributed)
                    .expect("a projection at the exact byte limit must prove");
            let projection = super::global_projection(&selection)
                .expect("the exact-limit selection must retain its projection");
            let actual = fs::metadata(projection.path())
                .expect("the exact-limit projection must remain readable")
                .len();

            assert_eq!(
                actual,
                super::super::LISTING_ARTIFACT_LIMIT_BYTES
                    .checked_sub(u64::from(slack))
                    .expect("the generated slack must fit")
            );
            assert_eq!(executor.requests.borrow().len(), 1);
        }

        pub(in crate::adapters::mutation) fn exercise_rejected_projection_limit(overage: u8) {
            let limit = usize::try_from(super::super::LISTING_ARTIFACT_LIMIT_BYTES)
                .expect("the projection limit must fit memory");
            let line_length = limit
                .checked_sub(single_line_projection_fixed_length("alpha/src/lib.rs", 1))
                .and_then(|length| length.checked_add(usize::from(overage)))
                .expect("the generated over-limit line must fit");
            let (source, target, document) = projection_limit_fixture(line_length);
            let directory = Path::new("/workspace/generated-over-limit");
            let attributed = attributed_source_on(directory, &source, &target, &document);
            let expected_request = attributed.listing().request().clone();
            let expected_result = Arc::clone(&attributed.listing().completed);
            let executor = Fake::new(&document);

            let error = prove_selection(&executor, directory, attributed)
                .expect_err("the generated over-limit projection must refuse");

            let cause = completed_initial_source(&error, &expected_request, &expected_result);
            assert_eq!(
                cause,
                &MutationError::ProjectionInput {
                    detail: "the target-span projection exceeds its 16777216-byte limit".to_owned(),
                }
            );
            assert!(executor.requests.borrow().is_empty());
            assert_eq!(executor.executor.used_bytes(), 0);
            assert!(
                !executor
                    .owned
                    .path()
                    .join("mutation-projection-global.diff")
                    .exists()
            );
        }

        #[test]
        fn refuses_the_first_byte_above_the_pinned_limit() {
            exercise_rejected_projection_limit(1);
        }

        #[test]
        fn refuses_a_projection_above_the_pinned_limit() {
            let limit = usize::try_from(super::super::LISTING_ARTIFACT_LIMIT_BYTES)
                .expect("the projection limit must fit memory");
            let (source, target, document) = projection_limit_fixture(limit);
            let attributed = attributed_source_on(
                Path::new("/workspace/above-limit"),
                &source,
                &target,
                &document,
            );
            let expected_request = attributed.listing().request().clone();
            let expected_result = Arc::clone(&attributed.listing().completed);
            let executor = Fake::new(&document);

            let error = prove_selection(&executor, Path::new("/workspace/above-limit"), attributed)
                .expect_err("a projection above the byte limit must refuse");
            let cause = completed_initial_source(&error, &expected_request, &expected_result);

            assert!(matches!(cause, MutationError::ProjectionInput { detail }
                if detail == "the target-span projection exceeds its 16777216-byte limit"));
            assert!(executor.requests.borrow().is_empty());
        }

        #[test]
        fn refuses_when_a_later_hunk_header_crosses_the_pinned_limit() {
            exercise_later_hunk_limit(1);
        }

        pub(in crate::adapters::mutation) fn exercise_later_hunk_limit(slack: u8) {
            let limit = usize::try_from(super::super::LISTING_ARTIFACT_LIMIT_BYTES)
                .expect("the projection limit must fit memory");
            let line_length = limit
                .checked_sub(single_line_projection_fixed_length("alpha/src/lib.rs", 1))
                .and_then(|length| length.checked_sub(usize::from(slack)))
                .expect("the first hunk must leave one byte");
            let length = u32::try_from(line_length).expect("the first target must fit u32");
            let later_start = u32::try_from(line_length.wrapping_add(5))
                .expect("the later target start must fit u32");
            let mut source = "x".repeat(line_length);
            source.push_str("\ngap\ntail\n");
            let targets = [
                target_at_path_with_span("alpha/src/lib.rs", "first", 0, length),
                target_at_path_with_span("alpha/src/lib.rs", "later", later_start, 4),
            ];
            let document = serde_json::Value::Array(vec![
                candidate(
                    "alpha/src/lib.rs",
                    "first",
                    1,
                    1,
                    line_length.wrapping_add(1),
                ),
                candidate("alpha/src/lib.rs", "later", 3, 3, 5),
            ])
            .to_string();
            let attributed = attributed_sources_on(
                Path::new("/workspace/hunk-limit"),
                &source,
                &targets,
                &document,
            );
            let expected_request = attributed.listing().request().clone();
            let expected_result = Arc::clone(&attributed.listing().completed);
            let executor = Fake::new(&document);

            let error = prove_selection(&executor, Path::new("/workspace/hunk-limit"), attributed)
                .expect_err("the later hunk header must not cross the byte limit");
            let cause = completed_initial_source(&error, &expected_request, &expected_result);

            assert_eq!(
                cause,
                &MutationError::ProjectionInput {
                    detail: "the target-span projection exceeds its 16777216-byte limit".to_owned(),
                }
            );
            assert!(executor.requests.borrow().is_empty());
            assert_eq!(executor.executor.used_bytes(), 0);
            assert!(
                !executor
                    .owned
                    .path()
                    .join("mutation-projection-global.diff")
                    .exists()
            );
        }

        #[test]
        fn refuses_when_a_later_file_header_crosses_the_pinned_limit() {
            exercise_later_file_limit(1);
        }

        pub(in crate::adapters::mutation) fn exercise_later_file_limit(slack: u8) {
            let limit = usize::try_from(super::super::LISTING_ARTIFACT_LIMIT_BYTES)
                .expect("the projection limit must fit memory");
            let line_length = limit
                .checked_sub(single_line_projection_fixed_length("alpha/src/lib.rs", 1))
                .and_then(|length| length.checked_sub(usize::from(slack)))
                .expect("the first file must leave one byte");
            let length = u32::try_from(line_length).expect("the first target must fit u32");
            let mut source = "x".repeat(line_length);
            source.push('\n');
            let targets = [
                target_at_path_with_span("alpha/src/lib.rs", "first", 0, length),
                target_at_path_with_span("zeta/src/lib.rs", "later", 0, 1),
            ];
            let document = serde_json::Value::Array(vec![
                candidate("zeta/src/lib.rs", "later", 1, 1, 2),
                candidate(
                    "alpha/src/lib.rs",
                    "first",
                    1,
                    1,
                    line_length.wrapping_add(1),
                ),
            ])
            .to_string();
            let attributed = attributed_sources_on(
                Path::new("/workspace/file-limit"),
                &source,
                &targets,
                &document,
            );
            let expected_request = attributed.listing().request().clone();
            let expected_result = Arc::clone(&attributed.listing().completed);
            let executor = Fake::new(&document);

            let error = prove_selection(&executor, Path::new("/workspace/file-limit"), attributed)
                .expect_err("the later file header must not cross the byte limit");
            let cause = completed_initial_source(&error, &expected_request, &expected_result);

            assert_eq!(
                cause,
                &MutationError::ProjectionInput {
                    detail: "the target-span projection exceeds its 16777216-byte limit".to_owned(),
                }
            );
            assert!(executor.requests.borrow().is_empty());
            assert_eq!(executor.executor.used_bytes(), 0);
            assert!(
                !executor
                    .owned
                    .path()
                    .join("mutation-projection-global.diff")
                    .exists()
            );
        }

        #[test]
        fn pinned_cargo_mutants_intersects_exact_regex_with_function_spans() {
            const MANIFEST: &str = "[package]\nname = \"mutant-projection-probe\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[workspace]\n";
            const LOCKFILE: &str = "# This file is automatically @generated by Cargo.\n# It is not intended for manual editing.\nversion = 4\n\n[[package]]\nname = \"mutant-projection-probe\"\nversion = \"0.0.0\"\n";
            const SOURCE: &str = "#[derive(Default)]\npub struct Request {\n    pub captured: bool,\n    pub count: u8,\n}\n\npub fn selected(value: bool) -> bool {\n    !value\n}\n\npub fn unrelated() -> Request {\n    Request {\n        captured: true,\n        ..Request::default()\n    }\n}\n";
            const PROJECTION: &str = "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -7,0 +7,3 @@\n+pub fn selected(value: bool) -> bool {\n+    !value\n+}\n";
            const SELECTED: &str = "src/lib.rs:8:5: delete ! in selected";
            const LEAKED: &str = "src/lib.rs:13:9: delete field captured from struct Request expression in unrelated";

            let workspace = tempdir().expect("the projection workspace must exist");
            fs::create_dir_all(workspace.path().join("src"))
                .expect("the source directory must exist");
            fs::write(workspace.path().join("Cargo.toml"), MANIFEST)
                .expect("the manifest must be writable");
            fs::write(workspace.path().join("Cargo.lock"), LOCKFILE)
                .expect("the lockfile must be writable");
            fs::write(workspace.path().join("src/lib.rs"), SOURCE)
                .expect("the source must be writable");
            let start = u32::try_from(
                SOURCE
                    .find("pub fn selected")
                    .expect("the selected source exists"),
            )
            .expect("the source offset fits u32");
            let length =
                u32::try_from("pub fn selected(value: bool) -> bool {\n    !value\n}".len())
                    .expect("the source length fits u32");
            let target = target_at_path_with_span("src/lib.rs", "selected", start, length);
            let listing =
                serde_json::Value::Array(vec![candidate("src/lib.rs", "selected", 7, 9, 2)])
                    .to_string();
            let attributed = attributed_source_on(workspace.path(), SOURCE, &target, &listing);
            let executor = Fake::new(&listing);
            let selection = prove_selection(&executor, workspace.path(), attributed)
                .expect("production must render the captured target span");
            let projection = super::global_projection(&selection)
                .expect("the production projection must exist")
                .path();
            assert_eq!(
                fs::read_to_string(projection).expect("the generated diff is readable"),
                PROJECTION
            );
            let regex = super::super::render_exact_regex(&[SELECTED]);
            let mut arguments = super::super::cargo_mutants_arguments(&super::configuration());
            arguments.extend([
                "--workspace".to_owned(),
                "--list".to_owned(),
                "--json".to_owned(),
                "--file".to_owned(),
                "src/lib.rs".to_owned(),
                "--re".to_owned(),
                regex,
            ]);
            let list = |child_arguments: Vec<String>| {
                ProcessExecutor
                    .execute(&ChildRequest {
                        program: "cargo".to_owned(),
                        arguments: child_arguments,
                        directory: workspace.path().to_path_buf(),
                        environment: Vec::new(),
                        stdout_capture: StdoutCapture::Structured,
                    })
                    .expect("the pinned cargo-mutants listing must run")
            };

            let regex_only = list(arguments.clone());
            let mut projected_arguments = arguments;
            projected_arguments.extend([
                "--in-diff".to_owned(),
                projection.to_string_lossy().into_owned(),
            ]);
            let projected = list(projected_arguments);

            assert_eq!(regex_only.completion, Completion::Succeeded);
            assert_eq!(projected.completion, Completion::Succeeded);
            assert_eq!(
                super::super::parse(regex_only.observation.stdout().retained())
                    .expect("the regex-only listing must parse")
                    .into_iter()
                    .map(|candidate| candidate.name().to_owned())
                    .collect::<Vec<_>>(),
                [SELECTED, LEAKED]
            );
            assert_eq!(
                super::super::parse(projected.observation.stdout().retained())
                    .expect("the projected listing must parse")
                    .into_iter()
                    .map(|candidate| candidate.name().to_owned())
                    .collect::<Vec<_>>(),
                [SELECTED]
            );
        }

        #[test]
        fn pinned_cargo_mutants_retains_a_same_line_non_function_candidate() {
            const MANIFEST: &str = "[package]\nname = \"mutant-projection-probe\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[workspace]\n";
            const LOCKFILE: &str = "# This file is automatically @generated by Cargo.\n# It is not intended for manual editing.\nversion = 4\n\n[[package]]\nname = \"mutant-projection-probe\"\nversion = \"0.0.0\"\n";
            const SOURCE: &str = "#[derive(Clone, Copy)]\npub struct Request { pub captured: bool, pub count: u8 }\nimpl Request { const EMPTY: Self = Self { captured: false, count: 0 }; }\npub static REQUEST: Request = Request { captured: true, ..Request::EMPTY }; pub fn selected(value: bool) -> bool { !value }\n";

            let workspace = tempdir().expect("the projection workspace must exist");
            fs::create_dir_all(workspace.path().join("src"))
                .expect("the source directory must exist");
            fs::write(workspace.path().join("Cargo.toml"), MANIFEST)
                .expect("the manifest must be writable");
            fs::write(workspace.path().join("Cargo.lock"), LOCKFILE)
                .expect("the lockfile must be writable");
            fs::write(workspace.path().join("src/lib.rs"), SOURCE)
                .expect("the source must be writable");
            let projection = workspace.path().join("selected.diff");
            let selected_line = SOURCE
                .lines()
                .position(|line| line.contains("pub fn selected"))
                .and_then(|index| index.checked_add(1))
                .expect("the selected function line must exist");
            fs::write(
                &projection,
                format!(
                    "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -{selected_line},0 +{selected_line},1 @@\n+{}\n",
                    SOURCE
                        .lines()
                        .nth(selected_line.wrapping_sub(1))
                        .expect("the selected source line must exist")
                ),
            )
            .expect("the projection must be writable");
            let list = |arguments: Vec<String>| {
                ProcessExecutor
                    .execute(&ChildRequest {
                        program: "cargo".to_owned(),
                        arguments,
                        directory: workspace.path().to_path_buf(),
                        environment: Vec::new(),
                        stdout_capture: StdoutCapture::Structured,
                    })
                    .expect("the pinned cargo-mutants listing must run")
            };
            let mut all_arguments = super::super::cargo_mutants_arguments(&super::configuration());
            all_arguments.extend([
                "--workspace".to_owned(),
                "--list".to_owned(),
                "--json".to_owned(),
                "--file".to_owned(),
                "src/lib.rs".to_owned(),
            ]);
            let all = list(all_arguments.clone());
            let all_candidates =
                serde_json::from_str::<Vec<serde_json::Value>>(all.observation.stdout().retained())
                    .expect("the complete listing must parse");
            let selected = all_candidates
                .iter()
                .find(|candidate| {
                    candidate
                        .get("function")
                        .and_then(|function| function.get("function_name"))
                        .and_then(serde_json::Value::as_str)
                        == Some("selected")
                })
                .and_then(|candidate| candidate.get("name"))
                .and_then(serde_json::Value::as_str)
                .expect("the selected function candidate must exist");
            let regex = super::super::render_exact_regex(&[selected]);
            let mut projected_arguments = all_arguments;
            projected_arguments.extend([
                "--re".to_owned(),
                regex,
                "--in-diff".to_owned(),
                projection.to_string_lossy().into_owned(),
            ]);

            let projected = list(projected_arguments);
            let candidates = serde_json::from_str::<Vec<serde_json::Value>>(
                projected.observation.stdout().retained(),
            )
            .expect("the projected listing must parse");

            assert_eq!(all.completion, Completion::Succeeded);
            assert_eq!(projected.completion, Completion::Succeeded);
            assert!(
                candidates.iter().any(|candidate| {
                    candidate
                        .get("function")
                        .is_some_and(serde_json::Value::is_null)
                }),
                "same-line candidates: {candidates:#?}"
            );
            assert!(candidates.iter().any(|candidate| {
                candidate.get("name").and_then(serde_json::Value::as_str) == Some(selected)
            }));
        }

        #[test]
        fn refuses_duplicate_names_with_the_initial_listing_evidence() {
            let executor = Fake::new(ATTRIBUTION_JSON);
            let attributed = duplicated_attributed_on(Path::new("/workspace"));
            let expected_request = attributed.listing().request().clone();
            let expected_result = Arc::clone(&attributed.listing().completed);

            let error = prove_selection(&executor, Path::new("/workspace"), attributed)
                .expect_err("duplicate names must refuse before a global child");
            let source = completed_initial_source(&error, &expected_request, &expected_result);

            assert!(matches!(
                source,
                MutationError::DuplicateSelection { candidate }
                    if candidate
                        == "alpha/src/lib.rs:2:5: replace double_until -> u64 with 0"
            ));
            assert!(executor.requests.borrow().is_empty());
            assert!(
                !executor
                    .owned
                    .path()
                    .join("mutation-projection-global.diff")
                    .exists()
            );
        }

        #[test]
        fn retains_a_global_proof_process_failure() {
            let source = ProcessError::Spawn {
                command: "cargo mutants --list --json --re candidate".to_owned(),
                detail: "missing".to_owned(),
            };
            let executor = RefusingFake::new(source.clone());

            let result = prove_selection(&executor, Path::new("/workspace"), attributed());

            assert_eq!(result, Err(MutationError::Process { source }));
        }
    }

    pub(super) mod prove_targets {
        use super::{
            ATTRIBUTION_JSON, Fake, JSON, MutationError, RefusingFake, completed_global_source,
            completed_initial_source, empty_attributed, mixed_listing, prove_selection,
            prove_targets, selection, target, tree,
        };
        use crate::adapters::mutation::Selection;
        use crate::git::blob::TreeSources;
        use crate::model::function::{FunctionKey, TargetFunction};
        use crate::model::repository::{AbsolutePath, RepositoryPath};
        use crate::model::task::JobLimit;
        use crate::process::{ArtifactCause, Error as ProcessError};
        use core::num::NonZeroUsize;
        use core::slice::from_ref;
        use serde_json::Value;
        use std::collections::BTreeMap;
        use std::fs;
        use std::path::{Path, PathBuf};
        use std::sync::Arc;

        struct TargetProjectionFixture {
            executor: Fake,
            targets: Vec<TargetFunction>,
            selection: Selection,
            expected: BTreeMap<FunctionKey, (PathBuf, String)>,
        }

        fn target_projection_fixture(
            segment: &str,
            suffix: &str,
            reverse: bool,
        ) -> TargetProjectionFixture {
            let path = format!("alpha/src/{segment}.rs");
            let first = format!("pub fn double_until() -> u64 {{ 11 /* first-{suffix} */ }}");
            let second = format!("pub fn untouched() -> u64 {{ 22 /* second-{suffix} */ }}");
            let source = format!("{first}\n{second}\n");
            let second_offset =
                u32::try_from(first.len().checked_add(1).expect("the offset must fit"))
                    .expect("the source offset must fit");
            let first_line: u32 = 1;
            let second_line: u32 = 2;
            let first_offset: u32 = 0;
            let mut records = [
                ("double_until", &first, first_offset, first_line),
                ("untouched", &second, second_offset, second_line),
            ].map(|(name, line, offset, line_number)| {
                let length = u32::try_from(line.len()).expect("the target length must fit");
                let target = super::target_at_path_with_span(&path, name, offset, length);
                let candidate = super::prove_selection::candidate(
                    &path, name, line_number, line_number,
                    line.len().checked_add(1).expect("the final column must fit"),
                );
                let projection = format!(
                    "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -{line_number},0 +{line_number},1 @@\n+{line}\n"
                );
                (target, candidate, projection)
            });
            if reverse {
                records.reverse();
            }
            let document = Value::Array(
                records
                    .iter()
                    .map(|(_target, entry, _projection)| entry.clone())
                    .collect(),
            )
            .to_string();
            let targets = records
                .iter()
                .map(|(target, _entry, _projection)| target.clone())
                .collect::<Vec<_>>();
            let mut executor = Fake::new(&document);
            let mut listing_sources = BTreeMap::from([
                (
                    RepositoryPath::parse("mutation/listings/initial.json")
                        .expect("the initial path must parse"),
                    executor.source.clone(),
                ),
                (
                    RepositoryPath::parse("mutation/listings/global.json")
                        .expect("the global path must parse"),
                    executor.source.clone(),
                ),
            ]);
            let mut expected = BTreeMap::new();
            for (index, (target, entry, projection)) in records.iter().enumerate() {
                let fixture_path = executor
                    .source
                    .with_file_name(format!("target-{index}.json"));
                fs::write(&fixture_path, Value::Array(vec![entry.clone()]).to_string())
                    .expect("the target listing fixture must be writable");
                listing_sources.insert(
                    RepositoryPath::parse(&format!("mutation/listings/target-{index}.json"))
                        .expect("the target listing path must parse"),
                    fixture_path,
                );
                expected.insert(
                    target.key().clone(),
                    (
                        executor
                            .owned
                            .path()
                            .join(format!("mutation-projection-target-{index}.diff")),
                        projection.clone(),
                    ),
                );
            }
            executor.listing_sources = Some(listing_sources);
            let directory = Path::new("/workspace");
            let git = super::CapturedSource(&source);
            let snapshot = TreeSources::new(&git, tree(), tree());
            let listed =
                super::list(&executor, directory).expect("the initial listing must complete");
            let attributed = super::attribute(listed, &targets, &snapshot)
                .expect("both captured targets must attribute");
            let selection = prove_selection(&executor, directory, attributed)
                .expect("the global proof must complete");

            TargetProjectionFixture {
                executor,
                targets,
                selection,
                expected,
            }
        }

        pub(in crate::adapters::mutation) fn exercise_distinct_target_projections(
            segment: &str,
            suffix: &str,
            reverse: bool,
        ) {
            let TargetProjectionFixture {
                executor,
                targets,
                selection,
                expected,
            } = target_projection_fixture(segment, suffix, reverse);
            let directory = Path::new("/workspace");

            let proven = prove_targets(&executor, directory, selection, &targets)
                .expect("both nonempty target projections must prove");

            assert_eq!(proven.targets().len(), 2);
            assert_eq!(executor.requests.borrow().len(), 4);
            for selected in proven.targets() {
                let (expected_path, expected_document) = expected
                    .get(selected.target())
                    .expect("each target has an independent expected projection");
                let projection = selected
                    .projection()
                    .expect("each target retains its projection");
                assert_eq!(projection.path(), expected_path);
                assert_eq!(
                    fs::read_to_string(expected_path)
                        .expect("the target projection must remain readable"),
                    *expected_document
                );
                let proof = selected
                    .proof()
                    .expect("each target retains its listing proof");
                let expected_pair = [
                    "--in-diff".to_owned(),
                    expected_path.to_string_lossy().into_owned(),
                ];
                assert_eq!(
                    proof
                        .request()
                        .child()
                        .arguments
                        .windows(2)
                        .filter(|pair| pair.first().is_some_and(|flag| flag == "--in-diff"))
                        .collect::<Vec<_>>(),
                    vec![expected_pair.as_slice()]
                );
            }
            let plan = super::plan_mutation(
                &targets,
                &super::contracts(&targets),
                &super::mutation_versions(),
                proven,
                JobLimit::new(NonZeroUsize::MIN).expect("one mutation job must be valid"),
                false,
            )
            .expect("both target classes must plan");
            let workspace = AbsolutePath::parse("/workspace").expect("the workspace must parse");
            assert_eq!(plan.plan().tasks().len(), 4);
            for task in plan.plan().tasks() {
                let (expected_path, _expected_document) = expected
                    .get(&task.id().target)
                    .expect("each task has its target's expected projection");
                let input =
                    super::execution_input(&plan, task.id()).expect("the task input must bind");
                let request = input
                    .request(&executor.executor, &workspace)
                    .expect("each nonempty target executes");
                let expected_pair = [
                    "--in-diff".to_owned(),
                    expected_path.to_string_lossy().into_owned(),
                ];
                assert_eq!(
                    request
                        .child()
                        .arguments
                        .windows(2)
                        .filter(|pair| pair.first().is_some_and(|flag| flag == "--in-diff"))
                        .collect::<Vec<_>>(),
                    vec![expected_pair.as_slice()]
                );
            }
            assert_eq!(executor.requests.borrow().len(), 4);
        }

        #[test]
        fn keeps_each_nonempty_target_projection_exclusive_through_execution() {
            exercise_distinct_target_projections("lib", "distinct", true);
        }

        pub(in crate::adapters::mutation) fn exercise_external_name_truth_table(directory: &Path) {
            let two = super::two_named_listing();
            let duplicate = super::duplicate_listing(ATTRIBUTION_JSON);
            let changed = super::same_name_different_candidate();
            for (initial, proof) in [
                (two.as_str(), duplicate.as_str()),
                (ATTRIBUTION_JSON, changed.as_str()),
            ] {
                let source = super::prove_selection(
                    &Fake::new(initial),
                    directory,
                    super::attributed_from_on(initial, directory),
                )
                .expect("the exact global proof must pass");
                let result = prove_targets(
                    &Fake::new(proof),
                    directory,
                    source,
                    &[target("double_until")],
                );
                assert!(matches!(
                    result,
                    Err(MutationError::CompletedListing { failure })
                        if failure.kind() == super::super::ListingKind::Target { index: 0 }
                            && matches!(failure.source(), MutationError::TargetProjection { .. })
                ));
            }
        }

        #[test]
        fn refuses_duplicate_names_and_changed_candidates_with_matching_external_names() {
            exercise_external_name_truth_table(Path::new("/workspace"));
        }

        #[test]
        fn production_entry_refuses_the_wrong_aggregate_budget() {
            let found = super::super::LISTING_AGGREGATE_LIMIT_BYTES
                .checked_sub(1)
                .expect("the wrong budget must remain non-zero");
            let (_owned, executor) = super::artifact_executor(found);
            let requested = target("double_until");

            let result = super::super::prove_targets(
                &executor,
                Path::new("/workspace"),
                selection(),
                &[requested],
                &super::configuration(),
            );

            assert_eq!(
                result,
                Err(MutationError::ArtifactBudget {
                    expected: super::super::LISTING_AGGREGATE_LIMIT_BYTES,
                    found,
                })
            );
        }

        #[test]
        fn proves_each_nonempty_target_and_retains_explicit_empty_sets() {
            let executor = Fake::new(ATTRIBUTION_JSON);
            let targets = vec![target("double_until"), target("untouched")];

            let proven = prove_targets(&executor, Path::new("/workspace"), selection(), &targets)
                .expect("each target projection must prove");

            let selected = proven
                .get(targets.first().expect("the selected target").key())
                .expect("the selected set must exist");
            let empty = proven
                .get(targets.get(1).expect("the empty target").key())
                .expect("the empty set must exist");
            assert_eq!(executor.requests.borrow().len(), 1);
            assert_eq!(selected.names().len(), 1);
            assert!(selected.proof().is_some() && selected.regex().is_some());
            let proof = selected
                .proof()
                .expect("the selected target must retain proof");
            let projection = selected
                .projection()
                .expect("the selected target must retain its span projection");
            assert_eq!(
                proof.artifact().path().relative().to_string(),
                "mutation/listings/target-0.json"
            );
            assert_eq!(proof.artifact().path(), proof.request().stdout());
            assert_eq!(
                proof.request().child().rendered(),
                format!(
                    "cargo mutants --no-config --profile test --cargo-arg=--target=x86_64-unknown-linux-gnu --cargo-arg=--locked --package alpha --list --json --file alpha/src/lib.rs --re {} --in-diff {}",
                    selected.regex().expect("the target regex must exist"),
                    projection.path().display()
                )
            );
            assert_eq!(
                fs::read_to_string(projection.path())
                    .expect("the target projection must remain readable"),
                "diff --git a/alpha/src/lib.rs b/alpha/src/lib.rs\n\
                 --- a/alpha/src/lib.rs\n\
                 +++ b/alpha/src/lib.rs\n\
                 @@ -1,0 +1,3 @@\n\
                 +pub fn double_until() -> u64 {\n\
                 +    0\n\
                 +}\n"
            );
            assert!(empty.names().is_empty());
            assert!(empty.proof().is_none() && empty.regex().is_none());
            assert_eq!(proven.targets().len(), 2);
            assert_eq!(proven.source().attributed().after_tree(), tree());
        }

        #[test]
        fn refuses_a_duplicate_target() {
            let executor = Fake::new(ATTRIBUTION_JSON);
            let duplicate = target("double_until");
            let selection = selection();
            let expected_request = selection
                .global_proof()
                .expect("the global proof must exist")
                .request()
                .clone();
            let expected_result = Arc::clone(
                &selection
                    .global_proof()
                    .expect("the global proof must exist")
                    .completed,
            );

            let error = prove_targets(
                &executor,
                Path::new("/workspace"),
                selection,
                &[duplicate.clone(), duplicate],
            )
            .expect_err("a duplicate requested target must refuse");
            let source = completed_global_source(&error, &expected_request, &expected_result);

            assert_eq!(
                source,
                &MutationError::DuplicateTarget {
                    qualified: "double_until".to_owned(),
                }
            );
            assert!(executor.requests.borrow().is_empty());
        }

        #[test]
        fn refuses_a_duplicate_target_from_an_empty_selection() {
            let executor = Fake::new("[]");
            let duplicate = target("untouched");
            let selection = prove_selection(&executor, Path::new("/workspace"), empty_attributed())
                .expect("the empty selection must prove without a global child");
            let expected_request = selection.attributed().listing().request().clone();
            let expected_result = Arc::clone(&selection.attributed().listing().completed);

            let error = prove_targets(
                &executor,
                Path::new("/workspace"),
                selection,
                &[duplicate.clone(), duplicate],
            )
            .expect_err("a duplicate empty target must refuse");
            let source = completed_initial_source(&error, &expected_request, &expected_result);

            assert!(matches!(source, MutationError::DuplicateTarget { .. }));
            assert!(executor.requests.borrow().is_empty());
        }

        #[test]
        fn refuses_a_candidate_outside_the_requested_targets() {
            let executor = Fake::new(ATTRIBUTION_JSON);
            let requested = target("untouched");
            let selection = selection();
            let expected_request = selection
                .global_proof()
                .expect("the global proof must exist")
                .request()
                .clone();
            let expected_result = Arc::clone(
                &selection
                    .global_proof()
                    .expect("the global proof must exist")
                    .completed,
            );

            let error = prove_targets(&executor, Path::new("/workspace"), selection, &[requested])
                .expect_err("a candidate outside the requested targets must refuse");
            let source = completed_global_source(&error, &expected_request, &expected_result);

            assert_eq!(
                source,
                &MutationError::UnrequestedTarget {
                    qualified: "double_until".to_owned(),
                }
            );
            assert!(executor.requests.borrow().is_empty());
        }

        pub(in crate::adapters::mutation) fn exercise_empty_global_proof_refusals() {
            refuses_a_duplicate_target();
            refuses_a_candidate_outside_the_requested_targets();
        }

        #[test]
        fn refuses_a_target_specific_listing_with_different_candidates() {
            let executor = Fake::new(JSON);
            let requested = target("double_until");

            let result = prove_targets(
                &executor,
                Path::new("/workspace"),
                selection(),
                &[requested],
            );

            assert!(matches!(
                result,
                Err(MutationError::CompletedListing { failure })
                    if failure.kind() == super::super::ListingKind::Target { index: 0 }
                        && matches!(
                            failure.source(),
                            MutationError::TargetProjection { intended, target, .. }
                                if intended.as_ref()
                                    == ["alpha/src/lib.rs:2:5: replace double_until -> u64 with 0"]
                                    && target.qualified() == "double_until"
                        )
            ));
        }

        #[test]
        fn refuses_duplicate_candidates_from_a_target_listing() {
            let duplicate = super::duplicate_listing(ATTRIBUTION_JSON);
            let executor = Fake::new(&duplicate);
            let requested = target("double_until");

            let result = prove_targets(
                &executor,
                Path::new("/workspace"),
                selection(),
                &[requested],
            );

            assert!(matches!(
                result,
                Err(MutationError::CompletedListing { failure })
                    if failure.kind() == super::super::ListingKind::Target { index: 0 }
                        && matches!(failure.source(), MutationError::TargetProjection { .. })
            ));
        }

        #[test]
        fn refuses_a_non_function_candidate_from_the_target_selection() {
            let mixed = mixed_listing();
            let requested = target("double_until");

            let error = prove_targets(
                &Fake::new(&mixed),
                Path::new("/workspace"),
                selection(),
                from_ref(&requested),
            )
            .expect_err("the extra reported name must refuse the target proof");

            assert!(matches!(
                error,
                MutationError::CompletedListing { failure }
                    if matches!(
                        failure.source(),
                        MutationError::TargetProjection { intended, proof, target }
                            if intended.len() == 1
                                && proof.reported_names.len() == 2
                                && proof.candidates().len() == 1
                                && target.as_ref() == requested.key()
                    )
            ));
        }

        #[test]
        fn retains_a_target_proof_process_failure() {
            let source = ProcessError::Spawn {
                command: "cargo mutants --list --json --re candidate".to_owned(),
                detail: "missing".to_owned(),
            };
            let executor = RefusingFake::new(source.clone());
            let requested = target("double_until");

            let result = prove_targets(
                &executor,
                Path::new("/workspace"),
                selection(),
                &[requested],
            );

            assert_eq!(result, Err(MutationError::Process { source }));
        }

        #[test]
        fn refuses_an_unwritable_target_projection() {
            exercise_unwritable_target_projection(Path::new("/workspace"));
        }

        pub(in crate::adapters::mutation) fn exercise_unwritable_target_projection(
            directory: &Path,
        ) {
            let target = target("double_until");
            let global_executor = Fake::new(ATTRIBUTION_JSON);
            let complete_selection =
                prove_selection(&global_executor, directory, super::attributed_on(directory))
                    .expect("the prior global projection must prove");
            let global_projection_path = super::global_projection(&complete_selection)
                .expect("the prior global projection must exist")
                .path()
                .to_path_buf();
            let global_projection_before = fs::read(&global_projection_path)
                .expect("the prior global projection must be readable");
            let global_requests_before = global_executor.requests.borrow().clone();
            let global_bytes_before = global_executor.executor.used_bytes();
            let executor = Fake::with_read_only_projection(ATTRIBUTION_JSON);
            let unwritable_request = complete_selection
                .global_proof()
                .expect("the global proof must exist")
                .request()
                .clone();
            let global_listing_path = unwritable_request.stdout().path().to_path_buf();
            let global_listing_before =
                fs::read(&global_listing_path).expect("the prior global listing must be readable");
            let unwritable_result = Arc::clone(
                &complete_selection
                    .global_proof()
                    .expect("the global proof must exist")
                    .completed,
            );
            let requests_before = executor.requests.borrow().clone();

            let unwritable =
                prove_targets(&executor, directory, complete_selection, from_ref(&target));

            let unwritable_error = unwritable.expect_err("the unwritable projection must refuse");
            let unwritable_source =
                completed_global_source(&unwritable_error, &unwritable_request, &unwritable_result);

            assert_eq!(
                unwritable_source,
                &MutationError::ProjectionArtifact {
                    path: RepositoryPath::parse("mutation-projection-target-0.diff")
                        .expect("the exact target projection path must parse"),
                    source: Box::new(ArtifactCause::Io {
                        operation: "write injected projection",
                        detail: "the projection writer refused".to_owned(),
                    }),
                }
            );
            assert_eq!(*executor.requests.borrow(), requests_before);
            assert_eq!(executor.executor.used_bytes(), 0);
            assert_eq!(*global_executor.requests.borrow(), global_requests_before);
            assert_eq!(global_executor.executor.used_bytes(), global_bytes_before);
            assert_eq!(
                fs::read(global_listing_path)
                    .expect("the prior global listing must remain readable"),
                global_listing_before,
            );
            assert_eq!(
                fs::read(global_projection_path)
                    .expect("the prior global projection must remain readable"),
                global_projection_before,
            );
            assert!(
                !executor
                    .owned
                    .path()
                    .join("mutation-projection-target-0.diff")
                    .exists()
            );
        }
    }

    pub(super) mod selection {
        pub(in crate::adapters::mutation) mod global_proof {
            use super::super::{empty_attributed, selection};
            use crate::adapters::mutation::{Selection, SelectionProof};

            pub(in crate::adapters::mutation) fn exercise(reverse: bool) {
                let exact = selection();
                let empty = Selection {
                    attributed: empty_attributed(),
                    proof: SelectionProof::Empty,
                };
                let mut cases = [(&exact, true), (&empty, false)];
                if reverse {
                    cases.reverse();
                }
                for (selection, expected) in cases {
                    assert_eq!(selection.global_proof().is_some(), expected);
                }
            }

            #[test]
            fn distinguishes_exact_and_empty_global_proofs() {
                exercise(false);
            }
        }

        pub(in crate::adapters::mutation) mod global_regex {
            use super::super::{empty_attributed, selection};
            use crate::adapters::mutation::{Selection, SelectionProof};

            pub(in crate::adapters::mutation) fn exercise(reverse: bool) {
                let exact = selection();
                let empty = Selection {
                    attributed: empty_attributed(),
                    proof: SelectionProof::Empty,
                };
                let mut cases = [(&exact, true), (&empty, false)];
                if reverse {
                    cases.reverse();
                }
                for (selection, expected) in cases {
                    assert_eq!(selection.global_regex().is_some(), expected);
                }
            }

            #[test]
            fn distinguishes_exact_and_empty_global_regexes() {
                exercise(false);
            }
        }
    }

    mod analysis {
        #[cfg(unix)]
        mod terminal {
            #[test]
            fn projects_every_sealed_analysis_disposition() {
                super::super::plan_mutation::exercise_terminal(false);
            }
        }
    }

    mod task_report {
        #[cfg(unix)]
        mod human {
            #[test]
            fn renders_empty_and_completed_reports() {
                super::super::plan_mutation::exercise_human(false);
            }
        }
    }

    mod target_selections {
        #[cfg(unix)]
        mod require_executor {
            #[test]
            fn accepts_its_owner_and_refuses_every_foreign_listing() {
                super::super::plan_mutation::exercise_require_executor(false);
            }
        }
    }

    #[cfg(unix)]
    pub(in crate::adapters::mutation) mod run_mutation_task {
        use super::plan_mutation::{cargo_alias_workspace, mutation_plan_setup_on};
        use super::{artifact_executor, target};
        use crate::adapters::mutation::{LISTING_AGGREGATE_LIMIT_BYTES, OUTCOME_ARTIFACT_LIMIT};
        use crate::dependency_seed::{fixture_unit, seed};
        use crate::failure::FailureClass;
        use crate::model::function::{Identifier, PackageName};
        use crate::model::mutation::MutationCandidate;
        use crate::model::repository::{InvocationArtifactPath, RepositoryPath};
        use crate::model::task::{
            Capture, Diagnostic, ExternalCommand, MutationEvidence, Observation, SourceLocation,
            SourcePosition, TaskFailure, TaskId, TerminalState,
        };
        use crate::plan::{MutationPlan, task_root_digest, task_root_name};
        use crate::process::{ProcessArtifactExecutor, cargo_environment};
        use std::collections::BTreeSet;
        use std::ffi::OsString;
        use std::fs;
        use std::path::{Path, PathBuf};
        use std::process::Command;
        use tempfile::TempDir;

        #[derive(Debug)]
        pub(in crate::adapters::mutation) struct DependencyFixture {
            pub workspace: TempDir,
            pub owned: TempDir,
            pub executor: ProcessArtifactExecutor,
            pub plan: MutationPlan,
            pub donor: TempDir,
            pub immutable: TempDir,
            pub donor_file: PathBuf,
            pub frame_files: Vec<(PathBuf, Vec<u8>)>,
            pub frame_directories: Vec<(PathBuf, BTreeSet<OsString>)>,
            pub expected_owned_names: BTreeSet<OsString>,
            pub cargo_stderr: Capture,
        }

        /// Arranges listings, a completed dependency donor and immutable input frames.
        pub(in crate::adapters::mutation) fn dependency_fixture(
            function: &str,
            payload: &[u8],
        ) -> DependencyFixture {
            let workspace = cargo_alias_workspace();
            let (owned, executor) = artifact_executor(LISTING_AGGREGATE_LIMIT_BYTES);
            let targets = vec![target(function)];
            let plan = mutation_plan_setup_on(&targets, &executor, workspace.path());
            let (cargo_stderr, lockfile) = native_alias_stderr(workspace.path());
            fs::write(owned.path().join("Cargo.lock"), &lockfile).expect("arranged owned lockfile");
            let donor = tempfile::tempdir().expect("private donor");
            let immutable =
                fixture_unit(donor.path(), "dependency", "000000000000abcd", &[], false);
            let donor_file = donor
                .path()
                .join("debug/deps/libdependency-000000000000abcd.rlib");
            fs::write(&donor_file, payload).expect("donor payload");
            let fingerprint = "dependency-000000000000abcd";
            let mut frame_files = [
                format!("debug/.fingerprint/{fingerprint}/lib-dependency"),
                format!("debug/.fingerprint/{fingerprint}/lib-dependency.json"),
                format!("debug/deps/{fingerprint}.d"),
                format!("debug/deps/lib{fingerprint}.rlib"),
            ]
            .into_iter()
            .map(|relative| {
                let path = donor.path().join(relative);
                let bytes = fs::read(&path).expect("arranged donor bytes");
                (path, bytes)
            })
            .collect::<Vec<_>>();
            frame_files.push((owned.path().join("Cargo.lock"), lockfile));
            frame_files.push((
                immutable.path().join("lib.rs"),
                b"pub fn value() -> u8 { 7 }".to_vec(),
            ));
            frame_files.extend(
                [
                    "Cargo.toml",
                    ".cargo/config.toml",
                    ".cargo/listing.json",
                    ".cargo/outcomes.json",
                    "src/bin/fixture_mutants.rs",
                ]
                .map(|relative| {
                    let path = workspace.path().join(relative);
                    let bytes = fs::read(&path).expect("arranged workspace input");
                    (path, bytes)
                }),
            );
            let frame_directories = [
                (donor.path().to_path_buf(), vec!["debug"]),
                (donor.path().join("debug"), vec![".fingerprint", "deps"]),
                (donor.path().join("debug/.fingerprint"), vec![fingerprint]),
                (
                    donor
                        .path()
                        .join("debug/.fingerprint/dependency-000000000000abcd"),
                    vec!["lib-dependency", "lib-dependency.json"],
                ),
                (
                    donor.path().join("debug/deps"),
                    vec![
                        "dependency-000000000000abcd.d",
                        "libdependency-000000000000abcd.rlib",
                    ],
                ),
                (immutable.path().to_path_buf(), vec!["lib.rs"]),
            ]
            .into_iter()
            .map(|(path, names)| {
                (
                    path,
                    names
                        .into_iter()
                        .map(OsString::from)
                        .collect::<BTreeSet<_>>(),
                )
            })
            .collect();
            let expected_owned_names = fs::read_dir(owned.path())
                .expect("arranged owned parent")
                .map(|entry| entry.expect("arranged entry").file_name())
                .collect();
            DependencyFixture {
                workspace,
                owned,
                executor,
                plan,
                donor,
                immutable,
                donor_file,
                frame_files,
                frame_directories,
                expected_owned_names,
                cargo_stderr,
            }
        }

        /// Configures the real alias child to check then overwrite only its private dependency.
        /// The existing shared Cargo alias factory and its baseline consumers stay unchanged.
        pub(in crate::adapters::mutation) fn arrange_private_worker(
            fixture: &mut DependencyFixture,
            payload: &[u8],
        ) {
            let alias = fixture.workspace.path().join("src/bin/fixture_mutants.rs");
            let original = fs::read_to_string(&alias).expect("arranged alias source");
            let marker = "    let jobs = arguments\n";
            let child_write = r#"    let private = std::path::PathBuf::from(env::var_os("CARGO_TARGET_DIR").expect("private target"))
        .join("debug/deps/libdependency-000000000000abcd.rlib");
    assert_eq!(fs::read(&private).expect("dependency before child"), fs::read(".cargo/expected-dependency").expect("expected dependency"));
    fs::write(private, fs::read(".cargo/private-worker-payload").expect("worker payload")).expect("private worker write");
"#;
            let (before, after) = original
                .split_once(marker)
                .expect("fixed alias child marker");
            let configured = format!("{before}{child_write}{marker}{after}");
            fs::write(&alias, configured.as_bytes()).expect("configured alias");
            fixture
                .frame_files
                .last_mut()
                .expect("alias source frame")
                .1 = configured.into_bytes();
            let expected = fixture.workspace.path().join(".cargo/expected-dependency");
            let changed = fixture
                .workspace
                .path()
                .join(".cargo/private-worker-payload");
            let worker = [payload, b"worker"].concat();
            fs::write(&expected, payload).expect("expected dependency");
            fs::write(&changed, &worker).expect("worker payload");
            fixture
                .frame_files
                .extend([(expected, payload.to_vec()), (changed, worker)]);
        }

        /// Arranges an actual failed alias child with a complete baseline refusal document.
        pub(in crate::adapters::mutation) fn arrange_failed_child(fixture: &mut DependencyFixture) {
            let alias = fixture.workspace.path().join("src/bin/fixture_mutants.rs");
            let alias_source = fs::read_to_string(&alias).expect("arranged alias source");
            let (before, after) = alias_source
                .rsplit_once("\n}")
                .expect("fixed alias main end");
            let configured = format!("{before}\n    process::exit(7);\n}}{after}");
            assert_ne!(
                configured, alias_source,
                "the fixed completion marker must exist"
            );
            fs::write(&alias, configured.as_bytes()).expect("failed alias source");
            let outcomes = fixture.workspace.path().join(".cargo/outcomes.json");
            let outcome_document = fs::read_to_string(&outcomes).expect("arranged outcomes");
            let refused =
                outcome_document.replace("\"summary\":\"Success\"", "\"summary\":\"Unviable\"");
            assert_ne!(refused, outcome_document, "the fixed baseline must exist");
            fs::write(&outcomes, refused.as_bytes()).expect("refused baseline fixture");
            let alias_bytes = &mut fixture
                .frame_files
                .iter_mut()
                .find(|input| input.0 == alias)
                .expect("exact alias frame")
                .1;
            *alias_bytes = configured.into_bytes();
            let outcome_bytes = &mut fixture
                .frame_files
                .iter_mut()
                .find(|input| input.0 == outcomes)
                .expect("exact outcome frame")
                .1;
            *outcome_bytes = refused.into_bytes();
        }

        /// Reconstructs the prior copied/overwritten parent without executing a mutation task.
        pub(in crate::adapters::mutation) fn arrange_existing_parent(
            fixture: &DependencyFixture,
            task: &TaskId,
            payload: &[u8],
        ) {
            let root = fixture.owned.path().join(task_root_name(task));
            let relative = RepositoryPath::invocation_artifact(
                InvocationArtifactPath::MutationDependencySeed(task_root_digest(task)),
            );
            fixture
                .executor
                .write_input(relative, &[], OUTCOME_ARTIFACT_LIMIT)
                .expect("arranged registered parent");
            let private = root.join("target");
            seed(
                fixture.donor.path(),
                &private,
                fixture.workspace.path(),
                &[fixture.immutable.path().to_path_buf()],
            )
            .expect("arranged private dependency");
            fs::write(
                private.join("debug/deps/libdependency-000000000000abcd.rlib"),
                [payload, b"worker"].concat(),
            )
            .expect("arranged worker bytes");
            fs::write(root.join("dependency-seed"), b"existing marker").expect("arranged marker");
        }

        /// Arranges the existing first private copy and the new second copy independently.
        pub(in crate::adapters::mutation) fn existing_private_frames(
            owned: &Path,
            tasks: &[TaskId],
            payload: &[u8],
        ) -> [(PathBuf, Vec<u8>, Vec<u8>); 2] {
            [
                (
                    owned.join(task_root_name(tasks.first().expect("first task"))),
                    [payload, b"worker"].concat(),
                    b"existing marker".to_vec(),
                ),
                (
                    owned.join(task_root_name(tasks.get(1).expect("second task"))),
                    payload.to_vec(),
                    Vec::new(),
                ),
            ]
        }

        /// Independent fixed mutant identity, including both complete spans.
        fn caught_candidate() -> MutationCandidate {
            MutationCandidate::new(
                RepositoryPath::parse("alpha/src/lib.rs").expect("file"),
                Identifier::parse("double_until").expect("function"),
                SourceLocation::new(
                    SourcePosition::new(1, 1).expect("start"),
                    SourcePosition::new(3, 2).expect("end"),
                )
                .expect("function span"),
                "FnValue".to_owned(),
                SourceLocation::new(
                    SourcePosition::new(2, 5).expect("start"),
                    SourcePosition::new(2, 6).expect("end"),
                )
                .expect("mutation span"),
                "alpha/src/lib.rs:2:5: replace double_until -> u64 with 0".to_owned(),
                PackageName::parse("alpha").expect("package"),
                "0".to_owned(),
                "-> u64".to_owned(),
            )
        }

        /// Captures native Cargo diagnostics independently before immutable fixture snapshots.
        fn native_alias_stderr(workspace: &Path) -> (Capture, Vec<u8>) {
            let probe = tempfile::tempdir().expect("private native listing probe");
            let output = Command::new("cargo")
                .args(["mutants", "--list", "--json"])
                .current_dir(workspace)
                .envs(cargo_environment(
                    &probe.path().join("target"),
                    &probe.path().join("Cargo.lock"),
                ))
                .env("RUSTUP_TOOLCHAIN", "1.98.1")
                .output()
                .expect("native fixture listing must run");
            assert!(
                output.status.success(),
                "native fixture listing must succeed"
            );
            assert_eq!(
                output.stdout,
                fs::read(workspace.join(".cargo/listing.json")).expect("fixed listing bytes")
            );
            let diagnostic = String::from_utf8(output.stderr).expect("Cargo diagnostic text");
            let capture = Capture::new(
                &diagnostic,
                u64::try_from(diagnostic.len()).expect("diagnostic byte count"),
            )
            .expect("complete bounded Cargo diagnostic");
            (
                capture,
                fs::read(probe.path().join("Cargo.lock")).expect("independent probe lockfile"),
            )
        }

        /// Arranges the exact completed child command independently of production builders.
        fn completed_command(task: &TaskId, owned: &Path, test: &str) -> ExternalCommand {
            let root = owned.join(task_root_name(task));
            let arguments = vec![
                "mutants".to_owned(),
                "--no-config".to_owned(),
                "--profile".to_owned(),
                "test".to_owned(),
                "--cargo-arg=--target=x86_64-unknown-linux-gnu".to_owned(),
                "--cargo-arg=--locked".to_owned(),
                "--jobs".to_owned(),
                "1".to_owned(),
                "--package".to_owned(),
                "alpha".to_owned(),
                "--test-tool".to_owned(),
                "nextest".to_owned(),
                "--timeout".to_owned(),
                "120".to_owned(),
                "--output".to_owned(),
                root.join("output").to_string_lossy().into_owned(),
                "--file".to_owned(),
                "alpha/src/lib.rs".to_owned(),
                "--re".to_owned(),
                r"^(?:alpha/src/lib\.rs:2:5: replace double_until \-> u64 with 0)$".to_owned(),
                "--in-diff".to_owned(),
                owned
                    .join("mutation-projection-target-0.diff")
                    .to_string_lossy()
                    .into_owned(),
                "--".to_owned(),
                "--config-file".to_owned(),
                owned
                    .join("rust-test-isolator-nextest.toml")
                    .to_string_lossy()
                    .into_owned(),
                "--ignore-default-filter".to_owned(),
                "--max-fail=1:immediate".to_owned(),
                "-E".to_owned(),
                format!("package(=alpha) & ((binary_id(=alpha) & test(={test})))"),
            ];
            ExternalCommand::new("cargo".to_owned(), arguments)
        }

        /// Arranges complete terminal evidence from fixed arguments, not a production request builder.
        pub(in crate::adapters::mutation) fn completed_state(
            task: &TaskId,
            owned: &Path,
            test: &str,
            cargo_stderr: &Capture,
        ) -> TerminalState {
            TerminalState::Passed {
                observation: Observation::captured(Capture::empty(), cargo_stderr.clone())
                    .with_command(completed_command(task, owned, test))
                    .with_mutation_evidence(MutationEvidence::new(
                        vec![caught_candidate()],
                        Vec::new(),
                    )),
            }
        }

        /// The fixed unit/property contract order and complete expected class evidence.
        pub(in crate::adapters::mutation) fn completed_outcomes(
            plan: &MutationPlan,
            owned: &Path,
            cargo_stderr: &Capture,
        ) -> Vec<(TaskId, TerminalState)> {
            plan.plan()
                .tasks()
                .iter()
                .zip([
                    "tests::double_until::example",
                    "proptests::double_until::holds",
                ])
                .map(|(task, test)| {
                    (
                        task.id().clone(),
                        completed_state(task.id(), owned, test, cargo_stderr),
                    )
                })
                .collect()
        }

        /// Arranges the exact baseline-refusal states while retaining each real child command.
        pub(in crate::adapters::mutation) fn failed_outcomes(
            plan: &MutationPlan,
            owned: &Path,
            cargo_stderr: &Capture,
        ) -> Vec<(TaskId, TerminalState)> {
            plan.plan()
                .tasks()
                .iter()
                .zip([
                    "tests::double_until::example",
                    "proptests::double_until::holds",
                ])
                .map(|(task, test)| {
                    (
                        task.id().clone(),
                        TerminalState::Failed {
                            observation: Observation::captured(Capture::empty(), cargo_stderr.clone())
                                .with_command(completed_command(task.id(), owned, test)),
                            failure: TaskFailure::RunnerFailure {
                                class: FailureClass::Tooling,
                                detail: Diagnostic::bounded(
                                    "mutation outcome accounting failed: the baseline did not report Success",
                                ),
                            },
                        },
                    )
                })
                .collect()
        }
    }

    #[cfg(unix)]
    pub(in crate::adapters::mutation) mod mutation_runner {
        pub(in crate::adapters::mutation) mod execute_with_cancellation {
            use super::super::plan_mutation::{cargo_alias_workspace, mutation_plan_setup_on};
            use super::super::run_mutation_task::{
                arrange_existing_parent, arrange_failed_child, arrange_private_worker,
                completed_outcomes, dependency_fixture, existing_private_frames, failed_outcomes,
            };
            use super::super::{
                artifact_executor, execution_input, exercise_observed_error_projection, target,
            };
            use crate::adapters::mutation::{
                Error as MutationError, ExecutionCancellation, GeneratedExecution, MutationRun,
                MutationRunner,
            };
            use crate::dependency_seed::Artifacts;
            use crate::failure::FailureClass;
            use crate::model::mutation::MutationCandidate;
            use crate::model::repository::AbsolutePath;
            use crate::model::task::Withheld;
            use crate::model::task::{MutationApplicability, Observation, TaskId, TerminalState};
            use crate::plan::task_root_name;
            use crate::process::{
                Cancellation, ChildExecution, ChildResult, Completion, Error as ProcessError,
                GeneratedArtifactCancellation, GeneratedArtifactRequest, GeneratedArtifactResult,
                ProcessArtifactExecutor,
            };
            use crate::scheduler::RunnerFailure;
            use std::collections::BTreeSet;
            use std::ffi::OsString;
            use std::fs;
            use std::io::ErrorKind;
            use std::thread;

            #[test]
            #[expect(
                clippy::too_many_lines,
                reason = "one public Act retains the complete independent request and filesystem frame inline"
            )]
            fn retains_mutation_evidence_and_private_dependency_writes() {
                let mut fixture = dependency_fixture("double_until", b"dependency");
                arrange_private_worker(&mut fixture, b"dependency");
                fixture.expected_owned_names.extend(
                    fixture
                        .plan
                        .plan()
                        .tasks()
                        .iter()
                        .map(|task| OsString::from(task_root_name(task.id()))),
                );
                let expected_tasks = fixture
                    .plan
                    .plan()
                    .tasks()
                    .iter()
                    .map(|task| task.id().clone())
                    .collect::<Vec<_>>();
                let expected =
                    completed_outcomes(&fixture.plan, fixture.owned.path(), &fixture.cargo_stderr);
                let runner = MutationRunner::new(
                    fixture.plan,
                    fixture.executor,
                    Artifacts::new(
                        fixture.donor.path().to_path_buf(),
                        fixture.workspace.path().to_path_buf(),
                        vec![fixture.immutable.path().to_path_buf()],
                    ),
                )
                .expect("complete invocation authority");

                let run = runner
                    .execute_with_cancellation(&Cancellation::new())
                    .expect("every admitted task must complete");

                assert_eq!(
                    run.outcomes()
                        .iter()
                        .map(|outcome| (outcome.task.id().clone(), outcome.state.clone()))
                        .collect::<Vec<_>>(),
                    expected
                );
                assert_eq!(
                    run.analyses()
                        .iter()
                        .map(|analysis| analysis.task().clone())
                        .collect::<Vec<_>>(),
                    expected_tasks
                );
                for task in &expected_tasks {
                    let target = fixture
                        .owned
                        .path()
                        .join(task_root_name(task))
                        .join("target");
                    assert!(
                        fs::symlink_metadata(
                            target.join("debug/deps/libdependency-000000000000abcd.rlib")
                        )
                        .expect("private dependency kind")
                        .is_file()
                    );
                    assert_eq!(
                        fs::read(target.join("debug/deps/libdependency-000000000000abcd.rlib"))
                            .expect("private worker bytes"),
                        b"dependencyworker"
                    );
                    assert_eq!(
                        fs::read(&fixture.donor_file).expect("unchanged donor"),
                        b"dependency"
                    );
                }
                assert_eq!(
                    fs::read(fixture.workspace.path().join(".cargo/outcome-runs"))
                        .expect("child ledger"),
                    b"run\nrun\n"
                );
                for (path, bytes) in &fixture.frame_files {
                    assert!(
                        fs::symlink_metadata(path)
                            .expect("frame file kind")
                            .is_file()
                    );
                    assert_eq!(&fs::read(path).expect("frame file bytes"), bytes);
                }
                for (path, names) in &fixture.frame_directories {
                    assert!(
                        fs::symlink_metadata(path)
                            .expect("frame directory kind")
                            .is_dir()
                    );
                    assert_eq!(
                        &fs::read_dir(path)
                            .expect("frame directory")
                            .map(|entry| entry.expect("entry").file_name())
                            .collect::<BTreeSet<_>>(),
                        names
                    );
                }
                assert_eq!(
                    fs::read_dir(fixture.owned.path())
                        .expect("owned parent")
                        .map(|entry| entry.expect("entry").file_name())
                        .collect::<BTreeSet<_>>(),
                    fixture.expected_owned_names
                );
            }

            #[test]
            fn retains_mutation_evidence_with_a_missing_dependency_donor() {
                let mut fixture = dependency_fixture("double_until", b"dependency");
                fixture.expected_owned_names.extend(
                    fixture
                        .plan
                        .plan()
                        .tasks()
                        .iter()
                        .map(|task| OsString::from(task_root_name(task.id()))),
                );
                let expected_tasks = fixture
                    .plan
                    .plan()
                    .tasks()
                    .iter()
                    .map(|task| task.id().clone())
                    .collect::<Vec<_>>();
                let expected =
                    completed_outcomes(&fixture.plan, fixture.owned.path(), &fixture.cargo_stderr);
                let runner = MutationRunner::new(
                    fixture.plan,
                    fixture.executor,
                    Artifacts::new(
                        fixture.owned.path().join("missing-dependency-donor"),
                        fixture.workspace.path().to_path_buf(),
                        vec![fixture.immutable.path().to_path_buf()],
                    ),
                )
                .expect("complete invocation authority");

                let run = runner
                    .execute_with_cancellation(&Cancellation::new())
                    .expect("every admitted task must complete");

                assert_eq!(
                    run.outcomes()
                        .iter()
                        .map(|outcome| (outcome.task.id().clone(), outcome.state.clone()))
                        .collect::<Vec<_>>(),
                    expected
                );
                assert_eq!(
                    run.analyses()
                        .iter()
                        .map(|analysis| analysis.task().clone())
                        .collect::<Vec<_>>(),
                    expected_tasks
                );
                for task in &expected_tasks {
                    assert_eq!(
                        fs::symlink_metadata(
                            fixture
                                .owned
                                .path()
                                .join(task_root_name(task))
                                .join("target/debug/deps/libdependency-000000000000abcd.rlib")
                        )
                        .expect_err("cold fallback does not fabricate a dependency")
                        .kind(),
                        ErrorKind::NotFound
                    );
                }
                assert_eq!(
                    fs::read(fixture.workspace.path().join(".cargo/outcome-runs"))
                        .expect("child ledger"),
                    b"run\nrun\n"
                );
                for (path, bytes) in &fixture.frame_files {
                    assert!(
                        fs::symlink_metadata(path)
                            .expect("frame file kind")
                            .is_file()
                    );
                    assert_eq!(&fs::read(path).expect("frame file bytes"), bytes);
                }
                for (path, names) in &fixture.frame_directories {
                    assert!(
                        fs::symlink_metadata(path)
                            .expect("frame directory kind")
                            .is_dir()
                    );
                    assert_eq!(
                        &fs::read_dir(path)
                            .expect("frame directory")
                            .map(|entry| entry.expect("entry").file_name())
                            .collect::<BTreeSet<_>>(),
                        names
                    );
                }
                assert_eq!(
                    fs::read_dir(fixture.owned.path())
                        .expect("owned parent")
                        .map(|entry| entry.expect("entry").file_name())
                        .collect::<BTreeSet<_>>(),
                    fixture.expected_owned_names
                );
            }

            #[test]
            fn retains_empty_mutation_evidence_without_a_task_parent() {
                let fixture = dependency_fixture("untouched", b"dependency");
                let expected_tasks = fixture
                    .plan
                    .plan()
                    .tasks()
                    .iter()
                    .map(|task| task.id().clone())
                    .collect::<Vec<_>>();
                let expected = expected_tasks
                    .iter()
                    .map(|task| {
                        (
                            task.clone(),
                            TerminalState::NotApplicable {
                                reason: MutationApplicability::NoGeneratedMutants,
                            },
                        )
                    })
                    .collect::<Vec<_>>();
                let runner = MutationRunner::new(
                    fixture.plan,
                    fixture.executor,
                    Artifacts::new(
                        fixture.donor.path().to_path_buf(),
                        fixture.workspace.path().to_path_buf(),
                        vec![fixture.immutable.path().to_path_buf()],
                    ),
                )
                .expect("complete invocation authority");

                let run = runner
                    .execute_with_cancellation(&Cancellation::new())
                    .expect("every admitted task must complete");

                assert_eq!(
                    run.outcomes()
                        .iter()
                        .map(|outcome| (outcome.task.id().clone(), outcome.state.clone()))
                        .collect::<Vec<_>>(),
                    expected
                );
                assert_eq!(
                    run.analyses()
                        .iter()
                        .map(|analysis| analysis.task().clone())
                        .collect::<Vec<_>>(),
                    expected_tasks
                );
                for task in &expected_tasks {
                    assert_eq!(
                        fs::symlink_metadata(fixture.owned.path().join(task_root_name(task)))
                            .expect_err("empty projection creates no task parent")
                            .kind(),
                        ErrorKind::NotFound
                    );
                }
                assert_eq!(
                    fs::symlink_metadata(fixture.workspace.path().join(".cargo/outcome-runs"))
                        .expect_err("empty projection starts no child")
                        .kind(),
                    ErrorKind::NotFound
                );
                for (path, bytes) in &fixture.frame_files {
                    assert!(
                        fs::symlink_metadata(path)
                            .expect("frame file kind")
                            .is_file()
                    );
                    assert_eq!(&fs::read(path).expect("frame file bytes"), bytes);
                }
                for (path, names) in &fixture.frame_directories {
                    assert!(
                        fs::symlink_metadata(path)
                            .expect("frame directory kind")
                            .is_dir()
                    );
                    assert_eq!(
                        &fs::read_dir(path)
                            .expect("frame directory")
                            .map(|entry| entry.expect("entry").file_name())
                            .collect::<BTreeSet<_>>(),
                        names
                    );
                }
                assert_eq!(
                    fs::read_dir(fixture.owned.path())
                        .expect("owned parent")
                        .map(|entry| entry.expect("entry").file_name())
                        .collect::<BTreeSet<_>>(),
                    fixture.expected_owned_names
                );
            }

            #[test]
            fn retains_mutation_evidence_after_dependency_copy_refusal() {
                let mut fixture = dependency_fixture("double_until", b"dependency");
                fixture.expected_owned_names.extend(
                    fixture
                        .plan
                        .plan()
                        .tasks()
                        .iter()
                        .map(|task| OsString::from(task_root_name(task.id()))),
                );
                let expected_tasks = fixture
                    .plan
                    .plan()
                    .tasks()
                    .iter()
                    .map(|task| task.id().clone())
                    .collect::<Vec<_>>();
                let expected =
                    completed_outcomes(&fixture.plan, fixture.owned.path(), &fixture.cargo_stderr);
                let runner = MutationRunner::new(
                    fixture.plan,
                    fixture.executor,
                    Artifacts::new(
                        fixture.donor.path().join("missing"),
                        fixture.workspace.path().to_path_buf(),
                        vec![fixture.immutable.path().to_path_buf()],
                    ),
                )
                .expect("complete invocation authority");

                let run = runner
                    .execute_with_cancellation(&Cancellation::new())
                    .expect("every admitted task must complete");

                assert_eq!(
                    run.outcomes()
                        .iter()
                        .map(|outcome| (outcome.task.id().clone(), outcome.state.clone()))
                        .collect::<Vec<_>>(),
                    expected
                );
                assert_eq!(
                    run.analyses()
                        .iter()
                        .map(|analysis| analysis.task().clone())
                        .collect::<Vec<_>>(),
                    expected_tasks
                );
                for task in &expected_tasks {
                    assert_eq!(
                        fs::symlink_metadata(
                            fixture
                                .owned
                                .path()
                                .join(task_root_name(task))
                                .join("target/debug/deps/libdependency-000000000000abcd.rlib")
                        )
                        .expect_err("cold fallback does not fabricate a dependency")
                        .kind(),
                        ErrorKind::NotFound
                    );
                }
                assert_eq!(
                    fs::read(fixture.workspace.path().join(".cargo/outcome-runs"))
                        .expect("child ledger"),
                    b"run\nrun\n"
                );
                for (path, bytes) in &fixture.frame_files {
                    assert!(
                        fs::symlink_metadata(path)
                            .expect("frame file kind")
                            .is_file()
                    );
                    assert_eq!(&fs::read(path).expect("frame file bytes"), bytes);
                }
                for (path, names) in &fixture.frame_directories {
                    assert!(
                        fs::symlink_metadata(path)
                            .expect("frame directory kind")
                            .is_dir()
                    );
                    assert_eq!(
                        &fs::read_dir(path)
                            .expect("frame directory")
                            .map(|entry| entry.expect("entry").file_name())
                            .collect::<BTreeSet<_>>(),
                        names
                    );
                }
                assert_eq!(
                    fs::read_dir(fixture.owned.path())
                        .expect("owned parent")
                        .map(|entry| entry.expect("entry").file_name())
                        .collect::<BTreeSet<_>>(),
                    fixture.expected_owned_names
                );
            }

            #[test]
            fn withholds_mutation_before_dependency_copy() {
                let fixture = dependency_fixture("double_until", b"dependency");
                let expected_tasks = fixture
                    .plan
                    .plan()
                    .tasks()
                    .iter()
                    .map(|task| task.id().clone())
                    .collect::<Vec<_>>();
                let dependencies = Artifacts::new(
                    fixture.donor.path().to_path_buf(),
                    fixture.workspace.path().to_path_buf(),
                    vec![fixture.immutable.path().to_path_buf()],
                );
                let runner = MutationRunner::new(fixture.plan, fixture.executor, dependencies)
                    .expect("listing executor binds mutation run");
                let cancellation = Cancellation::new();
                cancellation.request();

                let run = runner
                    .execute_with_cancellation(&cancellation)
                    .expect("every admitted task has a terminal result");

                assert_eq!(
                    run.outcomes()
                        .iter()
                        .map(|outcome| (outcome.task.id().clone(), outcome.state.clone()))
                        .collect::<Vec<_>>(),
                    expected_tasks
                        .iter()
                        .map(|task| (
                            task.clone(),
                            TerminalState::Withheld {
                                reason: Withheld::Unstarted
                            }
                        ))
                        .collect::<Vec<_>>()
                );
                assert!(run.analyses().is_empty());
                for task in &expected_tasks {
                    assert_eq!(
                        fs::symlink_metadata(fixture.owned.path().join(task_root_name(task)))
                            .expect_err("no task folder, marker, or copy")
                            .kind(),
                        ErrorKind::NotFound
                    );
                }
                assert_eq!(
                    fs::symlink_metadata(fixture.workspace.path().join(".cargo/outcome-runs"))
                        .expect_err("no child")
                        .kind(),
                    ErrorKind::NotFound
                );
                for (path, bytes) in &fixture.frame_files {
                    assert!(
                        fs::symlink_metadata(path)
                            .expect("frame file kind")
                            .is_file()
                    );
                    assert_eq!(&fs::read(path).expect("frame file bytes"), bytes);
                }
                for (path, names) in &fixture.frame_directories {
                    assert!(
                        fs::symlink_metadata(path)
                            .expect("frame directory kind")
                            .is_dir()
                    );
                    assert_eq!(
                        &fs::read_dir(path)
                            .expect("frame directory")
                            .map(|entry| entry.expect("entry").file_name())
                            .collect::<BTreeSet<_>>(),
                        names
                    );
                }
                assert_eq!(
                    fs::read_dir(fixture.owned.path())
                        .expect("owned parent")
                        .map(|entry| entry.expect("entry").file_name())
                        .collect::<BTreeSet<_>>(),
                    fixture.expected_owned_names
                );
            }

            #[test]
            fn retains_copied_dependencies_after_child_failure() {
                let mut fixture = dependency_fixture("double_until", b"dependency");
                arrange_failed_child(&mut fixture);
                let expected_tasks = fixture
                    .plan
                    .plan()
                    .tasks()
                    .iter()
                    .map(|task| task.id().clone())
                    .collect::<Vec<_>>();
                fixture.expected_owned_names.extend(
                    expected_tasks
                        .iter()
                        .map(|task| OsString::from(task_root_name(task))),
                );
                let expected =
                    failed_outcomes(&fixture.plan, fixture.owned.path(), &fixture.cargo_stderr);
                let dependencies = Artifacts::new(
                    fixture.donor.path().to_path_buf(),
                    fixture.workspace.path().to_path_buf(),
                    vec![fixture.immutable.path().to_path_buf()],
                );
                let runner = MutationRunner::new(fixture.plan, fixture.executor, dependencies)
                    .expect("listing executor binds mutation run");
                let cancellation = Cancellation::new();

                let run = runner
                    .execute_with_cancellation(&cancellation)
                    .expect("every admitted task has a terminal result");

                assert_eq!(
                    run.outcomes()
                        .iter()
                        .map(|outcome| (outcome.task.id().clone(), outcome.state.clone()))
                        .collect::<Vec<_>>(),
                    expected
                );
                assert!(run.analyses().is_empty());
                for task in &expected_tasks {
                    let root = fixture.owned.path().join(task_root_name(task));
                    let private =
                        root.join("target/debug/deps/libdependency-000000000000abcd.rlib");
                    assert!(
                        fs::symlink_metadata(&private)
                            .expect("private dependency kind")
                            .is_file()
                    );
                    assert_eq!(
                        fs::read(&private)
                            .expect("retained copied bytes")
                            .as_slice(),
                        b"dependency"
                    );
                    assert_eq!(
                        fs::read(root.join("dependency-seed")).expect("retained zero byte marker"),
                        b""
                    );
                }
                assert_eq!(
                    fs::read(fixture.workspace.path().join(".cargo/outcome-runs"))
                        .expect("two actual children"),
                    b"run\nrun\n"
                );
                for (path, bytes) in &fixture.frame_files {
                    assert!(
                        fs::symlink_metadata(path)
                            .expect("frame file kind")
                            .is_file()
                    );
                    assert_eq!(&fs::read(path).expect("frame file bytes"), bytes);
                }
                for (path, names) in &fixture.frame_directories {
                    assert!(
                        fs::symlink_metadata(path)
                            .expect("frame directory kind")
                            .is_dir()
                    );
                    assert_eq!(
                        &fs::read_dir(path)
                            .expect("frame directory")
                            .map(|entry| entry.expect("entry").file_name())
                            .collect::<BTreeSet<_>>(),
                        names
                    );
                }
                assert_eq!(
                    fs::read_dir(fixture.owned.path())
                        .expect("owned parent")
                        .map(|entry| entry.expect("entry").file_name())
                        .collect::<BTreeSet<_>>(),
                    fixture.expected_owned_names
                );
            }

            #[test]
            fn retains_existing_private_dependencies_during_public_execution() {
                let mut fixture = dependency_fixture("double_until", b"dependency");
                let expected_tasks = fixture
                    .plan
                    .plan()
                    .tasks()
                    .iter()
                    .map(|task| task.id().clone())
                    .collect::<Vec<_>>();
                let first = expected_tasks.first().expect("first arranged task");
                arrange_existing_parent(&fixture, first, b"dependency");
                fixture.expected_owned_names.extend(
                    expected_tasks
                        .iter()
                        .map(|task| OsString::from(task_root_name(task))),
                );
                let expected =
                    completed_outcomes(&fixture.plan, fixture.owned.path(), &fixture.cargo_stderr);
                let expected_private_frames =
                    existing_private_frames(fixture.owned.path(), &expected_tasks, b"dependency");
                let dependencies = Artifacts::new(
                    fixture.donor.path().to_path_buf(),
                    fixture.workspace.path().to_path_buf(),
                    vec![fixture.immutable.path().to_path_buf()],
                );
                let runner = MutationRunner::new(fixture.plan, fixture.executor, dependencies)
                    .expect("listing executor binds mutation run");
                let cancellation = Cancellation::new();

                let run = runner
                    .execute_with_cancellation(&cancellation)
                    .expect("every admitted task has a terminal result");

                assert_eq!(
                    run.outcomes()
                        .iter()
                        .map(|outcome| (outcome.task.id().clone(), outcome.state.clone()))
                        .collect::<Vec<_>>(),
                    expected
                );
                assert_eq!(
                    run.analyses()
                        .iter()
                        .map(|analysis| analysis.task().clone())
                        .collect::<Vec<_>>(),
                    expected_tasks.clone()
                );
                for (root, expected_bytes, marker_bytes) in &expected_private_frames {
                    let private =
                        root.join("target/debug/deps/libdependency-000000000000abcd.rlib");
                    assert!(
                        fs::symlink_metadata(&private)
                            .expect("private dependency kind")
                            .is_file()
                    );
                    assert_eq!(
                        &fs::read(&private).expect("retained worker bytes"),
                        expected_bytes
                    );
                    assert_eq!(
                        &fs::read(root.join("dependency-seed")).expect("retained marker"),
                        marker_bytes
                    );
                }
                assert_eq!(
                    fs::read(fixture.workspace.path().join(".cargo/outcome-runs"))
                        .expect("two actual children"),
                    b"run\nrun\n"
                );
                for (path, bytes) in &fixture.frame_files {
                    assert!(
                        fs::symlink_metadata(path)
                            .expect("frame file kind")
                            .is_file()
                    );
                    assert_eq!(&fs::read(path).expect("frame file bytes"), bytes);
                }
                for (path, names) in &fixture.frame_directories {
                    assert!(
                        fs::symlink_metadata(path)
                            .expect("frame directory kind")
                            .is_dir()
                    );
                    assert_eq!(
                        &fs::read_dir(path)
                            .expect("frame directory")
                            .map(|entry| entry.expect("entry").file_name())
                            .collect::<BTreeSet<_>>(),
                        names
                    );
                }
                assert_eq!(
                    fs::read_dir(fixture.owned.path())
                        .expect("owned parent")
                        .map(|entry| entry.expect("entry").file_name())
                        .collect::<BTreeSet<_>>(),
                    fixture.expected_owned_names
                );
            }

            #[test]
            fn retains_timeout_guidance_and_total_outcome_accounting() {
                super::super::plan_mutation::exercise_accounting(false);
            }

            #[derive(Debug, Clone, Copy)]
            enum ExecutionCase {
                Empty,
                Selected,
                CancelledBeforeRequest,
                CancelledGenerated,
                ProcessFailure,
                PoisonedStore,
            }

            #[expect(
                clippy::unnecessary_wraps,
                reason = "the witness must implement the fallible production execution boundary"
            )]
            fn cancel_generated(
                executor: &ProcessArtifactExecutor,
                request: GeneratedArtifactRequest,
                cancellation: &Cancellation,
            ) -> Result<
                ChildExecution<GeneratedArtifactResult, GeneratedArtifactCancellation>,
                ProcessError,
            > {
                cancellation.request();
                let evidence = GeneratedArtifactCancellation::started_and_reaped(
                    request,
                    ChildResult {
                        completion: Completion::Succeeded,
                        observation: Observation::blank(),
                    },
                    None,
                    0,
                    executor.used_bytes(),
                    cancellation,
                )
                .expect("the generated cancellation must bind to its request");
                Ok(ChildExecution::Cancelled(evidence))
            }

            fn refuse_generated(
                _executor: &ProcessArtifactExecutor,
                _request: GeneratedArtifactRequest,
                _cancellation: &Cancellation,
            ) -> Result<
                ChildExecution<GeneratedArtifactResult, GeneratedArtifactCancellation>,
                ProcessError,
            > {
                Err(ProcessError::Spawn {
                    command: "cargo mutants".to_owned(),
                    detail: "injected refusal".to_owned(),
                })
            }

            fn exercise_cancellation(before_request: bool) {
                let workspace = cargo_alias_workspace();
                let workspace_path = AbsolutePath::parse(
                    workspace
                        .path()
                        .to_str()
                        .expect("the workspace path must be UTF-8"),
                )
                .expect("the workspace path must parse");
                let (_owned, executor) =
                    artifact_executor(super::super::super::LISTING_AGGREGATE_LIMIT_BYTES);
                let targets = vec![target("double_until")];
                let plan = mutation_plan_setup_on(&targets, &executor, workspace.path());
                let task = plan.plan().tasks().first().expect("the unit task");
                let input = execution_input(&plan, task.id()).expect("the input must build");
                let cancellation = Cancellation::new();
                if before_request {
                    cancellation.request();
                }
                let execute: GeneratedExecution = cancel_generated;
                let execution = input
                    .run_with(&executor, &workspace_path, &cancellation, execute)
                    .expect("cancellation must remain an execution state");
                assert!(matches!(
                    (before_request, execution),
                    (
                        true,
                        ChildExecution::Cancelled(ExecutionCancellation::BeforeRequest {
                            task: found,
                        }),
                    ) | (
                        false,
                        ChildExecution::Cancelled(ExecutionCancellation::Generated {
                            task: found,
                            ..
                        }),
                    ) if found == *task.id()
                ));
            }

            fn exercise_process_failure() {
                let workspace = cargo_alias_workspace();
                let workspace_path = AbsolutePath::parse(
                    workspace
                        .path()
                        .to_str()
                        .expect("the workspace path must be UTF-8"),
                )
                .expect("the workspace path must parse");
                let (_owned, executor) =
                    artifact_executor(super::super::super::LISTING_AGGREGATE_LIMIT_BYTES);
                let targets = vec![target("double_until")];
                let plan = mutation_plan_setup_on(&targets, &executor, workspace.path());
                let task = plan.plan().tasks().first().expect("the unit task");
                let input = execution_input(&plan, task.id()).expect("the input must build");
                let execute: GeneratedExecution = refuse_generated;

                let error = input
                    .run_with(&executor, &workspace_path, &Cancellation::new(), execute)
                    .expect_err("the injected process refusal must remain typed");

                assert_eq!(
                    error,
                    MutationError::Process {
                        source: ProcessError::Spawn {
                            command: "cargo mutants".to_owned(),
                            detail: "injected refusal".to_owned(),
                        },
                    }
                );
            }

            fn execute_for(target_name: &str) -> (MutationRun, Vec<TaskId>) {
                use crate::adapters::mutation::tests::cold_dependencies;
                let workspace = cargo_alias_workspace();
                let (_owned, executor) =
                    artifact_executor(super::super::super::LISTING_AGGREGATE_LIMIT_BYTES);
                let targets = vec![target(target_name)];
                let plan = mutation_plan_setup_on(&targets, &executor, workspace.path());
                let expected_tasks = plan
                    .plan()
                    .tasks()
                    .iter()
                    .map(|task| task.id().clone())
                    .collect();
                let dependencies = cold_dependencies(&plan);
                let run = MutationRunner::new(plan, executor, dependencies)
                    .expect("the complete invocation authority must bind")
                    .execute_with_cancellation(&Cancellation::new())
                    .expect("the admitted run must complete");
                (run, expected_tasks)
            }

            fn assert_task_ids(run: &MutationRun, expected: &[TaskId]) {
                assert_eq!(
                    run.outcomes()
                        .iter()
                        .map(|outcome| outcome.task.id())
                        .collect::<Vec<_>>(),
                    expected.iter().collect::<Vec<_>>()
                );
            }

            fn exercise_empty() {
                let (run, expected_tasks) = execute_for("untouched");

                assert_eq!(run.outcomes().len(), 2);
                assert_eq!(run.analyses().len(), 2);
                assert_task_ids(&run, &expected_tasks);
                assert!(run.outcomes().iter().all(|outcome| matches!(
                    outcome.state,
                    TerminalState::NotApplicable {
                        reason: MutationApplicability::NoGeneratedMutants,
                    }
                )));
            }

            fn exercise_selected() {
                let (run, expected_tasks) = execute_for("double_until");

                assert_eq!(run.outcomes().len(), 2);
                assert_eq!(run.analyses().len(), 2);
                assert_task_ids(&run, &expected_tasks);
                for outcome in run.outcomes() {
                    assert!(matches!(outcome.state, TerminalState::Passed { .. }));
                    if let TerminalState::Passed { observation } = &outcome.state {
                        let evidence = observation
                            .mutation_evidence()
                            .expect("the passed task must retain mutation evidence");
                        assert_eq!(evidence.caught().len(), 1);
                        assert_eq!(
                            evidence.caught().first().map(MutationCandidate::name),
                            Some("alpha/src/lib.rs:2:5: replace double_until -> u64 with 0")
                        );
                        assert!(evidence.unviable().is_empty());
                    }
                }
            }

            #[expect(
                clippy::panic,
                reason = "the test must poison the runner store to exercise finalization refusal"
            )]
            fn exercise_poisoned_store() {
                use crate::adapters::mutation::tests::cold_dependencies;
                let workspace = cargo_alias_workspace();
                let (_owned, executor) =
                    artifact_executor(super::super::super::LISTING_AGGREGATE_LIMIT_BYTES);
                let targets = vec![target("double_until")];
                let plan = mutation_plan_setup_on(&targets, &executor, workspace.path());
                let dependencies = cold_dependencies(&plan);
                let runner = MutationRunner::new(plan, executor, dependencies)
                    .expect("the listing executor must bind the mutation run");
                thread::scope(|scope| {
                    scope
                        .spawn(|| {
                            let _guard = runner
                                .analyses
                                .lock()
                                .expect("the analysis lock must begin usable");
                            panic!("poison the runner analysis lock");
                        })
                        .join()
                        .expect_err("the arranged worker must panic");
                });
                let expected = RunnerFailure::new(
                    FailureClass::Internal,
                    "the mutation analysis lock was poisoned",
                );

                let error = runner
                    .execute_with_cancellation(&Cancellation::new())
                    .expect_err("a poisoned runner store must refuse finalization");

                let (outcomes, source) = error.into_parts();
                assert_eq!(source, expected);
                assert_eq!(outcomes.len(), 2);
                assert!(
                    outcomes
                        .iter()
                        .all(|outcome| matches!(outcome.state, TerminalState::Refused { .. }))
                );
            }

            fn exercise_case(case: ExecutionCase) {
                match case {
                    ExecutionCase::Empty => exercise_empty(),
                    ExecutionCase::Selected => exercise_selected(),
                    ExecutionCase::CancelledBeforeRequest => exercise_cancellation(true),
                    ExecutionCase::CancelledGenerated => exercise_cancellation(false),
                    ExecutionCase::ProcessFailure => exercise_process_failure(),
                    ExecutionCase::PoisonedStore => exercise_poisoned_store(),
                }
            }

            pub(in crate::adapters::mutation) fn exercise(reverse: bool) {
                let mut cases = [
                    ExecutionCase::Empty,
                    ExecutionCase::Selected,
                    ExecutionCase::CancelledBeforeRequest,
                    ExecutionCase::CancelledGenerated,
                    ExecutionCase::ProcessFailure,
                    ExecutionCase::PoisonedStore,
                ];
                if reverse {
                    cases.reverse();
                }
                for case in cases {
                    exercise_case(case);
                }
                exercise_observed_error_projection();
            }

            #[test]
            fn executes_only_under_one_complete_invocation_authority() {
                exercise(false);
            }
        }

        pub(in crate::adapters::mutation) mod new {
            use super::super::plan_mutation::{
                ListingBoundary, cargo_alias_workspace, drift_listing_directory, jobs,
                mutation_selections_setup_on,
            };
            use super::super::{
                MutationError, TargetSelections, artifact_executor, contracts, mutation_versions,
                target,
            };
            use crate::adapters::mutation::MutationRunner;
            use crate::model::function::TargetFunction;
            use crate::model::repository::AbsolutePath;
            use crate::plan::{MutationPlan, plan_mutation};
            use crate::process::ProcessArtifactExecutor;
            use core::num::NonZeroU64;

            #[derive(Debug, Clone, Copy)]
            enum AdmissionCase {
                WrongBudget,
                ForeignExecutor,
                WorkspaceDrift,
                Topology(TopologyRelationship),
            }

            #[derive(Debug, Clone, Copy)]
            enum TopologyRelationship {
                Equal,
                Inside,
                Contains,
                Disjoint,
            }

            fn plan(targets: &[TargetFunction], selections: TargetSelections) -> MutationPlan {
                plan_mutation(
                    targets,
                    &contracts(targets),
                    &mutation_versions(),
                    selections,
                    jobs(),
                    false,
                )
                .expect("the listing evidence must remain structurally plannable")
            }

            fn assert_admission(
                plan: MutationPlan,
                executor: ProcessArtifactExecutor,
                expected_error: Option<MutationError>,
            ) {
                use crate::adapters::mutation::tests::cold_dependencies;
                let dependencies = cold_dependencies(&plan);
                let result = MutationRunner::new(plan, executor, dependencies);
                match expected_error {
                    Some(error) => {
                        assert_eq!(
                            result.expect_err("the invalid invocation must refuse"),
                            error
                        );
                    }
                    None => {
                        let _runner = result.expect("a disjoint valid invocation must be admitted");
                    }
                }
            }

            fn exercise_budget() {
                let targets = vec![target("double_until")];
                let listing_workspace = cargo_alias_workspace();
                let (owned, proving_executor) =
                    artifact_executor(super::super::super::LISTING_AGGREGATE_LIMIT_BYTES);
                let selections = mutation_selections_setup_on(
                    &targets,
                    &proving_executor,
                    listing_workspace.path(),
                );
                let root = AbsolutePath::parse(
                    owned.path().to_str().expect("the owned root must be UTF-8"),
                )
                .expect("the owned root must parse");
                let found = super::super::super::LISTING_AGGREGATE_LIMIT_BYTES - 1;
                let split = ProcessArtifactExecutor::new(
                    root,
                    NonZeroU64::new(found).expect("the split limit must be non-zero"),
                )
                .expect("the physical root must reopen independently");
                assert_admission(
                    plan(&targets, selections),
                    split,
                    Some(MutationError::ArtifactBudget {
                        expected: super::super::super::LISTING_AGGREGATE_LIMIT_BYTES,
                        found,
                    }),
                );
            }

            fn exercise_executor() {
                let targets = vec![target("double_until")];
                let listing_workspace = cargo_alias_workspace();
                let (owned, proving_executor) =
                    artifact_executor(super::super::super::LISTING_AGGREGATE_LIMIT_BYTES);
                let selections = mutation_selections_setup_on(
                    &targets,
                    &proving_executor,
                    listing_workspace.path(),
                );
                let root = AbsolutePath::parse(
                    owned.path().to_str().expect("the owned root must be UTF-8"),
                )
                .expect("the owned root must parse");
                let reopened = ProcessArtifactExecutor::new(
                    root,
                    NonZeroU64::new(super::super::super::LISTING_AGGREGATE_LIMIT_BYTES)
                        .expect("the aggregate limit must be non-zero"),
                )
                .expect("the physical root must reopen independently");
                assert_admission(
                    plan(&targets, selections),
                    reopened,
                    Some(MutationError::ArtifactPath {
                        detail: "mutation listing artifact mutation/listings/initial.json belongs to another executor instance".to_owned(),
                    }),
                );
            }

            fn exercise_workspace() {
                let targets = vec![target("double_until")];
                let listing_workspace = cargo_alias_workspace();
                let foreign_workspace = cargo_alias_workspace();
                let (_owned, executor) =
                    artifact_executor(super::super::super::LISTING_AGGREGATE_LIMIT_BYTES);
                let mut selections =
                    mutation_selections_setup_on(&targets, &executor, listing_workspace.path());
                drift_listing_directory(
                    &mut selections,
                    ListingBoundary::Global,
                    foreign_workspace.path(),
                );
                let expected_error = selections
                    .workspace()
                    .expect_err("different listing repositories must refuse");
                assert_admission(plan(&targets, selections), executor, Some(expected_error));
            }

            fn exercise_topology(relationship: TopologyRelationship) {
                let targets = vec![target("double_until")];
                let listing_workspace = cargo_alias_workspace();
                let (owned, executor) =
                    artifact_executor(super::super::super::LISTING_AGGREGATE_LIMIT_BYTES);
                let mut selections =
                    mutation_selections_setup_on(&targets, &executor, listing_workspace.path());
                let (workspace, detail) = match relationship {
                    TopologyRelationship::Equal => (
                        owned.path().to_path_buf(),
                        Some("the repository and invocation root are equal"),
                    ),
                    TopologyRelationship::Inside => (
                        owned
                            .path()
                            .parent()
                            .expect("the owned root must have a parent")
                            .to_path_buf(),
                        Some("the invocation root lies inside the repository"),
                    ),
                    TopologyRelationship::Contains => (
                        owned.path().join("workspace"),
                        Some("the invocation root contains the repository"),
                    ),
                    TopologyRelationship::Disjoint => {
                        (listing_workspace.path().to_path_buf(), None)
                    }
                };
                if detail.is_some() {
                    for boundary in [
                        ListingBoundary::Initial,
                        ListingBoundary::Global,
                        ListingBoundary::Target,
                    ] {
                        drift_listing_directory(&mut selections, boundary, &workspace);
                    }
                }
                let expected_error = detail.map(|found_detail| MutationError::InvalidTopology {
                    detail: found_detail,
                });
                assert_admission(plan(&targets, selections), executor, expected_error);
            }

            fn exercise_case(case: AdmissionCase) {
                match case {
                    AdmissionCase::WrongBudget => exercise_budget(),
                    AdmissionCase::ForeignExecutor => exercise_executor(),
                    AdmissionCase::WorkspaceDrift => exercise_workspace(),
                    AdmissionCase::Topology(relationship) => exercise_topology(relationship),
                }
            }

            pub(in crate::adapters::mutation) fn exercise(reverse: bool) {
                let mut cases = [
                    AdmissionCase::WrongBudget,
                    AdmissionCase::ForeignExecutor,
                    AdmissionCase::WorkspaceDrift,
                    AdmissionCase::Topology(TopologyRelationship::Equal),
                    AdmissionCase::Topology(TopologyRelationship::Inside),
                    AdmissionCase::Topology(TopologyRelationship::Contains),
                    AdmissionCase::Topology(TopologyRelationship::Disjoint),
                ];
                if reverse {
                    cases.reverse();
                }
                for case in cases {
                    exercise_case(case);
                }
            }

            #[test]
            fn admits_only_one_complete_invocation_authority() {
                exercise(false);
            }
        }
    }

    pub(super) mod plan_mutation {
        use super::super::{
            AccountedOutcome, AccountedOutcomes, AccountedSummary, AnalysisEvidence, ClassReport,
            ExecutionCancellation, Listing, MutationRunner, Outcomes, SelectionProof, TargetProof,
            TargetSelection, TargetSelections, cancelled_terminal, empty_execution, judge,
            observed_error, retain_analysis, run_mutation_task, take_analyses,
        };
        use super::{
            Execution, MutationError, ONE_OUTCOME, OUTCOMES, OutcomeSummary, account,
            bind_execution_input, contracts, execution_input, gating_failures, mutation_versions,
            parse_outcomes, plan_mutation, selections, target,
        };
        use crate::cli::Mode;
        use crate::contracts::map::ContractMap;
        use crate::contracts::public::{Contracts, prefix_of};
        use crate::contracts::selection::{Error as SelectionError, render as render_selection};
        use crate::evidence::{Run, RunOptions};
        use crate::failure::{ExitStatus, FailureClass, InputStability};
        use crate::git::blob::TreeSources;
        use crate::model::contract::{
            BinaryKind, ClassTag, ContractSet, Property, RunnerBinaryId, TestBinaryId, TestId,
            TestName, Unit,
        };
        use crate::model::function::{PackageName, TargetFunction, TargetName};
        use crate::model::mutation::MutationCandidate;
        use crate::model::repository::fixture_cargo_execution_inputs;
        use crate::model::repository::{
            AbsolutePath, RepositoryPath, ToolName, ToolProbe, ToolVersions,
        };
        use crate::model::repository::{
            BuildConfiguration, FeatureSelection, ObjectId, Profile, RepositorySnapshot,
            Subdirectory, TargetTriple,
        };
        use crate::model::selector::Selector;
        use crate::model::task::{
            AggregateVerdict, Capture, Diagnostic, ExternalCommand, FailedExit, JobLimit,
            MutationApplicability, MutationFailureKind, Observation, RunSummary, Task,
            TaskDiscriminator, TaskFailure, TaskId, TaskOutcome, TerminalState, Withheld,
        };
        use crate::pipeline::{MutationDispatch, summarize_mutation};
        use crate::plan::{MutationPlan, plan_default, task_root_name};
        use crate::process::{
            ArtifactCause, ArtifactExecutor as _, ArtifactRequest, Cancellation, ChildExecution,
            ChildRequest, ChildResult, Completion, Error as ProcessError,
            GeneratedArtifactCancellation, GeneratedArtifactRequest, OwnedArtifactPath,
            ProcessArtifactExecutor, StdoutCapture, wait_for_process_identity,
        };
        use crate::scheduler::RunnerFailure;
        use core::array;
        use core::error::Error as _;
        use core::num::{NonZeroU8, NonZeroU64, NonZeroUsize};
        use core::ptr;
        use core::slice::from_ref;
        use core::time::Duration;
        use std::collections::{BTreeMap, BTreeSet};
        #[cfg(unix)]
        use std::ffi::OsString;
        use std::fs;
        use std::io::{Read as _, Seek as _, Write as _, copy};
        #[cfg(unix)]
        use std::net::Shutdown;
        #[cfg(unix)]
        use std::os::fd::OwnedFd;
        #[cfg(unix)]
        use std::os::unix::ffi::OsStringExt as _;
        #[cfg(unix)]
        use std::os::unix::fs::symlink;
        #[cfg(unix)]
        use std::os::unix::net::UnixStream;
        use std::path::{Path, PathBuf};
        use std::process::Command;
        use std::sync::Mutex;
        use std::thread;

        use tempfile::{TempDir, tempdir};

        #[derive(Debug)]
        enum ReportFixture {
            Exact(Box<[u8]>),
            Foreign(Box<[u8]>),
            Missing,
        }

        #[derive(Debug)]
        struct ExecutionCase {
            execution: Result<Execution, MutationError>,
            foreign_path: Option<PathBuf>,
            _owned: TempDir,
            _fixture: TempDir,
            path: PathBuf,
            request: GeneratedArtifactRequest,
            result: ChildResult,
            task: TaskId,
        }

        type AccountingCase = (&'static str, fn(&mut Outcomes), &'static str);

        fn has_one_caught_mutation(outcome: &TaskOutcome) -> bool {
            outcome
                .state
                .terminal_mutation_evidence()
                .is_some_and(|evidence| {
                    evidence.caught().len() == 1 && evidence.unviable().is_empty()
                })
        }

        #[derive(Debug, Clone, Copy)]
        pub(super) enum ListingBoundary {
            Initial,
            Global,
            Target,
        }

        pub(super) fn drift_listing_directory(
            selections: &mut TargetSelections,
            boundary: ListingBoundary,
            directory: &Path,
        ) {
            let listing = match boundary {
                ListingBoundary::Initial => &mut selections.source.attributed.listing,
                ListingBoundary::Global => match &mut selections.source.proof {
                    SelectionProof::Empty => return,
                    SelectionProof::Exact { listing, .. } => listing.as_mut(),
                },
                ListingBoundary::Target => selections
                    .targets
                    .iter_mut()
                    .find_map(|target| match &mut target.proof {
                        TargetProof::Empty => None,
                        TargetProof::Exact { listing, .. } => Some(listing.as_mut()),
                    })
                    .expect("one target listing must exist"),
            };
            replace_listing_directory(listing, directory);
        }

        fn replace_listing_directory(listing: &mut Listing, directory: &Path) {
            let mut child = listing.request.child().clone();
            child.directory = directory.to_path_buf();
            listing.request = ArtifactRequest::new(
                child,
                listing.request.stdout().clone(),
                listing.request.limit(),
            );
        }

        fn expected_listing_workspace_error(
            boundary: ListingBoundary,
            proven: &Path,
            foreign: &Path,
        ) -> MutationError {
            let (label, actual, expected) = match boundary {
                ListingBoundary::Initial => ("global", proven, foreign),
                ListingBoundary::Global => ("global", foreign, proven),
                ListingBoundary::Target => ("target-0", foreign, proven),
            };
            MutationError::ArtifactPath {
                detail: format!(
                    "{label} mutation listing directory {} differs from initial directory {}",
                    actual.display(),
                    expected.display()
                ),
            }
        }

        pub(super) fn jobs() -> JobLimit {
            JobLimit::new(NonZeroUsize::new(2).expect("two is non-zero"))
                .expect("the job limit must build")
        }

        fn mutation_snapshot(
            workspace: &Path,
            owned: &Path,
            checkout: ObjectId,
        ) -> RepositorySnapshot {
            let root = AbsolutePath::parse(
                workspace
                    .to_str()
                    .expect("the workspace path must be UTF-8"),
            )
            .expect("the workspace path must parse");
            let owned_root =
                AbsolutePath::parse(owned.to_str().expect("the owned root path must be UTF-8"))
                    .expect("the owned root path must parse");
            RepositorySnapshot::new(
                root,
                checkout,
                checkout,
                Subdirectory::Root,
                BuildConfiguration {
                    target: TargetTriple::parse("aarch64-apple-darwin")
                        .expect("the target triple must parse"),
                    profile: Profile::Test,
                    features: FeatureSelection::Default,
                },
                fixture_cargo_execution_inputs(),
                BTreeSet::from([owned_root]),
                mutation_versions(),
            )
            .expect("the mutation snapshot must build")
        }

        fn probes(reports: &[(ToolName, &str)]) -> ToolVersions {
            ToolVersions::from_probes(
                reports
                    .iter()
                    .map(|(tool, report)| {
                        ToolProbe::parse(*tool, report).expect("the probe must parse")
                    })
                    .collect(),
            )
            .expect("the tool table must build")
        }

        fn contract_set<Class>(target: &TargetFunction, packages: &[&str]) -> ContractSet<Class>
        where
            Class: ClassTag,
        {
            let tests = packages
                .iter()
                .map(|package| TestId {
                    binary: TestBinaryId {
                        package: PackageName::parse(package).expect("the package must parse"),
                        target: TargetName::parse(package).expect("the target must parse"),
                        kind: BinaryKind::Library,
                        runner_id: RunnerBinaryId::parse(package)
                            .expect("the runner ID must parse"),
                    },
                    name: TestName::parse(&format!(
                        "{}::{}::case",
                        Class::CLASS.module_name(),
                        target.key().name
                    ))
                    .expect("the test name must parse"),
                })
                .collect();
            ContractSet::new(
                target.key().clone(),
                prefix_of(target.key()).expect("the fixture prefix must project"),
                tests,
            )
            .expect("the contract set must build")
        }

        fn mapped_pair(
            key_target: &TargetFunction,
            unit_target: &TargetFunction,
            unit_packages: &[&str],
            property_target: &TargetFunction,
            property_packages: &[&str],
        ) -> ContractMap {
            ContractMap::fixture(vec![(
                key_target.key().clone(),
                Contracts::UnitAndProperty {
                    unit: contract_set::<Unit>(unit_target, unit_packages),
                    property: contract_set::<Property>(property_target, property_packages),
                },
            )])
        }

        fn mutation_plan_fixture(targets: &[TargetFunction]) -> MutationPlan {
            plan_mutation(
                targets,
                &contracts(targets),
                &mutation_versions(),
                selections(targets),
                jobs(),
                false,
            )
            .expect("the mutation plan must build")
        }

        #[cfg(unix)]
        pub(super) fn mutation_plan_fixture_on(
            targets: &[TargetFunction],
            executor: &ProcessArtifactExecutor,
            workspace: &Path,
        ) -> MutationPlan {
            mutation_plan_fixture_on_with(targets, executor, workspace, jobs(), false)
        }

        #[cfg(unix)]
        fn mutation_plan_fixture_on_with(
            targets: &[TargetFunction],
            executor: &ProcessArtifactExecutor,
            workspace: &Path,
            jobs: JobLimit,
            fail_fast: bool,
        ) -> MutationPlan {
            let selections = mutation_selections_fixture_on(targets, executor, workspace);
            plan_mutation(
                targets,
                &contracts(targets),
                &mutation_versions(),
                selections,
                jobs,
                fail_fast,
            )
            .expect("the mutation plan must build")
        }

        /// Prepares an admission/execution plan without compiling its listing provider.
        /// Native listing-acquisition contracts keep using `mutation_plan_fixture_on`.
        #[cfg(unix)]
        pub(super) fn mutation_plan_setup_on(
            targets: &[TargetFunction],
            executor: &ProcessArtifactExecutor,
            workspace: &Path,
        ) -> MutationPlan {
            plan_mutation(
                targets,
                &contracts(targets),
                &mutation_versions(),
                mutation_selections_setup_on(targets, executor, workspace),
                jobs(),
                false,
            )
            .expect("the mutation plan must build")
        }

        #[cfg(unix)]
        pub(super) fn mutation_selections_setup_on(
            targets: &[TargetFunction],
            executor: &ProcessArtifactExecutor,
            workspace: &Path,
        ) -> TargetSelections {
            fs::write(
                workspace.join(".cargo/listing.json"),
                super::ATTRIBUTION_JSON,
            )
            .expect("the attributed listing fixture must be writable");
            let git = super::Captured;
            let snapshot = TreeSources::new(&git, super::tree(), super::tree());
            super::super::acquire_selections_with(
                &super::ListingFixture(executor),
                workspace,
                targets,
                &snapshot,
                &super::configuration(),
            )
            .expect("the executor must acquire every listing proof")
        }

        #[cfg(unix)]
        pub(super) fn mutation_selections_fixture_on(
            targets: &[TargetFunction],
            executor: &ProcessArtifactExecutor,
            workspace: &Path,
        ) -> TargetSelections {
            fs::write(
                workspace.join(".cargo/listing.json"),
                super::ATTRIBUTION_JSON,
            )
            .expect("the attributed listing fixture must be writable");
            let git = super::Captured;
            let snapshot = TreeSources::new(&git, super::tree(), super::tree());
            super::super::acquire_selections(
                executor,
                workspace,
                targets,
                &snapshot,
                &super::configuration(),
            )
            .expect("the executor must acquire every listing proof")
        }

        #[cfg(unix)]
        #[test]
        fn runs_every_class_with_the_listing_executor_once() {
            use crate::adapters::mutation::tests::cold_dependencies;
            let workspace = cargo_alias_workspace();
            let (_owned, executor) =
                super::artifact_executor(super::super::LISTING_AGGREGATE_LIMIT_BYTES);
            let targets = vec![target("double_until")];
            let plan = mutation_plan_fixture_on(&targets, &executor, workspace.path());
            let expected = plan
                .plan()
                .tasks()
                .iter()
                .map(|task| task.id().clone())
                .collect::<Vec<_>>();
            let listing_bytes = executor.used_bytes();
            let listing_path = plan
                .selection(expected.first().expect("the first task must exist"))
                .expect("the task must retain listing authority")
                .1
                .source()
                .attributed()
                .listing()
                .artifact()
                .path()
                .clone();
            let dependencies = cold_dependencies(&plan);
            let run = MutationRunner::new(plan, executor, dependencies)
                .expect("the listing executor must bind the mutation run")
                .execute()
                .expect("the sealed mutation run must complete");
            assert_eq!(
                run.outcomes()
                    .iter()
                    .map(|outcome| outcome.task.id())
                    .collect::<Vec<_>>(),
                expected.iter().collect::<Vec<_>>()
            );
            assert_eq!(
                run.plan()
                    .plan()
                    .tasks()
                    .iter()
                    .map(Task::id)
                    .collect::<Vec<_>>(),
                expected.iter().collect::<Vec<_>>()
            );
            assert_eq!(
                run.analyses()
                    .iter()
                    .map(super::super::Analysis::task)
                    .collect::<Vec<_>>(),
                expected.iter().collect::<Vec<_>>()
            );
            assert!(
                run.outcomes()
                    .iter()
                    .all(|outcome| outcome.state.is_passed())
            );
            assert!(run.outcomes().iter().all(has_one_caught_mutation));
            let child_runs = fs::read_to_string(workspace.path().join(".cargo/outcome-runs"))
                .expect("the real child run ledger must remain readable");
            assert_eq!(child_runs.lines().count(), 2);
            assert!(run.executor().owns(&listing_path));
            let outcome_bytes = run
                .analyses()
                .iter()
                .map(|analysis| {
                    match &analysis.evidence {
                        AnalysisEvidence::Completed {
                            execution: Execution::Completed { result, .. },
                            ..
                        } => {
                            assert!(run.executor().owns(result.request().output()));
                            assert_eq!(
                                result
                                    .artifact()
                                    .reader()
                                    .stream_position()
                                    .expect("the retained reader position must be available"),
                                0
                            );
                            Some(result.artifact().total_bytes())
                        }
                        AnalysisEvidence::Empty { .. }
                        | AnalysisEvidence::Completed {
                            execution: Execution::Empty { .. },
                            ..
                        } => None,
                    }
                    .expect("the selected tasks must retain completed artifacts")
                })
                .sum::<u64>();
            assert_eq!(
                run.executor().used_bytes(),
                listing_bytes
                    .checked_add(outcome_bytes)
                    .expect("the invocation byte charge must fit")
            );
        }

        #[cfg(unix)]
        #[test]
        #[expect(
            clippy::panic,
            clippy::too_many_lines,
            reason = "the real affine projection oracle asserts one closed end-to-end state"
        )]
        fn projects_one_completed_run_without_discarding_its_authority() {
            use crate::adapters::mutation::tests::cold_dependencies;
            let workspace = cargo_alias_workspace();
            let (owned, executor) =
                super::artifact_executor(super::super::LISTING_AGGREGATE_LIMIT_BYTES);
            let targets = vec![target("double_until")];
            let plan = mutation_plan_fixture_on(&targets, &executor, workspace.path());
            let expected_tree = plan.selections().source().attributed().after_tree();
            let snapshot = mutation_snapshot(workspace.path(), owned.path(), expected_tree);
            let expected_tasks = plan
                .plan()
                .tasks()
                .iter()
                .map(|task| task.id().clone())
                .collect::<Vec<_>>();
            let dependencies = cold_dependencies(&plan);
            let run = MutationRunner::new(plan, executor, dependencies)
                .expect("the listing executor must bind the mutation run")
                .execute()
                .expect("the sealed mutation run must complete");
            let output = match &run
                .analyses()
                .first()
                .expect("one analysis must complete")
                .evidence
            {
                AnalysisEvidence::Completed {
                    execution: Execution::Completed { result, .. },
                    ..
                } => result.request().output().clone(),
                AnalysisEvidence::Empty { .. }
                | AnalysisEvidence::Completed {
                    execution: Execution::Empty { .. },
                    ..
                } => panic!("the selected task must retain completed evidence"),
            };

            let dispatch = MutationDispatch::Completed { run: Box::new(run) };
            let expected_outcomes = dispatch.outcomes().to_vec();
            let expected_reports = dispatch.reports();

            assert_eq!(dispatch.after_tree(), expected_tree);
            assert_eq!(
                dispatch.tasks().iter().map(Task::id).collect::<Vec<_>>(),
                expected_tasks.iter().collect::<Vec<_>>()
            );
            assert_eq!(dispatch.outcomes().len(), expected_tasks.len());
            assert_eq!(expected_reports.len(), expected_tasks.len());
            assert_eq!(dispatch.reports(), expected_reports);
            let retained = dispatch
                .completed_run()
                .expect("the completed projection must retain its invocation");
            assert!(retained.executor().owns(&output));
            assert_eq!(
                match &retained
                    .analyses()
                    .first()
                    .expect("one retained analysis must exist")
                    .evidence
                {
                    AnalysisEvidence::Completed {
                        execution: Execution::Completed { result, .. },
                        ..
                    } => result
                        .artifact()
                        .reader()
                        .stream_position()
                        .expect("the retained reader position must remain available"),
                    AnalysisEvidence::Empty { .. }
                    | AnalysisEvidence::Completed {
                        execution: Execution::Empty { .. },
                        ..
                    } => panic!("the selected task must retain completed evidence"),
                },
                0
            );

            let summarized = summarize_mutation(snapshot, dispatch)
                .expect("the retained mutation projection must summarize");
            let expected_human = format!(
                "rust-test-isolator: mutation after tree {expected_tree} produced {} report(s) for {} task(s)\n{}",
                expected_reports.len(),
                expected_tasks.len(),
                expected_reports
                    .iter()
                    .map(super::super::TaskReport::human)
                    .collect::<Vec<_>>()
                    .concat()
            );
            let (summary, human) = summarized.into_render_parts();

            assert_eq!(summary.mode(), Mode::Mutation);
            assert_eq!(
                summary.outcomes().collect::<Vec<_>>(),
                expected_outcomes.iter().collect::<Vec<_>>()
            );
            assert_eq!(human, expected_human);
            assert_eq!(
                ExitStatus::of_summary(&summary, InputStability::Stable),
                ExitStatus::Success
            );
            assert_eq!(
                ExitStatus::of_summary(&summary, InputStability::Drifted),
                ExitStatus::Failed(FailureClass::Repository)
            );
            let events = Run::new(
                Selector::parse("HEAD").expect("the selector must parse"),
                RunOptions {
                    jobs: jobs(),
                    fail_fast: false,
                },
                summary,
            )
            .render()
            .expect("the mutation JSONL must render");
            let documents = events
                .lines()
                .map(|line| {
                    serde_json::from_str::<serde_json::Value>(line)
                        .expect("one mutation event must parse")
                })
                .collect::<Vec<_>>();
            let observed_events = documents
                .iter()
                .filter_map(|document| document.get("event"))
                .filter_map(serde_json::Value::as_str)
                .collect::<Vec<_>>();
            let observed_tasks = documents
                .iter()
                .take(expected_tasks.len())
                .filter_map(|document| document.get("task_id"))
                .filter_map(serde_json::Value::as_str)
                .collect::<Vec<_>>();
            let expected_task_names = expected_tasks
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>();

            assert_eq!(
                observed_events,
                [
                    vec!["task_observation"; expected_tasks.len()],
                    vec!["run_summary"],
                ]
                .concat()
            );
            assert_eq!(observed_tasks, expected_task_names);
        }

        #[cfg(unix)]
        #[test]
        #[expect(
            clippy::panic,
            reason = "a completed-analysis fixture becoming empty is an invariant failure"
        )]
        fn derives_a_completed_task_report_without_consuming_analysis() {
            use crate::adapters::mutation::tests::cold_dependencies;
            let workspace = cargo_alias_workspace();
            let (_owned, executor) =
                super::artifact_executor(super::super::LISTING_AGGREGATE_LIMIT_BYTES);
            let targets = vec![target("double_until")];
            let plan = mutation_plan_fixture_on(&targets, &executor, workspace.path());
            let dependencies = cold_dependencies(&plan);
            let run = MutationRunner::new(plan, executor, dependencies)
                .expect("the listing executor must bind the mutation run")
                .execute()
                .expect("the sealed mutation run must complete");
            let analysis = run
                .analyses()
                .first()
                .expect("one completed analysis must exist");
            let (command, path, relative, total_bytes) = match &analysis.evidence {
                AnalysisEvidence::Completed {
                    execution: Execution::Completed { result, .. },
                    ..
                } => (
                    result.request().child().rendered(),
                    result.request().output().path().to_path_buf(),
                    result.request().output().relative().clone(),
                    result.artifact().total_bytes(),
                ),
                AnalysisEvidence::Empty { .. }
                | AnalysisEvidence::Completed {
                    execution: Execution::Empty { .. },
                    ..
                } => panic!("the selected task must retain completed evidence"),
            };
            let expected = completed_report_human(
                analysis,
                "caught 1, surviving 0, timed-out 0, unaccounted 0, unviable 0",
                "",
            );

            let report = analysis.report();
            let reports = run.reports();

            assert_eq!(report.task(), analysis.task());
            assert_eq!(report.human(), expected);
            assert_eq!(reports.first(), Some(&report));
            assert_eq!(analysis.report(), report);
            assert_eq!(run.reports(), reports);
            assert!(matches!(
                &report.execution,
                super::super::ReportExecution::Completed {
                    command: found_command,
                    path: found_path,
                    relative: found_relative,
                    total_bytes: found_total,
                } if found_command == &command
                    && found_path == &path
                    && found_relative == &relative
                    && found_total == &total_bytes
            ));
            assert_eq!(run.analyses().len(), 2);
            assert_eq!(run.outcomes().len(), 2);
            assert_eq!(
                match &analysis.evidence {
                    AnalysisEvidence::Completed {
                        execution: Execution::Completed { result, .. },
                        ..
                    } => result
                        .artifact()
                        .reader()
                        .stream_position()
                        .expect("the retained reader position must remain available"),
                    AnalysisEvidence::Empty { .. }
                    | AnalysisEvidence::Completed {
                        execution: Execution::Empty { .. },
                        ..
                    } => panic!("the selected task must retain completed evidence"),
                },
                0
            );
        }

        #[test]
        fn renders_completed_findings_in_canonical_order() {
            let [
                caught,
                missed_one,
                missed_two,
                timed_out,
                unaccounted,
                unviable,
            ] = array::from_fn(|replacement| candidate_with_replacement(&replacement.to_string()));
            let class_report = ClassReport {
                caught: vec![caught],
                missed: vec![missed_one, missed_two],
                timed_out: vec![timed_out],
                unaccounted: vec![unaccounted],
                unviable: vec![unviable],
            };
            let task = mutation_plan_fixture(&[target("double_until")])
                .plan()
                .tasks()
                .first()
                .expect("the unit task must exist")
                .id()
                .clone();
            let mut report = super::super::TaskReport {
                task: task.clone(),
                execution: super::super::ReportExecution::Completed {
                    command: "cargo mutants --package alpha".to_owned(),
                    path: PathBuf::from("/artifacts/task/outcomes.json"),
                    relative: RepositoryPath::parse("task/outcomes.json")
                        .expect("the relative path must parse"),
                    total_bytes: 123,
                },
                report: class_report,
            };
            let expected = format!(
                "rust-test-isolator: mutation task {task}\n\
                 rust-test-isolator: mutation command cargo mutants --package alpha\n\
                 rust-test-isolator: mutation outcomes /artifacts/task/outcomes.json (123 bytes)\n\
                 rust-test-isolator: mutation result caught 1, surviving 2, timed-out 1, unaccounted 1, unviable 1\n\
                 rust-test-isolator: mutation surviving alpha/src/lib.rs:2:5: replace double_until -> u64 with 1\n\
                 rust-test-isolator: mutation surviving alpha/src/lib.rs:2:5: replace double_until -> u64 with 2\n\
                 rust-test-isolator: mutation timed-out alpha/src/lib.rs:2:5: replace double_until -> u64 with 3\n\
                 rust-test-isolator: mutation unaccounted alpha/src/lib.rs:2:5: replace double_until -> u64 with 4\n\
                 rust-test-isolator: mutation unviable alpha/src/lib.rs:2:5: replace double_until -> u64 with 5\n\
                 rust-test-isolator: mutation test run exceeded 120 seconds; this should be unusual.\n\
                 rust-test-isolator: inspect the tests and the code under test, including unintended loops introduced by a mutation.\n\
                 rust-test-isolator: simplify or optimize the tests and optimize the code without losing coverage or effectiveness.\n"
            );

            let human = report.human();

            assert_eq!(human, expected);
            report.report.timed_out.clear();
            let without_timeout = report.human();
            assert!(without_timeout.contains("timed-out 0"));
            assert!(!without_timeout.contains("mutation timed-out"));
            assert!(!without_timeout.contains("seconds"));
            assert!(!without_timeout.contains("without losing coverage or effectiveness"));
        }

        #[test]
        fn derives_a_timed_out_report_from_sealed_analysis() {
            let document = String::from_utf8(ONE_OUTCOME.to_vec())
                .expect("the fixture must be UTF-8")
                .replace("\"caught\":1", "\"caught\":0")
                .replace("\"timeout\":0", "\"timeout\":1")
                .replace("CaughtMutant", "Timeout");
            let analysis = analyzed(
                document.as_bytes(),
                ChildResult {
                    completion: Completion::Succeeded,
                    observation: Observation::blank(),
                },
            );
            let expected = completed_report_human(
                &analysis,
                "caught 0, surviving 0, timed-out 1, unaccounted 0, unviable 0",
                "rust-test-isolator: mutation timed-out alpha/src/lib.rs:2:5: replace double_until -> u64 with 0\n\
                 rust-test-isolator: mutation test run exceeded 120 seconds; this should be unusual.\n\
                 rust-test-isolator: inspect the tests and the code under test, including unintended loops introduced by a mutation.\n\
                 rust-test-isolator: simplify or optimize the tests and optimize the code without losing coverage or effectiveness.\n",
            );

            let report = analysis.report();

            assert_eq!(report.human(), expected);
            assert!(!analysis.passed());
            assert_eq!(analysis.report(), report);
        }

        #[cfg(unix)]
        #[test]
        fn refuses_listing_repository_drift_before_scheduling() {
            use crate::adapters::mutation::tests::cold_dependencies;
            for boundary in [
                ListingBoundary::Initial,
                ListingBoundary::Global,
                ListingBoundary::Target,
            ] {
                let proven_workspace = cargo_alias_workspace();
                let foreign_workspace = cargo_alias_workspace();
                let sentinel = foreign_workspace.path().join("sentinel");
                fs::write(&sentinel, b"unchanged").expect("the sentinel must be writable");
                let (owned, executor) =
                    super::artifact_executor(super::super::LISTING_AGGREGATE_LIMIT_BYTES);
                let targets = vec![target("double_until")];
                let mut selections =
                    mutation_selections_fixture_on(&targets, &executor, proven_workspace.path());
                let listing_bytes = executor.used_bytes();
                let artifact_inventory = root_inventory(owned.path());
                let foreign_inventory = root_inventory(foreign_workspace.path());
                drift_listing_directory(&mut selections, boundary, foreign_workspace.path());
                let expected = expected_listing_workspace_error(
                    boundary,
                    proven_workspace.path(),
                    foreign_workspace.path(),
                );

                let validation = selections
                    .workspace()
                    .expect_err("every retained listing must prove one repository");

                assert_eq!(validation, expected);
                assert_eq!(executor.used_bytes(), listing_bytes);
                let plan = plan_mutation(
                    &targets,
                    &contracts(&targets),
                    &mutation_versions(),
                    selections,
                    jobs(),
                    false,
                )
                .expect("the drifted plan must remain structurally sealed");
                let dependencies = cold_dependencies(&plan);
                let error = MutationRunner::new(plan, executor, dependencies)
                    .expect_err("listing repository drift must refuse before scheduling");

                assert_eq!(error, expected);
                assert_eq!(root_inventory(owned.path()), artifact_inventory);
                assert_eq!(root_inventory(foreign_workspace.path()), foreign_inventory);
                assert_eq!(
                    fs::read(sentinel).expect("the sentinel must remain readable"),
                    b"unchanged"
                );
            }
        }

        #[cfg(unix)]
        #[test]
        fn refuses_a_symlink_spelling_for_one_listing_repository() {
            use crate::adapters::mutation::tests::cold_dependencies;
            let workspace = cargo_alias_workspace();
            let alias_root = tempdir().expect("the alias root must build");
            let alias = alias_root.path().join("workspace");
            symlink(workspace.path(), &alias).expect("the workspace alias must build");
            let (owned, executor) =
                super::artifact_executor(super::super::LISTING_AGGREGATE_LIMIT_BYTES);
            let targets = vec![target("double_until")];
            let mut selections =
                mutation_selections_fixture_on(&targets, &executor, workspace.path());
            let listing_bytes = executor.used_bytes();
            let artifact_inventory = root_inventory(owned.path());
            drift_listing_directory(&mut selections, ListingBoundary::Global, &alias);
            let expected =
                expected_listing_workspace_error(ListingBoundary::Global, workspace.path(), &alias);

            let validation = selections
                .workspace()
                .expect_err("one listing cannot substitute a symlink spelling");

            assert_eq!(validation, expected);
            assert_eq!(executor.used_bytes(), listing_bytes);
            let plan = plan_mutation(
                &targets,
                &contracts(&targets),
                &mutation_versions(),
                selections,
                jobs(),
                false,
            )
            .expect("the aliased plan must remain structurally sealed");
            let dependencies = cold_dependencies(&plan);
            let error = MutationRunner::new(plan, executor, dependencies)
                .expect_err("symlink spelling drift must refuse before scheduling");

            assert_eq!(error, expected);
            assert_eq!(root_inventory(owned.path()), artifact_inventory);
            assert!(alias.exists());
        }

        #[cfg(unix)]
        #[test]
        fn refuses_invalid_initial_listing_repository_paths() {
            let targets = vec![target("double_until")];
            let workspace = cargo_alias_workspace();
            let (_owned, executor) =
                super::artifact_executor(super::super::LISTING_AGGREGATE_LIMIT_BYTES);
            let mut non_utf8 =
                mutation_selections_fixture_on(&targets, &executor, workspace.path());
            drift_listing_directory(
                &mut non_utf8,
                ListingBoundary::Initial,
                &PathBuf::from(OsString::from_vec(vec![0xff])),
            );

            let text = non_utf8
                .workspace()
                .expect_err("a non-UTF-8 listing repository must refuse");

            assert_eq!(
                text,
                MutationError::ArtifactPath {
                    detail: "initial mutation listing directory is not UTF-8".to_owned(),
                }
            );

            let relative_workspace = cargo_alias_workspace();
            let (_relative_owned, relative_executor) =
                super::artifact_executor(super::super::LISTING_AGGREGATE_LIMIT_BYTES);
            let mut relative = mutation_selections_fixture_on(
                &targets,
                &relative_executor,
                relative_workspace.path(),
            );
            drift_listing_directory(
                &mut relative,
                ListingBoundary::Initial,
                Path::new("relative"),
            );

            let model = relative
                .workspace()
                .expect_err("a relative listing repository must refuse");

            assert!(matches!(model, MutationError::ArtifactPath { detail }
                if detail.starts_with("initial mutation listing directory relative is invalid: ")));
        }

        #[cfg(unix)]
        #[test]
        fn task_adapter_retains_cancellation_and_internal_refusals() {
            let targets = vec![target("double_until")];
            let workspace = cargo_alias_workspace();
            let (_owned, executor) =
                super::artifact_executor(super::super::LISTING_AGGREGATE_LIMIT_BYTES);
            let plan = mutation_plan_fixture_on(&targets, &executor, workspace.path());
            let dependencies = super::cold_dependencies(&plan);
            let mut runner = MutationRunner::new(plan, executor, dependencies)
                .expect("the listing executor must bind the mutation run");
            let task = runner
                .plan
                .plan()
                .tasks()
                .first()
                .expect("the first task must exist");
            let cancellation = Cancellation::new();
            cancellation.request();

            let withheld = run_mutation_task(&runner, task, &cancellation)
                .expect("cancellation must become a withheld state");

            assert_eq!(
                withheld,
                TerminalState::Withheld {
                    reason: Withheld::Cancelled,
                }
            );

            let default = plan_default(
                &targets,
                &contracts(&targets),
                &mutation_versions(),
                jobs(),
                false,
            )
            .expect("the default plan must build");
            let foreign = default
                .tasks()
                .first()
                .expect("the foreign task must exist");
            let unplanned = run_mutation_task(&runner, foreign, &Cancellation::new())
                .expect_err("a task outside the mutation plan must refuse");
            assert_eq!(unplanned.class, FailureClass::Internal);

            let missing = workspace.path().join("missing-workspace");
            runner.workspace =
                AbsolutePath::parse(missing.to_str().expect("the missing path must be UTF-8"))
                    .expect("the missing path must parse");
            let planned = runner
                .plan
                .plan()
                .tasks()
                .first()
                .expect("the first task must exist");
            let execution = run_mutation_task(&runner, planned, &Cancellation::new())
                .expect_err("a missing repository must refuse before observation");
            assert_eq!(execution.class, FailureClass::Tooling);
        }

        #[test]
        fn refuses_duplicate_and_poisoned_analysis_storage() {
            let result = ChildResult {
                completion: Completion::Succeeded,
                observation: Observation::blank(),
            };
            let first = analyzed(ONE_OUTCOME, result.clone());
            let task = first.task().clone();
            let analyses = Mutex::new(BTreeMap::new());
            retain_analysis(&analyses, &task, first).expect("the first analysis must be retained");
            let duplicate = retain_analysis(&analyses, &task, analyzed(ONE_OUTCOME, result))
                .expect_err("a second analysis for one task must refuse");
            assert_eq!(
                duplicate,
                RunnerFailure::new(
                    FailureClass::Internal,
                    "a mutation task produced two analyses",
                )
            );

            assert_eq!(
                take_analyses(analyses)
                    .expect("the usable store must be consumed")
                    .len(),
                1
            );
        }

        #[expect(
            clippy::panic,
            reason = "the test must poison the analysis lock to exercise its refusal"
        )]
        #[test]
        fn refuses_a_poisoned_analysis_storage() {
            let analyses = Mutex::<BTreeMap<_, _>>::new(BTreeMap::new());
            thread::scope(|scope| {
                scope
                    .spawn(|| {
                        let _guard = analyses
                            .lock()
                            .expect("the analysis lock must begin usable");
                        panic!("poison the analysis lock");
                    })
                    .join()
                    .expect_err("the arranged worker must panic");
            });
            let completed = analyzed(
                ONE_OUTCOME,
                ChildResult {
                    completion: Completion::Succeeded,
                    observation: Observation::blank(),
                },
            );
            let task = completed.task().clone();
            let expected = RunnerFailure::new(
                FailureClass::Internal,
                "the mutation analysis lock was poisoned",
            );

            let retained = retain_analysis(&analyses, &task, completed)
                .expect_err("a poisoned analysis store must refuse insertion");

            assert_eq!(retained, expected);
            assert_eq!(
                take_analyses(analyses)
                    .expect_err("a poisoned analysis store must refuse consumption"),
                expected
            );
        }

        #[cfg(unix)]
        #[test]
        fn seals_empty_classes_without_minting_task_paths() {
            use crate::adapters::mutation::tests::cold_dependencies;
            let workspace = cargo_alias_workspace();
            let (owned, executor) =
                super::artifact_executor(super::super::LISTING_AGGREGATE_LIMIT_BYTES);
            let targets = vec![target("double_until"), target("untouched")];
            let plan = mutation_plan_fixture_on(&targets, &executor, workspace.path());
            let empty = plan
                .plan()
                .tasks()
                .iter()
                .filter(|task| task.id().target.name.text() == "untouched")
                .map(|task| task.id().clone())
                .collect::<Vec<_>>();
            let listing_bytes = executor.used_bytes();

            let dependencies = cold_dependencies(&plan);
            let run = MutationRunner::new(plan, executor, dependencies)
                .expect("the listing executor must bind the mutation run")
                .execute()
                .expect("the sealed mutation run must complete");
            let reports = run.reports();
            let empty_reports = reports
                .iter()
                .filter(|report| report.task().target.name.text() == "untouched")
                .map(super::super::TaskReport::human)
                .collect::<Vec<_>>();
            let expected_empty_reports = empty
                .iter()
                .map(|task| {
                    format!(
                        "rust-test-isolator: mutation task {task}\n\
                         rust-test-isolator: mutation not applicable: no generated mutants; no child started\n"
                    )
                })
                .collect::<Vec<_>>();

            assert_eq!(run.outcomes().len(), 4);
            assert_eq!(run.analyses().len(), 4);
            assert_eq!(reports.len(), 4);
            assert_eq!(empty_reports, expected_empty_reports);
            assert_eq!(run.reports(), reports);
            assert_eq!(empty.len(), 2);
            assert!(empty.iter().all(|task| {
                run.analyses().iter().any(|analysis| {
                    analysis.task() == task
                        && matches!(analysis.evidence, AnalysisEvidence::Empty { .. })
                })
            }));
            assert!(
                empty
                    .iter()
                    .all(|task| { !owned.path().join(task_root_name(task)).exists() })
            );
            let completed_bytes = run
                .analyses()
                .iter()
                .filter_map(|analysis| match &analysis.evidence {
                    AnalysisEvidence::Completed {
                        execution: Execution::Completed { result, .. },
                        ..
                    } => Some(result.artifact().total_bytes()),
                    AnalysisEvidence::Empty { .. }
                    | AnalysisEvidence::Completed {
                        execution: Execution::Empty { .. },
                        ..
                    } => None,
                })
                .sum::<u64>();
            assert_eq!(
                run.executor().used_bytes(),
                listing_bytes
                    .checked_add(completed_bytes)
                    .expect("the invocation byte charge must fit")
            );
        }

        #[cfg(unix)]
        #[test]
        fn refuses_a_reopened_listing_executor_before_scheduling() {
            use crate::adapters::mutation::tests::cold_dependencies;
            let workspace = cargo_alias_workspace();
            let (owned, proving_executor) =
                super::artifact_executor(super::super::LISTING_AGGREGATE_LIMIT_BYTES);
            let root =
                AbsolutePath::parse(owned.path().to_str().expect("the owned root must be UTF-8"))
                    .expect("the owned root must parse");
            let targets = vec![target("double_until")];
            let plan = mutation_plan_fixture_on(&targets, &proving_executor, workspace.path());
            let expected_inventory = listing_root_inventory();
            let reopened = ProcessArtifactExecutor::new(
                root,
                NonZeroU64::new(super::super::LISTING_AGGREGATE_LIMIT_BYTES)
                    .expect("the aggregate limit must be non-zero"),
            )
            .expect("the physical root must reopen independently");

            let dependencies = cold_dependencies(&plan);
            let error = MutationRunner::new(plan, reopened, dependencies)
                .expect_err("a fresh executor must not acquire proven listing authority");

            assert!(matches!(error, MutationError::ArtifactPath { detail }
                if detail == "mutation listing artifact mutation/listings/initial.json belongs to another executor instance"));
            assert_eq!(root_inventory(owned.path()), expected_inventory);
        }

        #[cfg(unix)]
        #[test]
        fn refuses_a_split_aggregate_budget_before_scheduling() {
            use crate::adapters::mutation::tests::cold_dependencies;
            let workspace = cargo_alias_workspace();
            let (owned, proving_executor) =
                super::artifact_executor(super::super::LISTING_AGGREGATE_LIMIT_BYTES);
            let root =
                AbsolutePath::parse(owned.path().to_str().expect("the owned root must be UTF-8"))
                    .expect("the owned root must parse");
            let targets = vec![target("double_until")];
            let plan = mutation_plan_fixture_on(&targets, &proving_executor, workspace.path());
            let found = super::super::LISTING_AGGREGATE_LIMIT_BYTES - 1;
            let split = ProcessArtifactExecutor::new(
                root,
                NonZeroU64::new(found).expect("the split limit must be non-zero"),
            )
            .expect("the physical root must reopen independently");

            let dependencies = cold_dependencies(&plan);
            let error = MutationRunner::new(plan, split, dependencies)
                .expect_err("a split budget must not enter scheduling");

            assert!(
                matches!(error, MutationError::ArtifactBudget { expected, found: actual }
                if expected == super::super::LISTING_AGGREGATE_LIMIT_BYTES
                    && actual == found)
            );
            assert_eq!(root_inventory(owned.path()), listing_root_inventory());
        }

        #[cfg(unix)]
        #[test]
        fn fail_fast_stops_after_the_first_decisive_class() {
            use crate::adapters::mutation::tests::cold_dependencies;
            let workspace = cargo_alias_workspace();
            let missed = String::from_utf8(ONE_OUTCOME.to_vec())
                .expect("the outcome fixture must be UTF-8")
                .replace("\"caught\":1", "\"caught\":0")
                .replace("\"missed\":0", "\"missed\":1")
                .replace("CaughtMutant", "MissedMutant");
            fs::write(workspace.path().join(".cargo/outcomes.json"), missed)
                .expect("the missed outcome fixture must be writable");
            let (owned, executor) =
                super::artifact_executor(super::super::LISTING_AGGREGATE_LIMIT_BYTES);
            let targets = vec![target("double_until")];
            let plan = mutation_plan_fixture_on_with(
                &targets,
                &executor,
                workspace.path(),
                JobLimit::new(NonZeroUsize::MIN).expect("one job must be valid"),
                true,
            );
            let expected_tree = plan.selections().source().attributed().after_tree();
            let snapshot = mutation_snapshot(workspace.path(), owned.path(), expected_tree);
            let tasks = plan
                .plan()
                .tasks()
                .iter()
                .map(|task| task.id().clone())
                .collect::<Vec<_>>();

            let dependencies = cold_dependencies(&plan);
            let run = MutationRunner::new(plan, executor, dependencies)
                .expect("the listing executor must bind the mutation run")
                .execute()
                .expect("the fail-fast mutation run must complete");
            let reports = run.reports();

            assert!(matches!(
                run.outcomes().first().map(|outcome| &outcome.state),
                Some(TerminalState::Failed {
                    failure: TaskFailure::MutationFailures { .. },
                    ..
                })
            ));
            assert!(matches!(
                run.outcomes().get(1).map(|outcome| &outcome.state),
                Some(TerminalState::Withheld {
                    reason: Withheld::Unstarted,
                })
            ));
            assert_eq!(run.analyses().len(), 1);
            assert_eq!(reports.len(), 1);
            assert_eq!(
                reports.first().map(super::super::TaskReport::task),
                tasks.first()
            );
            assert_eq!(run.reports(), reports);
            assert!(
                owned
                    .path()
                    .join(task_root_name(
                        tasks.first().expect("the first task must exist")
                    ))
                    .exists()
            );
            assert!(
                !owned
                    .path()
                    .join(task_root_name(
                        tasks.get(1).expect("the second task must exist")
                    ))
                    .exists()
            );
            let dispatch = MutationDispatch::Completed { run: Box::new(run) };
            let expected_human = format!(
                "rust-test-isolator: mutation after tree {expected_tree} produced 1 report(s) for 2 task(s)\n{}",
                reports
                    .iter()
                    .map(super::super::TaskReport::human)
                    .collect::<Vec<_>>()
                    .concat()
            );
            let summarized = summarize_mutation(snapshot, dispatch)
                .expect("the fail-fast mutation projection must summarize");
            let (summary, human) = summarized.into_render_parts();

            assert_eq!(summary.count(), 2);
            assert_eq!(human, expected_human);
            assert_eq!(
                ExitStatus::of_summary(&summary, InputStability::Stable),
                ExitStatus::Failed(FailureClass::Verification)
            );
        }

        #[cfg(unix)]
        #[test]
        fn continue_mode_retains_every_failed_class_analysis() {
            use crate::adapters::mutation::tests::cold_dependencies;
            let workspace = cargo_alias_workspace();
            let missed = String::from_utf8(ONE_OUTCOME.to_vec())
                .expect("the outcome fixture must be UTF-8")
                .replace("\"caught\":1", "\"caught\":0")
                .replace("\"missed\":0", "\"missed\":1")
                .replace("CaughtMutant", "MissedMutant");
            fs::write(workspace.path().join(".cargo/outcomes.json"), missed)
                .expect("the missed outcome fixture must be writable");
            let (owned, executor) =
                super::artifact_executor(super::super::LISTING_AGGREGATE_LIMIT_BYTES);
            let targets = vec![target("double_until")];
            let plan = mutation_plan_fixture_on_with(
                &targets,
                &executor,
                workspace.path(),
                JobLimit::new(NonZeroUsize::MIN).expect("one job must be valid"),
                false,
            );
            let expected_tree = plan.selections().source().attributed().after_tree();
            let snapshot = mutation_snapshot(workspace.path(), owned.path(), expected_tree);
            let expected = plan
                .plan()
                .tasks()
                .iter()
                .map(|task| task.id().clone())
                .collect::<Vec<_>>();

            let dependencies = cold_dependencies(&plan);
            let run = MutationRunner::new(plan, executor, dependencies)
                .expect("the listing executor must bind the mutation run")
                .execute()
                .expect("the continuing mutation run must complete");

            assert_eq!(run.outcomes().len(), 2);
            assert_eq!(run.analyses().len(), 2);
            assert!(run.outcomes().iter().all(|outcome| {
                matches!(
                    outcome.state,
                    TerminalState::Failed {
                        failure: TaskFailure::MutationFailures { .. },
                        ..
                    }
                )
            }));
            assert_eq!(
                run.analyses()
                    .iter()
                    .map(super::super::Analysis::task)
                    .collect::<Vec<_>>(),
                expected.iter().collect::<Vec<_>>()
            );
            let dispatch = MutationDispatch::Completed { run: Box::new(run) };
            let reports = dispatch.reports();
            let expected_human = format!(
                "rust-test-isolator: mutation after tree {expected_tree} produced 2 report(s) for 2 task(s)\n{}",
                reports
                    .iter()
                    .map(super::super::TaskReport::human)
                    .collect::<Vec<_>>()
                    .concat()
            );
            let summarized = summarize_mutation(snapshot, dispatch)
                .expect("the continuing mutation projection must summarize");
            let (summary, human) = summarized.into_render_parts();

            assert_eq!(human, expected_human);
            assert!(summary.outcomes().all(|outcome| matches!(
                outcome.state,
                TerminalState::Failed {
                    failure: TaskFailure::MutationFailures { .. },
                    ..
                }
            )));
            assert_eq!(
                ExitStatus::of_summary(&summary, InputStability::Stable),
                ExitStatus::Failed(FailureClass::Verification)
            );
        }

        #[cfg(unix)]
        #[test]
        pub(super) fn preserves_a_reaped_generated_artifact_observation() {
            let observation = Observation::captured(
                Capture::new("stdout evidence", 15).expect("stdout must fit"),
                Capture::new("stderr evidence", 15).expect("stderr must fit"),
            );
            let case = execution_case(
                ReportFixture::Foreign(ONE_OUTCOME.into()),
                ChildResult {
                    completion: Completion::Succeeded,
                    observation: observation.clone(),
                },
            );
            let error = case
                .execution
                .expect_err("the foreign artifact must fail finalization");
            assert!(matches!(&error, MutationError::Process {
                source: ProcessError::GeneratedArtifact { failure },
            } if failure.request() == &case.request && failure.child() == &case.result));
            let detail = error.to_string();

            let terminal = observed_error(&error)
                .expect("the exact reaped observation must become terminal evidence");

            assert!(matches!(
                terminal,
                TerminalState::Failed {
                    failure: TaskFailure::RunnerFailure { .. },
                    ..
                }
            ));
            let TerminalState::Failed {
                observation: found,
                failure:
                    TaskFailure::RunnerFailure {
                        class,
                        detail: found_detail,
                    },
            } = terminal
            else {
                return;
            };
            assert_eq!(class, FailureClass::Tooling);
            assert_eq!(found_detail, Diagnostic::bounded(&detail));
            assert_eq!(found.stdout(), observation.stdout());
            assert_eq!(found.stderr(), observation.stderr());
            assert!(found.command().is_some());
        }

        #[test]
        fn does_not_fabricate_observation_for_generated_setup_refusal() {
            let (_owned, executor) =
                super::artifact_executor(super::super::LISTING_AGGREGATE_LIMIT_BYTES);
            let output =
                RepositoryPath::parse("task/output.json").expect("the generated path must parse");
            let request = executor.generated_request(
                ChildRequest {
                    program: "cargo".to_owned(),
                    arguments: vec!["mutants".to_owned()],
                    directory: PathBuf::from("/workspace"),
                    environment: Vec::new(),
                    stdout_capture: StdoutCapture::Diagnostic,
                },
                output.clone(),
                NonZeroU64::MIN,
            );
            let error = MutationError::Process {
                source: ProcessError::GeneratedArtifactSetup {
                    request: Box::new(request),
                    cause: ArtifactCause::Existing {
                        path: PathBuf::from(output.to_string()),
                    },
                },
            };
            let detail = error.to_string();

            let refusal = observed_error(&error)
                .expect_err("a pre-spawn refusal has no complete child observation");

            assert_eq!(refusal.class, FailureClass::Tooling);
            assert_eq!(refusal.detail, Diagnostic::bounded(&detail));
        }

        #[cfg(unix)]
        fn root_inventory(root: &Path) -> BTreeSet<(PathBuf, &'static str)> {
            fs::read_dir(root)
                .expect("the owned root must remain readable")
                .map(|entry_result| {
                    let entry = entry_result.expect("the root entry must be readable");
                    let file_type = entry.file_type().expect("the entry type must be readable");
                    let kind = if file_type.is_dir() {
                        "directory"
                    } else if file_type.is_symlink() {
                        "symlink"
                    } else {
                        "other"
                    };
                    (PathBuf::from(entry.file_name()), kind)
                })
                .collect()
        }

        #[cfg(unix)]
        fn listing_root_inventory() -> BTreeSet<(PathBuf, &'static str)> {
            let mut inventory = initial_listing_root_inventory();
            inventory.insert((PathBuf::from("mutation-projection-global.diff"), "other"));
            inventory.insert((PathBuf::from("mutation-projection-target-0.diff"), "other"));
            inventory
        }

        #[cfg(unix)]
        fn initial_listing_root_inventory() -> BTreeSet<(PathBuf, &'static str)> {
            BTreeSet::from([
                (PathBuf::from("Cargo.lock"), "other"),
                (PathBuf::from("mutation"), "directory"),
                (PathBuf::from("target"), "directory"),
            ])
        }

        fn selected_candidate() -> TargetSelection {
            let targets = vec![target("double_until")];
            selections(&targets)
                .targets()
                .first()
                .expect("the target proof")
                .clone()
        }

        fn parsed_outcomes(document: &[u8]) -> Outcomes {
            let case = execution_case(
                ReportFixture::Exact(document.into()),
                ChildResult {
                    completion: Completion::Succeeded,
                    observation: Observation::blank(),
                },
            );
            parse_outcomes(
                &case.task,
                case.execution
                    .as_ref()
                    .expect("raw execution evidence must exist"),
            )
            .expect("the outcome schema must parse")
            .expect("the completed execution must have outcomes")
        }

        fn accounted(document: &[u8]) -> AccountedOutcomes {
            account(&selected_candidate(), &parsed_outcomes(document))
                .expect("the outcomes must account")
        }

        fn candidate_with_replacement(replacement: &str) -> MutationCandidate {
            let document = String::from_utf8(ONE_OUTCOME.to_vec())
                .expect("the fixture must be UTF-8")
                .replace(
                    "replace double_until -> u64 with 0",
                    &format!("replace double_until -> u64 with {replacement}"),
                )
                .replace(
                    "\"replacement\":\"0\"",
                    &format!("\"replacement\":\"{replacement}\""),
                );
            parsed_outcomes(document.as_bytes())
                .items
                .get(1)
                .and_then(super::super::Outcome::candidate)
                .expect("the mutant candidate must exist")
                .clone()
        }

        fn analyzed(document: &[u8], result: ChildResult) -> super::super::Analysis {
            let case = execution_case(ReportFixture::Exact(document.into()), result);
            let targets = vec![target("double_until")];
            let plan = mutation_plan_fixture(&targets);
            let task = plan.plan().tasks().first().expect("the unit task");
            let input = execution_input(&plan, task.id()).expect("the input must build");
            input
                .analyze(case.execution.expect("raw execution evidence must exist"))
                .expect("the exact completed task must seal")
        }

        fn same_result_with_retained_command(found: &ChildResult, expected: &ChildResult) -> bool {
            found.completion == expected.completion
                && found.observation.stdout() == expected.observation.stdout()
                && found.observation.stderr() == expected.observation.stderr()
                && found.observation.command().is_some()
        }

        #[expect(
            clippy::panic,
            reason = "the expected completed report cannot be derived from an empty fixture"
        )]
        fn completed_report_human(
            analysis: &super::super::Analysis,
            counts: &str,
            findings: &str,
        ) -> String {
            let (command, path, total_bytes) = match &analysis.evidence {
                AnalysisEvidence::Completed {
                    execution: Execution::Completed { result, .. },
                    ..
                } => (
                    result.request().child().rendered(),
                    result.request().output().path(),
                    result.artifact().total_bytes(),
                ),
                AnalysisEvidence::Empty { .. }
                | AnalysisEvidence::Completed {
                    execution: Execution::Empty { .. },
                    ..
                } => panic!("the report fixture must retain completed evidence"),
            };
            format!(
                "rust-test-isolator: mutation task {}\n\
                 rust-test-isolator: mutation command {command}\n\
                 rust-test-isolator: mutation outcomes {} ({total_bytes} bytes)\n\
                 rust-test-isolator: mutation result {counts}\n\
                 {findings}",
                analysis.task(),
                path.display()
            )
        }

        fn execution_case(report: ReportFixture, expected_result: ChildResult) -> ExecutionCase {
            let targets = vec![target("double_until")];
            let plan = mutation_plan_fixture(&targets);
            let task = plan.plan().tasks().first().expect("the unit task");
            let (owned, executor) =
                super::artifact_executor(super::super::LISTING_AGGREGATE_LIMIT_BYTES);
            let relative = RepositoryPath::parse(&format!(
                "{}/output/mutants.out/outcomes.json",
                task_root_name(task.id())
            ))
            .expect("the outcome path must parse");
            let path = owned
                .path()
                .join(task_root_name(task.id()))
                .join("output/mutants.out/outcomes.json");
            let fixture = tempdir().expect("the outcome fixture root must build");
            let source = fixture.path().join("outcomes.json");
            let (mode, artifact_document, foreign_path) = match report {
                ReportFixture::Exact(outcomes) => ("exact", Some(outcomes), None),
                ReportFixture::Foreign(outcomes) => {
                    let foreign = path.with_file_name("foreign.json");
                    ("foreign", Some(outcomes), Some(foreign))
                }
                ReportFixture::Missing => ("missing", None, None),
            };
            if let Some(document) = artifact_document {
                fs::write(&source, document).expect("the outcome fixture must be writable");
            }
            assert!(
                !matches!(
                    expected_result.completion,
                    Completion::Failed {
                        exit: FailedExit::Signal { .. },
                    }
                ),
                "the generated fixture requires an exit-code completion"
            );
            let exit = match expected_result.completion {
                Completion::Succeeded
                | Completion::Failed {
                    exit: FailedExit::Signal { .. },
                } => 0,
                Completion::Failed {
                    exit: FailedExit::Code { code },
                } => code.get(),
            };
            let foreign_argument = foreign_path.as_ref().map_or_else(String::new, |foreign| {
                foreign.to_string_lossy().into_owned()
            });
            let child = ChildRequest {
                program: "sh".to_owned(),
                arguments: vec![
                    "-c".to_owned(),
                    "umask 077; case \"$1\" in exact) cat \"$2\" > \"$3\" ;; foreign) cat \"$2\" > \"$4\" ;; missing) : ;; esac; printf '%s' \"$5\"; printf '%s' \"$6\" >&2; exit \"$7\"".to_owned(),
                    "outcome-fixture".to_owned(),
                    mode.to_owned(),
                    source.to_string_lossy().into_owned(),
                    path.to_string_lossy().into_owned(),
                    foreign_argument,
                    expected_result.observation.stdout().retained().to_owned(),
                    expected_result.observation.stderr().retained().to_owned(),
                    exit.to_string(),
                ],
                directory: fixture.path().to_path_buf(),
                environment: Vec::new(),
                stdout_capture: StdoutCapture::Diagnostic,
            };
            let result = ChildResult {
                observation: expected_result
                    .observation
                    .with_command(ExternalCommand::new(
                        child.program.clone(),
                        child.arguments.clone(),
                    )),
                ..expected_result
            };
            let request = executor.generated_request(
                child,
                relative,
                NonZeroU64::new(super::super::OUTCOME_ARTIFACT_LIMIT_BYTES)
                    .expect("the outcome limit is non-zero"),
            );
            let execution = executor
                .execute_generated(request.clone())
                .map(|artifact_result| Execution::Completed {
                    task: Box::new(task.id().clone()),
                    result: Box::new(artifact_result),
                })
                .map_err(|process_source| MutationError::Process {
                    source: process_source,
                });
            ExecutionCase {
                execution,
                foreign_path,
                _owned: owned,
                _fixture: fixture,
                path,
                request,
                result,
                task: task.id().clone(),
            }
        }

        #[test]
        fn binds_both_classes_to_the_same_target_specific_set() {
            let targets = vec![target("double_until"), target("untouched")];
            let contracts = contracts(&targets);
            let selections = selections(&targets);

            let plan = plan_mutation(
                &targets,
                &contracts,
                &mutation_versions(),
                selections,
                jobs(),
                false,
            )
            .expect("the mutation plan must build");

            let tasks = plan.plan().tasks();
            let selected = (
                execution_input(&plan, tasks.first().expect("the first task").id())
                    .expect("the first input"),
                execution_input(&plan, tasks.get(1).expect("the second task").id())
                    .expect("the second input"),
            );
            let empty = execution_input(&plan, tasks.get(2).expect("the third task").id())
                .expect("the empty input");
            let mut foreign = tasks.first().expect("the first task").id().clone();
            foreign.discriminator = TaskDiscriminator::Test;
            assert_eq!(tasks.len(), 4);
            assert!(matches!(
                execution_input(&plan, &foreign),
                Err(MutationError::UnplannedTask { .. })
            ));
            assert!(plan.selection(&foreign).is_none());
            assert!(ptr::eq(selected.0.selection(), selected.1.selection()));
            assert!(ptr::eq(
                selected.0.task,
                tasks.first().expect("the first task")
            ));
            assert_eq!(
                selected.0.filterset(),
                "package(=alpha) & ((binary_id(=alpha) & \
                 test(=tests::double_until::example)))"
            );
            assert_eq!(
                selected.1.filterset(),
                "package(=alpha) & ((binary_id(=alpha) & \
                 test(=proptests::double_until::holds)))"
            );
            assert_eq!(selected.0.selection().names().len(), 1);
            assert!(empty.selection().names().is_empty());
        }

        #[cfg(unix)]
        #[test]
        fn refuses_invalid_execution_input_invariants() {
            let targets = vec![target("double_until")];
            let contracts = contracts(&targets);
            let plan = plan_mutation(
                &targets,
                &contracts,
                &mutation_versions(),
                selections(&targets),
                jobs(),
                false,
            )
            .expect("the mutation plan must build");
            let task = plan.plan().tasks().first().expect("the mutation task");
            let selection = plan.selection(task.id()).expect("the target proof");
            let missing = bind_execution_input(task, task.id(), None, &mut render_selection)
                .expect_err("a task without a proof must refuse");
            let default = plan_default(&targets, &contracts, &mutation_versions(), jobs(), false)
                .expect("the default plan must build");
            let default_task = default.tasks().first().expect("the default task");
            let wrong_scope = bind_execution_input(
                default_task,
                default_task.id(),
                Some(selection),
                &mut render_selection,
            )
            .expect_err("a non-mutation task must refuse");
            let invalid_filter =
                bind_execution_input(task, task.id(), Some(selection), &mut |_| {
                    Err(SelectionError::EmptySelection)
                })
                .expect_err("an invalid class filter must refuse");

            assert_eq!(
                missing.to_string(),
                format!("mutation task {} is not in the sealed plan", task.id())
            );
            assert_eq!(
                wrong_scope.to_string(),
                format!(
                    "mutation task {} is not in the sealed plan",
                    default_task.id()
                )
            );
            assert_eq!(
                invalid_filter.to_string(),
                "mutation contract selection is invalid: an exact selection requires at least one test"
            );
        }

        #[cfg(unix)]
        #[test]
        fn refuses_an_outcome_document_that_cannot_rewind() {
            let outcomes = br#"{"cargo_mutants_version":"27.1.0","caught":0,"end_time":"","missed":0,"outcomes":[],"start_time":"","success":0,"timeout":0,"total_mutants":0,"unviable":0}"#;
            let (mut writer, reader) =
                UnixStream::pair().expect("the outcome socket pair must open");
            writer
                .write_all(outcomes)
                .expect("the outcome socket must accept the document");
            writer
                .shutdown(Shutdown::Write)
                .expect("the outcome socket writer must close");
            drop(writer);
            let descriptor: OwnedFd = reader.into();
            let mut document = fs::File::from(descriptor);

            let error = super::super::read_raw_outcomes(&mut document)
                .expect_err("a retained outcome document must rewind");

            assert!(matches!(error, MutationError::OutcomeParse { .. }));
        }

        #[test]
        fn renders_the_exact_pinned_child_and_owned_paths() {
            let targets = vec![target("double_until")];
            let listing_workspace = cargo_alias_workspace();
            let (owned, executor) =
                super::artifact_executor(super::super::LISTING_AGGREGATE_LIMIT_BYTES);
            let plan = mutation_plan_fixture_on(&targets, &executor, listing_workspace.path());
            let task = plan.plan().tasks().first().expect("the unit task");
            let input = execution_input(&plan, task.id()).expect("the input must build");
            let workspace = AbsolutePath::parse("/workspace").expect("the workspace must parse");
            let owned_path =
                AbsolutePath::parse(owned.path().to_str().expect("the owned root must be UTF-8"))
                    .expect("the owned root must parse");

            let request = input
                .request(&executor, &workspace)
                .expect("the selected task must run");

            let root = format!("{owned_path}/{}", task_root_name(task.id()));
            let projection = input
                .selection()
                .projection()
                .expect("the selected task must retain a projection")
                .path()
                .to_string_lossy()
                .into_owned();
            assert_eq!(
                request.child(),
                &ChildRequest {
                    program: "cargo".to_owned(),
                    arguments: vec![
                        "mutants".to_owned(),
                        "--no-config".to_owned(),
                        "--profile".to_owned(),
                        "test".to_owned(),
                        "--cargo-arg=--target=x86_64-unknown-linux-gnu".to_owned(),
                        "--cargo-arg=--locked".to_owned(),
                        "--jobs".to_owned(),
                        "1".to_owned(),
                        "--package".to_owned(),
                        "alpha".to_owned(),
                        "--test-tool".to_owned(),
                        "nextest".to_owned(),
                        "--timeout".to_owned(),
                        "120".to_owned(),
                        "--output".to_owned(),
                        format!("{root}/output"),
                        "--file".to_owned(),
                        "alpha/src/lib.rs".to_owned(),
                        "--re".to_owned(),
                        input
                            .selection()
                            .regex()
                            .expect("the exact regex")
                            .to_owned(),
                        "--in-diff".to_owned(),
                        projection,
                        "--".to_owned(),
                        "--config-file".to_owned(),
                        format!("{owned_path}/rust-test-isolator-nextest.toml"),
                        "--ignore-default-filter".to_owned(),
                        "--max-fail=1:immediate".to_owned(),
                        "-E".to_owned(),
                        input.filterset().to_owned(),
                    ],
                    directory: PathBuf::from("/workspace"),
                    environment: vec![
                        ("CARGO_TARGET_DIR".to_owned(), format!("{root}/target")),
                        ("CARGO_BUILD_BUILD_DIR".to_owned(), format!("{root}/target")),
                        (
                            "CARGO_RESOLVER_LOCKFILE_PATH".to_owned(),
                            format!("{owned_path}/Cargo.lock"),
                        ),
                        ("RUSTUP_TOOLCHAIN".to_owned(), "1.98.1".to_owned()),
                    ],
                    stdout_capture: StdoutCapture::Diagnostic,
                }
            );
            assert_eq!(request.output().root(), &owned_path);
            assert_eq!(
                request.output().relative().to_string(),
                format!(
                    "{}/output/mutants.out/outcomes.json",
                    task_root_name(task.id())
                )
            );
        }

        #[test]
        fn renders_the_exact_property_child_with_serial_inner_jobs() {
            let targets = vec![target("double_until")];
            let listing_workspace = cargo_alias_workspace();
            let (owned, executor) =
                super::artifact_executor(super::super::LISTING_AGGREGATE_LIMIT_BYTES);
            let plan = mutation_plan_fixture_on(&targets, &executor, listing_workspace.path());
            let task = plan.plan().tasks().get(1).expect("the property task");
            let input = execution_input(&plan, task.id()).expect("the input must build");
            let workspace = AbsolutePath::parse("/workspace").expect("the workspace must parse");
            let owned_path =
                AbsolutePath::parse(owned.path().to_str().expect("the owned root must be UTF-8"))
                    .expect("the owned root must parse");

            let request = input
                .request(&executor, &workspace)
                .expect("the selected task must run");

            let root = format!("{owned_path}/{}", task_root_name(task.id()));
            let projection = input
                .selection()
                .projection()
                .expect("the selected task must retain a projection")
                .path()
                .to_string_lossy()
                .into_owned();
            assert_eq!(
                request.child().arguments,
                vec![
                    "mutants".to_owned(),
                    "--no-config".to_owned(),
                    "--profile".to_owned(),
                    "test".to_owned(),
                    "--cargo-arg=--target=x86_64-unknown-linux-gnu".to_owned(),
                    "--cargo-arg=--locked".to_owned(),
                    "--jobs".to_owned(),
                    "1".to_owned(),
                    "--package".to_owned(),
                    "alpha".to_owned(),
                    "--test-tool".to_owned(),
                    "nextest".to_owned(),
                    "--timeout".to_owned(),
                    "120".to_owned(),
                    "--output".to_owned(),
                    format!("{root}/output"),
                    "--file".to_owned(),
                    "alpha/src/lib.rs".to_owned(),
                    "--re".to_owned(),
                    input
                        .selection()
                        .regex()
                        .expect("the exact regex")
                        .to_owned(),
                    "--in-diff".to_owned(),
                    projection,
                    "--".to_owned(),
                    "--config-file".to_owned(),
                    format!("{owned_path}/rust-test-isolator-nextest.toml"),
                    "--ignore-default-filter".to_owned(),
                    "--max-fail=1:immediate".to_owned(),
                    "-E".to_owned(),
                    input.filterset().to_owned(),
                ]
            );
        }

        #[test]
        fn retains_nonzero_child_completion_and_bounded_raw_outcomes() {
            let outcomes: &[u8] = br#"{"outcomes":[]}"#;
            let child_result = ChildResult {
                completion: Completion::Failed {
                    exit: FailedExit::Code {
                        code: NonZeroU8::new(2).expect("two is non-zero"),
                    },
                },
                observation: Observation::captured(
                    Capture::new("stdout", 6).expect("the stdout capture must build"),
                    Capture::new("stderr", 6).expect("the stderr capture must build"),
                ),
            };
            let ExecutionCase {
                _owned,
                execution,
                path,
                request,
                result,
                task,
                ..
            } = execution_case(ReportFixture::Exact(outcomes.into()), child_result);

            let retained_execution = execution.expect("raw evidence must be retained");
            assert!(
                matches!(&retained_execution, Execution::Completed { .. }),
                "the completed child must retain generated evidence"
            );
            let Execution::Completed {
                task: found,
                result: retained,
            } = retained_execution
            else {
                return;
            };
            let mut reader = retained.artifact().reader();
            let mut document = vec![0; outcomes.len()];
            reader
                .read_exact(&mut document)
                .expect("the retained outcome must be readable");

            assert_eq!(found.as_ref(), &task);
            assert_eq!(retained.request(), &request);
            assert_eq!(retained.child(), &result);
            assert_eq!(retained.artifact().path(), path);
            assert_eq!(document, outcomes);
        }

        #[test]
        fn parses_candidate_projections_from_retained_raw_evidence() {
            let case = execution_case(
                ReportFixture::Exact(OUTCOMES.into()),
                ChildResult {
                    completion: Completion::Succeeded,
                    observation: Observation::blank(),
                },
            );
            let retained = case
                .execution
                .as_ref()
                .expect("raw execution evidence must exist");

            let outcomes = parse_outcomes(&case.task, retained)
                .expect("the pinned outcome schema must parse")
                .expect("the completed execution must have outcomes");

            let baseline = outcomes.items.first().expect("the baseline must exist");
            let candidate = outcomes
                .items
                .get(1)
                .and_then(super::super::Outcome::candidate)
                .expect("the first mutant must exist");
            assert_eq!(outcomes.total_mutants, 15);
            assert_eq!(baseline.summary(), OutcomeSummary::Success);
            assert_eq!(candidate.attribution().0.text(), "alpha");
            assert_eq!(candidate.attribution().1.to_string(), "alpha/src/lib.rs");
            assert_eq!(candidate.attribution().2.text(), "double_until");
            assert_eq!(candidate.evidence(), ("-> u64", "0", "FnValue"));
            assert_eq!(
                candidate.name(),
                "alpha/src/lib.rs:6:5: replace double_until -> u64 with 0"
            );
            assert!(
                matches!(retained, Execution::Completed { .. }),
                "the parser fixture must retain generated evidence"
            );
            let Execution::Completed { result, .. } = retained else {
                return;
            };
            let mut reader = result.artifact().reader();
            assert_eq!(
                reader
                    .stream_position()
                    .expect("the retained reader position must be available"),
                0
            );
        }

        #[test]
        fn accounts_one_exact_selected_candidate() {
            let selection = selected_candidate();
            let outcomes = parsed_outcomes(ONE_OUTCOME);

            let accounted = account(&selection, &outcomes)
                .expect("the selected candidate must account exactly once");

            let entry = accounted.entries().first().expect("the accounted mutant");
            assert_eq!(accounted.entries().len(), 1);
            assert_eq!(
                Some(entry.candidate().name()),
                selection.names().first().map(String::as_str)
            );
            assert_eq!(entry.summary(), AccountedSummary::Caught);
        }

        #[test]
        fn accounts_every_mutant_state() {
            let selection = selected_candidate();
            let cases = [
                (
                    OutcomeSummary::MissedMutant,
                    AccountedSummary::Missed,
                    [0, 1, 0, 0],
                ),
                (
                    OutcomeSummary::Timeout,
                    AccountedSummary::TimedOut,
                    [0, 0, 1, 0],
                ),
                (
                    OutcomeSummary::Unviable,
                    AccountedSummary::Unviable,
                    [0, 0, 0, 1],
                ),
            ];

            for (state, expected, [caught, missed, timeout, unviable]) in cases {
                let mut outcomes = parsed_outcomes(ONE_OUTCOME);
                outcomes.items.get_mut(1).expect("the mutant").summary = state;
                outcomes.caught = caught;
                outcomes.missed = missed;
                outcomes.timeout = timeout;
                outcomes.unviable = unviable;

                let accounted =
                    account(&selection, &outcomes).expect("every closed mutant state must account");

                assert_eq!(
                    accounted.entries().first().expect("the outcome").summary(),
                    expected
                );
            }
        }

        #[test]
        fn refuses_inconsistent_target_selection_carriers() {
            let targets = vec![target("double_until"), target("untouched")];
            let target_selections = selections(&targets);
            let empty = target_selections
                .targets()
                .get(1)
                .expect("the empty target");
            let outcomes = parsed_outcomes(ONE_OUTCOME);
            assert_eq!(
                account(empty, &outcomes),
                Err(MutationError::OutcomeAccounting {
                    detail: "an empty candidate set has no outcome document".to_owned()
                })
            );

            let mut missing = selected_candidate();
            *missing.names.first_mut().expect("the selected name") = "foreign".to_owned();
            assert_eq!(
                account(&missing, &outcomes),
                Err(MutationError::OutcomeAccounting {
                    detail: "a selected name has no proven candidate".to_owned()
                })
            );

            let mut extra = selected_candidate();
            extra.names.clear();
            assert_eq!(
                account(&extra, &outcomes),
                Err(MutationError::OutcomeAccounting {
                    detail: "the target proof has an unselected candidate".to_owned()
                })
            );
        }

        #[test]
        #[expect(
            clippy::too_many_lines,
            reason = "the refusal matrix keeps each inconsistent partition beside its exact diagnostic"
        )]
        fn refuses_every_non_total_candidate_partition() {
            let selection = selected_candidate();
            let cases: &[AccountingCase] = &[
                (
                    "duplicate",
                    |outcomes| {
                        let duplicate = outcomes.items.get(1).expect("the mutant").clone();
                        outcomes.items.push(duplicate);
                    },
                    "selected candidate `alpha/src/lib.rs:2:5: replace double_until -> u64 with 0` has multiple outcomes",
                ),
                (
                    "extra",
                    |outcomes| {
                        let document = String::from_utf8(ONE_OUTCOME.to_vec())
                            .expect("the fixture must be UTF-8")
                            .replace(
                                "alpha/src/lib.rs:2:5: replace double_until -> u64 with 0",
                                "extra candidate",
                            );
                        let extra = parsed_outcomes(document.as_bytes())
                            .items
                            .pop()
                            .expect("the extra mutant");
                        outcomes.items.push(extra);
                    },
                    "outcome candidate `extra candidate` differs from every selected projection",
                ),
                (
                    "foreign",
                    |outcomes| {
                        let document = String::from_utf8(ONE_OUTCOME.to_vec())
                            .expect("the fixture must be UTF-8")
                            .replace("\"replacement\":\"0\"", "\"replacement\":\"1\"");
                        *outcomes = parsed_outcomes(document.as_bytes());
                    },
                    "outcome candidate `alpha/src/lib.rs:2:5: replace double_until -> u64 with 0` differs from every selected projection",
                ),
                (
                    "missing baseline",
                    |outcomes| {
                        outcomes.items.remove(0);
                    },
                    "the outcome document must contain one baseline",
                ),
                (
                    "duplicate baseline",
                    |outcomes| {
                        let baseline = outcomes.items.first().expect("the baseline").clone();
                        outcomes.items.push(baseline);
                    },
                    "the outcome document must contain one baseline",
                ),
                (
                    "invalid baseline state",
                    |outcomes| {
                        outcomes.items.first_mut().expect("the baseline").summary =
                            OutcomeSummary::CaughtMutant;
                    },
                    "the baseline did not report Success",
                ),
                (
                    "invalid mutant state",
                    |outcomes| {
                        outcomes.items.get_mut(1).expect("the mutant").summary =
                            OutcomeSummary::Success;
                    },
                    "a mutant reported the baseline-only Success state",
                ),
                (
                    "success counter mismatch",
                    |outcomes| outcomes.success = 1,
                    "reported counters differ from structured outcomes",
                ),
                (
                    "total mutant counter mismatch",
                    |outcomes| outcomes.total_mutants = 0,
                    "reported counters differ from structured outcomes",
                ),
                (
                    "counter mismatch",
                    |outcomes| outcomes.caught = 0,
                    "reported counters differ from structured outcomes",
                ),
            ];

            for (name, mutate, detail) in cases {
                let mut outcomes = parsed_outcomes(ONE_OUTCOME);
                mutate(&mut outcomes);

                let error =
                    account(&selection, &outcomes).expect_err("a non-total partition must refuse");

                assert_eq!(
                    error,
                    MutationError::OutcomeAccounting {
                        detail: (*detail).to_owned(),
                    },
                    "case {name}"
                );
                assert_eq!(
                    error.to_string(),
                    format!("mutation outcome accounting failed: {detail}")
                );
            }
        }

        #[test]
        fn explains_a_timed_out_baseline_without_admitting_it() {
            let selection = selected_candidate();
            let mut outcomes = parsed_outcomes(ONE_OUTCOME);
            outcomes.items.first_mut().expect("the baseline").summary = OutcomeSummary::Timeout;

            let error =
                account(&selection, &outcomes).expect_err("a timed-out baseline must refuse");

            assert_eq!(
                error,
                MutationError::OutcomeAccounting {
                    detail: "the baseline test run exceeded 120 seconds; this should be unusual. \
                             Inspect the tests and the code under test. \
                             Simplify or optimize the tests and optimize the code without losing coverage or effectiveness."
                        .to_owned(),
                }
            );

            let document = String::from_utf8(ONE_OUTCOME.to_vec())
                .expect("the fixture must be UTF-8")
                .replace("\"summary\":\"Success\"", "\"summary\":\"Timeout\"");
            let case = execution_case(
                ReportFixture::Exact(document.into_bytes().into_boxed_slice()),
                ChildResult {
                    completion: Completion::Succeeded,
                    observation: Observation::blank(),
                },
            );
            let execution = case.execution.expect("completed evidence must exist");
            let expected_observation = execution.observation();
            let plan = mutation_plan_fixture(&[target("double_until")]);
            let input = execution_input(&plan, &case.task).expect("the task must be planned");

            let failure = input
                .analyze(execution)
                .expect_err("the baseline must refuse sealing");

            assert!(matches!(
                &failure,
                MutationError::ObservedOutcome { source, observation }
                    if **source == error && **observation == expected_observation
            ));
            assert_eq!(failure.to_string(), error.to_string());
        }

        pub(in crate::adapters::mutation) fn exercise_accounting(reverse: bool) {
            let mut cases: [fn(); 6] = [
                accounts_one_exact_selected_candidate,
                accounts_every_mutant_state,
                refuses_inconsistent_target_selection_carriers,
                refuses_every_non_total_candidate_partition,
                accounts_a_missing_planned_mutant_as_a_class_failure,
                explains_a_timed_out_baseline_without_admitting_it,
            ];
            if reverse {
                cases.reverse();
            }
            for case in cases {
                case();
            }
        }

        #[test]
        fn accounts_a_missing_planned_mutant_as_a_class_failure() {
            let selection = selected_candidate();
            let mut outcomes = parsed_outcomes(ONE_OUTCOME);
            outcomes
                .items
                .retain(|outcome| outcome.candidate().is_none());
            outcomes.caught = 0;

            let accounted =
                account(&selection, &outcomes).expect("the missing mutant must account");
            let entry = accounted.entries().first().expect("the planned mutant");
            let report = judge(&accounted);

            assert_eq!(entry.summary(), AccountedSummary::Unaccounted);
            assert!(!report.passed());
            assert_eq!(report.counts(), (0, 0, 0, 1, 0));
            assert_eq!(report.unaccounted(), from_ref(entry.candidate()));
        }

        #[test]
        fn passes_a_fully_caught_private_class() {
            let accounted = accounted(ONE_OUTCOME);

            let report = judge(&accounted);

            assert!(report.passed());
            assert_eq!(report.counts(), (1, 0, 0, 0, 0));
        }

        #[test]
        fn projects_every_gating_state_in_canonical_accounting_order() {
            let candidate = accounted(ONE_OUTCOME)
                .entries()
                .first()
                .expect("the planned mutant")
                .candidate()
                .clone();
            let summaries = [
                AccountedSummary::Caught,
                AccountedSummary::Missed,
                AccountedSummary::TimedOut,
                AccountedSummary::Unaccounted,
                AccountedSummary::Unviable,
            ];
            let accounted = AccountedOutcomes {
                entries: summaries
                    .map(|summary| AccountedOutcome {
                        candidate: candidate.clone(),
                        summary,
                    })
                    .to_vec(),
            };

            let failures = gating_failures(&accounted).expect("three states must fail");

            assert_eq!(
                failures
                    .iter()
                    .map(|finding| finding.kind)
                    .collect::<Vec<_>>(),
                vec![
                    MutationFailureKind::Surviving,
                    MutationFailureKind::TimedOut,
                    MutationFailureKind::Unaccounted,
                ]
            );
        }

        #[test]
        fn projects_a_sealed_failure_without_consuming_its_evidence() {
            let document = String::from_utf8(ONE_OUTCOME.to_vec())
                .expect("the fixture must be UTF-8")
                .replace("\"caught\":1", "\"caught\":0")
                .replace("\"missed\":0", "\"missed\":1")
                .replace("CaughtMutant", "MissedMutant")
                .into_bytes()
                .into_boxed_slice();
            let observation = Observation::captured(
                Capture::new("stdout", 6).expect("the stdout capture must build"),
                Capture::new("stderr", 6).expect("the stderr capture must build"),
            );
            let result = ChildResult {
                completion: Completion::Failed {
                    exit: FailedExit::Code {
                        code: NonZeroU8::new(2).expect("two is non-zero"),
                    },
                },
                observation: observation.clone(),
            };
            let analysis = analyzed(&document, result.clone());
            let expected_report = completed_report_human(
                &analysis,
                "caught 0, surviving 1, timed-out 0, unaccounted 0, unviable 0",
                "rust-test-isolator: mutation surviving alpha/src/lib.rs:2:5: replace double_until -> u64 with 0\n",
            );

            let terminal = analysis.terminal();

            assert!(matches!(
                &terminal,
                TerminalState::Failed {
                    failure: TaskFailure::MutationFailures { .. },
                    ..
                }
            ));
            let TerminalState::Failed {
                observation: found,
                failure: TaskFailure::MutationFailures { findings },
            } = terminal
            else {
                return;
            };
            let findings_vec = findings.iter().collect::<Vec<_>>();
            let finding = findings_vec.first().expect("the one mutation failure");
            assert_eq!(found.stdout(), observation.stdout());
            assert_eq!(found.stderr(), observation.stderr());
            assert_eq!(analysis.report().human(), expected_report);
            let evidence = found
                .mutation_evidence()
                .expect("a reached mutation verdict must retain evidence");
            assert!(evidence.caught().is_empty());
            assert!(evidence.unviable().is_empty());
            assert_eq!(findings_vec.len(), 1);
            assert_eq!(finding.kind, MutationFailureKind::Surviving);
            assert_eq!(
                finding.candidate.name(),
                "alpha/src/lib.rs:2:5: replace double_until -> u64 with 0"
            );
            let AnalysisEvidence::Completed {
                execution,
                outcomes,
                accounted,
            } = &analysis.evidence
            else {
                return;
            };
            assert!(matches!(execution, Execution::Completed {
                task: retained_task,
                result: retained,
            } if retained_task.as_ref() == analysis.task()
                && same_result_with_retained_command(retained.child(), &result)
                && retained.artifact().total_bytes()
                    == u64::try_from(document.len())
                        .expect("the document length must fit")));
            assert_eq!(outcomes.items.len(), 2);
            assert_eq!(accounted.entries().len(), 1);
        }

        #[test]
        fn seals_completed_evidence_behind_its_planned_task() {
            let result = ChildResult {
                completion: Completion::Succeeded,
                observation: Observation::blank(),
            };
            let analysis = analyzed(ONE_OUTCOME, result.clone());
            let targets = vec![target("double_until")];
            let plan = mutation_plan_fixture(&targets);
            let task = plan.plan().tasks().first().expect("the unit task");

            assert_eq!(analysis.task(), task.id());
            assert!(analysis.passed());
            let terminal = analysis.terminal();
            assert!(matches!(terminal, TerminalState::Passed { .. }));
            let TerminalState::Passed { observation } = terminal else {
                return;
            };
            let evidence = observation
                .mutation_evidence()
                .expect("a reached mutation verdict must retain evidence");
            assert_eq!(evidence.caught().len(), 1);
            assert_eq!(
                evidence.caught().first().map(MutationCandidate::name),
                Some("alpha/src/lib.rs:2:5: replace double_until -> u64 with 0")
            );
            assert!(evidence.unviable().is_empty());
            let AnalysisEvidence::Completed {
                execution,
                outcomes,
                accounted,
            } = &analysis.evidence
            else {
                return;
            };
            assert!(
                matches!(execution, Execution::Completed { task: found, result: retained }
                if found.as_ref() == task.id()
                    && same_result_with_retained_command(retained.child(), &result))
            );
            assert_eq!(outcomes.items.len(), 2);
            assert_eq!(accounted.entries().len(), 1);
        }

        #[test]
        fn projects_unviable_evidence_without_consuming_raw_execution() {
            let document = String::from_utf8(ONE_OUTCOME.to_vec())
                .expect("the fixture must be UTF-8")
                .replace("\"caught\":1", "\"caught\":0")
                .replace("\"unviable\":0", "\"unviable\":1")
                .replace("CaughtMutant", "Unviable")
                .into_bytes()
                .into_boxed_slice();
            let result = ChildResult {
                completion: Completion::Succeeded,
                observation: Observation::blank(),
            };
            let analysis = analyzed(&document, result.clone());
            let expected_report = completed_report_human(
                &analysis,
                "caught 0, surviving 0, timed-out 0, unaccounted 0, unviable 1",
                "rust-test-isolator: mutation unviable alpha/src/lib.rs:2:5: replace double_until -> u64 with 0\n",
            );

            let terminal = analysis.terminal();

            assert!(matches!(terminal, TerminalState::Passed { .. }));
            let TerminalState::Passed { observation } = terminal else {
                return;
            };
            let evidence = observation
                .mutation_evidence()
                .expect("a reached mutation verdict must retain evidence");
            assert!(evidence.caught().is_empty());
            assert_eq!(evidence.unviable().len(), 1);
            assert_eq!(
                evidence.unviable().first().map(MutationCandidate::name),
                Some("alpha/src/lib.rs:2:5: replace double_until -> u64 with 0")
            );
            assert_eq!(analysis.report().human(), expected_report);
            assert!(matches!(
                &analysis.evidence,
                AnalysisEvidence::Completed {
                    execution: Execution::Completed {
                        result: retained,
                        ..
                    },
                    ..
                } if same_result_with_retained_command(retained.child(), &result)
                    && retained.artifact().total_bytes()
                        == u64::try_from(document.len()).expect("the length must fit")
            ));
        }

        #[cfg(unix)]
        pub(super) fn cargo_alias_workspace() -> TempDir {
            let workspace = tempdir().expect("the workspace root must build");
            fs::create_dir_all(workspace.path().join(".cargo"))
                .expect("the Cargo configuration directory must build");
            fs::create_dir_all(workspace.path().join("src/bin"))
                .expect("the alias binary directory must build");
            fs::write(
                workspace.path().join("Cargo.toml"),
                "[package]\nname = \"alpha\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            )
            .expect("the fixture manifest must be writable");
            fs::write(
                workspace.path().join(".cargo/config.toml"),
                "[alias]\nmutants = \"run --quiet --bin fixture_mutants --\"\n",
            )
            .expect("the fixture Cargo alias must be writable");
            fs::write(workspace.path().join(".cargo/outcomes.json"), ONE_OUTCOME)
                .expect("the fixture outcomes must be writable");
            fs::write(workspace.path().join(".cargo/listing.json"), super::JSON)
                .expect("the fixture listing must be writable");
            fs::write(
                workspace.path().join("src/bin/fixture_mutants.rs"),
                r#"use std::io::{self, Write as _};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::{env, fs, path::Path, process, thread, time::Duration};

fn main() {
    let arguments = env::args().collect::<Vec<_>>();
    if arguments.iter().any(|argument| argument == "--list") {
        io::stdout()
            .write_all(&fs::read(".cargo/listing.json").expect("the listing must be readable"))
            .expect("the listing must be writable");
        return;
    }
    let jobs = arguments
        .windows(2)
        .find_map(|pair| (pair[0] == "--jobs").then_some(pair[1].as_str()))
        .expect("the inner job limit must exist");
    assert_eq!(jobs, "1", "the inner job limit must remain serial");
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(".cargo/outcome-runs")
        .expect("the outcome run ledger must open")
        .write_all(b"run\n")
        .expect("the outcome run ledger must be writable");
    let output = arguments
        .windows(2)
        .find_map(|pair| (pair[0] == "--output").then_some(&pair[1]))
        .expect("the output argument must exist");
    let path = Path::new(output).join("mutants.out/outcomes.json");
    fs::create_dir_all(path.parent().expect("the outcome parent must exist"))
        .expect("the outcome parent must build");
    fs::set_permissions(
        path.parent().expect("the outcome parent must exist"),
        fs::Permissions::from_mode(0o700),
    )
    .expect("the outcome parent must be owner-only");
    let cancelling = Path::new(".cargo/cancel").exists();
    let mut document = if cancelling {
        b"{".to_vec()
    } else {
        vec![b' '; 65_537]
    };
    if !cancelling {
        document.extend_from_slice(
            &fs::read(".cargo/outcomes.json").expect("the outcomes fixture must be readable"),
        );
    }
    let mut artifact = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .expect("the outcome artifact must be created once");
    artifact
        .write_all(&document)
        .expect("the outcome artifact must be writable");
    if cancelling {
        fs::write(".cargo/admitted.pid.tmp", process::id().to_string())
            .expect("the admitted process identity must be writable");
        fs::rename(".cargo/admitted.pid.tmp", ".cargo/admitted.pid")
            .expect("the admitted process identity must publish atomically");
        while !Path::new(".cargo/release").exists() {
            thread::sleep(Duration::from_millis(10));
        }
    }
}
"#,
            )
            .expect("the alias binary must be writable");
            workspace
        }

        #[cfg(unix)]
        #[test]
        fn parses_a_complete_outcome_larger_than_the_diagnostic_capture() {
            let workspace = cargo_alias_workspace();
            let workspace_path = AbsolutePath::parse(
                workspace
                    .path()
                    .to_str()
                    .expect("the workspace path must be UTF-8"),
            )
            .expect("the workspace path must parse");
            let (owned, executor) =
                super::artifact_executor(super::super::LISTING_AGGREGATE_LIMIT_BYTES);
            let owned_path =
                AbsolutePath::parse(owned.path().to_str().expect("the owned root must be UTF-8"))
                    .expect("the owned root must parse");
            let targets = vec![target("double_until")];
            let plan = mutation_plan_fixture_on(&targets, &executor, workspace.path());
            let task = plan.plan().tasks().first().expect("the unit task");
            let input = execution_input(&plan, task.id()).expect("the input must build");

            let execution_state = input
                .run_and_analyze(&executor, &workspace_path, &Cancellation::new())
                .expect("the complete generated outcome must parse");
            assert!(matches!(&execution_state, ChildExecution::Completed(_)));
            let ChildExecution::Completed(analysis) = execution_state else {
                return;
            };

            assert!(
                matches!(&analysis.evidence, AnalysisEvidence::Completed { .. }),
                "the selected mutation task must retain completed evidence"
            );
            let AnalysisEvidence::Completed { execution, .. } = &analysis.evidence else {
                return;
            };
            assert!(
                matches!(execution, Execution::Completed { .. }),
                "the completed analysis must retain generated evidence"
            );
            let Execution::Completed {
                task: retained_task,
                result,
            } = execution
            else {
                return;
            };
            let expected_relative = format!(
                "{}/output/mutants.out/outcomes.json",
                task_root_name(task.id())
            );
            let diagnostic_prefix: u64 = (64 * 1024) + 1;
            let total = diagnostic_prefix
                .checked_add(u64::try_from(ONE_OUTCOME.len()).expect("the outcome length must fit"))
                .expect("the artifact total must fit");
            let foreign = ProcessArtifactExecutor::new(
                owned_path.clone(),
                NonZeroU64::new(64 * 1024 * 1024).expect("the aggregate limit is non-zero"),
            )
            .expect("the second root instance must open")
            .generated_request(
                result.request().child().clone(),
                RepositoryPath::parse(&expected_relative).expect("the artifact path must parse"),
                NonZeroU64::new(16 * 1024 * 1024).expect("the local limit is non-zero"),
            );
            let mut reader = result.artifact().reader();
            let position = reader
                .stream_position()
                .expect("the retained reader position must be available");
            let mut document =
                vec![0; usize::try_from(total).expect("the artifact total must fit usize")];
            reader
                .read_exact(&mut document)
                .expect("the retained artifact must be readable");
            assert_eq!(analysis.task(), task.id());
            assert!(analysis.passed());
            assert_eq!(retained_task.as_ref(), task.id());
            assert_eq!(result.request().output().root(), &owned_path);
            assert_eq!(
                result.request().output().relative().to_string(),
                expected_relative
            );
            assert_ne!(foreign.output(), result.request().output());
            assert_eq!(result.artifact().total_bytes(), total);
            assert_eq!(position, 0);
            assert_eq!(
                u64::try_from(document.len()).expect("the document length must fit"),
                total
            );
            assert_eq!(result.child().completion, Completion::Succeeded);
        }

        #[cfg(unix)]
        fn replace_target_span(selections: &mut TargetSelections, foreign: OwnedArtifactPath) {
            let projection = selections
                .targets
                .first_mut()
                .and_then(|target| match &mut target.proof {
                    TargetProof::Empty => None,
                    TargetProof::Exact { projection, .. } => Some(projection),
                })
                .expect("the target must retain its exact projection");
            *projection = foreign;
        }

        #[cfg(unix)]
        #[test]
        fn requires_the_executor_to_own_each_retained_listing_artifact() {
            type ReplaceArtifact = fn(&mut TargetSelections, OwnedArtifactPath);

            fn replace_initial(selections: &mut TargetSelections, foreign: OwnedArtifactPath) {
                selections.source.attributed.listing.artifact.path = foreign;
            }

            fn replace_global(selections: &mut TargetSelections, foreign: OwnedArtifactPath) {
                if let SelectionProof::Exact { listing, .. } = &mut selections.source.proof {
                    listing.artifact.path = foreign;
                }
            }

            fn replace_target(selections: &mut TargetSelections, foreign: OwnedArtifactPath) {
                let listing = selections
                    .targets
                    .first_mut()
                    .and_then(|target| match &mut target.proof {
                        TargetProof::Empty => None,
                        TargetProof::Exact { listing, .. } => Some(listing),
                    })
                    .expect("the target proof must be exact");
                listing.artifact.path = foreign;
            }

            fn replace_projection(selections: &mut TargetSelections, foreign: OwnedArtifactPath) {
                if let SelectionProof::Exact { projection, .. } = &mut selections.source.proof {
                    *projection = foreign;
                }
            }

            let workspace = cargo_alias_workspace();
            fs::write(
                workspace.path().join(".cargo/listing.json"),
                super::ATTRIBUTION_JSON,
            )
            .expect("the attributed listing fixture must be writable");
            let (owned, executor) =
                super::artifact_executor(super::super::LISTING_AGGREGATE_LIMIT_BYTES);
            let owned_path =
                AbsolutePath::parse(owned.path().to_str().expect("the owned root must be UTF-8"))
                    .expect("the owned root must parse");
            let reopened = ProcessArtifactExecutor::new(
                owned_path,
                NonZeroU64::new(super::super::LISTING_AGGREGATE_LIMIT_BYTES)
                    .expect("the aggregate limit is non-zero"),
            )
            .expect("the same physical root must reopen");
            let targets = vec![target("double_until"), target("untouched")];
            let git = super::Captured;
            let snapshot = TreeSources::new(&git, super::tree(), super::tree());
            let selections = super::super::acquire_selections(
                &executor,
                workspace.path(),
                &targets,
                &snapshot,
                &super::configuration(),
            )
            .expect("the executor must acquire every listing proof");
            selections
                .require_executor(&executor)
                .expect("the acquiring executor must own every listing artifact");
            let cases: [(&str, ReplaceArtifact); 5] = [
                ("mutation/listings/initial.json", replace_initial),
                ("mutation/listings/global.json", replace_global),
                ("mutation/listings/target-0.json", replace_target),
                ("mutation-projection-global.diff", replace_projection),
                ("mutation-projection-target-0.diff", replace_target_span),
            ];

            for (relative, replace) in cases {
                let foreign = reopened
                    .request(
                        ChildRequest {
                            program: "true".to_owned(),
                            arguments: Vec::new(),
                            directory: workspace.path().to_path_buf(),
                            environment: Vec::new(),
                            stdout_capture: StdoutCapture::Diagnostic,
                        },
                        RepositoryPath::parse(relative).expect("the listing path must parse"),
                        NonZeroU64::MIN,
                    )
                    .stdout()
                    .clone();
                let mut drifted = selections.clone();
                replace(&mut drifted, foreign);

                let result = drifted.require_executor(&executor);

                if matches!(
                    relative,
                    "mutation-projection-global.diff" | "mutation-projection-target-0.diff"
                ) {
                    assert!(
                        matches!(result, Err(MutationError::ProjectionInput { detail })
                        if detail == format!(
                            "mutation target projection {relative} belongs to another executor instance"
                        ))
                    );
                } else {
                    assert!(matches!(result, Err(MutationError::ArtifactPath { detail })
                    if detail == format!(
                        "mutation listing artifact {relative} belongs to another executor instance"
                    )));
                }
            }
        }

        #[cfg(unix)]
        #[test]
        fn shares_one_root_and_budget_with_listing_acquisition() {
            let workspace = cargo_alias_workspace();
            let workspace_path = AbsolutePath::parse(
                workspace
                    .path()
                    .to_str()
                    .expect("the workspace path must be UTF-8"),
            )
            .expect("the workspace path must parse");
            let (_owned, executor) =
                super::artifact_executor(super::super::LISTING_AGGREGATE_LIMIT_BYTES);
            let targets = vec![target("double_until")];
            let plan = mutation_plan_fixture_on(&targets, &executor, workspace.path());
            let task = plan.plan().tasks().first().expect("the unit task");
            let input = execution_input(&plan, task.id()).expect("the input must build");
            let listing = input.authority.source().attributed().listing();
            let listing_bytes = executor.used_bytes();

            let execution_state = input
                .run_and_analyze(&executor, &workspace_path, &Cancellation::new())
                .expect("the generated outcomes must parse after the listing");
            assert!(matches!(&execution_state, ChildExecution::Completed(_)));
            let ChildExecution::Completed(analysis) = execution_state else {
                return;
            };

            assert!(
                matches!(&analysis.evidence, AnalysisEvidence::Completed { .. }),
                "the selected mutation task must retain completed evidence"
            );
            let AnalysisEvidence::Completed { execution, .. } = &analysis.evidence else {
                return;
            };
            assert!(
                matches!(execution, Execution::Completed { .. }),
                "the completed analysis must retain generated evidence"
            );
            let Execution::Completed { result, .. } = execution else {
                return;
            };
            assert_eq!(
                listing.artifact().path().root(),
                result.request().output().root()
            );
            assert_eq!(
                executor.aggregate_limit().get(),
                super::super::LISTING_AGGREGATE_LIMIT_BYTES
            );
            assert_eq!(
                executor.used_bytes(),
                listing_bytes
                    .checked_add(result.artifact().total_bytes())
                    .expect("the shared byte charge must fit")
            );
            assert_eq!(listing.candidates().len(), 1);
            assert!(analysis.passed());
        }

        #[test]
        fn accepts_the_exact_outcome_artifact_limit() {
            let prefix = usize::try_from(super::super::OUTCOME_ARTIFACT_LIMIT_BYTES)
                .expect("the outcome limit must fit usize")
                .checked_sub(ONE_OUTCOME.len())
                .expect("the outcome fixture must fit the local limit");
            let mut document = vec![b' '; prefix];
            document.extend_from_slice(ONE_OUTCOME);
            let case = execution_case(
                ReportFixture::Exact(document.into_boxed_slice()),
                ChildResult {
                    completion: Completion::Succeeded,
                    observation: Observation::blank(),
                },
            );
            let targets = vec![target("double_until")];
            let plan = mutation_plan_fixture(&targets);
            let task = plan.plan().tasks().first().expect("the unit task");
            let input = execution_input(&plan, task.id()).expect("the input must build");

            let analysis = input
                .analyze(
                    case.execution
                        .expect("the exact-limit artifact must complete"),
                )
                .expect("the exact-limit outcomes must parse");

            assert!(
                matches!(&analysis.evidence, AnalysisEvidence::Completed { .. }),
                "the exact-limit task must retain completed evidence"
            );
            let AnalysisEvidence::Completed { execution, .. } = &analysis.evidence else {
                return;
            };
            assert!(
                matches!(execution, Execution::Completed { .. }),
                "the exact-limit analysis must retain generated evidence"
            );
            let Execution::Completed { result, .. } = execution else {
                return;
            };
            assert_eq!(
                result.artifact().total_bytes(),
                super::super::OUTCOME_ARTIFACT_LIMIT_BYTES
            );
            assert!(analysis.passed());
        }

        #[test]
        fn refuses_to_repair_unit_evidence_to_a_property_task() {
            let case = execution_case(
                ReportFixture::Exact(ONE_OUTCOME.into()),
                ChildResult {
                    completion: Completion::Succeeded,
                    observation: Observation::blank(),
                },
            );
            let targets = vec![target("double_until")];
            let plan = mutation_plan_fixture(&targets);
            let property = plan.plan().tasks().get(1).expect("the property task");
            let input = execution_input(&plan, property.id()).expect("the input must build");

            let result = input.analyze(
                case.execution
                    .expect("the unit raw evidence must be retained"),
            );

            assert!(
                matches!(result, Err(MutationError::ObservedOutcome { source, .. })
                if matches!(&*source, MutationError::OutcomeTask { expected, found }
                    if **expected == *property.id() && **found == case.task))
            );
        }

        #[test]
        fn refuses_non_total_evidence_inside_the_sealed_analysis() {
            let document = String::from_utf8(ONE_OUTCOME.to_vec())
                .expect("the fixture must be UTF-8")
                .replace("\"caught\":1", "\"caught\":0");
            let case = execution_case(
                ReportFixture::Exact(document.into_bytes().into_boxed_slice()),
                ChildResult {
                    completion: Completion::Succeeded,
                    observation: Observation::blank(),
                },
            );
            let targets = vec![target("double_until")];
            let plan = mutation_plan_fixture(&targets);
            let task = plan.plan().tasks().first().expect("the unit task");
            let input = execution_input(&plan, task.id()).expect("the input must build");

            let error = input
                .analyze(case.execution.expect("the raw evidence must be retained"))
                .expect_err("non-total outcome evidence must refuse");

            let terminal = observed_error(&error)
                .expect("the post-child accounting refusal must remain observed");
            assert!(error.source().is_some());
            assert!(matches!(
                terminal,
                TerminalState::Failed { observation, .. }
                    if observation.command().is_some_and(|command| command.program() == "sh")
            ));

            let MutationError::ObservedOutcome {
                source,
                observation,
            } = error
            else {
                return;
            };
            assert_eq!(
                *source,
                MutationError::OutcomeAccounting {
                    detail: "reported counters differ from structured outcomes".to_owned()
                }
            );
            assert_eq!(
                observation.command().map(ExternalCommand::program),
                Some("sh")
            );
        }

        #[cfg(unix)]
        #[test]
        fn seals_an_empty_proof_without_starting_a_child() {
            let targets = vec![target("double_until"), target("untouched")];
            let listing_workspace = cargo_alias_workspace();
            let (owned, executor) =
                super::artifact_executor(super::super::LISTING_AGGREGATE_LIMIT_BYTES);
            let plan = mutation_plan_fixture_on(&targets, &executor, listing_workspace.path());
            let task = plan.plan().tasks().get(2).expect("the empty unit task");
            let input = execution_input(&plan, task.id()).expect("the input must build");
            let workspace = AbsolutePath::parse("/workspace").expect("the workspace must parse");
            let expected_inventory = listing_root_inventory();
            assert_eq!(root_inventory(owned.path()), expected_inventory);

            let execution_state = input
                .run_and_analyze(&executor, &workspace, &Cancellation::new())
                .expect("the empty task must seal");
            assert!(matches!(&execution_state, ChildExecution::Completed(_)));
            let ChildExecution::Completed(analysis) = execution_state else {
                return;
            };

            assert_eq!(analysis.task(), task.id());
            assert!(analysis.passed());
            let terminal = analysis.terminal();
            assert_eq!(
                terminal,
                TerminalState::NotApplicable {
                    reason: MutationApplicability::NoGeneratedMutants,
                }
            );
            assert!(matches!(analysis.evidence, AnalysisEvidence::Empty { .. }));
            assert_eq!(root_inventory(owned.path()), expected_inventory);
        }

        #[cfg(unix)]
        #[test]
        fn all_tasks_without_generated_mutants_report_not_applicable() {
            use crate::adapters::mutation::tests::cold_dependencies;
            let targets = vec![target("untouched")];
            let listing_workspace = cargo_alias_workspace();
            fs::write(listing_workspace.path().join(".cargo/listing.json"), "[]")
                .expect("the empty listing fixture must be writable");
            let (owned, executor) =
                super::artifact_executor(super::super::LISTING_AGGREGATE_LIMIT_BYTES);
            let plan = mutation_plan_fixture_on(&targets, &executor, listing_workspace.path());
            let tree = plan.selections().source().attributed().after_tree();
            let snapshot = mutation_snapshot(listing_workspace.path(), owned.path(), tree);
            let expected_inventory = initial_listing_root_inventory();

            let dependencies = cold_dependencies(&plan);
            let run = MutationRunner::new(plan, executor, dependencies)
                .expect("the empty listing authority must bind the mutation run")
                .execute()
                .expect("the non-applicable mutation run must complete");
            let outcomes = run.outcomes().to_vec();
            let summary = RunSummary::from_outcomes(snapshot, Mode::Mutation, outcomes.clone())
                .expect("the non-applicable outcomes must summarize");

            assert_eq!(outcomes.len(), 2);
            assert!(outcomes.iter().all(|outcome| matches!(
                outcome.state,
                TerminalState::NotApplicable {
                    reason: MutationApplicability::NoGeneratedMutants,
                }
            )));
            assert_eq!(summary.verdict(), AggregateVerdict::NotApplicable);
            assert_eq!(root_inventory(owned.path()), expected_inventory);
        }

        #[test]
        fn retains_cancellation_observed_after_an_empty_request() {
            let targets = vec![target("double_until"), target("untouched")];
            let plan = mutation_plan_fixture(&targets);
            let task = plan.plan().tasks().get(2).expect("the empty unit task");
            let cancellation = Cancellation::new();
            cancellation.request();

            let execution = empty_execution(task.id(), &cancellation);

            assert!(matches!(
                execution,
                ChildExecution::Cancelled(ExecutionCancellation::BeforeRequest { task: found })
                    if found == *task.id()
            ));
        }

        #[test]
        fn an_empty_execution_has_a_blank_observation() {
            let targets = vec![target("double_until"), target("untouched")];
            let plan = mutation_plan_fixture(&targets);
            let task = plan.plan().tasks().get(2).expect("the empty unit task");

            let result = empty_execution(task.id(), &Cancellation::new());
            let observation = match result {
                ChildExecution::Completed(completed) => Some(completed.observation()),
                ChildExecution::Cancelled(_) => None,
            };

            assert_eq!(observation, Some(Observation::blank()));
        }

        #[cfg(unix)]
        fn assert_foreign_cancellation_authority_refuses(
            plan: &MutationPlan,
            owned: &TempDir,
            executor: &ProcessArtifactExecutor,
            expected: &TaskId,
            evidence: &ExecutionCancellation,
        ) {
            let foreign_task = plan.plan().tasks().get(1).expect("the property task").id();
            let expected_failure = RunnerFailure::new(
                FailureClass::Internal,
                "mutation cancellation evidence lost task or executor authority",
            );
            assert_eq!(
                cancelled_terminal(foreign_task, executor, evidence)
                    .expect_err("a foreign task must not accept cancellation evidence"),
                expected_failure
            );
            let root = AbsolutePath::parse(
                owned
                    .path()
                    .to_str()
                    .expect("the owned root path must be UTF-8"),
            )
            .expect("the owned root must parse");
            let reopened = ProcessArtifactExecutor::new(
                root,
                NonZeroU64::new(super::super::LISTING_AGGREGATE_LIMIT_BYTES)
                    .expect("the listing aggregate limit must be non-zero"),
            )
            .expect("the same physical root must reopen with a fresh token");
            assert_eq!(
                cancelled_terminal(expected, &reopened, evidence)
                    .expect_err("a reopened root token must not accept foreign evidence"),
                expected_failure
            );
        }

        #[cfg(unix)]
        #[test]
        fn accepts_event_snapshot_after_same_executor_budget_drifts() {
            let workspace = cargo_alias_workspace();
            let workspace_path = AbsolutePath::parse(
                workspace
                    .path()
                    .to_str()
                    .expect("the workspace path must be UTF-8"),
            )
            .expect("the workspace path must parse");
            let (owned, executor) =
                super::artifact_executor(super::super::LISTING_AGGREGATE_LIMIT_BYTES);
            let targets = vec![target("double_until")];
            let plan = mutation_plan_fixture_on(&targets, &executor, workspace.path());
            let task = plan.plan().tasks().first().expect("the unit task");
            let input = execution_input(&plan, task.id()).expect("the input must build");
            let budget_before = executor.used_bytes();
            let cancellation = Cancellation::new();

            let outcome = input
                .run_with(
                    &executor,
                    &workspace_path,
                    &cancellation,
                    |artifact_executor, request, cancellation_token| {
                        assert!(artifact_executor.owns(request.output()));
                        cancellation_token.request();
                        let cancellation_evidence =
                            GeneratedArtifactCancellation::started_and_reaped(
                                request,
                                ChildResult {
                                    completion: Completion::Succeeded,
                                    observation: Observation::blank(),
                                },
                                None,
                                0,
                                artifact_executor.used_bytes(),
                                cancellation_token,
                            )
                            .expect("the injected evidence must bind one exact executor request");
                        Ok(ChildExecution::Cancelled(cancellation_evidence))
                    },
                )
                .expect("injected cancellation must remain an execution state");

            assert!(matches!(&outcome, ChildExecution::Cancelled(_)));
            let ChildExecution::Cancelled(evidence) = outcome else {
                return;
            };
            assert_foreign_cancellation_authority_refuses(
                &plan,
                &owned,
                &executor,
                task.id(),
                &evidence,
            );
            let sibling = executor.request(
                ChildRequest {
                    program: "printf".to_owned(),
                    arguments: vec!["sibling".to_owned()],
                    directory: workspace.path().to_path_buf(),
                    environment: Vec::new(),
                    stdout_capture: StdoutCapture::Diagnostic,
                },
                RepositoryPath::parse("sibling-output")
                    .expect("the sibling artifact path must parse"),
                NonZeroU64::new(7).expect("the sibling artifact limit must be non-zero"),
            );
            let sibling_result = executor
                .execute_artifact(&sibling)
                .expect("the same executor must charge a sibling artifact");
            assert_eq!(sibling_result.stdout().total_bytes(), 7);
            assert_eq!(executor.used_bytes(), budget_before + 7);
            assert_eq!(
                cancelled_terminal(task.id(), &executor, &evidence)
                    .expect("exact evidence must project"),
                TerminalState::Withheld {
                    reason: Withheld::Cancelled,
                }
            );
            assert!(matches!(&evidence, ExecutionCancellation::Generated { .. }));
            let ExecutionCancellation::Generated {
                task: retained_task,
                evidence: generated_evidence,
            } = evidence
            else {
                return;
            };
            assert_eq!(retained_task, *task.id());
            assert!(executor.owns(generated_evidence.request().output()));
            assert_eq!(
                generated_evidence.child().map(|child| &child.observation),
                Some(&Observation::blank())
            );
            assert!(generated_evidence.partial().is_none());
            assert_eq!(generated_evidence.aggregate_used_bytes(), budget_before);
            assert!(executor.used_bytes() > generated_evidence.aggregate_used_bytes());
            assert_eq!(
                fs::read(owned.path().join("sibling-output"))
                    .expect("the sibling artifact must remain readable"),
                b"sibling"
            );
            assert!(!generated_evidence.request().output().path().exists());
            assert!(cancellation.requested());
        }

        #[cfg(unix)]
        #[test]
        fn active_cancellation_withholds_malformed_partial_outcomes() {
            const ADMISSION_ATTEMPTS: usize = 10_000;
            const STOP_ATTEMPTS: usize = 100;

            let workspace = cargo_alias_workspace();
            let workspace_path = AbsolutePath::parse(
                workspace
                    .path()
                    .to_str()
                    .expect("the workspace path must be UTF-8"),
            )
            .expect("the workspace path must parse");
            let (owned, executor) =
                super::artifact_executor(super::super::LISTING_AGGREGATE_LIMIT_BYTES);
            let targets = vec![target("double_until")];
            let plan = mutation_plan_fixture_on(&targets, &executor, workspace.path());
            let task = plan.plan().tasks().first().expect("the unit task");
            let input = execution_input(&plan, task.id()).expect("the input must build");
            let sentinel = workspace.path().join(".cargo/admitted.pid");
            let release = workspace.path().join(".cargo/release");
            fs::write(workspace.path().join(".cargo/cancel"), b"cancel")
                .expect("the cancellation fixture must be enabled");
            let budget_before = executor.used_bytes();
            let cancellation = Cancellation::new();

            let (result, stopped) = thread::scope(|scope| {
                let execution = scope
                    .spawn(|| input.run_and_analyze(&executor, &workspace_path, &cancellation));
                let pid = wait_for_process_identity(&sentinel, &release, ADMISSION_ATTEMPTS)
                    .expect("the process identity wait must release or publish");
                cancellation.request();
                let mut stopped = false;
                if let Some(process_id) = pid.as_deref() {
                    for _attempt in 0..STOP_ATTEMPTS {
                        let status = Command::new("kill")
                            .args(["-0", process_id])
                            .status()
                            .expect("the process observation must execute");
                        if !status.success() {
                            stopped = true;
                            break;
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                }
                if !stopped && pid.is_some() {
                    fs::write(&release, b"release")
                        .expect("the bounded escape must release natural completion");
                }
                let result = execution
                    .join()
                    .expect("the mutation execution worker must not panic");
                (result, stopped)
            });
            let outcome = result.expect("active cancellation must remain a task state");

            assert!(matches!(&outcome, ChildExecution::Cancelled(_)));
            let ChildExecution::Cancelled(evidence) = outcome else {
                return;
            };
            assert!(stopped);
            assert_eq!(
                cancelled_terminal(task.id(), &executor, &evidence)
                    .expect("the exact cancellation evidence must project"),
                TerminalState::Withheld {
                    reason: Withheld::Cancelled,
                }
            );
            let ExecutionCancellation::Generated {
                task: retained_task,
                evidence: generated,
            } = &evidence
            else {
                return;
            };
            assert_eq!(retained_task, task.id());
            assert_eq!(
                generated
                    .partial()
                    .expect("the malformed prefix must remain")
                    .total_bytes(),
                1
            );
            let mut reader = generated
                .partial_reader()
                .expect("the malformed prefix must retain its descriptor");
            let mut bytes = Vec::new();
            copy(&mut reader, &mut bytes)
                .expect("the retained partial reader must remain readable");
            assert_eq!(bytes, b"{");
            assert_eq!(generated.aggregate_used_bytes(), budget_before + 1);
            assert_eq!(executor.used_bytes(), budget_before + 1);
            assert!(executor.owns(generated.request().output()));
            assert_eq!(
                fs::read(generated.request().output().path())
                    .expect("the malformed partial must remain for cleanup"),
                b"{"
            );
            assert!(owned.path().exists());
            assert!(!release.exists());
        }

        #[test]
        fn refuses_empty_execution_for_a_selected_proof() {
            let targets = vec![target("double_until")];
            let plan = mutation_plan_fixture(&targets);
            let task = plan.plan().tasks().first().expect("the selected unit task");
            let input = execution_input(&plan, task.id()).expect("the input must build");
            let execution = Execution::Empty {
                task: task.id().clone(),
            };

            let result = input.analyze(execution);

            assert!(matches!(
                result,
                Err(MutationError::OutcomeAccounting { detail })
                    if detail == "only an empty target proof has an empty verdict"
            ));
        }

        #[test]
        fn derives_each_private_class_policy_from_located_candidates() {
            type Locate = for<'report> fn(&'report ClassReport) -> &'report [MutationCandidate];
            type Case = (
                &'static str,
                &'static str,
                &'static str,
                &'static str,
                bool,
                (usize, usize, usize, usize, usize),
                Locate,
            );
            let cases: [Case; 3] = [
                (
                    "missed",
                    "\"missed\":0",
                    "\"missed\":1",
                    "MissedMutant",
                    false,
                    (0, 1, 0, 0, 0),
                    ClassReport::missed,
                ),
                (
                    "timeout",
                    "\"timeout\":0",
                    "\"timeout\":1",
                    "Timeout",
                    false,
                    (0, 0, 1, 0, 0),
                    ClassReport::timed_out,
                ),
                (
                    "unviable",
                    "\"unviable\":0",
                    "\"unviable\":1",
                    "Unviable",
                    true,
                    (0, 0, 0, 0, 1),
                    ClassReport::unviable,
                ),
            ];

            for (name, old_counter, new_counter, summary, passed, counts, locate) in cases {
                let document = String::from_utf8(ONE_OUTCOME.to_vec())
                    .expect("the fixture must be UTF-8")
                    .replace("\"caught\":1", "\"caught\":0")
                    .replace(old_counter, new_counter)
                    .replace("CaughtMutant", summary);
                let accounted = accounted(document.as_bytes());

                let report = judge(&accounted);

                assert_eq!(report.passed(), passed, "case {name}");
                assert_eq!(report.counts(), counts, "case {name}");
                let located = locate(&report);
                assert_eq!(located.len(), 1, "case {name}");
                assert_eq!(
                    located.first().map(MutationCandidate::name),
                    Some("alpha/src/lib.rs:2:5: replace double_until -> u64 with 0"),
                    "case {name}"
                );
            }
        }

        #[test]
        fn refuses_raw_evidence_from_another_task() {
            let case = execution_case(
                ReportFixture::Exact(OUTCOMES.into()),
                ChildResult {
                    completion: Completion::Succeeded,
                    observation: Observation::blank(),
                },
            );
            let mut foreign = case.task.clone();
            foreign.discriminator = TaskDiscriminator::Test;

            let error = parse_outcomes(
                &foreign,
                case.execution
                    .as_ref()
                    .expect("raw execution evidence must exist"),
            )
            .expect_err("foreign task evidence must refuse");

            assert!(matches!(&error, MutationError::OutcomeTask { .. }));
            assert!(error.to_string().starts_with("mutation outcome task "));
        }

        #[test]
        fn treats_a_matching_empty_execution_as_having_no_document() {
            let targets = vec![target("double_until")];
            let plan = mutation_plan_fixture(&targets);
            let task = plan.plan().tasks().first().expect("the unit task").id();
            let execution = Execution::Empty { task: task.clone() };

            let outcomes =
                parse_outcomes(task, &execution).expect("matching empty evidence must be accepted");

            assert!(outcomes.is_none());
        }

        #[test]
        fn refuses_malformed_outcome_json() {
            let case = execution_case(
                ReportFixture::Exact(Box::from(&b"{"[..])),
                ChildResult {
                    completion: Completion::Succeeded,
                    observation: Observation::blank(),
                },
            );

            let error = parse_outcomes(
                &case.task,
                case.execution
                    .as_ref()
                    .expect("raw execution evidence must exist"),
            )
            .expect_err("malformed outcomes must refuse");

            assert!(matches!(&error, MutationError::OutcomeParse { .. }));
            assert!(
                error
                    .to_string()
                    .starts_with("cargo-mutants outcomes are invalid: ")
            );
        }

        #[test]
        fn refuses_an_unknown_outcome_field() {
            let document = String::from_utf8(OUTCOMES.to_vec())
                .expect("the pinned fixture must be UTF-8")
                .replacen("\"caught\": 9", "\"caught\": 9,\"future\": 0", 1);
            let case = execution_case(
                ReportFixture::Exact(document.into_bytes().into_boxed_slice()),
                ChildResult {
                    completion: Completion::Succeeded,
                    observation: Observation::blank(),
                },
            );

            let result = parse_outcomes(
                &case.task,
                case.execution
                    .as_ref()
                    .expect("raw execution evidence must exist"),
            );

            assert!(matches!(result, Err(MutationError::OutcomeParse { .. })));
        }

        #[test]
        fn refuses_an_unknown_outcome_version() {
            let document = String::from_utf8(OUTCOMES.to_vec())
                .expect("the pinned fixture must be UTF-8")
                .replacen("\"27.1.0\"", "\"28.0.0\"", 1);
            let case = execution_case(
                ReportFixture::Exact(document.into_bytes().into_boxed_slice()),
                ChildResult {
                    completion: Completion::Succeeded,
                    observation: Observation::blank(),
                },
            );

            let error = parse_outcomes(
                &case.task,
                case.execution
                    .as_ref()
                    .expect("raw execution evidence must exist"),
            )
            .expect_err("an unsupported version must refuse");

            assert_eq!(
                error,
                MutationError::OutcomeVersion {
                    found: "28.0.0".to_owned(),
                }
            );
            assert_eq!(
                error.to_string(),
                "cargo-mutants outcomes report unsupported version 28.0.0"
            );
        }

        #[test]
        fn refuses_an_invalid_structured_candidate_identity() {
            let document = String::from_utf8(OUTCOMES.to_vec())
                .expect("the pinned fixture must be UTF-8")
                .replacen("\"package\": \"alpha\"", "\"package\": \"1alpha\"", 1);
            let case = execution_case(
                ReportFixture::Exact(document.into_bytes().into_boxed_slice()),
                ChildResult {
                    completion: Completion::Succeeded,
                    observation: Observation::blank(),
                },
            );

            let result = parse_outcomes(
                &case.task,
                case.execution
                    .as_ref()
                    .expect("raw execution evidence must exist"),
            );

            assert!(
                matches!(result, Err(MutationError::Candidate { detail, .. })
                if detail == "package name is malformed: a name starts with an ASCII letter")
            );
        }

        #[test]
        fn refuses_an_outcome_document_above_the_artifact_limit() {
            let oversized = usize::try_from(super::super::OUTCOME_ARTIFACT_LIMIT_BYTES)
                .expect("the outcome artifact limit must fit")
                .checked_add(1)
                .expect("the oversized length must fit");
            let ExecutionCase {
                _owned,
                execution,
                path,
                request,
                result,
                ..
            } = execution_case(
                ReportFixture::Exact(vec![b'x'; oversized].into_boxed_slice()),
                ChildResult {
                    completion: Completion::Succeeded,
                    observation: Observation::blank(),
                },
            );
            assert!(matches!(
                execution,
                Err(MutationError::Process {
                    source: ProcessError::GeneratedArtifact { failure },
                }) if failure.request() == &request
                    && failure.child() == &result
                    && failure.cause() == &ArtifactCause::Limit {
                        limit: super::super::OUTCOME_ARTIFACT_LIMIT_BYTES,
                        observed: Some(
                            u64::try_from(oversized)
                                .expect("the observed size must fit")
                        ),
                    }
            ));
            assert_eq!(
                fs::metadata(path)
                    .expect("the refused generated artifact must remain")
                    .len(),
                u64::try_from(oversized).expect("the artifact size must fit")
            );
        }

        #[test]
        fn retains_child_evidence_when_the_outcome_document_is_missing() {
            let ExecutionCase {
                execution,
                path,
                request,
                result,
                ..
            } = execution_case(
                ReportFixture::Missing,
                ChildResult {
                    completion: Completion::Succeeded,
                    observation: Observation::blank(),
                },
            );

            assert!(matches!(
                execution,
                Err(MutationError::Process {
                    source: ProcessError::GeneratedArtifact { failure },
                }) if failure.request() == &request
                    && failure.child() == &result
                    && matches!(failure.cause(), ArtifactCause::Io {
                        operation: "inspect generated artifact leaf",
                        ..
                    })
            ));
            assert!(!path.exists());
        }

        #[test]
        fn refuses_an_outcome_document_at_a_foreign_path() {
            let ExecutionCase {
                _owned,
                execution,
                foreign_path,
                path,
                request,
                result,
                ..
            } = execution_case(
                ReportFixture::Foreign(br#"{"outcomes":[]}"#.as_slice().into()),
                ChildResult {
                    completion: Completion::Succeeded,
                    observation: Observation::blank(),
                },
            );
            let foreign = foreign_path.expect("the foreign path must exist");

            assert!(foreign.is_file());
            assert!(!path.exists());
            assert!(matches!(
                execution,
                Err(MutationError::Process {
                    source: ProcessError::GeneratedArtifact { failure },
                }) if failure.request() == &request
                    && failure.child() == &result
                    && matches!(failure.cause(), ArtifactCause::Io {
                        operation: "inspect generated artifact leaf",
                        ..
                    })
            ));
        }

        #[cfg(unix)]
        #[test]
        fn gives_each_class_disjoint_artifact_paths() {
            let targets = vec![target("double_until")];
            let listing_workspace = cargo_alias_workspace();
            let (_owned, executor) =
                super::artifact_executor(super::super::LISTING_AGGREGATE_LIMIT_BYTES);
            let plan = mutation_plan_fixture_on(&targets, &executor, listing_workspace.path());
            let workspace = AbsolutePath::parse("/workspace").expect("the workspace must parse");

            let requests = plan
                .plan()
                .tasks()
                .iter()
                .map(|task| {
                    execution_input(&plan, task.id())
                        .expect("the input")
                        .request(&executor, &workspace)
                        .expect("the child")
                })
                .collect::<Vec<_>>();
            let unit = requests.first().expect("the unit request");
            let property = requests.get(1).expect("the property request");
            let unit_output = unit
                .child()
                .arguments
                .windows(2)
                .find(|pair| pair.first().is_some_and(|argument| argument == "--output"))
                .and_then(|pair| pair.get(1))
                .expect("the unit output argument must follow its flag");
            let property_output = property
                .child()
                .arguments
                .windows(2)
                .find(|pair| pair.first().is_some_and(|argument| argument == "--output"))
                .and_then(|pair| pair.get(1))
                .expect("the property output argument must follow its flag");

            assert_ne!(
                unit.child().environment.first(),
                property.child().environment.first()
            );
            assert_ne!(unit_output, property_output);
            assert_ne!(
                unit.child().arguments.last(),
                property.child().arguments.last()
            );
            assert_ne!(unit.output(), property.output());
        }

        #[cfg(unix)]
        #[test]
        fn starts_no_child_for_an_explicit_empty_set() {
            let targets = vec![target("double_until"), target("untouched")];
            let listing_workspace = cargo_alias_workspace();
            let (owned, executor) =
                super::artifact_executor(super::super::LISTING_AGGREGATE_LIMIT_BYTES);
            let plan = mutation_plan_fixture_on(&targets, &executor, listing_workspace.path());
            let task = plan.plan().tasks().get(2).expect("the first empty task");
            let input = execution_input(&plan, task.id()).expect("the empty input must build");
            let workspace = AbsolutePath::parse("/workspace").expect("the workspace must parse");
            let expected_inventory = listing_root_inventory();
            assert_eq!(root_inventory(owned.path()), expected_inventory);

            let execution = input
                .run(&executor, &workspace, &Cancellation::new())
                .expect("the empty task needs no child");

            assert!(
                matches!(execution, ChildExecution::Completed(Execution::Empty { task: found })
                if found == *task.id())
            );
            assert_eq!(root_inventory(owned.path()), expected_inventory);
        }

        #[cfg(unix)]
        #[test]
        fn retains_a_generated_child_spawn_failure() {
            let targets = vec![target("double_until")];
            let listing_workspace = cargo_alias_workspace();
            let (_owned, executor) =
                super::artifact_executor(super::super::LISTING_AGGREGATE_LIMIT_BYTES);
            let plan = mutation_plan_fixture_on(&targets, &executor, listing_workspace.path());
            let task = plan.plan().tasks().first().expect("the unit task");
            let input = execution_input(&plan, task.id()).expect("the input must build");
            let missing = listing_workspace.path().join("missing-workspace");
            let workspace =
                AbsolutePath::parse(missing.to_str().expect("the missing path must be UTF-8"))
                    .expect("the missing path must parse");

            let result = input.run(&executor, &workspace, &Cancellation::new());

            assert!(
                matches!(
                    &result,
                    Err(MutationError::Process {
                        source: ProcessError::GeneratedArtifactSpawn { .. },
                    })
                ),
                "unexpected execution result: {result:?}"
            );
        }

        #[test]
        fn refuses_a_selection_proven_for_an_unrequested_target() {
            let requested = vec![target("double_until")];
            let proven = vec![target("double_until"), target("untouched")];

            let error = plan_mutation(
                &requested,
                &contracts(&requested),
                &mutation_versions(),
                selections(&proven),
                jobs(),
                false,
            )
            .expect_err("a foreign target proof must refuse");

            assert_eq!(error.class(), FailureClass::Internal);
            assert!(
                error.to_string().contains("was proven but not requested"),
                "unexpected rendering: {error}"
            );
            assert!(error.source().is_none());
        }

        #[test]
        fn classifies_empty_and_unrequested_selections() {
            assert_eq!(
                MutationError::EmptySelection.class(),
                FailureClass::Contract
            );
            assert_eq!(
                MutationError::UnrequestedTarget {
                    qualified: "foreign".to_owned(),
                }
                .class(),
                FailureClass::Discovery
            );
        }

        #[test]
        fn refuses_a_requested_target_without_a_proof() {
            let requested = vec![target("double_until"), target("untouched")];
            let proven = vec![target("double_until")];

            let error = plan_mutation(
                &requested,
                &contracts(&requested),
                &mutation_versions(),
                selections(&proven),
                jobs(),
                false,
            )
            .expect_err("a missing target proof must refuse");

            assert!(
                error.to_string().contains("was requested without a proof"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_a_proven_target_without_contracts() {
            let requested = vec![target("double_until")];

            let error = plan_mutation(
                &requested,
                &contracts(&[]),
                &mutation_versions(),
                selections(&requested),
                jobs(),
                false,
            )
            .expect_err("a missing contract must refuse");

            assert!(
                error
                    .to_string()
                    .contains("reached planning with no mapped contracts"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_a_tool_table_without_the_runner() {
            let requested = vec![target("double_until")];
            let tools = probes(&[
                (ToolName::Rustc, "rustc 1.98.1 (48a229cea 2026-09-01)"),
                (ToolName::CargoMutants, "cargo-mutants 27.1.0"),
            ]);

            let error = plan_mutation(
                &requested,
                &contracts(&requested),
                &tools,
                selections(&requested),
                jobs(),
                false,
            )
            .expect_err("an absent runner must refuse");

            assert_eq!(error.class(), FailureClass::Tooling);
        }

        #[test]
        fn refuses_a_tool_table_without_the_mutation_probe() {
            let requested = vec![target("double_until")];
            let tools = probes(&[
                (ToolName::Rustc, "rustc 1.98.1 (48a229cea 2026-09-01)"),
                (
                    ToolName::CargoNextest,
                    "cargo-nextest 0.9.122 (14513ce84 2026-01-14)",
                ),
            ]);

            let error = plan_mutation(
                &requested,
                &contracts(&requested),
                &tools,
                selections(&requested),
                jobs(),
                false,
            )
            .expect_err("an absent mutation probe must refuse");

            assert_eq!(error.class(), FailureClass::Tooling);
        }

        #[test]
        fn refuses_unit_contracts_spanning_packages() {
            let requested_target = target("double_until");
            let mapped = mapped_pair(
                &requested_target,
                &requested_target,
                &["alpha", "beta"],
                &requested_target,
                &["alpha"],
            );
            let requested = vec![requested_target];

            let error = plan_mutation(
                &requested,
                &mapped,
                &mutation_versions(),
                selections(&requested),
                jobs(),
                false,
            )
            .expect_err("a mixed-package unit selection must refuse");

            assert_eq!(error.class(), FailureClass::Contract);
        }

        #[test]
        fn refuses_property_contracts_spanning_packages() {
            let requested_target = target("double_until");
            let mapped = mapped_pair(
                &requested_target,
                &requested_target,
                &["alpha"],
                &requested_target,
                &["alpha", "beta"],
            );
            let requested = vec![requested_target];

            let error = plan_mutation(
                &requested,
                &mapped,
                &mutation_versions(),
                selections(&requested),
                jobs(),
                false,
            )
            .expect_err("a mixed-package property selection must refuse");

            assert_eq!(error.class(), FailureClass::Contract);
        }

        #[test]
        fn refuses_a_foreign_unit_contract() {
            let requested_target = target("double_until");
            let foreign = target("untouched");
            let mapped = mapped_pair(
                &requested_target,
                &foreign,
                &["alpha"],
                &requested_target,
                &["alpha"],
            );
            let requested = vec![requested_target];

            let error = plan_mutation(
                &requested,
                &mapped,
                &mutation_versions(),
                selections(&requested),
                jobs(),
                false,
            )
            .expect_err("a foreign unit contract must refuse");

            assert_eq!(error.class(), FailureClass::Internal);
        }

        #[test]
        fn refuses_a_foreign_property_contract() {
            let requested_target = target("double_until");
            let foreign = target("untouched");
            let mapped = mapped_pair(
                &requested_target,
                &requested_target,
                &["alpha"],
                &foreign,
                &["alpha"],
            );
            let requested = vec![requested_target];

            let error = plan_mutation(
                &requested,
                &mapped,
                &mutation_versions(),
                selections(&requested),
                jobs(),
                false,
            )
            .expect_err("a foreign property contract must refuse");

            assert_eq!(error.class(), FailureClass::Internal);
        }

        #[test]
        fn refuses_duplicate_targets_that_would_share_output_roots() {
            let requested = target("double_until");
            let targets = vec![requested.clone(), requested.clone()];
            let proven = vec![requested];

            let error = plan_mutation(
                &targets,
                &contracts(&proven),
                &mutation_versions(),
                selections(&proven),
                jobs(),
                false,
            )
            .expect_err("duplicate targets must not share roots");

            assert_eq!(error.class(), FailureClass::Internal);
        }

        #[cfg(unix)]
        pub(in crate::adapters::mutation) fn exercise_terminal(reverse: bool) {
            let completed = || {
                seals_completed_evidence_behind_its_planned_task();
                projects_a_sealed_failure_without_consuming_its_evidence();
                projects_unviable_evidence_without_consuming_raw_execution();
            };
            if reverse {
                seals_an_empty_proof_without_starting_a_child();
                completed();
            } else {
                completed();
                seals_an_empty_proof_without_starting_a_child();
            }
        }

        #[cfg(unix)]
        pub(in crate::adapters::mutation) fn exercise_human(reverse: bool) {
            if reverse {
                seals_empty_classes_without_minting_task_paths();
                renders_completed_findings_in_canonical_order();
            } else {
                renders_completed_findings_in_canonical_order();
                seals_empty_classes_without_minting_task_paths();
            }
        }

        #[cfg(unix)]
        pub(in crate::adapters::mutation) fn exercise_require_executor(reverse: bool) {
            requires_the_executor_to_own_each_retained_listing_artifact();
            exercise_empty_selection_ownership(reverse);
        }

        #[cfg(unix)]
        fn exercise_empty_selection_ownership(reverse: bool) {
            let fake = super::Fake::new("[]");
            let targets = [target("double_until"), target("untouched")];
            let git = super::Captured;
            let snapshot = TreeSources::new(&git, super::tree(), super::tree());
            let selections = super::super::acquire_selections_with(
                &fake,
                Path::new("/workspace"),
                &targets,
                &snapshot,
                &super::configuration(),
            )
            .expect("the complete empty inventory must acquire");
            assert!(matches!(&selections.source.proof, SelectionProof::Empty));
            assert_eq!(selections.targets.len(), targets.len());
            assert!(
                selections
                    .targets
                    .iter()
                    .all(|target| target.proof().is_none())
            );
            let requests_before = fake.requests.borrow().clone();
            assert_eq!(requests_before.len(), 1);
            let bytes_before = fake.executor.used_bytes();
            let initial = selections.source.attributed().listing().request();
            let reopened = ProcessArtifactExecutor::new(
                initial.stdout().root().clone(),
                fake.executor.aggregate_limit(),
            )
            .expect("the initial artifact's physical root must reopen");
            let foreign = reopened.request(
                initial.child().clone(),
                initial.stdout().relative().clone(),
                initial.limit(),
            );
            let mut rebound = selections.clone();
            rebound.source.attributed.listing.artifact.path = foreign.stdout().clone();
            let refused = MutationError::ArtifactPath {
                detail: "mutation listing artifact mutation/listings/initial.json belongs to another executor instance".to_owned(),
            };
            let mut cases = [
                (&selections, &fake.executor, Ok(())),
                (&selections, &reopened, Err(refused.clone())),
                (&rebound, &fake.executor, Err(refused)),
                (&rebound, &reopened, Ok(())),
            ];
            if reverse {
                cases.reverse();
            }

            for (selection, executor, expected) in cases {
                assert_eq!(selection.require_executor(executor), expected);
            }

            assert_eq!(*fake.requests.borrow(), requests_before);
            assert_eq!(fake.executor.used_bytes(), bytes_before);
            assert_eq!(reopened.used_bytes(), 0);
            assert_eq!(
                fs::read(initial.stdout().path())
                    .expect("the initial inventory must remain readable"),
                b"[]",
            );
        }
    }
}

#[cfg(test)]
/// Generated cargo-mutants listing contracts, grouped by public function.
mod proptests {
    mod completed_listing_refusal {
        mod partial_eq {
            #[expect(
                clippy::expect_used,
                clippy::panic,
                reason = "the fixture input is fixed and rejects foreign completed evidence"
            )]
            mod eq {
                use crate::adapters::mutation::tests::{Fake, configuration};
                use crate::adapters::mutation::{
                    CompletedListingRefusal, Error as MutationError, ListingKind, list_with,
                };
                use crate::process::ArtifactRequest;
                use proptest::prelude::*;
                use std::path::Path;

                fn completed_parse_failure() -> CompletedListingRefusal {
                    let error =
                        list_with(&Fake::new("{"), Path::new("/workspace"), &configuration())
                            .expect_err("the malformed completed listing must refuse");
                    let MutationError::CompletedListing { failure } = error else {
                        panic!("the parse refusal must retain completed listing evidence");
                    };
                    failure
                }

                fn failure_with_detail(detail: &str) -> CompletedListingRefusal {
                    let mut failure = completed_parse_failure();
                    *failure.source = MutationError::Parse {
                        detail: detail.to_owned(),
                    };
                    failure
                }

                proptest! {
                    #[test]
                    fn preserves_reflexivity_for_every_generated_source(detail in "[a-z]{1,16}") {
                        let failure = failure_with_detail(&detail);

                        prop_assert_eq!(&failure, &failure.clone());
                    }

                    #[test]
                    fn distinguishes_the_phase_for_every_generated_source(
                        detail in "[a-z]{1,16}",
                    ) {
                        let failure = failure_with_detail(&detail);

                        let mut changed_kind = failure.clone();
                        changed_kind.kind = ListingKind::Global;

                        prop_assert_ne!(&failure, &changed_kind);
                    }

                    #[test]
                    fn distinguishes_every_generated_request_directory(
                        segment in "[a-z]{1,8}",
                    ) {
                        let failure = completed_parse_failure();

                        let mut changed_request = failure.clone();
                        let mut child = failure.request().child().clone();
                        child.directory = child.directory.join(segment);
                        *changed_request.request = ArtifactRequest::new(
                            child,
                            failure.request().stdout().clone(),
                            failure.request().limit(),
                        );

                        prop_assert_ne!(&failure, &changed_request);
                    }

                    #[test]
                    fn distinguishes_every_generated_source(detail in "[a-z]{1,16}") {
                        let failure = completed_parse_failure();

                        let mut changed_source = failure.clone();
                        *changed_source.source = MutationError::Parse {
                            detail: format!("{} {detail}", failure.source()),
                        };

                        prop_assert_ne!(&failure, &changed_source);
                    }

                    #[test]
                    fn distinguishes_result_identity_for_every_generated_source(
                        detail in "[a-z]{1,16}",
                    ) {
                        let failure = failure_with_detail(&detail);

                        let mut changed_result = failure.clone();
                        changed_result.result = completed_parse_failure().result;

                        prop_assert_ne!(&failure, &changed_result);
                    }
                }
            }
        }
    }

    mod listing_cancellation {
        mod partial_eq {
            mod eq {
                use crate::adapters::mutation::tests::cancelled_listing;
                use crate::adapters::mutation::{ListingCancellationCause, ListingKind};
                use proptest::prelude::*;
                use proptest::sample::select;

                fn causes() -> impl Strategy<Value = ListingCancellationCause> {
                    select(vec![
                        ListingCancellationCause::FailFast,
                        ListingCancellationCause::Interrupt,
                        ListingCancellationCause::Poisoned,
                    ])
                }

                fn other_cause(cause: ListingCancellationCause) -> ListingCancellationCause {
                    match cause {
                        ListingCancellationCause::FailFast => ListingCancellationCause::Interrupt,
                        ListingCancellationCause::Interrupt
                        | ListingCancellationCause::Poisoned => ListingCancellationCause::FailFast,
                    }
                }

                proptest! {
                    #![proptest_config(ProptestConfig::with_cases(16))]

                    #[test]
                    fn preserves_reflexivity_for_every_cause(expected in causes()) {
                        let failure = cancelled_listing(expected);

                        prop_assert_eq!(&failure, &failure.clone());
                    }

                    #[test]
                    fn distinguishes_the_phase_for_every_cause(expected in causes()) {
                        let failure = cancelled_listing(expected);

                        let mut changed_kind = failure.clone();
                        changed_kind.kind = ListingKind::Global;

                        prop_assert_ne!(&failure, &changed_kind);
                    }

                    #[test]
                    fn distinguishes_every_generated_cause(expected in causes()) {
                        let failure = cancelled_listing(expected);

                        let mut changed_cause = failure.clone();
                        changed_cause.cause = other_cause(expected);

                        prop_assert_ne!(&failure, &changed_cause);
                    }

                    #[test]
                    fn distinguishes_every_generated_evidence_identity(expected in causes()) {
                        let failure = cancelled_listing(expected);

                        let mut changed_evidence = failure.clone();
                        changed_evidence.evidence = cancelled_listing(expected).evidence;

                        prop_assert_ne!(&failure, &changed_evidence);
                    }
                }
            }
        }
    }

    #[cfg(unix)]
    mod process_artifact_executor {
        mod listing_executor {
            #[expect(
                clippy::expect_used,
                reason = "generated paths and positive limits are valid by construction"
            )]
            mod listing_request {
                use crate::adapters::mutation::ListingExecutor as _;
                use crate::adapters::mutation::tests::artifact_executor;
                use crate::model::repository::RepositoryPath;
                use crate::process::{ChildRequest, StdoutCapture};
                use core::num::NonZeroU64;
                use proptest::prelude::*;
                use std::path::PathBuf;

                fn positive_limits() -> impl Strategy<Value = u64> {
                    prop_oneof![Just(1), Just(u64::MAX), 1..=u64::MAX]
                }

                proptest! {
                    #[test]
                    fn binds_every_generated_request_to_the_executor(
                        leaf in "[a-z][a-z0-9]{0,8}\\.json",
                        limit in positive_limits(),
                        foreign_name in "[A-Z]{1,8}",
                        foreign_value in "[a-z]{0,8}",
                    ) {
                        let (directory, executor) = artifact_executor(u64::MAX);
                        let relative = RepositoryPath::parse(&leaf)
                            .expect("the artifact path must parse");
                        let child = ChildRequest {
                            program: "cargo".to_owned(),
                            arguments: vec!["mutants".to_owned()],
                            directory: PathBuf::from("/workspace"),
                            environment: vec![(foreign_name, foreign_value)],
                            stdout_capture: StdoutCapture::Diagnostic,
                        };
                        let local_limit = NonZeroU64::new(limit)
                            .expect("the generated limit must be non-zero");

                        let request = executor.listing_request(
                            child.clone(),
                            relative.clone(),
                            local_limit,
                        );

                        let mut expected_child = child;
                        expected_child.environment = vec![
                            (
                                "CARGO_TARGET_DIR".to_owned(),
                                directory.path().join("target").to_string_lossy().into_owned(),
                            ),
                            (
                                "CARGO_BUILD_BUILD_DIR".to_owned(),
                                directory.path().join("target").to_string_lossy().into_owned(),
                            ),
                            (
                                "CARGO_RESOLVER_LOCKFILE_PATH".to_owned(),
                                directory.path().join("Cargo.lock").to_string_lossy().into_owned(),
                            ),
                        ];
                        let expected = executor.request(expected_child, relative, local_limit);

                        prop_assert_eq!(request, expected);
                    }
                }
            }

            #[expect(
                clippy::expect_used,
                reason = "generated positive limits are valid by construction"
            )]
            mod listing_aggregate_limit {
                use crate::adapters::mutation::ListingExecutor as _;
                use crate::adapters::mutation::tests::artifact_executor;
                use core::num::NonZeroU64;
                use proptest::prelude::*;

                fn positive_limits() -> impl Strategy<Value = u64> {
                    prop_oneof![Just(1), Just(u64::MAX), 1..=u64::MAX]
                }

                proptest! {
                    #[test]
                    fn returns_every_generated_executor_limit(limit in positive_limits()) {
                        let (_directory, executor) = artifact_executor(limit);

                        let result = executor.listing_aggregate_limit();
                        let expected = NonZeroU64::new(limit)
                            .expect("the generated limit must be non-zero");

                        prop_assert_eq!(result, expected);
                    }
                }
            }

            #[expect(
                clippy::expect_used,
                reason = "generated paths, payloads, and positive limits are valid by construction"
            )]
            mod execute_listing_cancellable {
                use crate::adapters::mutation::ListingExecutor as _;
                use crate::adapters::mutation::tests::artifact_executor;
                use crate::model::repository::RepositoryPath;
                use crate::process::{
                    Cancellation, ChildExecution, ChildRequest, Completion, StdoutCapture,
                };
                use core::num::NonZeroU64;
                use proptest::prelude::*;
                use std::fs;

                proptest! {
                    #![proptest_config(ProptestConfig::with_cases(16))]

                    #[test]
                    fn preserves_every_generated_completed_artifact(
                        leaf in "[a-z][a-z0-9]{0,8}\\.json",
                        payload in "[a-z]{1,16}",
                    ) {
                        let (directory, executor) = artifact_executor(16);
                        let relative = RepositoryPath::parse(&leaf)
                            .expect("the artifact path must parse");
                        let child = ChildRequest {
                            program: "/usr/bin/printf".to_owned(),
                            arguments: vec!["%s".to_owned(), payload.clone()],
                            directory: directory.path().to_path_buf(),
                            environment: Vec::new(),
                            stdout_capture: StdoutCapture::Diagnostic,
                        };
                        let request = executor.request(
                            child,
                            relative,
                            NonZeroU64::new(16).expect("16 is non-zero"),
                        );
                        let expected_bytes = u64::try_from(payload.len())
                            .expect("the payload length must fit");

                        let outcome = executor
                            .execute_listing_cancellable(&request, &Cancellation::new())
                            .map(|execution| match execution {
                                ChildExecution::Completed(result) => Some((
                                    result.child().completion,
                                    result.stdout().total_bytes(),
                                )),
                                ChildExecution::Cancelled(_evidence) => None,
                            })
                            .map_err(|error| error.to_string());
                        let state = (
                            executor.used_bytes(),
                            fs::read(directory.path().join(leaf))
                                .map_err(|error| error.to_string()),
                        );

                        prop_assert_eq!(outcome, Ok(Some((Completion::Succeeded, expected_bytes))));
                        prop_assert_eq!(state, (expected_bytes, Ok(payload.into_bytes())));
                    }
                }
            }

            #[expect(
                clippy::expect_used,
                reason = "filesystem fixtures must fail rather than discard unexpected states"
            )]
            mod write_projection {
                use crate::adapters::mutation::ListingExecutor as _;
                use crate::adapters::mutation::tests::artifact_executor;
                use crate::model::repository::RepositoryPath;
                use crate::process::ArtifactCause;
                use core::num::NonZeroU64;
                use proptest::prelude::*;
                use std::fs;

                const MAX_BYTES: usize = 256;

                proptest! {
                    #[test]
                    fn forwards_generated_paths_and_documents(
                        leaf in "[a-z][a-z0-9]{0,8}\\.diff",
                        document in prop::collection::vec(any::<u8>(), 0..MAX_BYTES),
                    ) {
                        let (directory, executor) = artifact_executor(256);
                        let relative = RepositoryPath::parse(&leaf).expect("the projection path must parse");
                        let expected_path = directory.path().join(leaf);
                        let total = u64::try_from(document.len()).expect("the document size must fit");
                        let limit = NonZeroU64::new(total.max(1)).expect("the local limit must be non-zero");

                        let result = executor.write_projection(relative.clone(), &document, limit);

                        prop_assert_eq!(
                            result.map(|path| (path.relative().clone(), path.path().to_path_buf())),
                            Ok((relative, expected_path.clone()))
                        );
                        prop_assert_eq!(fs::read(expected_path).expect("the input must be readable"), document);
                        prop_assert_eq!(executor.used_bytes(), total);
                    }

                    #[test]
                    fn propagates_generated_local_limit_refusals(
                        limit in 1..u64::from(u8::MAX),
                        byte in any::<u8>(),
                    ) {
                        let (directory, executor) = artifact_executor(256);
                        let relative = RepositoryPath::parse("projection.diff").expect("the projection path must parse");
                        let total = limit.checked_add(1).expect("the document size must fit");
                        let document = vec![byte; usize::try_from(total).expect("the document size must fit")];
                        let local = NonZeroU64::new(limit).expect("the local limit must be non-zero");

                        let result = executor.write_projection(relative, &document, local);

                        prop_assert_eq!(result, Err(ArtifactCause::Limit { limit, observed: Some(total) }));
                        prop_assert_eq!(executor.used_bytes(), 0);
                        prop_assert!(!directory.path().join("projection.diff").exists());
                    }
                }
            }
        }
    }

    mod attributed_listing {
        mod candidates {
            use crate::adapters::mutation::tests::attributed_listing::candidates::fixture;
            use proptest::prelude::*;

            const MAX_CANDIDATES: usize = 4;

            proptest! {
                #[test]
                fn preserves_complete_generated_pairs_and_their_reported_order(
                    suffixes in prop::collection::vec("[a-z][a-z0-9]{0,8}", 0..=MAX_CANDIDATES),
                    reverse in any::<bool>(),
                ) {
                    let (attributed, expected) = fixture(&suffixes, reverse);

                    let result = attributed.candidates().map(|(target, candidate)| (target.clone(), candidate.clone())).collect::<Vec<_>>();

                    prop_assert_eq!(result, expected);
                }
            }
        }
    }

    mod error {
        mod class {
            use crate::adapters::mutation::tests::error::class::exercise;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn classifies_every_generated_projection_refusal(detail in any::<String>()) {
                    exercise(&detail);
                }
            }
        }

        mod fmt {
            mod display {
                mod fmt {
                    use crate::adapters::mutation::tests::error::fmt::display::fmt::exercise;
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn renders_every_generated_projection_detail(detail in any::<String>()) {
                            exercise(&detail);
                        }
                    }
                }
            }
        }

        #[expect(
            clippy::module_inception,
            reason = "the contract path mirrors the exact Rust source identity"
        )]
        mod error {
            #[expect(
                clippy::module_inception,
                reason = "the contract path mirrors the exact Rust source identity"
            )]
            mod error {
                mod source {
                    use crate::adapters::mutation::tests::error::error::error::source::exercise;
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn retains_every_generated_projection_source(detail in any::<String>()) {
                            exercise(&detail);
                        }
                    }
                }
            }
        }
    }

    #[cfg(unix)]
    mod mutation_runner {
        mod execute_with_cancellation {
            use crate::adapters::mutation::MutationRunner;
            use crate::adapters::mutation::tests::mutation_runner::execute_with_cancellation::exercise;
            use crate::adapters::mutation::tests::plan_mutation::exercise_accounting;
            use crate::adapters::mutation::tests::run_mutation_task::{
                arrange_existing_parent, arrange_failed_child, arrange_private_worker,
                completed_outcomes, dependency_fixture, existing_private_frames, failed_outcomes,
            };
            use crate::dependency_seed::Artifacts;
            use crate::model::task::{MutationApplicability, TerminalState, Withheld};
            use crate::plan::task_root_name;
            use crate::process::Cancellation;
            use proptest::collection::vec;
            use proptest::prelude::*;
            use std::collections::BTreeSet;
            use std::ffi::OsString;
            use std::fs;
            use std::io::ErrorKind;

            // Each leaf generates 1..32 payload bytes with cap 4.
            proptest! {
                #![proptest_config(ProptestConfig::with_cases(4))]
                #[test]
                #[expect(clippy::expect_used, reason = "the property owns exact arranged filesystem and mutation-driver observations")]
                fn preserves_retains_mutation_evidence_and_private_dependency_writes(payload in vec(any::<u8>(), 1..32)) {
                    let mut fixture = dependency_fixture("double_until", &payload);
                    arrange_private_worker(&mut fixture, &payload);
                    fixture.expected_owned_names.extend(
                        fixture
                            .plan
                            .plan()
                            .tasks()
                            .iter()
                            .map(|task| OsString::from(task_root_name(task.id()))),
                    );
                    let expected_tasks = fixture
                        .plan
                        .plan()
                        .tasks()
                        .iter()
                        .map(|task| task.id().clone())
                        .collect::<Vec<_>>();
                    let expected = completed_outcomes(&fixture.plan, fixture.owned.path(), &fixture.cargo_stderr);
                    let runner = MutationRunner::new(
                        fixture.plan,
                        fixture.executor,
                        Artifacts::new(
                            fixture.donor.path().to_path_buf(),
                            fixture.workspace.path().to_path_buf(),
                            vec![fixture.immutable.path().to_path_buf()],
                        ),
                    )
                    .expect("complete invocation authority");

                    let run = runner
                        .execute_with_cancellation(&Cancellation::new())
                        .expect("every admitted task must complete");

                    prop_assert_eq!(
                        run.outcomes()
                            .iter()
                            .map(|outcome| (outcome.task.id().clone(), outcome.state.clone()))
                            .collect::<Vec<_>>(),
                        expected
                    );
                    let actual_analysis_tasks = run.analyses()
                            .iter()
                            .map(|analysis| analysis.task().clone())
                            .collect::<Vec<_>>();
                    prop_assert_eq!(&actual_analysis_tasks, &expected_tasks);
                    for task in &expected_tasks {
                        let target = fixture
                            .owned
                            .path()
                            .join(task_root_name(task))
                            .join("target");
                        prop_assert!(
                            fs::symlink_metadata(target.join("debug/deps/libdependency-000000000000abcd.rlib"))
                                .expect("private dependency kind")
                                .is_file()
                        );
                        prop_assert_eq!(
                            fs::read(target.join("debug/deps/libdependency-000000000000abcd.rlib"))
                                .expect("private worker bytes"),
                            [payload.as_slice(), b"worker"].concat()
                        );
                        let actual_dependency_bytes = fs::read(&fixture.donor_file)
                                .expect("unchanged donor");
                        prop_assert_eq!(actual_dependency_bytes.as_slice(), payload.as_slice());
                    }
                    prop_assert_eq!(
                        fs::read(fixture.workspace.path().join(".cargo/outcome-runs")).expect("child ledger"),
                        b"run\nrun\n"
                    );
                    for (path, bytes) in &fixture.frame_files {
                        prop_assert!(
                            fs::symlink_metadata(path)
                                .expect("frame file kind")
                                .is_file()
                        );
                        prop_assert_eq!(&fs::read(path).expect("frame file bytes"), bytes);
                    }
                    for (path, names) in &fixture.frame_directories {
                        prop_assert!(
                            fs::symlink_metadata(path)
                                .expect("frame directory kind")
                                .is_dir()
                        );
                        prop_assert_eq!(
                            &fs::read_dir(path)
                                .expect("frame directory")
                                .map(|entry| entry.expect("entry").file_name())
                                .collect::<BTreeSet<_>>(),
                            names
                        );
                    }
                    prop_assert_eq!(
                        fs::read_dir(fixture.owned.path())
                            .expect("owned parent")
                            .map(|entry| entry.expect("entry").file_name())
                            .collect::<BTreeSet<_>>(),
                        fixture.expected_owned_names
                    );
                }
                #[test]
                #[expect(clippy::expect_used, reason = "the property owns exact arranged filesystem and mutation-driver observations")]
                fn preserves_retains_mutation_evidence_with_a_missing_dependency_donor(payload in vec(any::<u8>(), 1..32)) {
                    let mut fixture = dependency_fixture("double_until", &payload);
                    fixture.expected_owned_names.extend(
                        fixture
                            .plan
                            .plan()
                            .tasks()
                            .iter()
                            .map(|task| OsString::from(task_root_name(task.id()))),
                    );
                    let expected_tasks = fixture
                        .plan
                        .plan()
                        .tasks()
                        .iter()
                        .map(|task| task.id().clone())
                        .collect::<Vec<_>>();
                    let expected = completed_outcomes(&fixture.plan, fixture.owned.path(), &fixture.cargo_stderr);
                    let runner = MutationRunner::new(fixture.plan, fixture.executor, Artifacts::new(fixture.owned.path().join("missing-dependency-donor"), fixture.workspace.path().to_path_buf(), vec![fixture.immutable.path().to_path_buf()]))
                        .expect("complete invocation authority");

                    let run = runner
                        .execute_with_cancellation(&Cancellation::new())
                        .expect("every admitted task must complete");

                    prop_assert_eq!(
                        run.outcomes()
                            .iter()
                            .map(|outcome| (outcome.task.id().clone(), outcome.state.clone()))
                            .collect::<Vec<_>>(),
                        expected
                    );
                    let actual_analysis_tasks = run.analyses()
                            .iter()
                            .map(|analysis| analysis.task().clone())
                            .collect::<Vec<_>>();
                    prop_assert_eq!(&actual_analysis_tasks, &expected_tasks);
                    for task in &expected_tasks {
                        prop_assert_eq!(
                            fs::symlink_metadata(
                                fixture
                                    .owned
                                    .path()
                                    .join(task_root_name(task))
                                    .join("target/debug/deps/libdependency-000000000000abcd.rlib")
                            )
                            .expect_err("cold fallback does not fabricate a dependency")
                            .kind(),
                            ErrorKind::NotFound
                        );
                    }
                    prop_assert_eq!(
                        fs::read(fixture.workspace.path().join(".cargo/outcome-runs")).expect("child ledger"),
                        b"run\nrun\n"
                    );
                    for (path, bytes) in &fixture.frame_files {
                        prop_assert!(
                            fs::symlink_metadata(path)
                                .expect("frame file kind")
                                .is_file()
                        );
                        prop_assert_eq!(&fs::read(path).expect("frame file bytes"), bytes);
                    }
                    for (path, names) in &fixture.frame_directories {
                        prop_assert!(
                            fs::symlink_metadata(path)
                                .expect("frame directory kind")
                                .is_dir()
                        );
                        prop_assert_eq!(
                            &fs::read_dir(path)
                                .expect("frame directory")
                                .map(|entry| entry.expect("entry").file_name())
                                .collect::<BTreeSet<_>>(),
                            names
                        );
                    }
                    prop_assert_eq!(
                        fs::read_dir(fixture.owned.path())
                            .expect("owned parent")
                            .map(|entry| entry.expect("entry").file_name())
                            .collect::<BTreeSet<_>>(),
                        fixture.expected_owned_names
                    );
                }
                #[test]
                #[expect(clippy::expect_used, reason = "the property owns exact arranged filesystem and mutation-driver observations")]
                fn preserves_retains_empty_mutation_evidence_without_a_task_parent(payload in vec(any::<u8>(), 1..32)) {
                    let fixture = dependency_fixture("untouched", &payload);
                    let expected_tasks = fixture
                        .plan
                        .plan()
                        .tasks()
                        .iter()
                        .map(|task| task.id().clone())
                        .collect::<Vec<_>>();
                    let expected = expected_tasks
                        .iter()
                        .map(|task| {
                            (
                                task.clone(),
                                TerminalState::NotApplicable {
                                    reason: MutationApplicability::NoGeneratedMutants,
                                },
                            )
                        })
                        .collect::<Vec<_>>();
                    let runner = MutationRunner::new(
                        fixture.plan,
                        fixture.executor,
                        Artifacts::new(
                            fixture.donor.path().to_path_buf(),
                            fixture.workspace.path().to_path_buf(),
                            vec![fixture.immutable.path().to_path_buf()],
                        ),
                    )
                    .expect("complete invocation authority");

                    let run = runner
                        .execute_with_cancellation(&Cancellation::new())
                        .expect("every admitted task must complete");

                    prop_assert_eq!(
                        run.outcomes()
                            .iter()
                            .map(|outcome| (outcome.task.id().clone(), outcome.state.clone()))
                            .collect::<Vec<_>>(),
                        expected
                    );
                    let actual_analysis_tasks = run.analyses()
                            .iter()
                            .map(|analysis| analysis.task().clone())
                            .collect::<Vec<_>>();
                    prop_assert_eq!(&actual_analysis_tasks, &expected_tasks);
                    for task in &expected_tasks {
                        prop_assert_eq!(
                            fs::symlink_metadata(fixture.owned.path().join(task_root_name(task)))
                                .expect_err("empty projection creates no task parent")
                                .kind(),
                            ErrorKind::NotFound
                        );
                    }
                    prop_assert_eq!(
                        fs::symlink_metadata(fixture.workspace.path().join(".cargo/outcome-runs"))
                            .expect_err("empty projection starts no child")
                            .kind(),
                        ErrorKind::NotFound
                    );
                    for (path, bytes) in &fixture.frame_files {
                        prop_assert!(
                            fs::symlink_metadata(path)
                                .expect("frame file kind")
                                .is_file()
                        );
                        prop_assert_eq!(&fs::read(path).expect("frame file bytes"), bytes);
                    }
                    for (path, names) in &fixture.frame_directories {
                        prop_assert!(
                            fs::symlink_metadata(path)
                                .expect("frame directory kind")
                                .is_dir()
                        );
                        prop_assert_eq!(
                            &fs::read_dir(path)
                                .expect("frame directory")
                                .map(|entry| entry.expect("entry").file_name())
                                .collect::<BTreeSet<_>>(),
                            names
                        );
                    }
                    prop_assert_eq!(
                        fs::read_dir(fixture.owned.path())
                            .expect("owned parent")
                            .map(|entry| entry.expect("entry").file_name())
                            .collect::<BTreeSet<_>>(),
                        fixture.expected_owned_names
                    );
                }
                #[test]
                #[expect(clippy::expect_used, reason = "the property owns exact arranged filesystem and mutation-driver observations")]
                fn preserves_retains_mutation_evidence_after_dependency_copy_refusal(payload in vec(any::<u8>(), 1..32)) {
                    let mut fixture = dependency_fixture("double_until", &payload);
                    fixture.expected_owned_names.extend(
                        fixture
                            .plan
                            .plan()
                            .tasks()
                            .iter()
                            .map(|task| OsString::from(task_root_name(task.id()))),
                    );
                    let expected_tasks = fixture
                        .plan
                        .plan()
                        .tasks()
                        .iter()
                        .map(|task| task.id().clone())
                        .collect::<Vec<_>>();
                    let expected = completed_outcomes(&fixture.plan, fixture.owned.path(), &fixture.cargo_stderr);
                    let runner = MutationRunner::new(
                        fixture.plan,
                        fixture.executor,
                        Artifacts::new(
                            fixture.donor.path().join("missing"),
                            fixture.workspace.path().to_path_buf(),
                            vec![fixture.immutable.path().to_path_buf()],
                        ),
                    )
                    .expect("complete invocation authority");

                    let run = runner
                        .execute_with_cancellation(&Cancellation::new())
                        .expect("every admitted task must complete");

                    prop_assert_eq!(
                        run.outcomes()
                            .iter()
                            .map(|outcome| (outcome.task.id().clone(), outcome.state.clone()))
                            .collect::<Vec<_>>(),
                        expected
                    );
                    let actual_analysis_tasks = run.analyses()
                            .iter()
                            .map(|analysis| analysis.task().clone())
                            .collect::<Vec<_>>();
                    prop_assert_eq!(&actual_analysis_tasks, &expected_tasks);
                    for task in &expected_tasks {
                        prop_assert_eq!(
                            fs::symlink_metadata(
                                fixture
                                    .owned
                                    .path()
                                    .join(task_root_name(task))
                                    .join("target/debug/deps/libdependency-000000000000abcd.rlib")
                            )
                            .expect_err("cold fallback does not fabricate a dependency")
                            .kind(),
                            ErrorKind::NotFound
                        );
                    }
                    prop_assert_eq!(
                        fs::read(fixture.workspace.path().join(".cargo/outcome-runs")).expect("child ledger"),
                        b"run\nrun\n"
                    );
                    for (path, bytes) in &fixture.frame_files {
                        prop_assert!(
                            fs::symlink_metadata(path)
                                .expect("frame file kind")
                                .is_file()
                        );
                        prop_assert_eq!(&fs::read(path).expect("frame file bytes"), bytes);
                    }
                    for (path, names) in &fixture.frame_directories {
                        prop_assert!(
                            fs::symlink_metadata(path)
                                .expect("frame directory kind")
                                .is_dir()
                        );
                        prop_assert_eq!(
                            &fs::read_dir(path)
                                .expect("frame directory")
                                .map(|entry| entry.expect("entry").file_name())
                                .collect::<BTreeSet<_>>(),
                            names
                        );
                    }
                    prop_assert_eq!(
                        fs::read_dir(fixture.owned.path())
                            .expect("owned parent")
                            .map(|entry| entry.expect("entry").file_name())
                            .collect::<BTreeSet<_>>(),
                        fixture.expected_owned_names
                    );
                }
                #[test]
                #[expect(clippy::expect_used, reason = "the property owns exact arranged filesystem and mutation-driver observations")]
                fn preserves_withholds_mutation_before_dependency_copy(payload in vec(any::<u8>(), 1..32)) {
                    let fixture = dependency_fixture("double_until", payload.as_slice());
                    let expected_tasks = fixture.plan.plan().tasks().iter().map(|task| task.id().clone()).collect::<Vec<_>>();
                    let dependencies = Artifacts::new(fixture.donor.path().to_path_buf(), fixture.workspace.path().to_path_buf(), vec![fixture.immutable.path().to_path_buf()]);
                    let runner = MutationRunner::new(fixture.plan, fixture.executor, dependencies).expect("listing executor binds mutation run");
                    let cancellation = Cancellation::new();
                    cancellation.request();

                    let run = runner.execute_with_cancellation(&cancellation).expect("every admitted task has a terminal result");

                    prop_assert_eq!(run.outcomes().iter().map(|outcome| (outcome.task.id().clone(), outcome.state.clone())).collect::<Vec<_>>(), expected_tasks.iter().map(|task| (task.clone(), TerminalState::Withheld { reason: Withheld::Unstarted })).collect::<Vec<_>>());
                    prop_assert!(run.analyses().is_empty());
                    for task in &expected_tasks {
                        prop_assert_eq!(fs::symlink_metadata(fixture.owned.path().join(task_root_name(task))).expect_err("no task folder, marker, or copy").kind(), ErrorKind::NotFound);
                    }
                    prop_assert_eq!(fs::symlink_metadata(fixture.workspace.path().join(".cargo/outcome-runs")).expect_err("no child").kind(), ErrorKind::NotFound);
                    for (path, bytes) in &fixture.frame_files {
                        prop_assert!(
                            fs::symlink_metadata(path)
                                .expect("frame file kind")
                                .is_file()
                        );
                        prop_assert_eq!(&fs::read(path).expect("frame file bytes"), bytes);
                    }
                    for (path, names) in &fixture.frame_directories {
                        prop_assert!(
                            fs::symlink_metadata(path)
                                .expect("frame directory kind")
                                .is_dir()
                        );
                        prop_assert_eq!(
                            &fs::read_dir(path)
                                .expect("frame directory")
                                .map(|entry| entry.expect("entry").file_name())
                                .collect::<BTreeSet<_>>(),
                            names
                        );
                    }
                    prop_assert_eq!(
                        fs::read_dir(fixture.owned.path())
                            .expect("owned parent")
                            .map(|entry| entry.expect("entry").file_name())
                            .collect::<BTreeSet<_>>(),
                        fixture.expected_owned_names
                    );
                }
                #[test]
                #[expect(clippy::expect_used, reason = "the property owns exact arranged filesystem and mutation-driver observations")]
                fn preserves_retains_copied_dependencies_after_child_failure(payload in vec(any::<u8>(), 1..32)) {
                    let mut fixture = dependency_fixture("double_until", payload.as_slice());
                    arrange_failed_child(&mut fixture);
                    let expected_tasks = fixture.plan.plan().tasks().iter().map(|task| task.id().clone()).collect::<Vec<_>>();
                    fixture.expected_owned_names.extend(expected_tasks.iter().map(|task| OsString::from(task_root_name(task))));
                    let expected = failed_outcomes(&fixture.plan, fixture.owned.path(), &fixture.cargo_stderr);
                    let dependencies = Artifacts::new(fixture.donor.path().to_path_buf(), fixture.workspace.path().to_path_buf(), vec![fixture.immutable.path().to_path_buf()]);
                    let runner = MutationRunner::new(fixture.plan, fixture.executor, dependencies).expect("listing executor binds mutation run");
                    let cancellation = Cancellation::new();

                    let run = runner.execute_with_cancellation(&cancellation).expect("every admitted task has a terminal result");

                    prop_assert_eq!(run.outcomes().iter().map(|outcome| (outcome.task.id().clone(), outcome.state.clone())).collect::<Vec<_>>(), expected);
                    prop_assert!(run.analyses().is_empty());
                    for task in &expected_tasks {
                        let root = fixture.owned.path().join(task_root_name(task));
                        let private = root.join("target/debug/deps/libdependency-000000000000abcd.rlib");
                        prop_assert!(fs::symlink_metadata(&private).expect("private dependency kind").is_file());
                        let copied = fs::read(&private).expect("retained copied bytes");
                        prop_assert_eq!(copied.as_slice(), payload.as_slice());
                        prop_assert_eq!(fs::read(root.join("dependency-seed")).expect("retained zero byte marker"), b"");
                    }
                    prop_assert_eq!(fs::read(fixture.workspace.path().join(".cargo/outcome-runs")).expect("two actual children"), b"run\nrun\n");
                    for (path, bytes) in &fixture.frame_files {
                        prop_assert!(
                            fs::symlink_metadata(path)
                                .expect("frame file kind")
                                .is_file()
                        );
                        prop_assert_eq!(&fs::read(path).expect("frame file bytes"), bytes);
                    }
                    for (path, names) in &fixture.frame_directories {
                        prop_assert!(
                            fs::symlink_metadata(path)
                                .expect("frame directory kind")
                                .is_dir()
                        );
                        prop_assert_eq!(
                            &fs::read_dir(path)
                                .expect("frame directory")
                                .map(|entry| entry.expect("entry").file_name())
                                .collect::<BTreeSet<_>>(),
                            names
                        );
                    }
                    prop_assert_eq!(
                        fs::read_dir(fixture.owned.path())
                            .expect("owned parent")
                            .map(|entry| entry.expect("entry").file_name())
                            .collect::<BTreeSet<_>>(),
                        fixture.expected_owned_names
                    );
                }
                #[test]
                #[expect(clippy::expect_used, reason = "the property owns exact arranged filesystem and mutation-driver observations")]
                fn preserves_retains_existing_private_dependencies_during_public_execution(payload in vec(any::<u8>(), 1..32)) {
                    let mut fixture = dependency_fixture("double_until", payload.as_slice());
                    let expected_tasks = fixture.plan.plan().tasks().iter().map(|task| task.id().clone()).collect::<Vec<_>>();
                    let first = expected_tasks.first().expect("first arranged task");
                    arrange_existing_parent(&fixture, first, payload.as_slice());
                    fixture.expected_owned_names.extend(expected_tasks.iter().map(|task| OsString::from(task_root_name(task))));
                    let expected = completed_outcomes(&fixture.plan, fixture.owned.path(), &fixture.cargo_stderr);
                    let expected_private_frames = existing_private_frames(fixture.owned.path(), &expected_tasks, payload.as_slice());
                    let dependencies = Artifacts::new(fixture.donor.path().to_path_buf(), fixture.workspace.path().to_path_buf(), vec![fixture.immutable.path().to_path_buf()]);
                    let runner = MutationRunner::new(fixture.plan, fixture.executor, dependencies).expect("listing executor binds mutation run");
                    let cancellation = Cancellation::new();

                    let run = runner.execute_with_cancellation(&cancellation).expect("every admitted task has a terminal result");

                    prop_assert_eq!(run.outcomes().iter().map(|outcome| (outcome.task.id().clone(), outcome.state.clone())).collect::<Vec<_>>(), expected);
                    prop_assert_eq!(run.analyses().iter().map(|analysis| analysis.task().clone()).collect::<Vec<_>>(), expected_tasks.clone());
                    for (root, expected_bytes, marker_bytes) in &expected_private_frames {
                        let private = root.join("target/debug/deps/libdependency-000000000000abcd.rlib");
                        prop_assert!(fs::symlink_metadata(&private).expect("private dependency kind").is_file());
                        prop_assert_eq!(&fs::read(&private).expect("retained worker bytes"), expected_bytes);
                        prop_assert_eq!(&fs::read(root.join("dependency-seed")).expect("retained marker"), marker_bytes);
                    }
                    prop_assert_eq!(fs::read(fixture.workspace.path().join(".cargo/outcome-runs")).expect("two actual children"), b"run\nrun\n");
                    for (path, bytes) in &fixture.frame_files {
                        prop_assert!(
                            fs::symlink_metadata(path)
                                .expect("frame file kind")
                                .is_file()
                        );
                        prop_assert_eq!(&fs::read(path).expect("frame file bytes"), bytes);
                    }
                    for (path, names) in &fixture.frame_directories {
                        prop_assert!(
                            fs::symlink_metadata(path)
                                .expect("frame directory kind")
                                .is_dir()
                        );
                        prop_assert_eq!(
                            &fs::read_dir(path)
                                .expect("frame directory")
                                .map(|entry| entry.expect("entry").file_name())
                                .collect::<BTreeSet<_>>(),
                            names
                        );
                    }
                    prop_assert_eq!(
                        fs::read_dir(fixture.owned.path())
                            .expect("owned parent")
                            .map(|entry| entry.expect("entry").file_name())
                            .collect::<BTreeSet<_>>(),
                        fixture.expected_owned_names
                    );
                }
            }

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(2))]

                #[test]
                fn retains_accounting_and_timeout_advice_in_every_order(reverse in any::<bool>()) {
                    exercise_accounting(reverse);
                }

                #[test]
                fn preserves_every_execution_authority_in_every_order(reverse in any::<bool>()) {
                    exercise(reverse);
                }
            }
        }

        mod new {
            use crate::adapters::mutation::tests::mutation_runner::new::exercise;
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(2))]

                #[test]
                fn admits_every_case_in_every_generated_order(reverse in any::<bool>()) {
                    exercise(reverse);
                }
            }
        }
    }

    mod selection {
        mod global_proof {
            use crate::adapters::mutation::tests::selection::global_proof::exercise;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn distinguishes_every_proof_shape_in_every_generated_order(reverse in any::<bool>()) {
                    exercise(reverse);
                }
            }
        }

        mod global_regex {
            use crate::adapters::mutation::tests::selection::global_regex::exercise;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn distinguishes_every_regex_shape_in_every_generated_order(reverse in any::<bool>()) {
                    exercise(reverse);
                }
            }
        }
    }

    mod analysis {
        #[cfg(unix)]
        mod terminal {
            use crate::adapters::mutation::tests::plan_mutation::exercise_terminal;
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(2))]

                #[test]
                fn projects_every_analysis_shape_in_every_generated_order(reverse in any::<bool>()) {
                    exercise_terminal(reverse);
                }
            }
        }
    }

    mod task_report {
        #[cfg(unix)]
        mod human {
            use crate::adapters::mutation::tests::plan_mutation::exercise_human;
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(2))]

                #[test]
                fn renders_every_report_shape_in_every_generated_order(reverse in any::<bool>()) {
                    exercise_human(reverse);
                }
            }
        }
    }

    mod target_selections {
        #[cfg(unix)]
        mod require_executor {
            use crate::adapters::mutation::tests::plan_mutation::exercise_require_executor;
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(1))]

                #[test]
                fn binds_every_listing_to_its_generated_executor(reverse in any::<bool>()) {
                    exercise_require_executor(reverse);
                }
            }
        }
    }

    mod list {
        use crate::adapters::mutation::tests::list::{
            exercise_external_candidate_names, exercise_production_entry_refusal,
        };
        use proptest::prelude::*;

        const MIN_COPIES: usize = 1;
        const MAX_COPIES: usize = 4;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(2))]

            #[test]
            fn retains_every_external_candidate_name(
                name in ".{0,16}",
                copies in MIN_COPIES..=MAX_COPIES,
                reverse in any::<bool>(),
            ) {
                exercise_external_candidate_names(&name, copies, reverse);
                exercise_production_entry_refusal();
            }
        }
    }

    mod listing {
        mod partial_eq {
            mod eq {
                use crate::adapters::mutation::tests::list::exercise_listing_equality;
                use proptest::prelude::*;

                proptest! {
                    #![proptest_config(ProptestConfig::with_cases(2))]

                    #[test]
                    fn compares_every_generated_projection(
                        suffix in "[a-z][a-z0-9]{0,15}"
                    ) {
                        exercise_listing_equality(&suffix);
                    }
                }
            }
        }
    }

    mod acquire_selections {
        use crate::adapters::mutation::tests::{
            acquire_selections::{
                exercise_listing_refusals, exercise_workspace_and_empty_acquisition,
            },
            execution_request_at,
        };
        use proptest::prelude::*;
        use std::path::PathBuf;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(4))]

            #[test]
            fn carries_the_exact_aggregate_budget_through_every_generated_workspace(
                segment in "[a-z][a-z0-9]{0,7}"
            ) {
                let workspace = PathBuf::from(format!("/workspace/{segment}"));

                let observed = execution_request_at(&workspace);
                exercise_workspace_and_empty_acquisition();

                prop_assert!(observed.is_ok());
            }

            #[test]
            fn refuses_every_listing_boundary_in_every_order(reverse in any::<bool>()) {
                exercise_listing_refusals(reverse);
            }
        }
    }

    mod attribute {
        use crate::adapters::mutation::tests::{
            Captured, Missing, attribute::run_contract_scenarios, completed_initial_source, listed,
            target, target_with_span, tree,
        };
        use crate::adapters::mutation::{Error as MutationError, attribute};
        use crate::git::blob::TreeSources;
        use core::slice::from_ref;
        use proptest::prelude::*;
        use std::sync::Arc;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(1))]

            #[test]
            fn preserves_every_source_and_identity_boundary(_rotate in any::<bool>()) {
                run_contract_scenarios();
            }
        }

        proptest! {
            #[test]
            fn partitions_every_generated_target_relationship(
                related in any::<bool>(),
                matching_span in any::<bool>(),
                duplicate in any::<bool>(),
            ) {
                let git = Captured;
                let snapshot = TreeSources::new(&git, tree(), tree());
                let name = if related { "double_until" } else { "unrelated" };
                let requested = if matching_span {
                    target(name)
                } else {
                    target_with_span(name, 0, 1)
                };
                let mut targets = vec![requested.clone()];
                if duplicate {
                    targets.push(requested);
                }

                let listing = listed();
                let expected_request = listing.request().clone();
                let expected_result = Arc::clone(&listing.completed);
                let observed = attribute(listing, &targets, &snapshot)
                    .map(|attributed| attributed.candidates().len());

                if !related {
                    prop_assert_eq!(observed, Ok(0));
                } else if !matching_span {
                    if let Err(error) = observed {
                        let source = completed_initial_source(
                            &error,
                            &expected_request,
                            &expected_result,
                        );
                        prop_assert!(
                            matches!(source, MutationError::Unattributed { .. }),
                            "wrong-span refusal lost its source"
                        );
                    } else {
                        prop_assert!(false, "the generated wrong span was accepted");
                    }
                } else if duplicate {
                    if let Err(error) = observed {
                        let source = completed_initial_source(
                            &error,
                            &expected_request,
                            &expected_result,
                        );
                        prop_assert!(
                            matches!(source, MutationError::Ambiguous { .. }),
                            "ambiguous refusal lost its source"
                        );
                    } else {
                        prop_assert!(false, "the generated ambiguity was accepted");
                    }
                } else {
                    prop_assert_eq!(observed, Ok(1));
                }
            }

            #[test]
            fn refuses_every_generated_target_without_captured_source(
                name in "[a-z][a-z0-9_]{0,15}"
            ) {
                let git = Missing;
                let snapshot = TreeSources::new(&git, tree(), tree());
                let requested = target(&name);
                let listing = listed();
                let expected_request = listing.request().clone();
                let expected_result = Arc::clone(&listing.completed);

                let observed = attribute(listing, from_ref(&requested), &snapshot);
                if let Err(error) = observed {
                    let source = completed_initial_source(
                        &error,
                        &expected_request,
                        &expected_result,
                    );
                    prop_assert!(
                        matches!(source, MutationError::Source { .. }),
                        "missing-source refusal lost its source"
                    );
                } else {
                    prop_assert!(false, "the generated missing source was accepted");
                }
            }
        }
    }

    mod prove_selection {
        proptest! {
            #![proptest_config(ProptestConfig::with_cases(2))]

            #[test]
            fn preserves_generated_pinned_limit_boundaries_and_refusal_provenance(
                slack in Range::<u8> { start: 0, end: 8 },
                overage in Range::<u8> { start: 1, end: 8 },
            ) {
                exercise_accepted_projection_limit(slack);
                exercise_rejected_projection_limit(overage);
                exercise_later_hunk_limit(slack);
                exercise_later_file_limit(slack);
            }

            #[test]
            fn refuses_generated_reused_and_unwritable_global_inputs_without_a_child(
                segment in "[a-z][a-z0-9]{0,7}",
            ) {
                let directory = workspace(&segment);

                exercise_reused_global_projection(&directory);
                exercise_unwritable_global_projection(&directory);
            }
        }
        proptest! {
            #[test]
            fn renders_generated_overlapping_duplicate_and_reordered_span_unions(
                endpoints in vec((Range::<u8> { start: 0, end: 16 }, Range::<u8> { start: 0, end: 16 }), 1..9),
                reverse in any::<bool>(),
            ) {
                exercise_target_span_union(
                    &endpoints, reverse,
                );
            }

            #[test]
            fn renders_every_generated_contiguous_target_span(
                segment in "[a-z][a-z0-9]{0,7}",
                prefix_count in optional_line_count(),
                selected_count in nonempty_line_count(),
                suffix_count in optional_line_count(),
            ) {
                let directory = workspace(&segment);

                exercise_contiguous_target_span(
                    &directory, prefix_count, selected_count, suffix_count,
                );
            }
        }
        use crate::adapters::mutation::tests::prove_selection::{
            exercise_accepted_projection_limit, exercise_later_file_limit,
            exercise_later_hunk_limit, exercise_rejected_projection_limit,
            exercise_reused_global_projection, exercise_target_span_union,
            exercise_unwritable_global_projection,
        };
        use crate::adapters::mutation::tests::{
            duplicated_attributed_on, prove_selection::exercise_contiguous_target_span,
        };
        use core::ops::Range;
        use proptest::collection::vec;
        fn optional_line_count() -> impl Strategy<Value = u8> {
            Range::<u8> { start: 0, end: 8 }
        }

        fn nonempty_line_count() -> impl Strategy<Value = u8> {
            Range::<u8> { start: 1, end: 8 }
        }

        use crate::adapters::mutation::prove_selection_with;
        use crate::adapters::mutation::tests::prove_selection::exercise_external_name_truth_table;
        use crate::adapters::mutation::tests::{
            ATTRIBUTION_JSON, Fake, JSON, RefusingFake, attributed_on, configuration,
            duplicate_listing, empty_attributed_on, mixed_listing,
        };
        use crate::process::Error as ProcessError;
        use proptest::prelude::*;
        use std::path::PathBuf;

        fn workspace(segment: &str) -> PathBuf {
            PathBuf::from(format!("/workspace/{segment}"))
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(4))]

            #[test]
            fn partitions_every_generated_projection_relationship(
                segment in "[a-z][a-z0-9]{0,7}"
            ) {
                let directory = workspace(&segment);
                exercise_external_name_truth_table(&directory);
                let duplicate = duplicate_listing(ATTRIBUTION_JSON);
                let mixed = mixed_listing();
                let cases = [
                    (ATTRIBUTION_JSON, true),
                    (duplicate.as_str(), false),
                    (mixed.as_str(), false),
                    (JSON, false),
                ];

                for (output, accepted) in cases {
                    let observed = prove_selection_with(
                        &Fake::new(output),
                        &directory,
                        attributed_on(&directory),
                        &configuration(),
                    );
                    prop_assert_eq!(observed.is_ok(), accepted);
                }

                let empty = prove_selection_with(
                    &Fake::new(ATTRIBUTION_JSON),
                    &directory,
                    empty_attributed_on(&directory),
                    &configuration(),
                );
                prop_assert!(matches!(
                    empty,
                    Ok(selection)
                        if selection.global_proof().is_none()
                            && selection.global_regex().is_none()
                ));

                let duplicated = duplicated_attributed_on(&directory);
                let duplicate_names = prove_selection_with(
                    &Fake::new(ATTRIBUTION_JSON),
                    &directory,
                    duplicated,
                    &configuration(),
                );
                prop_assert!(duplicate_names.is_err());

                let process = prove_selection_with(
                    &RefusingFake::new(ProcessError::Spawn {
                        command: "cargo mutants --list".to_owned(),
                        detail: segment,
                    }),
                    &directory,
                    attributed_on(&directory),
                    &configuration(),
                );
                prop_assert!(process.is_err());
            }
        }
    }

    mod prove_targets {
        use crate::adapters::mutation::prove_selection_with;
        use crate::adapters::mutation::tests::prove_targets::{
            exercise_distinct_target_projections, exercise_external_name_truth_table,
            exercise_unwritable_target_projection,
        };
        use crate::adapters::mutation::tests::{
            ATTRIBUTION_JSON, Fake, JSON, RefusingFake, completed_global_source, configuration,
            duplicate_listing, mixed_listing, prove_targets::exercise_empty_global_proof_refusals,
            selection_on, target,
        };
        use crate::adapters::mutation::tests::{completed_initial_source, empty_attributed_on};
        use crate::adapters::mutation::{Error as MutationError, prove_targets_with};
        use crate::process::Error as ProcessError;
        use proptest::prelude::*;
        use std::path::PathBuf;
        use std::sync::Arc;

        fn workspace(segment: &str) -> PathBuf {
            PathBuf::from(format!("/workspace/{segment}"))
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(4))]

            #[test]
            fn refuses_unwritable_target_inputs_without_changing_generated_workspace_evidence(
                segment in "[a-z][a-z0-9]{0,7}",
            ) {
                let directory = workspace(&segment);

                exercise_unwritable_target_projection(&directory);
            }

            #[test]
            fn keeps_generated_nonempty_target_spans_exclusive_through_execution(
                segment in "[a-z][a-z0-9]{0,7}",
                suffix in "[a-z][a-z0-9]{0,7}",
                reverse in any::<bool>(),
            ) {
                exercise_distinct_target_projections(&segment, &suffix, reverse);
            }

            #[test]
            fn partitions_every_generated_target_relationship(
                segment in "[a-z][a-z0-9]{0,7}"
            ) {
                exercise_empty_global_proof_refusals();
                let directory = workspace(&segment);
                exercise_external_name_truth_table(&directory);
                let duplicate = duplicate_listing(ATTRIBUTION_JSON);
                let mixed = mixed_listing();
                for relationship in [
                    "exact",
                    "empty",
                    "duplicate",
                    "unrequested",
                    "duplicate-proof",
                    "non-function-proof",
                    "foreign-proof",
                ] {
                    let selected = target("double_until");
                    let (output, targets, expected) = match relationship {
                        "exact" => (ATTRIBUTION_JSON, vec![selected], "accepted"),
                        "empty" => (
                            ATTRIBUTION_JSON,
                            vec![selected, target("untouched")],
                            "accepted",
                        ),
                        "duplicate" => (
                            ATTRIBUTION_JSON,
                            vec![selected.clone(), selected],
                            "duplicate",
                        ),
                        "unrequested" => (
                            ATTRIBUTION_JSON,
                            vec![target("untouched")],
                            "unrequested",
                        ),
                        "duplicate-proof" => {
                            (duplicate.as_str(), vec![selected], "projection")
                        }
                        "non-function-proof" => {
                            (mixed.as_str(), vec![selected], "projection")
                        }
                        _ => (JSON, vec![selected], "projection"),
                    };
                    let selection = selection_on(&directory);
                    let Some(proof) = selection.global_proof() else {
                        prop_assert!(false, "the fixture selection must be non-empty");
                        continue;
                    };
                    let expected_request = proof.request().clone();
                    let expected_result = Arc::clone(&proof.completed);
                    let observed = prove_targets_with(
                        &Fake::new(output),
                        &directory,
                        selection,
                        &targets,
                        &configuration(),
                    );
                    let classified = match expected {
                        "accepted" => observed.is_ok(),
                        "duplicate" => observed.as_ref().is_err_and(|error| matches!(
                            completed_global_source(
                                error,
                                &expected_request,
                                &expected_result,
                            ),
                            MutationError::DuplicateTarget { .. }
                        )),
                        "unrequested" => observed.as_ref().is_err_and(|error| matches!(
                            completed_global_source(
                                error,
                                &expected_request,
                                &expected_result,
                            ),
                            MutationError::UnrequestedTarget { .. }
                        )),
                        "projection" => matches!(
                            observed,
                            Err(MutationError::CompletedListing { failure })
                                if matches!(
                                    failure.source(),
                                    MutationError::TargetProjection { .. }
                                )
                        ),
                        _ => false,
                    };

                    prop_assert!(classified);
                }

                let empty = prove_selection_with(
                    &Fake::new("[]"),
                    &directory,
                    empty_attributed_on(&directory),
                    &configuration(),
                );
                let refused_empty_duplicate = empty.is_ok_and(|empty_selection| {
                    let expected_request =
                        empty_selection.attributed().listing().request().clone();
                    let expected_result =
                        Arc::clone(&empty_selection.attributed().listing().completed);
                    let empty_target = target("untouched");
                    prove_targets_with(
                        &Fake::new("[]"),
                        &directory,
                        empty_selection,
                        &[empty_target.clone(), empty_target],
                        &configuration(),
                    )
                    .as_ref()
                    .is_err_and(|error| {
                        matches!(
                            completed_initial_source(error, &expected_request, &expected_result),
                            MutationError::DuplicateTarget { .. }
                        )
                    })
                });
                prop_assert!(refused_empty_duplicate);

                let process = prove_targets_with(
                    &RefusingFake::new(ProcessError::Spawn {
                        command: "cargo mutants --list".to_owned(),
                        detail: segment,
                    }),
                    &directory,
                    selection_on(&directory),
                    &[target("double_until")],
                    &configuration(),
                );
                let refused = matches!(process, Err(MutationError::Process { .. }));
                prop_assert!(refused);
            }
        }
    }

    mod plan_mutation {
        use crate::adapters::mutation::tests::execution_request_at;
        use proptest::prelude::*;
        use std::path::PathBuf;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(4))]

            #[test]
            fn renders_every_generated_workspace_request(segment in "[a-z][a-z0-9]{0,7}") {
                let workspace = PathBuf::from(format!("/workspace/{segment}"));

                let observed = execution_request_at(&workspace).map(|request| {
                    let has_timeout = request.arguments.windows(2).any(|pair| {
                        pair.first().map(String::as_str) == Some("--timeout")
                            && pair.get(1).map(String::as_str) == Some("120")
                    });
                    let has_immediate_cancellation = request.arguments.windows(2).any(|pair| {
                        pair.first().map(String::as_str) == Some("--max-fail=1:immediate")
                            && pair.get(1).map(String::as_str) == Some("-E")
                    });
                    (request.directory, has_timeout, has_immediate_cancellation)
                });

                prop_assert_eq!(observed, Ok((workspace, true, true)));
            }
        }
    }

    mod parse {
        use crate::adapters::mutation::{Error as MutationError, parse};
        use proptest::prelude::*;

        const MIN_LISTING_COUNT: usize = 1;
        const MAX_LISTING_COUNT: usize = 8;
        const FUNCTION_CANDIDATE: &str = r#"[{"diff":"patch","file":"alpha/src/lib.rs","function":{"function_name":"%FUNCTION%","return_type":"-> u64","span":{"start":{"line":4,"column":1},"end":{"line":10,"column":2}}},"genre":"FnValue","name":"alpha/src/lib.rs:6:5: replace method -> u64 with 0","package":"alpha","replacement":"0","span":{"start":{"line":6,"column":5},"end":{"line":9,"column":10}}}]"#;
        const NON_FUNCTION_CANDIDATE: &str = r#"{"diff":"patch","file":"alpha/src/lib.rs","function":null,"genre":"BinaryOperator","name":"alpha/src/lib.rs:2:16: replace * with +","package":"alpha","replacement":"+","span":{"start":{"line":2,"column":16},"end":{"line":2,"column":17}}}"#;

        proptest! {
            #[test]
            fn refuses_every_out_of_range_function_position(above_max in any::<bool>()) {
                let line = if above_max { u64::from(u32::MAX) + 1 } else { 0 };
                let document = FUNCTION_CANDIDATE
                    .replace("%FUNCTION%", "method")
                    .replace(r#""line":4"#, &format!(r#""line":{line}"#));

                prop_assert!(
                    matches!(parse(&document), Err(MutationError::Candidate { .. })),
                    "out-of-range positions must fail candidate validation",
                );
            }

            #[test]
            fn projects_every_generated_function_name_to_its_item_identifier(
                owner in "[A-Z][A-Za-z0-9]{0,15}",
                method in "[a-z][a-z0-9_]{0,15}",
                qualified in any::<bool>(),
            ) {
                let function = if qualified {
                    format!("{owner}::{method}")
                } else {
                    method.clone()
                };
                let document = FUNCTION_CANDIDATE.replace("%FUNCTION%", &function);

                let observed = parse(&document).map(|candidates| {
                    candidates
                        .into_iter()
                        .map(|candidate| candidate.attribution().2.to_string())
                        .collect::<Vec<_>>()
                });

                prop_assert_eq!(observed, Ok(vec![method]));
            }

            #[test]
            fn refuses_every_generated_non_string_function_name(value in any::<bool>()) {
                let document = FUNCTION_CANDIDATE.replace(
                    r#""%FUNCTION%""#,
                    &value.to_string(),
                );

                let rejected = parse(&document).is_err();

                prop_assert!(rejected);
            }

            #[test]
            fn skips_every_generated_non_function_listing(
                count in MIN_LISTING_COUNT..=MAX_LISTING_COUNT
            ) {
                let entries = vec![NON_FUNCTION_CANDIDATE; count].join(",");
                let document = format!("[{entries}]");

                let candidates = parse(&document);

                prop_assert_eq!(candidates, Ok(Vec::new()));
            }
        }
    }
}
